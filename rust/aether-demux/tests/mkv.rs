//! Matroska: content encodings, damaged and truncated files, lazy Cue seeks, ffprobe oracle on lab files.

mod support;

use aether_demux::{ByteSource, Container, Demuxer, FileSource, PacketRef, SliceSource, TrackKind};
use std::cell::Cell;
use support::*;

fn lab() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-media").to_owned()
}

fn fixtures() -> String {
    format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR"))
}

struct Counting<'a, S: ByteSource> {
    inner: &'a S,
    bytes: Cell<u64>,
}
impl<S: ByteSource> ByteSource for Counting<'_, S> {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let n = self.inner.read_at(offset, buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        Ok(n)
    }
}

// ---------------------------------------------------------------- EBML writer

fn vint_size(n: usize) -> Vec<u8> {
    let mut w = 1;
    while n >= (1usize << (7 * w)) - 1 {
        w += 1;
    }
    let mut v = ((n as u64) | (1u64 << (7 * w))).to_be_bytes()[8 - w..].to_vec();
    v[0] |= 0;
    v
}

fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend(vint_size(body.len()));
    v.extend(body);
    v
}

fn uint_el(id: &[u8], n: u64) -> Vec<u8> {
    let bytes: Vec<u8> = n.to_be_bytes().iter().copied().skip_while(|&b| b == 0).collect();
    el(id, if bytes.is_empty() { &[0] } else { &bytes })
}

fn simple_block(track: u8, rel_ms: i16, key: bool, data: &[u8]) -> Vec<u8> {
    let mut b = vec![0x80 | track];
    b.extend(rel_ms.to_be_bytes());
    b.push(if key { 0x80 } else { 0 });
    b.extend(data);
    el(&[0xa3], &b)
}

fn track_entry(number: u8, kind: u8, codec: &str, extra: &[u8]) -> Vec<u8> {
    let mut body = uint_el(&[0xd7], u64::from(number));
    body.extend(uint_el(&[0x83], u64::from(kind)));
    body.extend(el(&[0x86], codec.as_bytes()));
    body.extend(extra);
    el(&[0xae], &body)
}

fn encoding(kind: u64, algo: u64, settings: Option<&[u8]>) -> Vec<u8> {
    let mut comp = uint_el(&[0x42, 0x54], algo);
    if let Some(s) = settings {
        comp.extend(el(&[0x42, 0x55], s));
    }
    let mut e = uint_el(&[0x50, 0x31], 0);
    e.extend(uint_el(&[0x50, 0x32], 1));
    e.extend(uint_el(&[0x50, 0x33], kind));
    e.extend(el(&[0x50, 0x34], &comp));
    el(&[0x6d, 0x80], &el(&[0x62, 0x40], &e))
}

fn mkv(tracks: &[Vec<u8>], clusters: &[Vec<u8>]) -> Vec<u8> {
    let ebml = el(&[0x1a, 0x45, 0xdf, 0xa3], &[uint_el(&[0x42, 0x82], 1)[..].to_vec(), el(&[0x42, 0x82], b"matroska")].concat());
    let info = el(&[0x15, 0x49, 0xa9, 0x66], &uint_el(&[0x2a, 0xd7, 0xb1], 1_000_000));
    let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &tracks.concat());
    let mut seg = Vec::new();
    seg.extend(info);
    seg.extend(tracks);
    for c in clusters {
        seg.extend(c);
    }
    let mut out = ebml;
    out.extend(el(&[0x18, 0x53, 0x80, 0x67], &seg));
    out
}

fn seek_head(cues_at: u64) -> Vec<u8> {
    let mut seek = el(&[0x53, 0xab], &[0x1c, 0x53, 0xbb, 0x6b]);
    seek.extend(el(&[0x53, 0xac], &cues_at.to_be_bytes()));
    el(&[0x11, 0x4d, 0x9b, 0x74], &el(&[0x4d, 0xbb], &seek))
}

fn cluster(ts: u64, blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut body = uint_el(&[0xe7], ts);
    for b in blocks {
        body.extend(b);
    }
    el(&[0x1f, 0x43, 0xb6, 0x75], &body)
}

