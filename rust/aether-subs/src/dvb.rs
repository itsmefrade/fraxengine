// SPDX-License-Identifier: LGPL-3.0-only
// FFmpeg reference decoder copyright (c) 2005 Ian Caulfield (LGPL-2.1-or-later). See ../NOTICE.
//! DVB subtitles (ETSI EN 300 743, MPEG-TS stream type 0x06 with a subtitling descriptor).
//!
//! Follows FFmpeg's `dvbsubdec.c`. A packet is a PES payload: `0x20 0x00`, then segments (`0x0f`, type, page id, length):
//! display definition (0x14, the frame and an optional window), page composition (0x10: time-out, state, the regions'
//! places), region composition (0x11: size, depth, CLUT, fill, the objects' places), CLUT definition (0x12: Y Cr Cb T,
//! full or reduced range) and object data (0x13: the two fields as strings of 2, 4 or 8-bit pixels with run lengths and
//! map tables). The end of display set (0x80) shows the page: every region an object was drawn into, through its CLUT,
//! from the packet's time for the page's time-out. A page with no region clears the screen.
//!
//! Regions, objects and CLUTs live across packets; a page in the acquisition or mode-change state starts them afresh,
//! and so does [`DvbSubDecoder::reset`] after a jump. Character objects (coding method 1) are not drawn (FFmpeg neither).
//! Unlike FFmpeg, a region on the default CLUT keeps it (FFmpeg guesses a CLUT from the picture there), and a non-modifying
//! colour skips its pixels without shifting the rest of the line.

use crate::pgs::{ycbcr_to_rgb, Display, PgsBitmap};
use std::collections::HashMap;

/// The largest region accepted (FFmpeg checks the size against the image limits).
const MAX_REGION_PIXELS: usize = 4096 * 4096;

fn rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
    u32::from_be_bytes([r, g, b, a])
}

#[derive(Clone)]
struct Clut {
    version: i32,
    c4: [u32; 4],
    c16: [u32; 16],
    c256: [u32; 256],
}

/// FFmpeg's `default_clut`.
fn default_clut() -> Clut {
    let mut c = Clut { version: -1, c4: [0; 4], c16: [0; 16], c256: [0; 256] };
    c.c4 = [rgba(0, 0, 0, 0), rgba(255, 255, 255, 255), rgba(0, 0, 0, 255), rgba(127, 127, 127, 255)];
    for i in 1..16usize {
        let v = if i < 8 { 255 } else { 127 };
        let bit = |m: usize| if i & m != 0 { v } else { 0 };
        c.c16[i] = rgba(bit(1), bit(2), bit(4), 255);
    }
    for i in 1..256usize {
        let b = |m: usize, v: u8| if i & m != 0 { v } else { 0 };
        c.c256[i] = if i < 8 {
            rgba(b(1, 255), b(2, 255), b(4, 255), 63)
        } else {
            match i & 0x88 {
                0x00 => rgba(b(1, 85) + b(0x10, 170), b(2, 85) + b(0x20, 170), b(4, 85) + b(0x40, 170), 255),
                0x08 => rgba(b(1, 85) + b(0x10, 170), b(2, 85) + b(0x20, 170), b(4, 85) + b(0x40, 170), 127),
                0x80 => rgba(127 + b(1, 43) + b(0x10, 85), 127 + b(2, 43) + b(0x20, 85), 127 + b(4, 43) + b(0x40, 85), 255),
                _ => rgba(b(1, 43) + b(0x10, 85), b(2, 43) + b(0x20, 85), b(4, 43) + b(0x40, 85), 255),
            }
        };
    }
    c
}

struct Region {
    width: usize,
    height: usize,
    depth: u8,
    clut: u8,
    bg: u8,
    pixels: Vec<u8>,
    /// An object was drawn into it: it is shown.
    dirty: bool,
}

/// An object's place in a region.
#[derive(Clone, Copy)]
struct Placement {
    region: u8,
    x: usize,
    y: usize,
}

