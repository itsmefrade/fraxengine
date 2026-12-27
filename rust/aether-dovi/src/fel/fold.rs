//! FEL curve fold (upstream AetherEngine 7.61.0, `DolbyVisionFelCurves`): a Profile 7 FEL stream shown as Profile 8.1 keeps
//! its own mapping, and the luma residual its enhancement layer adds is folded into the luma polynomial, one fit per scene.
//! The platform's Dolby Vision decoder then applies the mapping; nothing here evaluates the stream's mapping on a pixel.
//!
//! The fit is an ordinary least-squares parabola per piece of the luma curve (the stream's own pivots), over samples of
//! base-layer luma and the residual the enhancement layer adds at the same place. Chroma is not fitted. Local detail (the
//! 12-bit refinement, grain) stays out of reach: the curve only moves the mean residual at each base-layer level.
use crate::fel::{Curve, Error, Plane, Piece, Result};

/// Base-layer luma codes and the luma residual (VDR codes) the enhancement layer adds there, one entry per sample.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FoldSamples {
    pub base: Vec<f32>,
    pub residual: Vec<f32>,
}

/// Samples drawn by upstream's sampler.
pub const DEFAULT_SAMPLES: usize = 100_000;
/// A piece with fewer samples gets no fit of its own (it is bridged from its neighbours).
pub const MIN_SAMPLES_PER_PIECE: usize = 30;

/// Samples from one decoded picture pair. Positions are drawn on the enhancement layer's luma grid, where its residual is
/// coded, and the base layer's luma is averaged over the block one enhancement-layer pixel covers. `residual` is the luma
/// inverse quantiser as a table over enhancement-layer codes (`FelFrameParams::nlq_tables(UpstreamVdrF64)[0]`). Every
/// position counts, the darkest and the letterbox included. None when the grids do not divide.
pub fn draw_samples(base: Plane<'_>, enhancement: Plane<'_>, residual: &[i32; 1024], count: usize, seed: u64) -> Option<FoldSamples> {
    let (bw, bh, ew, eh) = (base.width(), base.height(), enhancement.width(), enhancement.height());
    if ew < 2 || eh < 2 || bw < ew || bh < eh || bw % ew != 0 || bh % eh != 0 {
        return None;
    }
    let (rx, ry) = (bw / ew, bh / eh);
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };
    let mut out = FoldSamples { base: Vec::with_capacity(count), residual: Vec::with_capacity(count) };
    for _ in 0..count {
        let (x, y) = (next() % ew, next() % eh);
        let mut sum = 0u32;
        for dy in 0..ry {
            for dx in 0..rx {
                sum += u32::from(base.get(x * rx + dx, y * ry + dy));
            }
        }
        out.base.push(sum as f32 / (rx * ry) as f32);
        out.residual.push(residual[usize::from(enhancement.get(x, y).min(1023))] as f32);
    }
    Some(out)
}

/// Per piece of `pivots`, `[c0, c1, c2]` of the parabola in normalised base input (`code / base_scale`) that best fits the
/// residual normalised by `vdr_scale`. A piece whose samples span little of it gets a lower order; a piece with fewer than
/// `MIN_SAMPLES_PER_PIECE` samples is bridged from its neighbours.
pub fn residual_curve(samples: &FoldSamples, pivots: &[u16], base_scale: f64, vdr_scale: f64) -> Vec<[f64; 3]> {
    let pieces = pivots.len().saturating_sub(1);
    if pieces == 0 {
        return Vec::new();
    }
    let mut sx = vec![[0f64; 5]; pieces];
    let mut sy = vec![[0f64; 3]; pieces];
    let mut n = vec![0usize; pieces];
    let mut lo = vec![f64::INFINITY; pieces];
    let mut hi = vec![f64::NEG_INFINITY; pieces];
    for (&code, &res) in samples.base.iter().zip(&samples.residual) {
        let piece = (0..pieces - 1).find(|&p| code < f32::from(pivots[p + 1])).unwrap_or(pieces - 1);
        let x = f64::from(code) / base_scale;
        let y = f64::from(res) / vdr_scale;
        let x2 = x * x;
        let s = &mut sx[piece];
        s[0] += 1.0;
        s[1] += x;
        s[2] += x2;
        s[3] += x2 * x;
        s[4] += x2 * x2;
        let t = &mut sy[piece];
        t[0] += y;
        t[1] += y * x;
        t[2] += y * x2;
        n[piece] += 1;
        lo[piece] = lo[piece].min(x);
        hi[piece] = hi[piece].max(x);
    }
    let fitted: Vec<Option<[f64; 3]>> = (0..pieces)
        .map(|p| {
            // A parabola fitted to samples bunched in part of a piece is unconstrained over the rest of it, where another
            // frame of the scene may have pixels, so a narrow spread gets a lower order.
            let width = f64::from(pivots[p + 1].saturating_sub(pivots[p])) / base_scale;
            let spread = if n[p] > 0 && width > 0.0 { (hi[p] - lo[p]) / width } else { 0.0 };
            let order = if spread >= 0.5 { 3 } else if spread >= 0.1 { 2 } else { 1 };
            if n[p] >= MIN_SAMPLES_PER_PIECE { solve(&sx[p], &sy[p], order) } else { None }
        })
        .collect();
    bridge_empty_pieces(&fitted, pivots, base_scale)
}