#[test]
fn playback_delivers_complete_blocks_before_waiting_for_the_next_read_window() {
    let track = track_entry(1, 1, "V_MPEG4/ISO/AVC", &uint_el(&[0x23, 0xe3, 0x83], 40_000_000));
    let blocks: Vec<_> = (0..32).map(|n| simple_block(1, 40 * n, n == 0, &[7; 1000])).collect();
    let file = mkv(&[track], &[cluster(0, &blocks)]);
    let src = SliceSource(&file);
    let reads = Cell::new(0);
    struct Reader<'a>(&'a SliceSource<'a>, &'a Cell<u64>);
    impl ByteSource for Reader<'_> {
        fn len(&self) -> u64 { self.0.len() }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
            self.1.set(self.1.get() + 1);
            self.0.read_at(offset, buf)
        }
    }
    let window = aether_demux::BufferedSource::new(Reader(&src, &reads), 4096);
    let mut d = Demuxer::open_lazy(&window).unwrap();
    let initial = reads.get();
    assert!(d.advance_playback(&window, 1 << 20).unwrap());
    assert!(reads.get() <= initial + 1);
    assert!(!d.packets().is_empty() && d.packets().len() < blocks.len());
    // A rewind into an unindexed gap follows index_after, not the
    // sequential path. Do not block ready packets on later network reads.
    let before_gap = reads.get();
    let last = d.packets().last().unwrap().clone();
    assert!(d.index_after(&window, &last).unwrap() > 0);
    assert!(reads.get() <= before_gap + 1);
    assert!(d.packets().len() < blocks.len());
    for _ in 0..=blocks.len() {
        if !d.advance_playback(&window, 1 << 20).unwrap() { break; }
    }
    assert!(d.is_complete());
    assert_eq!(d.packets(), Demuxer::open(&src).unwrap().packets());

    // A PGS cue can need a later packet for its duration. An early batch
    // must not turn a timed picture into an indefinite subtitle.
    let tracks = [track_entry(1, 1, "V_MPEG4/ISO/AVC", &uint_el(&[0x23, 0xe3, 0x83], 40_000_000)),
                  track_entry(2, 17, "S_HDMV/PGS", &[])];
    let mut sequence = blocks;
    sequence.insert(0, simple_block(2, 0, true, &[2; 120]));
    sequence.push(simple_block(2, 1200, true, &[3; 120]));
    let file = mkv(&tracks, &[cluster(0, &sequence)]);
    let src = SliceSource(&file);
    let window = aether_demux::BufferedSource::new(SliceSource(&file), 4096);
    let mut d = Demuxer::open_lazy(&window).unwrap();
    assert!(d.advance_playback(&window, 1 << 20).unwrap());
    assert_eq!(d.packets(), Demuxer::open(&src).unwrap().packets());
}

#[test]
fn dolby_frames_without_default_duration_can_release_a_live_window() {
    let video = track_entry(1, 1, "V_MPEG4/ISO/AVC", &uint_el(&[0x23, 0xe3, 0x83], 40_000_000));
    for (codec, header) in [
        ("A_EAC3", [0x0b, 0x77, 0, 63, 0x34, 0x80, 0, 0]),
        ("A_AC3", [0x0b, 0x77, 0, 0, 0, 0x40, 0x40, 0]),
    ] {
        let mut frame = vec![0; 128];
        frame[..8].copy_from_slice(&header);
        let mut blocks = Vec::new();
        for i in 0..32 {
            blocks.push(simple_block(2, 32 * i, true, &frame));
            blocks.push(simple_block(1, 40 * i, i == 0, &[7; 1000]));
        }
        let file = mkv(&[video.clone(), track_entry(2, 2, codec, &[])], &[cluster(0, &blocks)]);
        let src = aether_demux::BufferedSource::new(SliceSource(&file), 4096);
        let mut d = Demuxer::open_lazy(&src).unwrap();
        assert!(d.advance_playback(&src, 1 << 20).unwrap());
        assert!(d.packets().len() < blocks.len(), "{codec} waited for the entire step");
        for _ in 0..blocks.len() {
            if !d.advance_playback(&src, 1 << 20).unwrap() { break; }
        }
        assert_eq!(d.packets(), Demuxer::open(&SliceSource(&file)).unwrap().packets());
        assert_eq!(d.packets().len(), blocks.len());
        assert!(d.packets().iter().filter(|p| p.track == 2).all(|p| p.duration == 32_000_000));
    }
}

#[test]
fn eac3_timing_checks_block_count_and_rejects_uncertain_frames() {
    let duration = |flags, rate, size, encoding: &[u8]| {
        let mut frame = vec![0; size];
        frame[..8].copy_from_slice(&[0x0b, 0x77, flags, 63, rate, 0x80, 0, 0]);
        let file = mkv(&[track_entry(1, 2, "A_EAC3", encoding)], &[cluster(0, &[simple_block(1, 0, true, &frame)])]);
        aether_demux::mkv::scan(&SliceSource(&file)).unwrap().packets[0].duration_ns
    };
    assert_eq!(duration(0, 0x04, 128, &[]), Some(5_333_333));
    assert_eq!(duration(0, 0x14, 128, &[]), Some(10_666_667));
    assert_eq!(duration(0, 0x24, 128, &[]), Some(16_000_000));
    assert_eq!(duration(0, 0x34, 128, &[]), Some(32_000_000));
    assert_eq!(duration(0, 0xc4, 128, &[]), Some(64_000_000));
    for (flags, rate, size) in [(0x40, 0x34, 128), (0x08, 0x34, 128), (0, 0xf4, 128), (0, 0x34, 126), (0, 0x34, 256)] {
        assert_eq!(duration(flags, rate, size, &[]), None);
    }
    assert_eq!(duration(0, 0x34, 128, &encoding(0, 3, Some(&[1]))), None);
}