pub struct DvbSubDecoder {
    regions: HashMap<u8, Region>,
    /// Per object, where it is drawn.
    objects: HashMap<u16, Vec<Placement>>,
    cluts: HashMap<u8, Clut>,
    /// The page: regions in the order FFmpeg lists them (last composed first), with their places.
    page: Vec<(u8, usize, usize)>,
    page_version: i32,
    time_out: u8,
    /// Display definition: frame size and window offset.
    frame: (u32, u32),
    window: (usize, usize),
    default: Clut,
}

impl Default for DvbSubDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl DvbSubDecoder {
    pub fn new() -> Self {
        Self {
            regions: HashMap::new(),
            objects: HashMap::new(),
            cluts: HashMap::new(),
            page: vec![],
            page_version: -1,
            time_out: 0,
            frame: (720, 576),
            window: (0, 0),
            default: default_clut(),
        }
    }

    /// After a jump: everything is read again from the next acquisition point.
    pub fn reset(&mut self) {
        *self = Self::new()
    }

    /// One PES payload (with or without its `0x20 0x00` header). Returns the pages its end-of-display segments show.
    pub fn push(&mut self, pts_us: i64, data: &[u8]) -> Vec<Display> {
        let mut b = data;
        if b.len() >= 2 && b[0] == 0x20 && b[1] == 0x00 {
            b = &b[2..]
        }
        let mut out = vec![];
        while b.len() >= 6 && b[0] == 0x0f {
            let kind = b[1];
            let len = u16::from_be_bytes([b[4], b[5]]) as usize;
            if b.len() < 6 + len {
                break;
            }
            let seg = &b[6..6 + len];
            match kind {
                0x10 => self.page_segment(seg),
                0x11 => self.region_segment(seg),
                0x12 => self.clut_segment(seg),
                0x13 => self.object_segment(seg),
                0x14 => self.display_definition(seg),
                0x80 => out.push(self.show(pts_us)),
                _ => {}
            }
            b = &b[6 + len..]
        }
        out
    }

    fn display_definition(&mut self, s: &[u8]) {
        if s.len() < 5 {
            return;
        }
        let flags = s[0];
        self.frame = (u16::from_be_bytes([s[1], s[2]]) as u32 + 1, u16::from_be_bytes([s[3], s[4]]) as u32 + 1);
        self.window = (0, 0);
        if flags & 0x08 != 0 && s.len() >= 13 {
            self.window = (u16::from_be_bytes([s[5], s[6]]) as usize, u16::from_be_bytes([s[9], s[10]]) as usize)
        }
    }

    fn page_segment(&mut self, s: &[u8]) {
        if s.len() < 2 {
            return;
        }
        let version = ((s[1] >> 4) & 15) as i32;
        let state = (s[1] >> 2) & 3;
        if version == self.page_version {
            return;
        }
        self.time_out = s[0];
        self.page_version = version;
        if state == 1 || state == 2 {
            self.regions.clear();
            self.objects.clear();
            self.cluts.clear();
        }
        let mut page: Vec<(u8, usize, usize)> = vec![];
        let mut p = 2;
        while p + 6 <= s.len() {
            let id = s[p];
            if page.iter().any(|r| r.0 == id) {
                break;
            }
            page.insert(0, (id, u16::from_be_bytes([s[p + 2], s[p + 3]]) as usize, u16::from_be_bytes([s[p + 4], s[p + 5]]) as usize));
            p += 6
        }
        self.page = page
    }

