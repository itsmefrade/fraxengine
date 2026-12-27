// SPDX-License-Identifier: LGPL-3.0-only
// FFmpeg reference decoder copyright (c) 2005 Fabrice Bellard (LGPL-2.1-or-later). See ../NOTICE.
//! DVD subtitles (VobSub: Matroska `S_VOBSUB`, MPEG-PS stream 0x20 to 0x3f).
//!
//! Follows FFmpeg's `dvdsubdec.c`. A packet is one sub-picture unit (SPU): its size, the offset of its first control
//! sequence, two fields of 2-bit run-length coded pixels, then the control sequences, each with a delay from the
//! packet's pts (in units of 1024/90000 s) and commands: forced start (0x00), start (0x01), stop (0x02), the four
//! colours as indexes into the 16-entry palette (0x03), their 4-bit alphas (0x04), the area (0x05) and the offsets of the
//! two fields (0x06). The palette and the frame size come from the `.idx` text that Matroska keeps as CodecPrivate
//! (`size: 720x480`, `palette: 000000, ...`); without a palette the colours are guessed as FFmpeg does. Transparent rows
//! and columns around the picture are cropped, as FFmpeg does.
//!
//! An SPU that arrives in pieces (MPEG-PS) is put back together from its size field.

use crate::pgs::{Display, PgsBitmap};

/// FFmpeg's default when the track has no palette: yellow, in levels.
const GUESS_COLOUR: u32 = 0xffff00;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VobSubHeader {
    /// `size:` of the `.idx`, the frame the positions are in.
    pub size: Option<(u32, u32)>,
    /// `palette:`, 16 RGB entries.
    pub palette: Option<[u32; 16]>,
    /// `forced subs: on`: only the pictures started by a forced start are shown.
    pub forced_only: bool,
}

/// Reads the `.idx` header text (Matroska CodecPrivate). Unknown lines are ignored.
pub fn parse_idx(text: &[u8]) -> VobSubHeader {
    let text = String::from_utf8_lossy(text);
    let mut h = VobSubHeader { size: None, palette: None, forced_only: false };
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "size" => {
                if let Some((w, h2)) = value.split_once('x') {
                    if let (Ok(w), Ok(hh)) = (w.trim().parse::<u32>(), h2.trim().parse::<u32>()) {
                        if (1..=4096).contains(&w) && (1..=4096).contains(&hh) {
                            h.size = Some((w, hh))
                        }
                    }
                }
            }
            "palette" => {
                let entries: Vec<u32> =
                    value.split(',').filter_map(|v| u32::from_str_radix(v.trim(), 16).ok()).map(|v| v & 0xffffff).collect();
                if entries.len() >= 16 {
                    let mut p = [0; 16];
                    p.copy_from_slice(&entries[..16]);
                    h.palette = Some(p)
                }
            }
            "forced subs" => h.forced_only = value.to_ascii_lowercase().starts_with("on"),
            _ => {}
        }
    }
    h
}

pub struct VobSubDecoder {
    header: VobSubHeader,
    /// The video's size, for a track whose `.idx` has none.
    video: Option<(u32, u32)>,
    /// An SPU still arriving: its pts and the bytes so far.
    partial: Option<(i64, Vec<u8>)>,
}

impl VobSubDecoder {
    pub fn new(idx: &[u8], video: Option<(u32, u32)>) -> Self {
        Self { header: parse_idx(idx), video: video.filter(|(w, h)| *w > 0 && *h > 0), partial: None }
    }

    pub fn header(&self) -> &VobSubHeader {
        &self.header
    }

    pub fn reset(&mut self) {
        self.partial = None
    }

    /// One packet (or a piece of one). `duration_us` > 0 ends a picture that has no stop command.
    pub fn push(&mut self, pts_us: i64, duration_us: i64, data: &[u8]) -> Vec<Display> {
        let spu = match self.partial.take() {
            Some((pts, mut buf)) if buf.len() < spu_size(&buf).unwrap_or(0) => {
                buf.extend_from_slice(data);
                (pts, buf)
            }
            _ => (pts_us, data.to_vec()),
        };
        match spu_size(&spu.1) {
            Some(n) if spu.1.len() < n => {
                self.partial = Some(spu);
                return vec![];
            }
            None => return vec![],
            _ => {}
        }
        let (pts, buf) = spu;
        decode_spu(&buf, pts, duration_us, &self.header, self.video).into_iter().collect()
    }
}

