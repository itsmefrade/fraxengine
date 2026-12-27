//! Port of AetherEngine BedRegression at 74db82a2b02d3e282d8f04a415578e34e936c346.
//! Inputs are already decoded, aligned planar PCM; placement/panning is external.
//!
//! The spectra are f32 real FFTs (a 1024-point complex FFT with tables made once, split into the 1025 bins of the
//! 2048-point window), as upstream's vDSP f32 DFT; the covariances, the Cholesky solve and the energy guard stay f64.
//! A hop allocates nothing but its placement snapshot. `bed_regression_f64.rs` keeps the first port (an f64 complex
//! FFT of the whole window) as the reference the tests hold this one to.
const N: usize = 2048;
const H: usize = 512;
const M: usize = N / 2;
const BINS: usize = M + 1;

#[cfg(test)]
#[path = "bed_regression_f64.rs"]
mod reference;

/// Complex f64, for the per-band solve only.
#[derive(Clone, Copy, Default, Debug)]
struct C {
    r: f64,
    i: f64,
}
impl C {
    fn conj(self) -> Self {
        Self { r: self.r, i: -self.i }
    }
    fn mul(self, b: Self) -> Self {
        Self { r: self.r * b.r - self.i * b.i, i: self.r * b.i + self.i * b.r }
    }
    fn add(self, b: Self) -> Self {
        Self { r: self.r + b.r, i: self.i + b.i }
    }
    fn sub(self, b: Self) -> Self {
        Self { r: self.r - b.r, i: self.i - b.i }
    }
    fn scale(self, x: f64) -> Self {
        Self { r: self.r * x, i: self.i * x }
    }
}

/// Bins whose weights are interpolated between the same two bands.
struct Segment {
    start: usize,
    end: usize,
    lower: u16,
    upper: u16,
}

/// Real FFT of N points through a complex FFT of M = N/2 points (even samples real, odd imaginary).
struct Fft {
    /// Bit reversal of 0..M.
    rev: Vec<u16>,
    /// exp(-2πi k/M), k < M/2.
    tw: Vec<[f32; 2]>,
    /// exp(-2πi k/N), k ≤ M: the split of the half-size transform into the real one.
    split: Vec<[f32; 2]>,
    z: Vec<[f32; 2]>,
}
impl Fft {
    fn new() -> Self {
        let bits = M.trailing_zeros();
        let unit = |k: usize, n: usize| {
            let a = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
            [a.cos() as f32, a.sin() as f32]
        };
        Self {
            rev: (0..M).map(|i| (i.reverse_bits() >> (usize::BITS - bits)) as u16).collect(),
            tw: (0..M / 2).map(|k| unit(k, M)).collect(),
            split: (0..BINS).map(|k| unit(k, N)).collect(),
            z: vec![[0.; 2]; M],
        }
    }
    /// Forward DFT of `self.z` in place.
    fn complex(&mut self) {
        let z = &mut self.z;
        for i in 0..M {
            let j = self.rev[i] as usize;
            if i < j {
                z.swap(i, j)
            }
        }
        // First stage: twiddle 1.
        for p in z.chunks_exact_mut(2) {
            let (a, b) = (p[0], p[1]);
            p[0] = [a[0] + b[0], a[1] + b[1]];
            p[1] = [a[0] - b[0], a[1] - b[1]];
        }
        let mut half = 2;
        while half < M {
            let step = M / (2 * half);
            for block in z.chunks_exact_mut(2 * half) {
                let (lo, hi) = block.split_at_mut(half);
                for (k, (a, b)) in lo.iter_mut().zip(hi.iter_mut()).enumerate() {
                    let w = self.tw[k * step];
                    let v = [b[0] * w[0] - b[1] * w[1], b[0] * w[1] + b[1] * w[0]];
                    let u = *a;
                    *a = [u[0] + v[0], u[1] + v[1]];
                    *b = [u[0] - v[0], u[1] - v[1]];
                }
            }
            half *= 2
        }
    }
    /// Bins 0..=M of the windowed `x` (N samples).
    fn forward(&mut self, x: &[f32], window: &[f32], re: &mut [f32], im: &mut [f32]) {
        for (n, z) in self.z.iter_mut().enumerate() {
            *z = [x[2 * n] * window[2 * n], x[2 * n + 1] * window[2 * n + 1]]
        }
        self.complex();
        for k in 0..BINS {
            let a = self.z[k % M];
            let b = self.z[(M - k) % M];
            // even part (a + conj b)/2, odd part (a - conj b)/2i, bin = even + W^k odd
            let (er, ei) = ((a[0] + b[0]) * 0.5, (a[1] - b[1]) * 0.5);
            let (or, oi) = ((a[1] + b[1]) * 0.5, (b[0] - a[0]) * 0.5);
            let w = self.split[k];
            re[k] = er + w[0] * or - w[1] * oi;
            im[k] = ei + w[0] * oi + w[1] * or;
        }
    }
    /// N real samples from bins 0..=M; the imaginary parts of DC and Nyquist are not heard, as a real inverse.
    fn inverse(&mut self, re: &[f32], im: &[f32], out: &mut [f32]) {
        for k in 0..M {
            let a = [re[k], if k == 0 { 0. } else { im[k] }];
            let b = [re[M - k], if k == 0 { 0. } else { im[M - k] }];
            let (er, ei) = ((a[0] + b[0]) * 0.5, (a[1] - b[1]) * 0.5);
            let (dr, di) = ((a[0] - b[0]) * 0.5, (a[1] + b[1]) * 0.5);
            let w = self.split[k];
            // odd = d · conj(W^k); z = even + i odd, conjugated for the inverse through the forward transform
            let (or, oi) = (dr * w[0] + di * w[1], di * w[0] - dr * w[1]);
            self.z[k] = [er - oi, -(ei + or)];
        }
        self.complex();
        let s = 1. / M as f32;
        for (n, z) in self.z.iter().enumerate() {
            out[2 * n] = z[0] * s;
            out[2 * n + 1] = -z[1] * s;
        }
    }
}