    fn region_segment(&mut self, s: &[u8]) {
        if s.len() < 10 {
            return;
        }
        let id = s[0];
        let mut fill = (s[1] >> 3) & 1 == 1;
        let (w, h) = (u16::from_be_bytes([s[2], s[3]]) as usize, u16::from_be_bytes([s[4], s[5]]) as usize);
        if w == 0 || h == 0 || w * h > MAX_REGION_PIXELS {
            return;
        }
        let r = self.regions.entry(id).or_insert(Region { width: 0, height: 0, depth: 4, clut: 0, bg: 0, pixels: vec![], dirty: false });
        if w * h != r.pixels.len() {
            r.pixels = vec![0; w * h];
            fill = true;
            r.dirty = false;
        }
        r.width = w;
        r.height = h;
        r.depth = 1 << ((s[6] >> 2) & 7);
        if !(2..=8).contains(&r.depth) {
            r.depth = 4
        }
        r.clut = s[7];
        r.bg = match r.depth {
            8 => s[8],
            4 => (s[9] >> 4) & 15,
            _ => (s[9] >> 2) & 3,
        };
        if fill {
            r.pixels.fill(r.bg)
        }
        for list in self.objects.values_mut() {
            list.retain(|o| o.region != id)
        }
        let mut p = 10;
        while p + 6 <= s.len() {
            let object = u16::from_be_bytes([s[p], s[p + 1]]);
            let kind = s[p + 2] >> 6;
            let x = (u16::from_be_bytes([s[p + 2], s[p + 3]]) & 0xfff) as usize;
            let y = (u16::from_be_bytes([s[p + 4], s[p + 5]]) & 0xfff) as usize;
            p += 6;
            if x >= w || y >= h {
                return;
            }
            if kind == 1 || kind == 2 {
                p += 2
            }
            self.objects.entry(object).or_default().push(Placement { region: id, x, y })
        }
    }

    fn clut_segment(&mut self, s: &[u8]) {
        if s.len() < 2 {
            return;
        }
        let id = s[0];
        let version = ((s[1] >> 4) & 15) as i32;
        let default = &self.default;
        let clut = self.cluts.entry(id).or_insert_with(|| default.clone());
        if clut.version == version {
            return;
        }
        clut.version = version;
        let mut p = 2;
        while p + 4 < s.len() {
            let entry = s[p] as usize;
            let depth = s[p + 1] & 0xe0;
            let full = s[p + 1] & 1 == 1;
            if p + if full { 6 } else { 4 } > s.len() {
                break;
            }
            p += 2;
            let (y, cr, cb, mut alpha) = if full {
                let v = (s[p], s[p + 1], s[p + 2], s[p + 3]);
                p += 4;
                v
            } else {
                let (a, b) = (s[p], s[p + 1]);
                p += 2;
                (a & 0xfc, (((a & 3) << 2) | ((b >> 6) & 3)) << 4, (b << 2) & 0xf0, (b << 6) & 0xc0)
            };
            if y == 0 {
                alpha = 0xff
            }
            let (r, g, b) = ycbcr_to_rgb(y as i32, cb as i32, cr as i32, false);
            let c = rgba(r, g, b, 255 - alpha);
            if depth & 0x80 != 0 && entry < 4 {
                clut.c4[entry] = c
            } else if depth & 0x40 != 0 && entry < 16 {
                clut.c16[entry] = c
            } else if depth & 0x20 != 0 {
                clut.c256[entry] = c
            }
        }
    }

    fn object_segment(&mut self, s: &[u8]) {
        if s.len() < 3 {
            return;
        }
        let id = u16::from_be_bytes([s[0], s[1]]);
        let Some(places) = self.objects.get(&id).cloned() else { return };
        let method = (s[2] >> 2) & 3;
        let non_mod = (s[2] >> 1) & 1 == 1;
        if method != 0 || s.len() < 7 {
            return;
        }
        let (top, bottom) = (u16::from_be_bytes([s[3], s[4]]) as usize, u16::from_be_bytes([s[5], s[6]]) as usize);
        let data = &s[7..];
        if top + bottom > data.len() {
            return;
        }
        for at in places {
            let Some(r) = self.regions.get_mut(&at.region) else { continue };
            pixel_block(r, at, &data[..top], 0, non_mod);
            let second = if bottom > 0 { &data[top..top + bottom] } else { &data[..top] };
            pixel_block(r, at, second, 1, non_mod);
        }
    }