fn spu_size(b: &[u8]) -> Option<usize> {
    (b.len() >= 2).then(|| u16::from_be_bytes([b[0], b[1]]) as usize).filter(|n| *n >= 4)
}

/// 1024/90000 s, in microseconds.
fn delay_us(date: u16) -> i64 {
    date as i64 * 102_400 / 9
}

struct Nibbles<'a> {
    b: &'a [u8],
    /// Position in nibbles.
    pos: usize,
    end: usize,
}
impl Nibbles<'_> {
    fn get(&mut self) -> u32 {
        if self.pos >= self.end {
            return 0;
        }
        let byte = self.b[self.pos / 2];
        let v = if self.pos % 2 == 0 { byte >> 4 } else { byte & 15 };
        self.pos += 1;
        v as u32
    }
}

/// One field: every other row from `first`, FFmpeg's `decode_rle` for 2-bit pixels.
fn decode_field(out: &mut [u8], w: usize, rows: usize, first: usize, b: &[u8], start: usize, end: usize) {
    let mut n = Nibbles { b, pos: start * 2, end: end * 2 };
    let mut row = 0;
    let mut x = 0;
    while row < rows && n.pos < n.end {
        let mut v = n.get();
        if v < 0x4 {
            v = (v << 4) | n.get();
            if v < 0x10 {
                v = (v << 4) | n.get();
                if v < 0x40 {
                    v = (v << 4) | n.get();
                    if v < 0x4 {
                        v |= ((w - x) as u32) << 2
                    }
                }
            }
        }
        let len = ((v >> 2) as usize).min(w - x);
        let line = (first + 2 * row) * w;
        out[line + x..line + x + len].fill((v & 3) as u8);
        x += len;
        if x >= w {
            row += 1;
            x = 0;
            n.pos = n.pos.div_ceil(2) * 2
        }
    }
}

fn rgba_palette(colours: [u8; 4], alpha: [u8; 4], palette: Option<&[u32; 16]>) -> [u32; 4] {
    let mut out = [0u32; 4];
    if let Some(p) = palette {
        for i in 0..4 {
            out[i] = p[colours[i] as usize] | ((alpha[i] as u32 * 17) << 24)
        }
        return out;
    }
    const LEVELS: [[u32; 4]; 4] = [[0xff, 0, 0, 0], [0x00, 0xff, 0, 0], [0x00, 0x80, 0xff, 0], [0x00, 0x55, 0xaa, 0xff]];
    let mut used = [0usize; 16];
    let opaque = (0..4)
        .filter(|&i| alpha[i] != 0)
        .filter(|&i| {
            let fresh = used[colours[i] as usize] == 0;
            used[colours[i] as usize] = 1;
            fresh
        })
        .count();
    if opaque == 0 {
        return out;
    }
    used = [0; 16];
    let mut j = 0;
    for i in 0..4 {
        if alpha[i] == 0 {
            continue;
        }
        let a = (alpha[i] as u32 * 17) << 24;
        let c = colours[i] as usize;
        if used[c] == 0 {
            let level = LEVELS[opaque - 1][j];
            let ch = |s: u32| (((GUESS_COLOUR >> s) & 0xff) * level) >> 8;
            out[i] = (ch(16) << 16) | (ch(8) << 8) | ch(0) | a;
            used[c] = i + 1;
            j += 1
        } else {
            out[i] = (out[used[c] - 1] & 0xffffff) | a
        }
    }
    out
}