/// A scene that opens dark leaves its bright pieces without samples; a zero residual there would drop later highlights back
/// to base-layer level with a step at the pivot. An empty piece holds its fitted neighbour's edge value, or runs straight
/// between both neighbours' edges, so the curve stays continuous. Without any fitted piece the residual stays zero.
pub fn bridge_empty_pieces(fitted: &[Option<[f64; 3]>], pivots: &[u16], base_scale: f64) -> Vec<[f64; 3]> {
    let value = |w: &[f64; 3], x: f64| w[0] + w[1] * x + w[2] * x * x;
    let x = |p: usize| f64::from(pivots[p]) / base_scale;
    let mut out: Vec<[f64; 3]> = fitted.iter().map(|f| f.unwrap_or([0.0; 3])).collect();
    let mut p = 0;
    while p < fitted.len() {
        if fitted[p].is_some() {
            p += 1;
            continue;
        }
        let mut end = p;
        while end + 1 < fitted.len() && fitted[end + 1].is_none() {
            end += 1;
        }
        let left = if p > 0 { fitted[p - 1].map(|w| value(&w, x(p))) } else { None };
        let right = if end + 1 < fitted.len() { fitted[end + 1].map(|w| value(&w, x(end + 1))) } else { None };
        let line = match (left, right) {
            (Some(l), Some(r)) => {
                let slope = (r - l) / (x(end + 1) - x(p));
                [l - slope * x(p), slope, 0.0]
            }
            (Some(l), None) => [l, 0.0, 0.0],
            (None, Some(r)) => [r, 0.0, 0.0],
            (None, None) => [0.0; 3],
        };
        for q in &mut out[p..=end] {
            *q = line;
        }
        p = end + 1;
    }
    out
}

/// The normal equations for up to `max_terms` terms by Gaussian elimination with partial pivoting; a line, then a constant,
/// when the samples span too few distinct codes for a parabola.
pub fn solve(s: &[f64; 5], t: &[f64; 3], max_terms: usize) -> Option<[f64; 3]> {
    let eliminate = |size: usize| -> Option<Vec<f64>> {
        let mut a: Vec<Vec<f64>> = (0..size).map(|r| (0..size).map(|c| s[r + c]).chain([t[r]]).collect()).collect();
        for col in 0..size {
            let pivot = (col..size).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
            if a[pivot][col].abs() <= 1e-12 * s[0].abs().max(1.0) {
                return None;
            }
            a.swap(col, pivot);
            for r in 0..size {
                if r == col {
                    continue;
                }
                let f = a[r][col] / a[col][col];
                for k in col..=size {
                    a[r][k] -= f * a[col][k];
                }
            }
        }
        let w: Vec<f64> = (0..size).map(|r| a[r][size] / a[r][r]).collect();
        w.iter().all(|v| v.is_finite()).then_some(w)
    };
    for size in (1..=max_terms.min(3)).rev() {
        if let Some(w) = eliminate(size) {
            let mut out = [0.0; 3];
            out[..size].copy_from_slice(&w);
            return Some(out);
        }
    }
    None
}

