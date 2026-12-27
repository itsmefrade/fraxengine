//! Measures the FEL curve fold against the exact composition of a Profile 7 FEL stream, as Delta E ITP over the frames.
//!
//!   node web/fel/tools/prep-media.mjs <file.mkv> <name> 3000        (writes web/fel/media/<name>-bl.hevc, -el.hevc, -rpu.bin, -index.json)
//!   node web/fel/tools/fold-index.mjs <name>
//!   cargo run --manifest-path rust/Cargo.toml -p aether-dovi --release --example fel-curve-fold -- web/fel/media/<name> [every]
//!
//! ffmpeg decodes both layers to 10-bit planes. For every `every`-th frame shown (default 12) four pictures are compared with
//! the exact composition (base layer through the stream's mapping plus the enhancement residual, `fel::compose`):
//!   base     the base layer as HDR10 (what the WebKit route shows today, `baseOnly`)
//!   map81    Profile 8.1 with the stream's mapping, no residual (dovi_tool mode 2 keeping the mapping)
//!   folded   Profile 8.1 with the mapping and the luma residual folded in per scene (`fel::fold`, upstream 7.61.0)
//! A scene's fit uses its first frame (scene_refresh_flag, and the first frame), as upstream does.
use aether_dovi::fel::{
    Frame420, MappingHistory, Output420, Plane, ReconstructionMode, SpatialPolicy, compose,
    fold::{DEFAULT_SAMPLES, draw_samples, fold_curve, residual_curve},
};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