/// Decodes one whole SPU. None when it shows nothing (no start, or an empty picture) and stops nothing.
pub fn decode_spu(b: &[u8], pts_us: i64, duration_us: i64, header: &VobSubHeader, video: Option<(u32, u32)>) -> Option<Display> {
    let size = spu_size(b)?.min(b.len());
    let b = &b[..size];
    let mut pos = u16::from_be_bytes([*b.get(2)?, *b.get(3)?]) as usize;
    let (mut start, mut stop, mut forced) = (None, None, false);
    let (mut colours, mut alpha) = ([0u8; 4], [0u8; 4]);
    let mut area = None;
    let mut fields = None;
    for _ in 0..64 {
        if pos + 4 > b.len() {
            break;
        }
        let date = u16::from_be_bytes([b[pos], b[pos + 1]]);
        let next = u16::from_be_bytes([b[pos + 2], b[pos + 3]]) as usize;
        let mut p = pos + 4;
        while p < b.len() {
            let cmd = b[p];
            p += 1;
            let need = match cmd {
                0x03 | 0x04 => 2,
                0x05 => 6,
                0x06 => 4,
                _ => 0,
            };
            if p + need > b.len() {
                break;
            }
            let arg = &b[p..p + need];
            match cmd {
                0x00 => {
                    forced = true;
                    start = Some(date)
                }
                0x01 => start = Some(date),
                0x02 => stop = Some(date),
                0x03 => colours = [arg[1] & 15, arg[1] >> 4, arg[0] & 15, arg[0] >> 4],
                0x04 => alpha = [arg[1] & 15, arg[1] >> 4, arg[0] & 15, arg[0] >> 4],
                0x05 => {
                    let x1 = ((arg[0] as usize) << 4) | (arg[1] as usize >> 4);
                    let x2 = (((arg[1] & 15) as usize) << 8) | arg[2] as usize;
                    let y1 = ((arg[3] as usize) << 4) | (arg[4] as usize >> 4);
                    let y2 = (((arg[4] & 15) as usize) << 8) | arg[5] as usize;
                    area = Some((x1, y1, x2, y2))
                }
                0x06 => fields = Some((u16::from_be_bytes([arg[0], arg[1]]) as usize, u16::from_be_bytes([arg[2], arg[3]]) as usize)),
                0xff => break,
                // 0x07 (CHG_COLCON) and anything unknown: FFmpeg stops reading the sequence too.
                _ => break,
            }
            p += need;
        }
        if next <= pos || next >= b.len() {
            break;
        }
        pos = next
    }
    let (vw, vh) = header.size.or(video).unwrap_or_else(|| {
        let tall = area.is_some_and(|(_, _, _, y2)| y2 >= 480);
        (720, if tall { 576 } else { 480 })
    });
    let start_us = pts_us + delay_us(start?);
    let end_us = stop.map(|d| pts_us + delay_us(d)).filter(|e| *e > start_us).or((duration_us > 0).then(|| start_us + duration_us));
    let mut display = Display {
        start_us,
        end_us,
        video_width: vw,
        video_height: vh,
        composition_number: 0,
        composition_state: 0,
        clear: false,
        bitmaps: vec![],
    };
    if header.forced_only && !forced {
        display.clear = true;
        return Some(display);
    }
    if let (Some((x1, y1, x2, y2)), Some((top, bottom))) = (area, fields) {
        if x2 >= x1 && y2 >= y1 {
            let (w, h) = (x2 - x1 + 1, y2 - y1 + 1);
            let mut idx = vec![0u8; w * h];
            let data_end = u16::from_be_bytes([b[2], b[3]]) as usize;
            decode_field(&mut idx, w, h.div_ceil(2), 0, b, top.min(b.len()), data_end.min(b.len()));
            decode_field(&mut idx, w, h / 2, 1, b, bottom.min(b.len()), data_end.min(b.len()));
            let pal = rgba_palette(colours, alpha, header.palette.as_ref());
            if let Some(bitmap) = crop(&idx, w, h, &pal, x1, y1, forced) {
                display.bitmaps.push(bitmap)
            }
        }
    }
    if display.bitmaps.is_empty() {
        display.clear = true
    }
    Some(display)
}