    fn show(&self, pts_us: i64) -> Display {
        let mut bitmaps = vec![];
        for &(id, x, y) in &self.page {
            let Some(r) = self.regions.get(&id).filter(|r| r.dirty) else { continue };
            let clut = self.cluts.get(&r.clut).unwrap_or(&self.default);
            let table: &[u32] = match r.depth {
                2 => &clut.c4,
                8 => &clut.c256,
                _ => &clut.c16,
            };
            let colour = |i: usize| table.get(r.pixels[i] as usize).copied().unwrap_or(0);
            if let Some(b) = crop(r.width, r.height, colour, x + self.window.0, y + self.window.1) {
                bitmaps.push(b)
            }
        }
        Display {
            start_us: pts_us,
            end_us: (self.time_out > 0).then(|| pts_us + self.time_out as i64 * 1_000_000),
            video_width: self.frame.0,
            video_height: self.frame.1,
            composition_number: 0,
            composition_state: 0,
            clear: bitmaps.is_empty(),
            bitmaps,
        }
    }
}

/// The visible part of a region, as RGBA.
fn crop(w: usize, h: usize, colour: impl Fn(usize) -> u32, x0: usize, y0: usize) -> Option<PgsBitmap> {
    let seen = |i: usize| colour(i) & 0xff != 0;
    let rows: Vec<usize> = (0..h).filter(|y| (0..w).any(|x| seen(y * w + x))).collect();
    let (&top, &bottom) = (rows.first()?, rows.last()?);
    let left = (0..w).find(|x| (top..=bottom).any(|y| seen(y * w + x)))?;
    let right = (0..w).rev().find(|x| (top..=bottom).any(|y| seen(y * w + x)))?;
    let mut rgba = Vec::with_capacity((right - left + 1) * (bottom - top + 1) * 4);
    for y in top..=bottom {
        for x in left..=right {
            rgba.extend_from_slice(&colour(y * w + x).to_be_bytes())
        }
    }
    Some(PgsBitmap {
        x: (x0 + left) as i32,
        y: (y0 + top) as i32,
        width: (right - left + 1) as u32,
        height: (bottom - top + 1) as u32,
        forced: false,
        rgba,
    })
}

struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn get(&mut self, n: usize) -> usize {
        let mut v = 0;
        for _ in 0..n {
            let bit = self.b.get(self.pos / 8).map_or(0, |x| (x >> (7 - self.pos % 8)) & 1);
            v = (v << 1) | bit as usize;
            self.pos += 1
        }
        v
    }
    fn left(&self) -> bool {
        self.pos < self.b.len() * 8
    }
    fn bytes_used(&self) -> usize {
        self.pos.div_ceil(8)
    }
}

/// Writes runs into one line of a region.
struct Line<'a> {
    row: &'a mut [u8],
    x: usize,
    non_mod: bool,
}
impl Line<'_> {
    fn run(&mut self, n: usize, code: usize, map: Option<&[u8]>) {
        let n = n.min(self.row.len().saturating_sub(self.x));
        if !(self.non_mod && code == 1) {
            let v = map.map_or(code as u8, |m| m[code]);
            self.row[self.x..self.x + n].fill(v);
        }
        self.x += n
    }
    fn full(&self) -> bool {
        self.x >= self.row.len()
    }
}

/// One field of an object: FFmpeg's `dvbsub_parse_pixel_data_block`.
fn pixel_block(r: &mut Region, at: Placement, mut b: &[u8], field: usize, non_mod: bool) {
    let mut map2to4 = [0x0, 0x7, 0x8, 0xf];
    let mut map2to8 = [0x00, 0x77, 0x88, 0xff];
    let mut map4to8 = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
    let (mut x, mut y) = (at.x, at.y + field);
    r.dirty = true;
    while let Some((&code, rest)) = b.split_first() {
        if (code != 0xf0 && x >= r.width) || y >= r.height {
            return;
        }
        b = rest;
        let row = &mut r.pixels[y * r.width..(y + 1) * r.width];
        let mut line = Line { row, x, non_mod };
        let used = match code {
            0x10 => {
                let map = match r.depth {
                    8 => Some(&map2to8[..]),
                    4 => Some(&map2to4[..]),
                    _ => None,
                };
                string2(&mut line, b, map)
            }
            0x11 => {
                if r.depth < 4 {
                    return;
                }
                string4(&mut line, b, (r.depth == 8).then_some(&map4to8[..]))
            }
            0x12 => {
                if r.depth < 8 {
                    return;
                }
                string8(&mut line, b)
            }
            0x20 if b.len() >= 2 => {
                map2to4 = [b[0] >> 4, b[0] & 15, b[1] >> 4, b[1] & 15];
                b = &b[2..];
                continue;
            }
            0x21 if b.len() >= 4 => {
                map2to8.copy_from_slice(&b[..4]);
                b = &b[4..];
                continue;
            }
            0x22 if b.len() >= 16 => {
                map4to8.copy_from_slice(&b[..16]);
                b = &b[16..];
                continue;
            }
            0xf0 => {
                x = at.x;
                y += 2;
                continue;
            }
            _ => continue,
        };
        x = line.x;
        b = &b[used.min(b.len())..];
    }
}