/// `curve` (a polynomial luma curve, coefficients Q(`denominator`)) with `residual` added piece by piece. Errors when the
/// curve is not a polynomial on the same number of pieces, or a coefficient leaves the RPU's range.
pub fn fold_curve(curve: &Curve, residual: &[[f64; 3]], denominator: u8) -> Result<Curve> {
    if residual.len() != curve.pieces().len() {
        return Err(Error::Parameters);
    }
    let scale = f64::from(1u32 << denominator);
    let mut pieces = Vec::with_capacity(residual.len());
    for (piece, add) in curve.pieces().iter().zip(residual) {
        let Piece::Polynomial { order, coefficients } = piece else { return Err(Error::Unsupported) };
        let mut c = [0i32; 3];
        for i in 0..3 {
            let own = if i <= usize::from(*order) { f64::from(coefficients[i]) } else { 0.0 };
            let v = (own + add[i] * scale).round();
            if !v.is_finite() || v.abs() > f64::from(i32::MAX) {
                return Err(Error::Overflow);
            }
            c[i] = v as i32;
        }
        let order = if c[2] != 0 || *order == 2 { 2 } else { 1 };
        pieces.push(Piece::Polynomial { order, coefficients: c });
    }
    Curve::new(curve.pivots().to_vec(), pieces)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(points: &[(f32, f32)]) -> FoldSamples {
        FoldSamples { base: points.iter().map(|p| p.0).collect(), residual: points.iter().map(|p| p.1).collect() }
    }

    #[test]
    fn a_parabola_is_recovered_exactly() {
        let pivots = [0u16, 512, 1023];
        let f = |x: f64| 0.01 + 0.02 * x + 0.03 * x * x;
        let pts: Vec<(f32, f32)> = (0..1024).map(|c| (c as f32, (f(f64::from(c) / 1024.0) * 4096.0) as f32)).collect();
        let r = residual_curve(&samples(&pts), &pivots, 1024.0, 4096.0);
        for w in &r {
            assert!((w[0] - 0.01).abs() < 1e-4 && (w[1] - 0.02).abs() < 1e-3 && (w[2] - 0.03).abs() < 1e-3, "{w:?}");
        }
    }

    #[test]
    fn an_empty_piece_is_bridged_between_its_neighbours() {
        let pivots = [0u16, 256, 512, 768, 1023];
        // Samples only in the first and last piece: a constant 100 and a constant 300 VDR codes.
        let mut pts: Vec<(f32, f32)> = (0..200).map(|c| (c as f32, 100.0)).collect();
        pts.extend((800..1000).map(|c| (c as f32, 300.0)));
        let r = residual_curve(&samples(&pts), &pivots, 1024.0, 4096.0);
        let v = |w: [f64; 3], x: f64| (w[0] + w[1] * x + w[2] * x * x) * 4096.0;
        assert!((v(r[1], 0.25) - 100.0).abs() < 0.5);
        assert!((v(r[2], 0.75) - 300.0).abs() < 0.5, "a straight line from the left edge to the right one");
        assert!((v(r[1], 0.5) - v(r[2], 0.5)).abs() < 1e-6, "continuous at the inner pivot");
        assert_eq!(bridge_empty_pieces(&[None, None], &[0, 512, 1023], 1024.0), vec![[0.0; 3]; 2]);
    }

    #[test]
    fn too_few_codes_fall_back_to_a_line_then_a_constant() {
        // One distinct x: only a constant is determined.
        let s = [40.0, 40.0 * 0.5, 40.0 * 0.25, 40.0 * 0.125, 40.0 * 0.0625];
        let t = [40.0 * 0.1, 40.0 * 0.05, 40.0 * 0.025];
        let w = solve(&s, &t, 3).unwrap();
        assert!((w[0] - 0.1).abs() < 1e-9 && w[1] == 0.0 && w[2] == 0.0);
        assert_eq!(solve(&[0.0; 5], &[0.0; 3], 3), None);
    }

    #[test]
    fn the_fold_adds_in_fixed_point_and_raises_the_order_when_needed() {
        let curve = Curve::new(vec![0, 1023], vec![Piece::Polynomial { order: 1, coefficients: [0, 1 << 23, 0] }]).unwrap();
        let folded = fold_curve(&curve, &[[0.5, 0.0, 0.25]], 23).unwrap();
        assert_eq!(folded.pieces(), &[Piece::Polynomial { order: 2, coefficients: [1 << 22, 1 << 23, 1 << 21] }]);
        assert_eq!(fold_curve(&curve, &[[0.0; 3], [0.0; 3]], 23), Err(Error::Parameters));
    }

    #[test]
    fn samples_average_the_base_block_under_each_enhancement_pixel() {
        let mut table = [0i32; 1024];
        table[7] = -12;
        // 4x4 base over a 2x2 enhancement layer: each EL pixel covers a 2x2 block of mean 250 (left) or 650 (right).
        let base: Vec<u16> = (0..16).map(|i| [100u16, 200, 500, 600][i % 4] + if i / 4 % 2 == 1 { 200 } else { 0 }).collect();
        let el = [7u16; 4];
        let s = draw_samples(Plane::new(&base, 4, 4, 4).unwrap(), Plane::new(&el, 2, 2, 2).unwrap(), &table, 64, 5).unwrap();
        assert!(s.base.iter().all(|&v| v == 250.0 || v == 650.0), "{:?}", &s.base[..8]);
        assert!(s.base.contains(&250.0) && s.base.contains(&650.0));
        assert!(s.residual.iter().all(|&r| r == -12.0));
        let one_row = [7u16, 7];
        assert!(draw_samples(Plane::new(&base, 4, 2, 4).unwrap(), Plane::new(&one_row, 2, 1, 2).unwrap(), &table, 10, 1).is_none());
    }
}