/// The smallest rectangle holding every visible pixel, as RGBA.
fn crop(idx: &[u8], w: usize, h: usize, pal: &[u32; 4], x0: usize, y0: usize, forced: bool) -> Option<PgsBitmap> {
    let seen = |i: usize| pal[idx[i] as usize] >> 24 != 0;
    let rows: Vec<usize> = (0..h).filter(|y| (0..w).any(|x| seen(y * w + x))).collect();
    let (&top, &bottom) = (rows.first()?, rows.last()?);
    let left = (0..w).find(|x| (top..=bottom).any(|y| seen(y * w + x)))?;
    let right = (0..w).rev().find(|x| (top..=bottom).any(|y| seen(y * w + x)))?;
    let (cw, ch) = (right - left + 1, bottom - top + 1);
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in top..=bottom {
        for x in left..=right {
            let c = pal[idx[y * w + x] as usize];
            rgba.extend_from_slice(&[(c >> 16) as u8, (c >> 8) as u8, c as u8, (c >> 24) as u8]);
        }
    }
    Some(PgsBitmap { x: (x0 + left) as i32, y: (y0 + top) as i32, width: cw as u32, height: ch as u32, forced, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an SPU: a w x h picture of 2-bit pixels from `pixel(x, y)`, shown from `start` to `stop` (in 1024/90000 s).
    pub(crate) fn spu(w: usize, h: usize, pos: (usize, usize), pixel: impl Fn(usize, usize) -> u8, start: u16, stop: Option<u16>, forced: bool) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 0];
        let mut field_offsets = [0usize; 2];
        for (f, offset) in field_offsets.iter_mut().enumerate() {
            *offset = out.len();
            let mut nib: Vec<u8> = vec![];
            for y in (f..h).step_by(2) {
                let mut x = 0;
                while x < w {
                    let c = pixel(x, y);
                    let mut run = 1;
                    while x + run < w && pixel(x + run, y) == c && run < 255 {
                        run += 1
                    }
                    let v = ((run as u32) << 2) | c as u32;
                    let digits = if run < 4 { 1 } else if run < 16 { 2 } else if run < 64 { 3 } else { 4 };
                    for d in (0..digits).rev() {
                        nib.push(((v >> (4 * d)) & 15) as u8)
                    }
                    x += run
                }
                if nib.len() % 2 == 1 {
                    nib.push(0)
                }
            }
            for p in nib.chunks(2) {
                out.push((p[0] << 4) | p[1])
            }
        }
        let ctrl = out.len();
        let (x1, y1, x2, y2) = (pos.0, pos.1, pos.0 + w - 1, pos.1 + h - 1);
        let second = ctrl + 4 + 1 + 3 + 3 + 7 + 5 + 1;
        out.extend_from_slice(&start.to_be_bytes());
        out.extend_from_slice(&(if stop.is_some() { second as u16 } else { ctrl as u16 }).to_be_bytes());
        out.push(if forced { 0x00 } else { 0x01 });
        out.extend_from_slice(&[0x03, 0x32, 0x10]);
        out.extend_from_slice(&[0x04, 0xff, 0xf0]);
        out.extend_from_slice(&[0x05, (x1 >> 4) as u8, (((x1 & 15) << 4) | (x2 >> 8)) as u8, x2 as u8, (y1 >> 4) as u8, (((y1 & 15) << 4) | (y2 >> 8)) as u8, y2 as u8]);
        out.extend_from_slice(&[0x06]);
        out.extend_from_slice(&(field_offsets[0] as u16).to_be_bytes());
        out.extend_from_slice(&(field_offsets[1] as u16).to_be_bytes());
        out.push(0xff);
        if let Some(stop) = stop {
            assert_eq!(out.len(), second);
            out.extend_from_slice(&stop.to_be_bytes());
            out.extend_from_slice(&(second as u16).to_be_bytes());
            out.extend_from_slice(&[0x02, 0xff]);
        }
        let n = out.len() as u16;
        out[0..2].copy_from_slice(&n.to_be_bytes());
        out[2..4].copy_from_slice(&(ctrl as u16).to_be_bytes());
        out
    }

    const IDX: &[u8] = b"# VobSub index file, v7\nsize: 720x480\npalette: 000000, ffffff, 808080, ff0000, 00ff00, 0000ff, 111111, 222222, 333333, 444444, 555555, 666666, 777777, 888888, 999999, aaaaaa\n";

    #[test]
    fn reads_the_idx_header() {
        let h = parse_idx(IDX);
        assert_eq!(h.size, Some((720, 480)));
        assert_eq!(h.palette.unwrap()[3], 0xff0000);
        assert!(!h.forced_only);
        assert!(parse_idx(b"forced subs: ON\n").forced_only);
        assert_eq!(parse_idx(b"palette: 1, 2\n").palette, None);
    }

    #[test]
    fn decodes_runs_fields_colours_times_and_crops() {
        // A 300 x 40 picture at (100, 400): a frame of colour 0 (transparent) two pixels wide around stripes of 1, 2 and 3
        // in runs of every length class (1, 5, 20, 100 and to the end of the line).
        let pixel = |x: usize, y: usize| -> u8 {
            if x < 2 || y < 2 || x >= 298 || y >= 38 {
                0
            } else if x < 3 {
                1
            } else if x < 8 {
                2
            } else if x < 28 {
                3
            } else if x < 128 {
                1 + (y % 3) as u8
            } else {
                2
            }
        };
        let b = spu(300, 40, (100, 400), pixel, 9, Some(270), false);
        let mut d = VobSubDecoder::new(IDX, None);
        let out = d.push(10_000_000, 0, &b);
        assert_eq!(out.len(), 1);
        let s = &out[0];
        assert_eq!(s.start_us, 10_000_000 + 9 * 102_400 / 9);
        assert_eq!(s.end_us, Some(10_000_000 + 270 * 102_400 / 9));
        assert_eq!((s.video_width, s.video_height), (720, 480));
        let bm = &s.bitmaps[0];
        assert_eq!((bm.x, bm.y, bm.width, bm.height), (102, 402, 296, 36));
        // SET_COLOR 0x3210: index 1 is palette 1 (white), 2 is palette 2 (grey), 3 is palette 3 (red); alpha 0xfff0.
        let at = |x: usize, y: usize| {
            let i = ((y - 402) * 296 + (x - 102)) * 4;
            [bm.rgba[i], bm.rgba[i + 1], bm.rgba[i + 2], bm.rgba[i + 3]]
        };
        for y in 2..38 {
            for x in 2..298 {
                let want = match pixel(x, y) {
                    1 => [255, 255, 255, 255],
                    2 => [128, 128, 128, 255],
                    3 => [255, 0, 0, 255],
                    _ => unreachable!(),
                };
                assert_eq!(at(x + 100, y + 400), want, "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn a_split_spu_is_put_together_and_forced_only_hides_the_rest() {
        let b = spu(20, 4, (0, 0), |_, _| 1, 0, None, false);
        let mut d = VobSubDecoder::new(IDX, None);
        assert!(d.push(0, 0, &b[..7]).is_empty());
        let out = d.push(0, 2_000_000, &b[7..]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].end_us, Some(2_000_000));
        let mut f = VobSubDecoder::new(b"size: 720x576\nforced subs: on\n", None);
        let hidden = f.push(0, 0, &b);
        assert!(hidden[0].clear && hidden[0].bitmaps.is_empty());
        let shown = f.push(0, 0, &spu(20, 4, (0, 0), |_, _| 3, 0, None, true));
        assert!(shown[0].bitmaps[0].forced);
        // No palette: FFmpeg's guess, levels of yellow from dark to full over the three opaque colours (index 3 the last).
        assert_eq!(&shown[0].bitmaps[0].rgba[..4], &[254, 254, 0, 255]); // (255 * 255) >> 8, as FFmpeg
        assert_eq!(shown[0].video_height, 576);
    }

    #[test]
    fn hostile_packets_do_not_panic() {
        let b = spu(30, 6, (5, 5), |x, _| (x % 4) as u8, 0, Some(90), false);
        let mut d = VobSubDecoder::new(IDX, Some((1920, 1080)));
        for cut in 0..b.len() {
            let mut x = b.clone();
            x.truncate(cut);
            let _ = decode_spu(&x, 0, 0, d.header(), None);
            for i in 0..x.len() {
                let mut y = x.clone();
                y[i] ^= 0xa5;
                let _ = decode_spu(&y, 0, 0, d.header(), None);
            }
        }
        d.reset();
        assert_eq!(d.push(0, 0, &b).len(), 1);
    }
}