fn string2(line: &mut Line, src: &[u8], map: Option<&[u8]>) -> usize {
    let mut g = Bits { b: src, pos: 0 };
    while g.left() && !line.full() {
        let bits = g.get(2);
        if bits != 0 {
            line.run(1, bits, map);
        } else if g.get(1) == 1 {
            let n = g.get(3) + 3;
            let c = g.get(2);
            line.run(n, c, map)
        } else if g.get(1) == 0 {
            match g.get(2) {
                2 => {
                    let n = g.get(4) + 12;
                    let c = g.get(2);
                    line.run(n, c, map)
                }
                3 => {
                    let n = g.get(8) + 29;
                    let c = g.get(2);
                    line.run(n, c, map)
                }
                1 => line.run(2, 0, map),
                _ => return g.bytes_used(),
            }
        } else {
            line.run(1, 0, map)
        }
    }
    g.get(6);
    g.bytes_used()
}

fn string4(line: &mut Line, src: &[u8], map: Option<&[u8]>) -> usize {
    let mut g = Bits { b: src, pos: 0 };
    while g.left() && !line.full() {
        let bits = g.get(4);
        if bits != 0 {
            line.run(1, bits, map);
        } else if g.get(1) == 0 {
            let n = g.get(3);
            if n == 0 {
                return g.bytes_used();
            }
            line.run(n + 2, 0, map)
        } else if g.get(1) == 0 {
            let n = g.get(2) + 4;
            let c = g.get(4);
            line.run(n, c, map)
        } else {
            match g.get(2) {
                2 => {
                    let n = g.get(4) + 9;
                    let c = g.get(4);
                    line.run(n, c, map)
                }
                3 => {
                    let n = g.get(8) + 25;
                    let c = g.get(4);
                    line.run(n, c, map)
                }
                1 => line.run(2, 0, map),
                _ => line.run(1, 0, map),
            }
        }
    }
    g.get(8);
    g.bytes_used()
}