fn pq_eotf(e: f64) -> f64 {
    let (m1, m2, c1, c2, c3) = (0.1593017578125, 78.84375, 0.8359375, 18.8515625, 18.6875);
    let p = e.clamp(0.0, 1.0).powf(1.0 / m2);
    ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1)
}
fn pq_oetf(y: f64) -> f64 {
    let (m1, m2, c1, c2, c3) = (0.1593017578125, 78.84375, 0.8359375, 18.8515625, 18.6875);
    let p = y.clamp(0.0, 1.0).powf(m1);
    ((c1 + c2 * p) / (1.0 + c3 * p)).powf(m2)
}
/// BT.2020 non-constant-luminance Y'CbCr (normalised, chroma centred) in PQ to ICtCp.
fn itp(y: f64, cb: f64, cr: f64) -> [f64; 3] {
    let rgb = [y + 1.4746 * cr, y - 0.16455 * cb - 0.57135 * cr, y + 1.8814 * cb].map(pq_eotf);
    let lms = [
        (1688.0 * rgb[0] + 2146.0 * rgb[1] + 262.0 * rgb[2]) / 4096.0,
        (683.0 * rgb[0] + 2951.0 * rgb[1] + 462.0 * rgb[2]) / 4096.0,
        (99.0 * rgb[0] + 309.0 * rgb[1] + 3688.0 * rgb[2]) / 4096.0,
    ]
    .map(pq_oetf);
    [
        0.5 * lms[0] + 0.5 * lms[1],
        (6610.0 * lms[0] - 13613.0 * lms[1] + 7003.0 * lms[2]) / 4096.0,
        (17933.0 * lms[0] - 17390.0 * lms[1] - 543.0 * lms[2]) / 4096.0,
    ]
}
fn delta_e(a: [f64; 3], b: [f64; 3]) -> f64 {
    720.0 * ((a[0] - b[0]).powi(2) + (0.5 * (a[1] - b[1])).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}
/// Normalised Y'CbCr of a code triple at `bits`, full or limited range.
fn norm(y: u16, cb: u16, cr: u16, bits: u32, full: bool) -> (f64, f64, f64) {
    let s = f64::from(1u32 << (bits - 8));
    let half = f64::from(1u32 << (bits - 1));
    if full {
        let m = f64::from((1u32 << bits) - 1);
        (f64::from(y) / m, (f64::from(cb) - half) / m, (f64::from(cr) - half) / m)
    } else {
        ((f64::from(y) - 16.0 * s) / (219.0 * s), (f64::from(cb) - half) / (224.0 * s), (f64::from(cr) - half) / (224.0 * s))
    }
}

struct Decoder {
    child: std::process::Child,
    w: usize,
    h: usize,
}
impl Decoder {
    fn open(path: &str, w: usize, h: usize) -> Self {
        let child = Command::new("ffmpeg")
            .args(["-v", "error", "-threads", "0", "-i", path, "-f", "rawvideo", "-pix_fmt", "yuv420p10le", "-"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("ffmpeg");
        Self { child, w, h }
    }
    fn next(&mut self, buf: &mut Vec<u16>) -> bool {
        let n = self.w * self.h * 3 / 2;
        let mut bytes = vec![0u8; n * 2];
        if self.child.stdout.as_mut().unwrap().read_exact(&mut bytes).is_err() {
            return false;
        }
        buf.clear();
        buf.extend(bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])));
        true
    }
}
fn frame(buf: &[u16], w: usize, h: usize) -> Frame420<'_> {
    let (cw, ch) = (w / 2, h / 2);
    let y = Plane::new(&buf[..w * h], w, h, w).unwrap();
    let cb = Plane::new(&buf[w * h..w * h + cw * ch], cw, ch, cw).unwrap();
    let cr = Plane::new(&buf[w * h + cw * ch..], cw, ch, cw).unwrap();
    Frame420::new(y, cb, cr).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let prefix = &args[1];
    let every: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(12);
    let index = std::fs::read_to_string(format!("{prefix}-index.txt")).expect("index.txt (see web/fel/tools/fold-index.mjs)");
    let mut lines = index.lines();
    let rpus = std::fs::read(format!("{prefix}-rpu.bin")).unwrap();
    let mut decode: Vec<Option<(usize, usize)>> = Vec::new();
    let mut display: Vec<usize> = Vec::new();
    for l in lines.by_ref() {
        if let Some(rest) = l.strip_prefix("display ") {
            display = rest.split(' ').map(|v| v.parse().unwrap()).collect();
            break;
        }
        let v: Vec<i64> = l.split(' ').map(|v| v.parse().unwrap()).collect();
        decode.push((v[0] >= 0).then(|| (v[0] as usize, v[1] as usize)));
    }
    // Parameters and scene flags in decode order: mapping reuse needs it.
    let mut history = MappingHistory::default();
    history.reset(0);
    let mut params = Vec::with_capacity(decode.len());
    let mut scene = Vec::with_capacity(decode.len());
    let mut full = Vec::with_capacity(decode.len());
    let (mut last, mut reused, mut polynomial) = (None, 0, 0);
    for d in &decode {
        let p = d.and_then(|(o, n)| {
            let nal = &rpus[o..o + n];
            let rpu = aether_dovi::semantic::parse_rpu_checked(nal).ok();
            scene.push(rpu.as_ref().and_then(|r| r.vdr_dm_data.as_ref()).is_some_and(|dm| dm.scene_refresh_flag != 0));
            full.push(rpu.as_ref().and_then(|r| r.vdr_dm_data.as_ref()).is_none_or(|dm| dm.signal_full_range_flag != 0));
            if rpu.as_ref().is_some_and(|r| r.header.use_prev_vdr_rpu_flag) {
                reused += 1;
            }
            history.resolve(0, nal).ok()
        });
        if d.is_none() {
            scene.push(false);
            full.push(true);
        }
        let p = p.or_else(|| last.clone());
        if let Some(p) = &p {
            if matches!(p.curves()[0].pieces()[0], aether_dovi::fel::Piece::Polynomial { .. }) {
                polynomial += 1;
            }
        }
        last = p.clone();
        params.push(p);
    }
    let scenes = display.iter().filter(|&&i| scene[i]).count();
    eprintln!("{} frames, {} scene starts, {} reuse the previous mapping, {} with a polynomial luma curve", display.len(), scenes, reused, polynomial);

    let (w, h) = (3840, 2160);
    let mut bl = Decoder::open(&format!("{prefix}-bl.hevc"), w, h);
    let mut el = Decoder::open(&format!("{prefix}-el.hevc"), w / 2, h / 2);
    let (mut b, mut e) = (Vec::new(), Vec::new());
    let cancel = AtomicBool::new(false);
    let mut out = [vec![0u16; w * h], vec![0u16; w * h / 4], vec![0u16; w * h / 4]];
    let mut exact = [vec![0u16; w * h], vec![0u16; w * h / 4], vec![0u16; w * h / 4]];
    let mut fold: Option<(Vec<u16>, Vec<[f64; 3]>, aether_dovi::fel::Curve)> = None;
    let names = ["base", "map81", "folded"];
    let mut all: [Vec<f32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut per_frame = Vec::new();
    let mut fitted = 0;
    for (k, &di) in display.iter().enumerate() {
        if !bl.next(&mut b) || !el.next(&mut e) {
            eprintln!("decode ended at frame {k}");
            break;
        }
        let Some(p) = params[di].clone() else { continue };
        let blf = frame(&b, w, h);
        let elf = frame(&e, w / 2, h / 2);
        if (scene[di] || k == 0) && !p.disable_residual() {
            let table = p.nlq_tables(ReconstructionMode::UpstreamVdrF64).unwrap();
            if let Some(s) = draw_samples(Plane::new(&b[..w * h], w, h, w).unwrap(), Plane::new(&e[..w * h / 4], w / 2, h / 2, w / 2).unwrap(), &table[0], DEFAULT_SAMPLES, 0x5EED) {
                let luma = &p.curves()[0];
                let r = residual_curve(&s, luma.pivots(), 1024.0, f64::from(1u32 << p.vdr_depth()));
                let mean: f64 = s.residual.iter().map(|&v| f64::from(v)).sum::<f64>() / s.residual.len() as f64;
                eprintln!("scene at frame {k}: mean luma residual {mean:.1} VDR codes");
                let folded = fold_curve(luma, &r, p.coefficient_denominator());
                if folded.is_err() { eprintln!("fold refused at {k}: {folded:?}"); }
                if let Ok(c) = folded {
                    fold = Some((luma.pivots().to_vec(), r, c));
                    fitted += 1;
                }
            }
        }
        if k % every != 0 {
            continue;
        }
        let depth = u32::from(p.vdr_depth());
        let vfull = full[di];
        let run = |pp: &aether_dovi::fel::FelFrameParams, o: &mut [Vec<u16>; 3]| {
            let [y, cb, cr] = o;
            compose(pp, blf, elf, Output420 { y, cb, cr }, ReconstructionMode::UpstreamVdrF64, SpatialPolicy::EngineBilinearLumaAnnexBChromaClip10, &cancel).unwrap();
        };
        run(&p, &mut exact);
        let folded_params = fold.as_ref().map(|(pivots, r, fallback)| {
            let own = &p.curves()[0];
            let luma = if own.pivots() == pivots.as_slice() { fold_curve(own, r, p.coefficient_denominator()).unwrap_or_else(|_| fallback.clone()) } else { fallback.clone() };
            p.with_luma(luma).mapping_only()
        });
        let mut medians = [0f32; 3];
        for (vi, name) in names.iter().enumerate() {
            let src: Option<&[Vec<u16>; 3]> = match *name {
                "base" => None,
                "map81" => {
                    run(&p.mapping_only(), &mut out);
                    Some(&out)
                }
                _ => match &folded_params {
                    Some(fp) => {
                        run(fp, &mut out);
                        Some(&out)
                    }
                    None => {
                        run(&p.mapping_only(), &mut out);
                        Some(&out)
                    }
                },
            };
            let mut frame_d = Vec::with_capacity(w * h / 16);
            for y in (0..h).step_by(4) {
                for x in (0..w).step_by(4) {
                    let ci = (y / 2) * (w / 2) + x / 2;
                    let (ey, ecb, ecr) = norm(exact[0][y * w + x], exact[1][ci], exact[2][ci], depth, vfull);
                    let ref_itp = itp(ey, ecb, ecr);
                    let (ty, tcb, tcr) = match src {
                        None => norm(b[y * w + x], b[w * h + ci], b[w * h + w * h / 4 + ci], 10, false),
                        Some(o) => norm(o[0][y * w + x], o[1][ci], o[2][ci], depth, vfull),
                    };
                    frame_d.push(delta_e(itp(ty, tcb, tcr), ref_itp) as f32);
                }
            }
            let mut sorted = frame_d.clone();
            sorted.sort_by(f32::total_cmp);
            medians[vi] = sorted[sorted.len() / 2];
            all[vi].extend(frame_d);
        }
        per_frame.push((k, medians));
        if per_frame.len() % 20 == 0 {
            eprintln!("frame {k}: median dE ITP base {:.2} map81 {:.2} folded {:.2}", medians[0], medians[1], medians[2]);
        }
    }
    let _ = (bl.child.kill(), el.child.kill());
    println!("frames compared: {} (every {every}th of {}), scenes fitted: {fitted}", per_frame.len(), display.len());
    // Per frame (frame shown, median Delta E ITP of base, map81, folded), for splits by scene.
    for (k, m) in &per_frame {
        println!("frame,{k},{:.3},{:.3},{:.3}", m[0], m[1], m[2]);
    }
    for (vi, name) in names.iter().enumerate() {
        let v = &mut all[vi];
        v.sort_by(f32::total_cmp);
        let q = |f: f64| v[((v.len() as f64 - 1.0) * f) as usize];
        let mut fm: Vec<f32> = per_frame.iter().map(|x| x.1[vi]).collect();
        fm.sort_by(f32::total_cmp);
        println!(
            "{name:>7}: Delta E ITP over all sampled pixels median {:.2} p90 {:.2} p99 {:.2}; per-frame median: median {:.2}, worst {:.2}",
            q(0.5),
            q(0.9),
            q(0.99),
            fm[fm.len() / 2],
            fm[fm.len() - 1]
        );
    }
}