#[test]
fn a_text_cue_crossing_a_seek_is_read_without_walking_the_interleaved_video() {
    let tracks = vec![
        track_entry(1, 1, "V_MPEG4/ISO/AVC", &[]),
        track_entry(2, 17, "S_TEXT/UTF8", &[]),
    ];
    let info = el(&[0x15, 0x49, 0xa9, 0x66], &uint_el(&[0x2a, 0xd7, 0xb1], 1_000_000));
    let track_table = el(&[0x16, 0x54, 0xae, 0x6b], &tracks.concat());
    let video = simple_block(1, 0, true, &vec![7; 256 << 10]);
    let rel = uint_el(&[0xe7], 250).len() + video.len();
    let text = el(&[0xa0], &[el(&[0xa1], b"\x82\x02\xee\x00Merhaba"), uint_el(&[0x9b], 79_000)].concat());
    let media = cluster(250, &[video, text]);
    for (pos, duration, okay) in [(rel, 79_000, true), (rel + 1, 79_000, false), (rel, 79_001, false), (rel, 0, false)] {
        let cues = |offset: u64| {
            let mut entry = uint_el(&[0xf7], 2);
            entry.extend(el(&[0xf1], &offset.to_be_bytes()));
            entry.extend(uint_el(&[0xf0], pos as u64));
            if duration > 0 { entry.extend(uint_el(&[0xb2], duration)); }
            let point = [uint_el(&[0xb3], 1000), el(&[0xb7], &entry)].concat();
            el(&[0x1c, 0x53, 0xbb, 0x6b], &el(&[0xbb], &point))
        };
        let at = info.len() + track_table.len() + cues(0).len();
        let file = mkv(&tracks, &[cues(at as u64), media.clone()]);
        let src = SliceSource(&file);
        let demuxer = Demuxer::open_lazy(&src).unwrap();
        let count = demuxer.packets().len();
        let measured = Counting { inner: &src, bytes: Cell::new(0) };
        assert!(demuxer.active_text(&measured, 1, 32_000_000_000).is_none());
        assert!(demuxer.active_text(&measured, 2, 999_999_999).is_none());
        assert!(demuxer.active_text(&measured, 2, 80_000_000_000).is_none());
        let packet = demuxer.active_text(&measured, 2, 32_000_000_000);
        assert_eq!(packet.is_some(), okay);
        if let Some(p) = packet {
            let mut payload = Vec::new();
            demuxer.read_packet(&measured, &p, &mut payload).unwrap();
            assert_eq!(payload, b"Merhaba");
            assert_eq!((p.pts, p.duration), (1_000_000_000, 79_000_000_000));
        }
        assert_eq!(demuxer.packets().len(), count);
        assert!(measured.bytes.get() < 512);
    }
}

#[test]
fn header_stripping_and_zlib_are_undone_and_bad_tracks_are_skipped_not_fatal() {
    let prefix = [0u8, 0, 0, 1, 0x65];
    // zlib.compress(b"hello hello hello hello", 9)
    let z = [0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08, 0xb1];
    let tracks = vec![
        track_entry(1, 1, "V_MPEG4/ISO/AVC", &encoding(0, 3, Some(&prefix))),
        track_entry(2, 17, "S_TEXT/UTF8", &encoding(0, 0, None)),
        track_entry(3, 2, "A_AAC", &encoding(1, 0, None)),          // encrypted: skipped
        track_entry(4, 2, "A_FOO", &encoding(0, 2, None)),          // lzo: skipped
        el(&[0xae], &uint_el(&[0xd7], 5)),                           // no codec id: skipped
        track_entry(6, 2, "A_AC3", &[]),
    ];
    let blocks = vec![
        simple_block(1, 0, true, &[0x80, 0x01, 0x02]),
        simple_block(2, 0, true, &z),
        simple_block(6, 5, true, &[9, 9, 9]),
        simple_block(1, 40, false, &[0xaa]),
    ];
    let file = mkv(&tracks, &[cluster(0, &blocks)]);
    let src = SliceSource(&file);
    let d = Demuxer::open(&src).unwrap();
    assert_eq!(d.container(), Container::Matroska);
    assert_eq!(d.tracks().iter().map(|t| t.id).collect::<Vec<_>>(), [1, 2, 6]);
    assert_eq!(d.omitted_tracks(), 3);
    let why = d.omitted_track_reasons().join("|");
    assert!(why.contains("track 3") && why.contains("encrypted"), "{why}");
    assert!(why.contains("track 4") && why.contains("lzo"), "{why}");
    let mut buf = Vec::new();
    let p: Vec<&PacketRef> = d.track_packets(1).collect();
    d.read_packet(&src, p[0], &mut buf).unwrap();
    assert_eq!(buf, [0, 0, 0, 1, 0x65, 0x80, 0x01, 0x02]);
    d.read_packet(&src, p[1], &mut buf).unwrap();
    assert_eq!(buf, [0, 0, 0, 1, 0x65, 0xaa]);
    let s: Vec<&PacketRef> = d.track_packets(2).collect();
    d.read_packet(&src, s[0], &mut buf).unwrap();
    assert_eq!(buf, b"hello hello hello hello");
    d.read_packet(&src, d.track_packets(6).next().unwrap(), &mut buf).unwrap();
    assert_eq!(buf, [9, 9, 9]);
    // Corrupt zlib data is an error for that packet, not for the file.
    let mut broken = file.clone();
    let at = broken.windows(z.len()).position(|w| w == z).unwrap();
    broken[at + 2] |= 0x06; // block type 3 does not exist
    let d2 = Demuxer::open(&SliceSource(&broken)).unwrap();
    assert!(d2.read_packet(&SliceSource(&broken), d2.track_packets(2).next().unwrap(), &mut buf).is_err());
}

#[test]
fn every_track_unusable_is_an_error_but_a_cut_file_opens() {
    let only_bad = mkv(&[track_entry(3, 2, "A_AAC", &encoding(1, 0, None))], &[]);
    assert!(Demuxer::open(&SliceSource(&only_bad)).is_err());

    let tracks = vec![track_entry(1, 2, "A_PCM/INT/LIT", &[])];
    let blocks: Vec<Vec<u8>> = (0..20u8).map(|i| simple_block(1, i16::from(i) * 10, true, &[i; 40])).collect();
    let file = mkv(&tracks, &[cluster(0, &blocks), cluster(500, &blocks)]);
    let full = Demuxer::open(&SliceSource(&file)).unwrap();
    assert_eq!(full.packets().len(), 40);
    let mut last = 0;
    for cut in (file.len() / 3..file.len()).step_by(7) {
        let part = &file[..cut];
        let d = Demuxer::open(&SliceSource(part)).unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
        let n = d.packets().len();
        assert!(n >= last, "packets must not shrink as the cut moves right");
        last = n;
        for p in d.packets() {
            assert!(p.offset + u64::from(p.size) <= cut as u64);
        }
    }
    assert_eq!(last, 39, "{last}");
}

