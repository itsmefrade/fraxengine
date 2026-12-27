//! TrueHD Atmos built from its lossless bed (`atmos::TrueHdAtmos`). Uses local raw .thd files named by
//! AETHER_ATMOS_THD (an Atmos stream) and AETHER_TRUEHD71_THD (plain 7.1); skipped without them.
use aether_audio::atmos::{Error, LABELS, TrueHdAtmos};

fn file(var: &str) -> Option<Vec<u8>> {
    std::fs::read(std::env::var(var).ok()?).ok()
}

fn run(d: &mut TrueHdAtmos, bytes: &[u8]) -> Result<(usize, Vec<f64>), Error> {
    let mut frames = 0;
    let mut energy = vec![0.; LABELS.len()];
    for chunk in bytes.chunks(32768) {
        d.push(chunk)?;
        while let Some(b) = d.pull()? {
            assert_eq!(b.planes.len(), 12);
            for (c, p) in b.planes.iter().enumerate() {
                energy[c] += p.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
            frames += b.planes[0].len();
        }
    }
    Ok((frames, energy))
}

#[test]
fn an_atmos_stream_gives_7_1_4_with_its_heights() {
    let Some(bytes) = file("AETHER_ATMOS_THD") else { return eprintln!("skipped: no AETHER_ATMOS_THD") };
    let mut d = TrueHdAtmos::new();
    let (frames, energy) = run(&mut d, &bytes).unwrap();
    assert!(frames > 48_000 * 10);
    assert!(d.updates > 0, "the objects were placed");
    let total: f64 = energy.iter().sum();
    let heights: f64 = energy[8..].iter().sum();
    assert!(heights > 0.01 * total, "heights carry {:.3} of the energy", heights / total);
}

#[test]
fn a_start_in_the_middle_finds_the_next_major_sync() {
    let Some(bytes) = file("AETHER_ATMOS_THD") else { return eprintln!("skipped: no AETHER_ATMOS_THD") };
    let mut d = TrueHdAtmos::new();
    let from = bytes.len() * 2 / 5 + 1234;
    let (frames, energy) = run(&mut d, &bytes[from..]).unwrap();
    assert!(frames > 48_000 * 10);
    assert!(energy[8..].iter().sum::<f64>() > 0.);
    assert!(d.damaged < 5, "{} access units damaged", d.damaged);
}

#[test]
fn plain_truehd_is_not_atmos() {
    let Some(bytes) = file("AETHER_TRUEHD71_THD") else { return eprintln!("skipped: no AETHER_TRUEHD71_THD") };
    let mut d = TrueHdAtmos::new();
    assert_eq!(run(&mut d, &bytes).unwrap_err(), Error::NotAtmos);
}

#[test]
fn the_atmos_codec_plays_plain_truehd_as_its_7_1() {
    use aether_audio::decoder::{Codec, open};
    for (var, channels) in [("AETHER_TRUEHD71_THD", 8), ("AETHER_ATMOS_THD", 12)] {
        let Some(bytes) = file(var) else { return eprintln!("skipped: no {var}") };
        let mut d = open(Codec::TrueHdAtmos).unwrap();
        let mut frames = 0;
        for chunk in bytes[..bytes.len().min(4 << 20)].chunks(16384) {
            d.push_packet(chunk).unwrap();
            while let Some(b) = d.pull().unwrap() {
                assert_eq!(b.channels(), channels, "{var}");
                frames += b.frames;
            }
        }
        assert!(frames > 48_000, "{var}: {frames} frames");
    }
}

#[test]
fn a_start_before_the_major_sync_keeps_every_access_unit_in_place() {
    let Some(bytes) = file("AETHER_ATMOS_THD") else { return eprintln!("skipped: no AETHER_ATMOS_THD") };
    // The whole file against the same file from an access unit that is not a major sync: the output is shorter by
    // exactly the frames cut off, so the dropped access units came back as silence and the rest stays on its time.
    let mut whole = TrueHdAtmos::new();
    let (all, _) = run(&mut whole, &bytes).unwrap();
    whole.finish();
    let mut tail = 0;
    while let Some(b) = whole.pull().unwrap() { tail += b.planes[0].len(); }
    // An access unit boundary a little way in: TrueHD access units start with a 4-byte header whose first nibble
    // pair gives the length in 16-bit words; walk them.
    let mut at = 0usize;
    let mut aus = 0;
    while aus < 1001 {
        let words = (((bytes[at] & 0x0f) as usize) << 8) | bytes[at + 1] as usize;
        at += words * 2;
        aus += 1;
    }
    let mut part = TrueHdAtmos::new();
    let (cut, _) = run(&mut part, &bytes[at..]).unwrap();
    part.finish();
    let mut tail2 = 0;
    while let Some(b) = part.pull().unwrap() { tail2 += b.planes[0].len(); }
    assert_eq!((all + tail) - (cut + tail2), 1001 * 40, "frames from the first access unit given");
}