fn string8(line: &mut Line, src: &[u8]) -> usize {
    let mut p = 0;
    while p < src.len() && !line.full() {
        let bits = src[p] as usize;
        p += 1;
        if bits != 0 {
            line.run(1, bits, None);
            continue;
        }
        let Some(&flag) = src.get(p) else { break };
        p += 1;
        let n = (flag & 0x7f) as usize;
        let c = if flag & 0x80 == 0 {
            if n == 0 {
                return p;
            }
            0
        } else {
            let Some(&c) = src.get(p) else { break };
            p += 1;
            c as usize
        };
        line.run(n, c, None)
    }
    // The end-of-string zero; FFmpeg's encoder writes a second one after a full line, which FFmpeg's decoder skips too.
    p += 1;
    if src.get(p) == Some(&0) {
        p += 1
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![0x0f, kind, 0, 1];
        s.extend_from_slice(&(body.len() as u16).to_be_bytes());
        s.extend_from_slice(body);
        s
    }

    /// A 4-bit line: pixels as given, coded with single pixels and the two run forms, then the end of the string.
    fn line4(px: &[u8]) -> Vec<u8> {
        let mut bits: Vec<u8> = vec![];
        let mut put = |v: usize, n: usize| (0..n).rev().for_each(|i| bits.push(((v >> i) & 1) as u8));
        let mut i = 0;
        while i < px.len() {
            let c = px[i] as usize;
            let mut n = 1;
            while i + n < px.len() && px[i + n] as usize == c && n < 280 {
                n += 1
            }
            if n >= 25 {
                put(0, 4);
                put(1, 1);
                put(1, 1);
                put(3, 2);
                put(n - 25, 8);
                put(c, 4);
            } else if n >= 9 {
                put(0, 4);
                put(1, 1);
                put(1, 1);
                put(2, 2);
                put(n - 9, 4);
                put(c, 4);
            } else if c != 0 {
                for _ in 0..n {
                    put(c, 4)
                }
            } else {
                for _ in 0..n {
                    put(0, 4);
                    put(1, 1);
                    put(1, 1);
                    put(0, 2)
                }
            }
            i += n
        }
        put(0, 4);
        put(0, 1);
        put(0, 3);
        while bits.len() % 8 != 0 {
            bits.push(0)
        }
        let mut out = vec![0x11];
        out.extend(bits.chunks(8).map(|c| c.iter().fold(0u8, |a, b| (a << 1) | b)));
        out.push(0xf0);
        out
    }

    #[test]
    fn a_page_of_one_4_bit_region_with_its_clut() {
        let (w, h) = (40usize, 6usize);
        let pixel = |x: usize, y: usize| -> u8 { if x < 3 || y == 0 { 0 } else if x < 30 { 1 } else { 2 + (y % 2) as u8 } };
        let mut field = |f: usize| -> Vec<u8> { (f..h).step_by(2).flat_map(|y| line4(&(0..w).map(|x| pixel(x, y)).collect::<Vec<_>>())).collect() };
        let (top, bottom) = (field(0), field(1));
        let mut pes = vec![0x20, 0x00];
        pes.extend(seg(0x14, &[0x00, 0x07, 0x7f, 0x04, 0x37]));
        pes.extend(seg(0x10, &[5, 0x14, 7, 0, 0x00, 100, 0x01, 0x00]));
        pes.extend(seg(0x11, &[7, 0x18, 0, w as u8, 0, h as u8, 0x08, 3, 0, 0x00, 0, 9, 0x00, 0, 0, 0]));
        // CLUT 3: entry 1 white (Y 235, full range), entry 2 reduced range, entry 3 Y 0 (transparent).
        pes.extend(seg(0x12, &[3, 0x00, 1, 0x41, 235, 128, 128, 0, 2, 0x40, 0xa2, 0x00, 3, 0x41, 0, 128, 128, 0]));
        let mut obj = vec![0, 9, 0x00];
        obj.extend_from_slice(&(top.len() as u16).to_be_bytes());
        obj.extend_from_slice(&(bottom.len() as u16).to_be_bytes());
        obj.extend(&top);
        obj.extend(&bottom);
        pes.extend(seg(0x13, &obj));
        pes.extend(seg(0x80, &[]));
        pes.push(0xff);
        let mut d = DvbSubDecoder::new();
        let out = d.push(2_000_000, &pes);
        assert_eq!(out.len(), 1);
        let s = &out[0];
        assert_eq!((s.start_us, s.end_us, s.video_width, s.video_height), (2_000_000, Some(7_000_000), 1920, 1080));
        let b = &s.bitmaps[0];
        // Row 0 and columns 0..3 transparent, odd rows end in entry 3 (transparent): cropped to x 103.., y 257..
        assert_eq!((b.x, b.y, b.width, b.height), (103, 257, 37, 5));
        let at = |x: usize, y: usize| {
            let i = ((y - 1) * 37 + (x - 3)) * 4;
            [b.rgba[i], b.rgba[i + 1], b.rgba[i + 2], b.rgba[i + 3]]
        };
        assert_eq!(at(3, 1), [255, 255, 255, 255]);
        let (r, g, bl) = ycbcr_to_rgb(0xa0, 0x00, (0x2 << 2 | 0) << 4, false);
        assert_eq!(at(35, 2), [r, g, bl, 255]);
        assert_eq!(at(35, 1)[3], 0);
        // A page of no regions clears; the same page version again is ignored.
        let mut clear = vec![0x20, 0x00];
        clear.extend(seg(0x10, &[5, 0x20]));
        clear.extend(seg(0x80, &[]));
        let c = d.push(3_000_000, &clear);
        assert!(c[0].clear && c[0].bitmaps.is_empty());
    }

    #[test]
    fn two_and_eight_bit_strings() {
        let mut r = Region { width: 16, height: 2, depth: 8, clut: 0, bg: 0, pixels: vec![0; 32], dirty: false };
        // 2-bit: pixel 1, a run of 4 of code 2 (00 1 001 10), a run of 2 of 0 (00 0 0 01), end (00 0 0 00).
        let mut bits = vec![];
        let mut put = |v: usize, n: usize| (0..n).rev().for_each(|i| bits.push(((v >> i) & 1) as u8));
        put(1, 2);
        put(0, 2);
        put(1, 1);
        put(1, 3);
        put(2, 2);
        put(0, 2);
        put(0, 1);
        put(0, 1);
        put(1, 2);
        put(0, 2);
        put(0, 1);
        put(0, 1);
        put(0, 2);
        while bits.len() % 8 != 0 {
            bits.push(0)
        }
        let mut data = vec![0x10];
        data.extend(bits.chunks(8).map(|c| c.iter().fold(0u8, |a, b| (a << 1) | b)));
        // 8-bit on the same line: pixel 0x40, a run of 3 of 0x41, a run of 2 of 0, end.
        data.extend([0x12, 0x40, 0x00, 0x83, 0x41, 0x00, 0x02, 0x00, 0x00]);
        pixel_block(&mut r, Placement { region: 0, x: 0, y: 0 }, &data, 0, false);
        assert_eq!(&r.pixels[..13], &[0x77, 0x88, 0x88, 0x88, 0x88, 0, 0, 0x40, 0x41, 0x41, 0x41, 0, 0]);
    }

    #[test]
    fn a_full_8_bit_line_ends_with_ffmpegs_two_zeros() {
        // FFmpeg's encoder ends a line that fills the region with 00 00 after the last run; the next line must still be read.
        let mut r = Region { width: 4, height: 4, depth: 8, clut: 0, bg: 0, pixels: vec![0; 16], dirty: false };
        let data = [0x12, 0x00, 0x84, 0x05, 0x00, 0x00, 0xf0, 0x12, 0x00, 0x84, 0x06, 0x00, 0x00, 0xf0];
        pixel_block(&mut r, Placement { region: 0, x: 0, y: 0 }, &data, 0, false);
        assert_eq!(r.pixels, [5, 5, 5, 5, 0, 0, 0, 0, 6, 6, 6, 6, 0, 0, 0, 0]);
    }

    #[test]
    fn default_clut_matches_ffmpeg() {
        let c = default_clut();
        assert_eq!(c.c16[9], rgba(127, 0, 0, 255));
        assert_eq!(c.c256[5], rgba(255, 0, 255, 63));
        assert_eq!(c.c256[0x99], rgba(43 + 85, 0, 0, 255));
        assert_eq!(c.c256[0x81], rgba(170, 127, 127, 255));
    }

    #[test]
    fn hostile_packets_do_not_panic() {
        let mut pes = vec![0x20, 0x00];
        pes.extend(seg(0x10, &[5, 0x14, 7, 0, 0x00, 100, 0x01, 0x00]));
        pes.extend(seg(0x11, &[7, 0x18, 0, 30, 0, 4, 0x04, 3, 0, 0x00, 0, 9, 0x00, 0, 0, 0]));
        pes.extend(seg(0x13, &[0, 9, 0x00, 0, 4, 0, 0, 0x10, 0x55, 0x00, 0xf0]));
        pes.extend(seg(0x80, &[]));
        for i in 0..pes.len() {
            for v in [0x00, 0xff, 0x0f, 0x80] {
                let mut x = pes.clone();
                x[i] = v;
                DvbSubDecoder::new().push(0, &x);
                x.truncate(i);
                DvbSubDecoder::new().push(0, &x);
            }
        }
    }
}