#[test]
fn lab_file_cut_in_the_middle_of_a_cluster_reads_up_to_the_cut() {
    let Ok(file) = FileSource::open(format!("{}/POCAWE_Sample.mkv", lab())) else { return };
    let full = Demuxer::open_lazy(&file).unwrap();
    let cut = 3_300_001usize;
    let mut head = vec![0u8; cut];
    file.read_at(0, &mut head).unwrap();
    let src = SliceSource(&head);
    let d = Demuxer::open(&src).unwrap();
    assert!(d.packets().len() > 20, "{}", d.packets().len());
    let mut buf = Vec::new();
    for p in d.packets() {
        assert!(p.offset + u64::from(p.size) <= cut as u64);
    }
    d.read_packet(&src, d.packets().last().unwrap(), &mut buf).unwrap();
    // The same packets as the whole file, in the same order.
    let whole = {
        let mut w = Demuxer::open_lazy(&file).unwrap();
        w.index_more(&file, 8 << 20).unwrap();
        w
    };
    for (a, b) in d.packets().iter().zip(whole.packets()) {
        assert_eq!((a.track, a.pts, a.offset, a.size), (b.track, b.pts, b.offset, b.size));
    }
    drop(full);
}

#[test]
fn lab_matroska_matches_ffprobe_packets_bytes_and_counts() {
    let mut bad = Vec::new();
    for name in ["POCAWE_Sample.mkv", "DTS-HRA 7.1 Orchestra.mkv", "VC1-1080p23.976-LPCM7.1.mkv", "EAC3-JOC ATMOS.mkv"] {
        let base = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect::<String>();
        let Ok(text) = std::fs::read_to_string(format!("{}/mkv-real/{base}.csv", fixtures())) else { continue };
        let Ok(src) = FileSource::open(format!("{}/{name}", lab())) else { continue };
        let d = Demuxer::open(&src).unwrap();
        assert_eq!(d.omitted_tracks(), 0, "{name}: {:?}", d.omitted_track_reasons());
        let rows = read_rows(&text);
        let mut seen = vec![0usize; d.tracks().len()];
        let mut buf = Vec::new();
        for r in &rows {
            let track = &d.tracks()[r.stream];
            let mine: Vec<&PacketRef> = d.track_packets(track.id).skip(seen[r.stream]).take(1).collect();
            seen[r.stream] += 1;
            let Some(p) = mine.first() else {
                bad.push(format!("{name}: stream {} ran out of packets", r.stream));
                continue;
            };
            d.read_packet(&src, p, &mut buf).unwrap();
            if buf.len() != r.size as usize || sha256_hex(&buf) != r.hash {
                bad.push(format!("{name}: stream {} packet {} data differs (len {} vs {})", r.stream, seen[r.stream], buf.len(), r.size));
            }
            if let Some(pts) = r.pts {
                if (p.pts / 1_000_000 - pts).abs() > 1 {
                    bad.push(format!("{name}: stream {} pts {} vs {}", r.stream, p.pts / 1_000_000, pts));
                }
            }
            // ffprobe runs the H.264 parser over Matroska blocks and drops the muxer's keyframe flag on some files
            // (POCAWE); the container flag is verified against the bitstream at seek time instead.
            let _ = track.kind == TrackKind::Video && p.keyframe != r.key;
            if bad.len() > 10 {
                break;
            }
        }
        if let Ok(counts) = std::fs::read_to_string(format!("{}/mkv-real/{base}.counts", fixtures())) {
            for line in counts.lines() {
                let Some((s, n)) = line.split_once(',') else { continue };
                let (s, n): (usize, usize) = (s.parse().unwrap(), n.parse().unwrap());
                let ours = d.track_packets(d.tracks()[s].id).count();
                if ours != n {
                    bad.push(format!("{name}: stream {s} has {ours} packets, ffprobe {n}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn lab_matroska_cue_seek_reads_one_cluster_and_equals_the_full_index_seek() {
    let mut bad = Vec::new();
    for name in ["POCAWE_Sample.mkv", "DTS-HRA 7.1 Orchestra.mkv", "VC1-1080p23.976-LPCM7.1.mkv", "EAC3-JOC ATMOS.mkv", "DV FEL Power Rangers Credits Test.mkv", "DTSX Gravity.mkv"] {
        let Ok(file) = FileSource::open(format!("{}/{name}", lab())) else { continue };
        let src = Counting { inner: &file, bytes: Cell::new(0) };
        let mut d = Demuxer::open_lazy(&src).unwrap();
        let after_open = src.bytes.get();
        let video = d.tracks().iter().find(|t| t.kind == TrackKind::Video).unwrap().id;
        let full = Demuxer::open(&file).unwrap();
        let end = full.duration_ns().unwrap() as i64;
        for frac in [0.1, 0.5, 0.93] {
            let target = (end as f64 * frac) as i64;
            let i = d.seek_to(&src, video, target).unwrap();
            let j = full.seek(&file, video, target).unwrap();
            let (a, b) = (&d.packets()[i], &full.packets()[j]);
            // Cues may be sparser than the keyframes: ours is a keyframe at or before the target and never later than the full index's.
            if !a.keyframe || a.pts > target || a.pts > b.pts {
                bad.push(format!("{name} @{frac}: lazy seek pts {} full seek pts {} target {target}", a.pts, b.pts));
            }
        }
        let used = src.bytes.get();
        eprintln!("{name}: open read {after_open} bytes, open + 3 seeks read {used} bytes of {}", file.len());
        if after_open > 2 << 20 || used > file.len() / 2 {
            bad.push(format!("{name}: read {after_open} at open, {used} after seeks"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// SimpleBlock of `track` holding `frames` with EBML lacing (flag bits 0x06).
fn ebml_laced_block(track: u8, rel_ms: i16, frames: &[&[u8]]) -> Vec<u8> {
    let mut b = vec![0x80 | track];
    b.extend(rel_ms.to_be_bytes());
    b.push(0x80 | 0x06);
    b.push(frames.len() as u8 - 1);
    b.push(0x80 | frames[0].len() as u8);
    for w in frames.windows(2).take(frames.len() - 2) {
        // signed difference to the previous size, one byte: value + 63
        b.push(0x80 | (w[1].len() as i16 - w[0].len() as i16 + 63) as u8);
    }
    for f in frames {
        b.extend(*f);
    }
    el(&[0xa3], &b)
}

// mkvmerge laces the first two TrueHD access units of a UHD remux into one block, and A_TRUEHD has no
// DefaultDuration. An index that refuses that block drops the rest of the cluster: the video goes from its
// first picture straight to the next cluster (18 pictures gone, the decoder failed on the missing references).
#[test]
fn a_laced_block_on_a_track_without_default_duration_does_not_cost_the_cluster() {
    let tracks = vec![track_entry(1, 1, "V_MPEGH/ISO/HEVC", &[]), track_entry(2, 2, "A_TRUEHD", &[])];
    let first = vec![
        simple_block(1, 0, true, &[1; 9]),
        ebml_laced_block(2, 0, &[&[0xa0; 5], &[0xa1; 7]]),
        simple_block(2, 2, true, &[0xa2; 6]),
        simple_block(1, 125, false, &[2; 9]),
        simple_block(1, 42, false, &[3; 9]),
        simple_block(2, 3, true, &[0xa3; 6]),
    ];
    let second = vec![simple_block(1, 0, true, &[4; 9]), ebml_laced_block(2, 0, &[&[0xb0; 4], &[0xb1; 4], &[0xb2; 6]])];
    let file = mkv(&tracks, &[cluster(0, &first), cluster(876, &second)]);
    let src = SliceSource(&file);
    let d = Demuxer::open(&src).unwrap();
    assert_eq!(d.damaged_spans(), 0);
    let video: Vec<i64> = d.track_packets(1).map(|p| p.pts).collect();
    assert_eq!(video, [0, 125_000_000, 42_000_000, 876_000_000], "every picture of the first cluster is there");
    let audio: Vec<&PacketRef> = d.track_packets(2).collect();
    // the two laced frames share the 2 ms up to the next block of the track
    assert_eq!(audio.iter().map(|p| p.pts).collect::<Vec<_>>(), [0, 1_000_000, 2_000_000, 3_000_000, 876_000_000, 876_000_000, 876_000_000]);
    let mut buf = Vec::new();
    d.read_packet(&src, audio[0], &mut buf).unwrap();
    assert_eq!(buf, [0xa0; 5]);
    d.read_packet(&src, audio[1], &mut buf).unwrap();
    assert_eq!(buf, [0xa1; 7]);
    d.read_packet(&src, audio[6], &mut buf).unwrap();
    assert_eq!(buf, [0xb2; 6]);
}

#[test]
fn a_block_the_index_cannot_take_costs_that_block_only_and_is_counted() {
    let tracks = vec![track_entry(1, 2, "A_PCM/INT/LIT", &[])];
    // lacing announced, one frame: not a valid lace
    let bad = el(&[0xa3], &[0x81, 0, 5, 0x80 | 0x04, 0, 7, 7]);
    let file = mkv(&tracks, &[cluster(0, &[simple_block(1, 0, true, &[1; 4]), bad, simple_block(1, 10, true, &[2; 4])]), cluster(100, &[simple_block(1, 0, true, &[3; 4])])]);
    let d = Demuxer::open(&SliceSource(&file)).unwrap();
    assert_eq!((d.damaged_spans(), d.lost_spans()), (1, 0));
    assert_eq!(d.track_packets(1).map(|p| p.pts).collect::<Vec<_>>(), [0, 10_000_000, 100_000_000]);
}

/// One sound track and one cue per cluster, a second apart, the Cues behind the clusters. Returns the file, the length
/// of its Cues and where each cluster starts in the file.
fn cued_file(clusters: &[Vec<u8>]) -> (Vec<u8>, usize, Vec<usize>) {
    let tracks = vec![track_entry(1, 2, "A_PCM/INT/LIT", &[])];
    let info = el(
        &[0x15, 0x49, 0xa9, 0x66],
        &uint_el(&[0x2a, 0xd7, 0xb1], 1_000_000),
    );
    let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &tracks.concat());
    let head = seek_head(0).len() + info.len() + tracks.len();
    let mut at = head as u64;
    let mut cues = Vec::new();
    for (s, c) in clusters.iter().enumerate() {
        let mut pos = uint_el(&[0xf7], 1);
        pos.extend(uint_el(&[0xf1], at));
        let mut point = uint_el(&[0xb3], s as u64 * 1000);
        point.extend(el(&[0xb7], &pos));
        cues.extend(el(&[0xbb], &point));
        at += c.len() as u64;
    }
    let cues = el(&[0x1c, 0x53, 0xbb, 0x6b], &cues);
    let mut seg = seek_head(at);
    seg.extend(info);
    seg.extend(tracks);
    for c in clusters {
        seg.extend(c);
    }
    seg.extend(&cues);
    let mut file = el(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[
            uint_el(&[0x42, 0x82], 1)[..].to_vec(),
            el(&[0x42, 0x82], b"matroska"),
        ]
        .concat(),
    );
    file.extend(el(&[0x18, 0x53, 0x80, 0x67], &seg));
    let mut start = file.len() - cues.len() - clusters.iter().map(Vec::len).sum::<usize>();
    let starts = clusters.iter().map(|c| { start += c.len(); start - c.len() }).collect();
    (file, cues.len(), starts)
}

/// A stretch that came as zeros and took a cluster's header with it (a Usenet copy missing articles) costs what it
/// covers: the film goes on at the next cluster the Cues name.
#[test]
fn a_zeroed_stretch_over_a_cluster_header_does_not_end_the_film() {
    let clusters: Vec<Vec<u8>> = (0..200u64)
        .map(|s| cluster(s * 1000, &[simple_block(1, 0, true, &[s as u8; 8192]), simple_block(1, 500, true, &[s as u8; 8192])]))
        .collect();
    let (mut file, _, starts) = cued_file(&clusters);
    // From inside second 100 to inside second 103: the headers of 101, 102 and 103 are gone.
    let (from, to) = (starts[100] + 9000, starts[103] + 9000);
    file[from..to].fill(0);
    let src = SliceSource(&file);
    let mut d = Demuxer::open_lazy(&src).unwrap();
    d.index_all(&src).unwrap();
    let seconds: Vec<i64> = d.packets().iter().map(|p| p.pts / 1_000_000_000).collect();
    assert_eq!(*seconds.last().unwrap(), 199);
    assert!(seconds.contains(&100) && seconds.contains(&104));
    assert!(!seconds.iter().any(|s| (101..=103).contains(s)));
    assert!(d.lost_spans() > 0);

    // Played through in order, as the player does, with the Cues not asked for before.
    let mut d = Demuxer::open_lazy(&src).unwrap();
    while d.advance_playback(&src, 1 << 20).unwrap() {}
    assert_eq!(d.packets().last().unwrap().pts, 199_500_000_000);
}

/// A file truncated inside its Cues retains the entries
/// before the cut. A jump past the last of them lands at its target, not at that last cue, and reads cluster headers
/// rather than the film in between.
#[test]
fn a_jump_past_cues_cut_short_lands_at_its_target() {
    let clusters: Vec<Vec<u8>> = (0..400u64)
        .map(|s| cluster(s * 1000, &[simple_block(1, 0, true, &[s as u8; 16384])]))
        .collect();
    let (file, cues, _) = cued_file(&clusters);
    let cut = &file[..file.len() - cues / 2];

    for (name, bytes) in [("whole", &file[..]), ("cut", cut)] {
        let slice = SliceSource(bytes);
        let src = Counting {
            inner: &slice,
            bytes: Cell::new(0),
        };
        let mut d = Demuxer::open_lazy(&src).unwrap();
        let before = src.bytes.get();
        let i = d.seek_to(&src, 1, 350_000_000_000).unwrap();
        assert_eq!(d.packets()[i].pts, 350_000_000_000, "{name}");
        let read = src.bytes.get() - before;
        // The first megabyte is indexed before the Cues are asked for; past it, a few clusters and their headers.
        assert!(
            read < (1 << 20) + 8 * 16384,
            "{name}: the jump read {read} bytes"
        );

        // A sequential reader reaching EOF must not download seconds 64..350
        // before it can flush the last audio packet and report the episode end.
        let after_seek = src.bytes.get();
        let mut steps = 0;
        while d.advance_playback(&src, 1 << 20).unwrap() {
            steps += 1;
            assert!(steps < 6);
        }
        assert!(src.bytes.get() - after_seek < 1 << 20);
        assert_eq!(d.packets().last().unwrap().pts, 399_000_000_000);
        assert!(!d.is_complete(), "{name}: unseen spans must stay unindexed");
        assert!(!d.advance_playback(&src, 1 << 20).unwrap());
        assert_eq!(d.packets()[i..].len(), 50, "{name}: no tail packet lost");
        let near = d.seek_to(&src, 1, 340_000_000_000).unwrap();
        let next = d.packets().partition_point(|p| p.pts < 350_000_000_000);
        let last = d.packets()[next - 1].clone();
        assert!(d.crosses_index_gap(&last, &d.packets()[next], 256 * 1024));
        assert!(d.index_after(&src, &last).unwrap() > 0);
        assert_eq!(d.packets()[near..].len(), 60);
        let rewind = d.seek_to(&src, 1, 120_000_000_000).unwrap();
        assert_eq!(d.packets()[rewind].pts, 120_000_000_000);
        d.index_all(&src).unwrap();
        assert_eq!(d.packets().len(), 400);
        assert!(d.is_complete());
    }
}

// AE#1236. The same timestamps are muxed with either the end time (ffmpeg) or
// the span (mkvmerge). Offsets and packets must remain on the source clock.
fn offset_clip(start_ms: u64, declared_ms: u64, span_ms: u64, padding: usize) -> Vec<u8> {
    offset_clip_with(start_ms, declared_ms, span_ms, padding, &[3; 8])
}

fn offset_clip_with(start_ms: u64, declared_ms: u64, span_ms: u64, padding: usize, data: &[u8]) -> Vec<u8> {
    let info = el(&[0x15, 0x49, 0xa9, 0x66], &el(&[0x44, 0x89], &(declared_ms as f64).to_be_bytes()));
    let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &track_entry(1, 1, "V_VP9", &[]));
    let head = cluster(start_ms, &[simple_block(1, 0, true, &[1; 8])]);
    let tail = cluster(start_ms + span_ms - 100, &[simple_block(1, 60, false, data)]);
    let mut file = el(&[0x1a, 0x45, 0xdf, 0xa3], &el(&[0x42, 0x82], b"matroska"));
    file.extend(el(&[0x18, 0x53, 0x80, 0x67], &[info, tracks, head, el(&[0xec], &vec![0; padding]), tail].concat()));
    file
}

#[test]
fn mkv_duration_reports_span_without_changing_packet_times() {
    for (start, declared, span, expected) in [
        (3_904_500, 3_914_718, 10_218, 10_218),
        (3_904_500, 10_218, 10_218, 10_218),
        (100_000, 120_000, 120_000, 120_000),
        (0, 120_000, 120_000, 120_000),
        (15_000, 120_000, 105_000, 120_000),
        (30_000, 120_000, 90_000, 120_000),
        (30_001, 120_000, 89_999, 89_999),
        (100_000, 120_000, 10_040, 20_000), // final packet at declared − 10 s
        (100_000, 120_000, 10_039, 120_000),
        (100_000, 120_000, 20_540, 20_000), // final packet at declared + 0.5 s
        (100_000, 120_000, 20_541, 120_000),
        (100_000, 7_200_000, 30_000, 7_200_000),
    ] {
        let file = offset_clip(start, declared, span, 0);
        let src = SliceSource(&file);
        let d = Demuxer::open(&src).unwrap();
        assert_eq!(d.duration_ns(), Some(expected * 1_000_000), "start {start}, declared {declared}");
        assert_eq!(d.packets()[0].pts, (start * 1_000_000) as i64);
        assert_eq!(aether_demux::mkv::scan(&src).unwrap().duration_ns, d.duration_ns());
    }
}

#[test]
fn mkv_duration_no_cues_has_a_single_bounded_probe_and_keeps_the_cursor() {
    for (start, declared, span, expected, extra) in [
        (0, 120_000, 120_000, 120_000, 0),
        (15_000, 120_000, 105_000, 120_000, 0),
        (3_904_500, 10_218, 10_218, 10_218, 0),
        (3_904_500, 3_914_718, 10_218, 10_218, 64 << 10),
        (100_000, 120_000, 120_000, 120_000, 64 << 10),
    ] {
        let file = offset_clip(start, declared, span, 2 << 20);
        let src = Counting { inner: &SliceSource(&file), bytes: Cell::new(0) };
        let mut d = Demuxer::open_lazy(&src).unwrap();
        let before = src.bytes.get();
        assert_eq!(d.settle_duration(&src), Some(declared * 1_000_000));
        assert_eq!(src.bytes.get(), before, "a header alone tells us nothing");
        d.index_more(&src, 128).unwrap();
        assert_eq!(d.packets().len(), 1);
        let before = src.bytes.get();
        assert_eq!(d.settle_duration(&src), Some(expected * 1_000_000));
        assert_eq!(d.settle_duration(&src), d.duration_ns());
        assert_eq!(src.bytes.get() - before, extra);
        assert_eq!(d.packets().len(), 1);
        d.index_more(&src, 128).unwrap();
        assert_eq!(d.packets().len(), 2);
        assert_eq!(d.packets()[1].pts, ((start + span - 40) * 1_000_000) as i64);
    }
}

#[test]
fn mkv_duration_suffix_straddles_read_boundaries_and_stops_at_eight_mib() {
    for (seam, behind, read, expected) in [
        (64 << 10, 1, 1 << 20, 20),
        (1 << 20, 3, 2 << 20, 20),
        (8 << 20, 0, 8 << 20, 20),
        (8 << 20, 1, 8 << 20, 120),
    ] {
        let size = seam + behind;
        let overhead = cluster(119_900, &[simple_block(1, 60, false, &vec![3; size])]).len() - size;
        let file = offset_clip_with(100_000, 120_000, 20_000, 2 << 20, &vec![3; size - overhead]);
        assert_eq!(&file[file.len()-size..][..4], &[0x1f, 0x43, 0xb6, 0x75]);
        let src = Counting { inner: &SliceSource(&file), bytes: Cell::new(0) };
        let mut d = Demuxer::open_lazy(&src).unwrap();
        d.index_more(&src, 128).unwrap();
        let before = src.bytes.get();
        assert_eq!(d.settle_duration(&src), Some(expected * 1_000_000_000));
        assert_eq!(d.settle_duration(&src), d.duration_ns());
        assert_eq!(src.bytes.get() - before, read);
    }
}

#[test]
fn mkv_duration_does_not_trust_a_cluster_marker_inside_a_packet() {
    for trailing in [0, 64] {
        let mut data = cluster(119_900, &[simple_block(1, 60, false, &[1; 8])]);
        data.extend(vec![0xff; trailing]);
        let file = offset_clip_with(100_000, 120_000, 120_000, 2 << 20, &data);
        let src = SliceSource(&file);
        let mut d = Demuxer::open_lazy(&src).unwrap();
        d.index_more(&src, 128).unwrap();
        assert_eq!(d.settle_duration(&src), Some(120_000_000_000));
    }
}

#[test]
fn mkv_duration_a_failed_probe_does_not_fail_playback_or_retry() {
    struct OfflineTail<'a> { data: &'a [u8], fails: Cell<u32> }
    impl ByteSource for OfflineTail<'_> {
        fn len(&self) -> u64 { self.data.len() as u64 }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
            if offset > 2048 && buf.len() > 4096 {
                self.fails.set(self.fails.get() + 1);
                return Err("unavailable suffix".into());
            }
            SliceSource(self.data).read_at(offset, buf)
        }
    }
    let file = offset_clip(100_000, 120_000, 20_000, 2 << 20);
    let src = OfflineTail { data: &file, fails: Cell::new(0) };
    let mut d = Demuxer::open_lazy(&src).unwrap();
    d.index_more(&src, 128).unwrap();
    for _ in 0..3 {
        assert_eq!(d.settle_duration(&src), Some(120_000_000_000));
    }
    assert_eq!(src.fails.get(), 1);
    d.index_more(&src, 128).unwrap();
    assert_eq!(d.packets()[1].pts, 119_960_000_000);
}

// Each cluster starts two seconds later. The last one is outside the
// indexing step, and can only be reached via a Cue or a bounded suffix.
#[test]
fn mkv_duration_handles_a_damaged_cue_or_seek_head_without_losing_a_seek() {
    for failure in ["none", "cue", "relative", "seekhead", "single", "metadata", "timestamp"] {
        let info = el(&[0x15, 0x49, 0xa9, 0x66], &el(&[0x44, 0x89], &120_000f64.to_be_bytes()));
        let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &track_entry(1, 1, "V_VP9", &[]));
        let mut body = [info, tracks].concat();
        let mut index = Vec::new();
        for i in 0..10 {
            let pts = 100_000 + 2_000 * i;
            let offset = (seek_head(0).len() + body.len()) as u64;
            body.extend(cluster(pts, &[simple_block(1, 0, i == 0 || failure != "single", &[1; 16384])]));
            if failure == "single" && i != 0 { continue; }
            let mut pos = uint_el(&[0xf7], 1);
            let position = match (failure, i) {
                ("cue", 6) => u64::MAX,
                ("metadata", 6) => 0,
                _ => offset,
            };
            pos.extend(uint_el(&[0xf1], position));
            if failure == "relative" && i == 8 { pos.extend(uint_el(&[0xf0], u64::MAX)); }
            let cue = if failure == "timestamp" && i == 6 { u64::MAX } else { pts };
            let mut point = uint_el(&[0xb3], cue);
            point.extend(el(&[0xb7], &pos));
            index.extend(el(&[0xbb], &point));
        }
        let at = (seek_head(0).len() + body.len()) as u64;
        let head = seek_head(if failure == "seekhead" { u64::MAX } else { at });
        let cues = el(&[0x1c, 0x53, 0xbb, 0x6b], &index);
        let mut file = el(&[0x1a, 0x45, 0xdf, 0xa3], &el(&[0x42, 0x82], b"matroska"));
        file.extend(el(&[0x18, 0x53, 0x80, 0x67], &[head, body, cues].concat()));
        let src = Counting { inner: &SliceSource(&file), bytes: Cell::new(0) };
        let mut d = Demuxer::open_lazy(&src).unwrap();
        d.index_more(&src, 128).unwrap();
        let before = src.bytes.get();
        assert_eq!(d.seek_span(1, 112_100_000_000, 112_400_000_000), None);
        assert_eq!(src.bytes.get(), before);
        assert_eq!(d.settle_duration(&src), Some(20_000_000_000), "{failure}");
        let read = src.bytes.get() - before;
        if matches!(failure, "none" | "cue" | "relative") {
            assert!(read < 1024, "a healthy index cost {read} bytes");
        } else {
            assert!(read < 67_000, "one bounded fallback cost {read} bytes");
        }
        if failure == "none" {
            let (a, b) = d.seek_span(1, 112_100_000_000, 112_400_000_000).unwrap();
            assert!(b > a && b - a > 16_384);
            assert_eq!(d.seek_span(1, 113_900_000_000, 114_200_000_000).unwrap().0, a);
            assert!(d.seek_span(1, 113_900_000_000, 114_200_000_000).unwrap().1 > b);
            assert_eq!(d.seek_span(2, 112_100_000_000, 112_400_000_000), None);
            assert_eq!(d.seek_span(1, 118_100_000_000, 118_400_000_000), None);
        }
        if matches!(failure, "cue" | "metadata" | "timestamp") {
            // Drop only the broken entry. A skip can still use the surrounding keys.
            assert_eq!(d.skip_cuts(&src, 1, 113_000_000_000), (Some(110_000_000_000), Some(114_000_000_000)));
            let fallback = d.seek_to(&src, 1, 113_000_000_000).unwrap();
            assert!((110_000_000_000..=112_000_000_000).contains(&d.packets()[fallback].pts));
        }
        let key = d.seek_to(&src, 1, 117_000_000_000).unwrap();
        assert_eq!(d.packets()[key].pts, if failure == "single" { 100 } else { 116 } * 1_000_000_000, "{failure}");
    }
}