#[derive(Clone, Debug)]
pub struct Fold {
    pub element: usize,
    pub bed_plane: usize,
    pub gain: f32,
}
#[derive(Clone, Debug)]
pub struct Config {
    pub bed_channels: usize,
    pub bed_lfe: Option<usize>,
    pub outputs: usize,
    pub output_lfe: usize,
    /// output-major D matrix excluding the input LFE
    pub fallback: Vec<f32>,
    pub elements: usize,
    pub folds: Vec<Fold>,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub placed: Vec<bool>,
    /// element-major output gains
    pub gains: Vec<f32>,
}
#[derive(Debug, PartialEq)]
pub enum Error {
    InvalidConfig,
    InvalidInput,
    InvalidSnapshot,
    Arithmetic,
}
pub struct BedRegression {
    cfg: Config,
    inputs: Vec<usize>,
    /// Band b covers bins edges[b]..edges[b + 1].
    edges: Vec<usize>,
    /// Runs of bins between the same two band centres, and where each bin lies between them.
    segments: Vec<Segment>,
    t: Vec<f32>,
    window: Vec<f32>,
    fold: Vec<f32>,
    fft: Fft,
    bh: Vec<Vec<f32>>,
    eh: Vec<Vec<f32>>,
    hopb: Vec<Vec<f32>>,
    hope: Vec<Vec<f32>>,
    accum: Vec<Vec<f32>>,
    ready: Vec<Vec<f32>>,
    filled: usize,
    consumed: usize,
    written: usize,
    cov: Vec<C>,
    cross: Vec<C>,
    snapshot: Option<Snapshot>,
    ring: Vec<Vec<f32>>,
    // Per-hop work, kept between hops.
    bed_re: Vec<Vec<f32>>,
    bed_im: Vec<Vec<f32>>,
    lfe_re: Vec<f32>,
    lfe_im: Vec<f32>,
    el_re: Vec<Vec<f32>>,
    el_im: Vec<Vec<f32>>,
    out_re: Vec<f32>,
    out_im: Vec<f32>,
    time: Vec<f32>,
    active: Vec<bool>,
    /// (output, bed plane)-major, band-minor.
    w_re: Vec<f32>,
    w_im: Vec<f32>,
    l: Vec<C>,
    a: Vec<C>,
    y: Vec<C>,
    w: Vec<C>,
}
impl BedRegression {
    pub fn new(cfg: Config) -> Result<Self, Error> {
        if cfg.bed_channels == 0
            || cfg.bed_channels > 16
            || cfg.outputs == 0
            || cfg.outputs > 16
            || cfg.elements > 64
            || cfg.folds.len() > 1024
            || cfg.output_lfe >= cfg.outputs
            || cfg.bed_lfe.is_some_and(|i| i >= cfg.bed_channels)
        {
            return Err(Error::InvalidConfig);
        }
        let inputs: Vec<_> = (0..cfg.bed_channels).filter(|i| Some(*i) != cfg.bed_lfe).collect();
        let nb = inputs.len();
        if nb == 0
            || cfg.fallback.len() != cfg.outputs * nb
            || cfg.fallback.iter().any(|x| !x.is_finite() || x.abs() > 16.)
            || cfg.folds.iter().any(|f| {
                f.element >= cfg.elements || !inputs.contains(&f.bed_plane) || !f.gain.is_finite() || f.gain.abs() > 16.
            })
        {
            return Err(Error::InvalidConfig);
        }
        let mut fold = vec![0.; cfg.elements * cfg.outputs];
        for f in &cfg.folds {
            let j = inputs.iter().position(|x| *x == f.bed_plane).unwrap();
            for o in 0..cfg.outputs {
                fold[f.element * cfg.outputs + o] -= f.gain * cfg.fallback[o * nb + j]
            }
        }
        let mut edges = vec![0];
        for i in 0..64 {
            let e = (2. * ((BINS as f64) / 2.).powf(i as f64 / 63.)).round() as usize;
            if e > *edges.last().unwrap() {
                edges.push(e.min(BINS))
            }
        }
        if *edges.last().unwrap() < BINS {
            edges.push(BINS)
        }
        let centers: Vec<f32> = edges.windows(2).map(|e| (e[0] + e[1] - 1) as f32 / 2.).collect();
        let bc = centers.len();
        let mut segments: Vec<Segment> = vec![];
        let mut t = vec![0f32; BINS];
        let mut lo = 0;
        for f in 0..BINS {
            while lo + 1 < bc && centers[lo + 1] <= f as f32 {
                lo += 1
            }
            let up = (lo + 1).min(bc - 1);
            match segments.last_mut() {
                Some(s) if s.lower as usize == lo => s.end = f + 1,
                _ => segments.push(Segment { start: f, end: f + 1, lower: lo as u16, upper: up as u16 }),
            }
            t[f] = if up != lo && (f as f32) > centers[lo] {
                ((f as f32 - centers[lo]) / (centers[up] - centers[lo])).min(1.)
            } else {
                0.
            };
        }
        let window = (0..N)
            .map(|i| (0.5f32 - 0.5 * (2. * std::f32::consts::PI * i as f32 / N as f32).cos()).sqrt())
            .collect();
        let planes = |c, n| vec![vec![0.; n]; c];
        let (k, o) = (cfg.elements, cfg.outputs);
        Ok(Self {
            bh: planes(cfg.bed_channels, N),
            eh: planes(k, N),
            hopb: planes(cfg.bed_channels, H),
            hope: planes(k, H),
            accum: planes(o, N),
            ready: planes(o, H),
            cov: vec![C::default(); bc * nb * nb],
            cross: vec![C::default(); bc * k * nb],
            bed_re: planes(nb, BINS),
            bed_im: planes(nb, BINS),
            lfe_re: vec![0.; BINS],
            lfe_im: vec![0.; BINS],
            el_re: planes(k, BINS),
            el_im: planes(k, BINS),
            out_re: vec![0.; BINS],
            out_im: vec![0.; BINS],
            time: vec![0.; N],
            active: vec![false; k],
            w_re: vec![0.; o * nb * bc],
            w_im: vec![0.; o * nb * bc],
            l: vec![C::default(); nb * nb],
            a: vec![C::default(); k * nb],
            y: vec![C::default(); nb],
            w: vec![C::default(); o * nb],
            cfg,
            inputs,
            edges,
            segments,
            t,
            window,
            fold,
            fft: Fft::new(),
            filled: 0,
            consumed: 0,
            written: 0,
            snapshot: None,
            ring: vec![],
        })
    }
    pub fn set_gains(&mut self, s: Snapshot) -> Result<(), Error> {
        if s.placed.len() != self.cfg.elements
            || s.gains.len() != self.cfg.elements * self.cfg.outputs
            || s.gains.iter().any(|x| !x.is_finite() || x.abs() > 16.)
        {
            return Err(Error::InvalidSnapshot);
        }
        self.snapshot = Some(s);
        Ok(())
    }
    pub fn latency(&self) -> usize {
        N
    }
    pub fn backlog(&self) -> usize {
        self.consumed - self.written
    }
    pub fn reset(&mut self) {
        for p in self
            .bh
            .iter_mut()
            .chain(self.eh.iter_mut())
            .chain(self.hopb.iter_mut())
            .chain(self.hope.iter_mut())
            .chain(self.accum.iter_mut())
            .chain(self.ready.iter_mut())
        {
            p.fill(0.)
        }
        self.cov.fill(C::default());
        self.cross.fill(C::default());
        self.filled = 0;
        self.consumed = 0;
        self.written = 0;
        self.ring.clear();
        self.snapshot = None
    }
    /// Empty input is permitted. Gain changes are sampled at each completed hop, as upstream.
    pub fn process(&mut self, bed: &[&[f32]], elements: &[&[f32]]) -> Result<Vec<Vec<f32>>, Error> {
        if bed.len() != self.cfg.bed_channels || elements.len() != self.cfg.elements {
            return Err(Error::InvalidInput);
        }
        let n = bed[0].len();
        if n > 1_048_576
            || bed
                .iter()
                .chain(elements.iter())
                .any(|p| p.len() != n || p.iter().any(|x| !x.is_finite() || x.abs() > 1e6))
        {
            return Err(Error::InvalidInput);
        }
        let mut out = vec![Vec::new(); self.cfg.outputs];
        let mut pos = 0;
        while pos < n {
            let take = (H - self.filled).min(n - pos);
            for (c, p) in bed.iter().enumerate() {
                self.hopb[c][self.filled..self.filled + take].copy_from_slice(&p[pos..pos + take])
            }
            for (c, p) in elements.iter().enumerate() {
                self.hope[c][self.filled..self.filled + take].copy_from_slice(&p[pos..pos + take])
            }
            let skip = take.min(N.saturating_sub(self.consumed));
            for (o, p) in out.iter_mut().enumerate() {
                p.extend_from_slice(&self.ready[o][self.filled + skip..self.filled + take])
            }
            self.consumed += take;
            self.filled += take;
            pos += take;
            if self.filled == H {
                self.filled = 0;
                self.hop()
            }
        }
        self.written += out[0].len();
        Ok(out)
    }
    pub fn drain(&mut self) -> Result<Vec<Vec<f32>>, Error> {
        let pending = self.backlog();
        let zero = vec![0.; N];
        let b = vec![zero.as_slice(); self.cfg.bed_channels];
        let e = vec![zero.as_slice(); self.cfg.elements];
        let mut out = self.process(&b, &e)?;
        for p in &mut out {
            p.truncate(pending)
        }
        self.reset();
        Ok(out)
    }
    fn hop(&mut self) {
        for (h, p) in self.bh.iter_mut().zip(&self.hopb) {
            h.copy_within(H.., 0);
            h[N - H..].copy_from_slice(p)
        }
        for (h, p) in self.eh.iter_mut().zip(&self.hope) {
            h.copy_within(H.., 0);
            h[N - H..].copy_from_slice(p)
        }
        if let Some(s) = &self.snapshot {
            let mut g = if self.ring.len() == 3 { self.ring.remove(0) } else { vec![] };
            g.clear();
            g.extend_from_slice(&s.gains);
            for e in 0..self.cfg.elements {
                for o in 0..self.cfg.outputs {
                    if !s.placed[e] || o == self.cfg.output_lfe {
                        g[e * self.cfg.outputs + o] = 0.
                    }
                }
            }
            self.ring.push(g)
        }
        let nb = self.inputs.len();
        let k = self.cfg.elements;
        let o = self.cfg.outputs;
        let bc = self.edges.len() - 1;
        for (j, &i) in self.inputs.iter().enumerate() {
            self.fft.forward(&self.bh[i], &self.window, &mut self.bed_re[j], &mut self.bed_im[j])
        }
        if let Some(i) = self.cfg.bed_lfe {
            self.fft.forward(&self.bh[i], &self.window, &mut self.lfe_re, &mut self.lfe_im)
        }
        let gains = self.ring.first();
        for e in 0..k {
            self.active[e] = gains.is_some_and(|g| g[e * o..(e + 1) * o].iter().any(|x| *x != 0.));
            if self.active[e] {
                self.fft.forward(&self.eh[e], &self.window, &mut self.el_re[e], &mut self.el_im[e])
            }
        }
        for x in self.cov.iter_mut().chain(self.cross.iter_mut()) {
            *x = x.scale(0.5)
        }
        // Σ x·conj(y) over a band's bins, halved into the smoothed spectra.
        let band_sum = |xr: &[f32], xi: &[f32], yr: &[f32], yi: &[f32]| {
            let (mut r, mut i) = (0f32, 0f32);
            for f in 0..xr.len() {
                r += xr[f] * yr[f] + xi[f] * yi[f];
                i += xi[f] * yr[f] - xr[f] * yi[f];
            }
            C { r: r as f64 * 0.5, i: i as f64 * 0.5 }
        };
        for b in 0..bc {
            let band = self.edges[b]..self.edges[b + 1];
            for i in 0..nb {
                let (xr, xi) = (&self.bed_re[i][band.clone()], &self.bed_im[i][band.clone()]);
                for j in i..nb {
                    let p = b * nb * nb + i * nb + j;
                    let s = band_sum(xr, xi, &self.bed_re[j][band.clone()], &self.bed_im[j][band.clone()]);
                    self.cov[p] = self.cov[p].add(s)
                }
            }
            for e in 0..k {
                if self.active[e] {
                    let (xr, xi) = (&self.el_re[e][band.clone()], &self.el_im[e][band.clone()]);
                    for j in 0..nb {
                        let p = b * k * nb + e * nb + j;
                        let s = band_sum(xr, xi, &self.bed_re[j][band.clone()], &self.bed_im[j][band.clone()]);
                        self.cross[p] = self.cross[p].add(s)
                    }
                }
            }
        }
        self.w_re.fill(0.);
        self.w_im.fill(0.);
        let any_active = self.active.iter().any(|x| *x);
        for band in 0..bc {
            let base = band * nb * nb;
            let Some(gains) = gains.filter(|_| any_active) else {
                for q in 0..o * nb {
                    self.w_re[q * bc + band] = self.cfg.fallback[q]
                }
                continue;
            };
            let trace: f64 = (0..nb).map(|i| self.cov[base + i * nb + i].r).sum();
            if trace <= 1e-12 {
                continue;
            }
            let l = &mut self.l;
            for i in 0..nb {
                for j in 0..nb {
                    l[i * nb + j] = if j >= i { self.cov[base + i * nb + j] } else { self.cov[base + j * nb + i].conj() }
                }
                l[i * nb + i].r += 0.001 * trace / nb as f64 + 1e-15
            }
            let mut ok = true;
            for j in 0..nb {
                let mut d = l[j * nb + j].r;
                for q in 0..j {
                    let x = l[j * nb + q];
                    d -= x.r * x.r + x.i * x.i
                }
                if d <= 0. {
                    ok = false;
                    break;
                }
                let diag = d.sqrt();
                l[j * nb + j] = C { r: diag, i: 0. };
                for i in j + 1..nb {
                    let mut x = l[i * nb + j];
                    for q in 0..j {
                        x = x.sub(l[i * nb + q].mul(l[j * nb + q].conj()))
                    }
                    l[i * nb + j] = x.scale(1. / diag)
                }
            }
            if !ok {
                continue;
            }
            let (a, y) = (&mut self.a, &mut self.y);
            a.fill(C::default());
            for e in 0..k {
                if !self.active[e] {
                    continue;
                }
                for i in 0..nb {
                    let mut x = self.cross[band * k * nb + e * nb + i].conj();
                    for q in 0..i {
                        x = x.sub(l[i * nb + q].mul(y[q]))
                    }
                    y[i] = x.scale(1. / l[i * nb + i].r)
                }
                for i in (0..nb).rev() {
                    let mut x = y[i];
                    for q in i + 1..nb {
                        x = x.sub(l[q * nb + i].conj().mul(a[e * nb + q].conj()))
                    }
                    a[e * nb + i] = x.scale(1. / l[i * nb + i].r).conj()
                }
            }
            let w = &mut self.w;
            w.fill(C::default());
            for c in 0..o {
                for j in 0..nb {
                    if !self.cfg.folds.is_empty() {
                        w[c * nb + j].r = self.cfg.fallback[c * nb + j] as f64
                    }
                }
                if c == self.cfg.output_lfe {
                    continue;
                }
                for e in 0..k {
                    if self.active[e] {
                        let mut g = gains[e * o + c] as f64;
                        if !self.cfg.folds.is_empty() {
                            g += self.fold[e * o + c] as f64
                        }
                        for j in 0..nb {
                            w[c * nb + j] = w[c * nb + j].add(a[e * nb + j].scale(g))
                        }
                    }
                }
            }
            let mut eo = 0.;
            for c in 0..o {
                if c == self.cfg.output_lfe {
                    continue;
                }
                for i in 0..nb {
                    let mut t = C::default();
                    for j in 0..nb {
                        let cv = if j <= i { self.cov[base + j * nb + i] } else { self.cov[base + i * nb + j].conj() };
                        t = t.add(w[c * nb + j].mul(cv))
                    }
                    eo += t.mul(w[c * nb + i].conj()).r
                }
            }
            let bounds = if self.cfg.folds.is_empty() { (0.9, 1.6) } else { (0.5, 2.5) };
            let r = eo / trace;
            let scale = if eo > 1e-15 && r > bounds.1 {
                (bounds.1 / r).sqrt()
            } else if eo > 1e-15 && r < bounds.0 {
                (bounds.0 / r).sqrt()
            } else {
                1.
            };
            for q in 0..o * nb {
                self.w_re[q * bc + band] = (w[q].r * scale) as f32;
                self.w_im[q * bc + band] = (w[q].i * scale) as f32;
            }
        }
        for c in 0..o {
            if c == self.cfg.output_lfe {
                if self.cfg.bed_lfe.is_some() {
                    self.out_re.copy_from_slice(&self.lfe_re);
                    self.out_im.copy_from_slice(&self.lfe_im);
                } else {
                    self.out_re.fill(0.);
                    self.out_im.fill(0.);
                }
            } else {
                self.out_re.fill(0.);
                self.out_im.fill(0.);
                for j in 0..nb {
                    let row = (c * nb + j) * bc;
                    let (wr, wi) = (&self.w_re[row..row + bc], &self.w_im[row..row + bc]);
                    let (xr, xi) = (&self.bed_re[j], &self.bed_im[j]);
                    for s in &self.segments {
                        let (lo, up) = (s.lower as usize, s.upper as usize);
                        let (ar, ai) = (wr[lo], wi[lo]);
                        let (dr, di) = (wr[up] - ar, wi[up] - ai);
                        let r = s.start..s.end;
                        let (or, oi) = (&mut self.out_re[r.clone()], &mut self.out_im[r.clone()]);
                        let (xr, xi, t) = (&xr[r.clone()], &xi[r.clone()], &self.t[r]);
                        for f in 0..t.len() {
                            let a = ar + dr * t[f];
                            let b = ai + di * t[f];
                            or[f] += a * xr[f] - b * xi[f];
                            oi[f] += a * xi[f] + b * xr[f];
                        }
                    }
                }
            }
            self.fft.inverse(&self.out_re, &self.out_im, &mut self.time);
            let acc = &mut self.accum[c];
            for i in 0..N {
                acc[i] += self.time[i] * self.window[i] * 0.5
            }
            self.ready[c].copy_from_slice(&acc[..H]);
            acc.copy_within(H.., 0);
            acc[N - H..].fill(0.)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        Config {
            bed_channels: 2,
            bed_lfe: Some(1),
            outputs: 2,
            output_lfe: 1,
            fallback: vec![1., 0.],
            elements: 1,
            folds: vec![],
        }
    }
    #[test]
    fn streaming_partition_reset_and_validation() {
        let n = 4097;
        let x: Vec<f32> = (0..n).map(|i| ((i as f32) * 0.04).sin() * 0.2).collect();
        let l: Vec<f32> = (0..n).map(|i| ((i as f32) * 0.01).cos() * 0.1).collect();
        let mut a = BedRegression::new(config()).unwrap();
        let mut b = BedRegression::new(config()).unwrap();
        let one = a.process(&[&x, &l], &[&x]).unwrap();
        assert_eq!(one[0].len(), n - N);
        let mut chunks = vec![vec![], vec![]];
        let mut p = 0;
        while p < n {
            let end = (p + 137).min(n);
            let got = b.process(&[&x[p..end], &l[p..end]], &[&x[p..end]]).unwrap();
            for c in 0..2 {
                chunks[c].extend_from_slice(&got[c])
            }
            p = end
        }
        assert_eq!(one, chunks);
        let before = b.backlog();
        assert_eq!(
            b.process(&[&[f32::NAN], &[0.]], &[&[0.]]),
            Err(Error::InvalidInput)
        );
        assert_eq!(b.backlog(), before);
        let taila = a.drain().unwrap();
        let tailb = b.drain().unwrap();
        assert_eq!(taila, tailb);
        assert_eq!(taila[0].len(), N);
        assert_eq!(a.backlog(), 0);
        for (i, v) in one[0].iter().chain(taila[0].iter()).enumerate().skip(4 * H) {
            assert!((v - x[i]).abs() < 2e-5)
        }
    }
    #[test]
    fn rejects_bad_config_and_snapshots() {
        let mut c = config();
        c.folds.push(Fold {
            element: 1,
            bed_plane: 0,
            gain: 1.,
        });
        assert!(matches!(BedRegression::new(c), Err(Error::InvalidConfig)));
        let mut excessive = config();
        excessive.folds = vec![
            Fold {
                element: 0,
                bed_plane: 0,
                gain: 0.5
            };
            1025
        ];
        assert!(matches!(
            BedRegression::new(excessive),
            Err(Error::InvalidConfig)
        ));
        let mut r = BedRegression::new(config()).unwrap();
        assert_eq!(
            r.set_gains(Snapshot {
                placed: vec![true],
                gains: vec![f32::NAN, 0.]
            }),
            Err(Error::InvalidSnapshot)
        );
    }

    /// Runs this version and the f64 reference on the same stream: changing snapshots, an unplaced element, folds or
    /// none, with or without a bed LFE, no snapshot at all, chunked input and the drain.
    fn against_reference(cfg: Config, snapshots: bool, tonal: bool, bound: (f64, f64)) {
        let n = 24_000;
        // Broadband: a fixed pseudo-random noise per plane, the elements part bed and part their own.
        let noise = |seed: u32| {
            let mut s = seed.wrapping_mul(2654435761).max(1);
            (0..n)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    (s as f32 / u32::MAX as f32 - 0.5) * 0.5
                })
                .collect::<Vec<f32>>()
        };
        // Or three tones a plane: most bands then hold almost nothing, and the solve there magnifies the f32 spectra's
        // rounding, as it does upstream's vDSP f32 DFT.
        let tone = |c: usize| {
            let seed = 1. + c as f32 * 0.37;
            (0..n)
                .map(|i| {
                    let x = i as f32;
                    0.3 * (x * 0.013 * seed).sin() + 0.2 * (x * 0.071 / seed).cos() + 0.05 * ((x * 1.37 * seed).sin() * 9.).sin()
                })
                .collect::<Vec<f32>>()
        };
        let bed: Vec<Vec<f32>> =
            (0..cfg.bed_channels).map(|c| if tonal { tone(c) } else { noise(c as u32 + 1) }).collect();
        let el: Vec<Vec<f32>> = (0..cfg.elements)
            .map(|e| {
                let own = noise(100 + e as u32);
                (0..n).map(|i| 0.7 * bed[e % cfg.bed_channels][i] + 0.3 * bed[(e + 2) % cfg.bed_channels][i] + 0.2 * own[i]).collect()
            })
            .collect();
        let mut a = BedRegression::new(cfg.clone()).unwrap();
        let mut b = reference::BedRegression::new(cfg.clone()).unwrap();
        let (mut got, mut want) = (vec![vec![]; cfg.outputs], vec![vec![]; cfg.outputs]);
        let mut p = 0;
        let mut step = 0;
        while p < n {
            let end = (p + 1000 + 317 * (step % 5)).min(n);
            if snapshots {
                let s = Snapshot {
                    placed: (0..cfg.elements).map(|e| !(e == 1 && step % 3 == 0)).collect(),
                    gains: (0..cfg.elements * cfg.outputs).map(|q| (((q + step) * 7 % 11) as f32 / 10.).min(0.9)).collect(),
                };
                a.set_gains(s.clone()).unwrap();
                b.set_gains(s).unwrap();
            }
            let bs: Vec<&[f32]> = bed.iter().map(|x| &x[p..end]).collect();
            let es: Vec<&[f32]> = el.iter().map(|x| &x[p..end]).collect();
            for (o, x) in got.iter_mut().zip(a.process(&bs, &es).unwrap()) {
                o.extend(x)
            }
            for (o, x) in want.iter_mut().zip(b.process(&bs, &es).unwrap()) {
                o.extend(x)
            }
            p = end;
            step += 1
        }
        for (o, x) in got.iter_mut().zip(a.drain().unwrap()) {
            o.extend(x)
        }
        for (o, x) in want.iter_mut().zip(b.drain().unwrap()) {
            o.extend(x)
        }
        let (mut max, mut sq, mut energy, mut count) = (0f64, 0f64, 0f64, 0usize);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g.len(), n);
            assert_eq!(w.len(), n);
            for (x, y) in g.iter().zip(w) {
                let d = (*x as f64 - *y as f64).abs();
                max = max.max(d);
                sq += d * d;
                energy += (*y as f64).powi(2);
                count += 1
            }
        }
        let rms = (sq / count as f64).sqrt();
        assert!(energy / count as f64 > 1e-3, "the stream is not silent");
        assert!(max < bound.0 && rms < bound.1, "max {max:e} rms {rms:e}");
    }
    fn multi(bed_lfe: Option<usize>, folds: Vec<Fold>) -> Config {
        let bed_channels = 5;
        let nb = bed_channels - usize::from(bed_lfe.is_some());
        let outputs = 6;
        Config {
            bed_channels,
            bed_lfe,
            outputs,
            output_lfe: 3,
            fallback: (0..outputs * nb).map(|q| if q / nb == q % nb { 1. } else { 0.1 * (q % 3) as f32 }).collect(),
            elements: 4,
            folds,
        }
    }
    #[test]
    fn matches_the_f64_reference() {
        let folds = vec![Fold { element: 0, bed_plane: 0, gain: 1. }, Fold { element: 2, bed_plane: 4, gain: 0.7 }];
        let close = (1e-6, 1e-7);
        against_reference(multi(Some(3), vec![]), true, false, close);
        against_reference(multi(None, vec![]), true, false, close);
        against_reference(multi(Some(3), folds), true, false, close);
        against_reference(multi(Some(3), vec![]), false, false, close);
        // Tones: about -92 dB of the signal measured (rms 6.7e-6 at a level of 0.27).
        against_reference(multi(Some(3), vec![]), true, true, (1e-4, 1e-5));
    }
    #[test]
    fn real_fft_round_trips_and_matches_a_dft() {
        let mut f = Fft::new();
        let x: Vec<f32> = (0..N).map(|i| ((i * 37 % 101) as f32 / 50. - 1.) * 0.5).collect();
        let ones = vec![1f32; N];
        let (mut re, mut im) = (vec![0.; BINS], vec![0.; BINS]);
        f.forward(&x, &ones, &mut re, &mut im);
        for k in [0, 1, 7, 300, 511, 1023, 1024] {
            let (mut r, mut i) = (0f64, 0f64);
            for (n, v) in x.iter().enumerate() {
                let a = -2. * std::f64::consts::PI * (k * n) as f64 / N as f64;
                r += *v as f64 * a.cos();
                i += *v as f64 * a.sin();
            }
            assert!((re[k] as f64 - r).abs() < 2e-3 && (im[k] as f64 - i).abs() < 2e-3, "bin {k}")
        }
        let mut back = vec![0.; N];
        f.inverse(&re, &im, &mut back);
        for (a, b) in x.iter().zip(&back) {
            assert!((a - b).abs() < 1e-5)
        }
    }
}
