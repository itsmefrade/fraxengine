//! TrueHD Atmos through `atmos::TrueHdAtmos` (bed regression) on a local raw .thd file; does not embed programme PCM.
//! `atmos-local <file.thd> [out.f32]`: frames, speed, per-output RMS, and the interleaved 7.1.4 when asked.
use aether_audio::atmos::{LABELS, TrueHdAtmos};
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let input = std::fs::read(&args[1]).unwrap();
    let mut d = TrueHdAtmos::new();
    let mut frames = 0usize;
    let mut energy = vec![0f64; LABELS.len()];
    let mut out = Vec::new();
    let mut rate = 0;
    let t0 = std::time::Instant::now();
    let mut take = |b: aether_audio::atmos::Block, frames: &mut usize, rate: &mut u32| {
        *rate = b.sample_rate;
        let n = b.planes[0].len();
        for i in 0..n {
            for (c, p) in b.planes.iter().enumerate() {
                assert!(p[i].is_finite());
                energy[c] += (p[i] as f64).powi(2);
                if args.len() > 2 {
                    out.extend_from_slice(&p[i].to_le_bytes());
                }
            }
        }
        *frames += n;
    };
    for chunk in input.chunks(32768) {
        d.push(chunk).unwrap();
        while let Some(b) = d.pull().unwrap() {
            take(b, &mut frames, &mut rate);
        }
    }
    d.finish();
    while let Some(b) = d.pull().unwrap() {
        take(b, &mut frames, &mut rate);
    }
    let secs = t0.elapsed().as_secs_f64();
    if let Some(p) = args.get(2) {
        std::fs::write(p, &out).unwrap();
    }
    println!(
        "frames={frames} rate={rate} realtime={:.1}x damaged={} updates={} labels={LABELS:?} rms={:?}",
        frames as f64 / rate.max(1) as f64 / secs,
        d.damaged,
        d.updates,
        energy.iter().map(|e| ((e / frames.max(1) as f64).sqrt() * 1e4).round() / 1e4).collect::<Vec<_>>()
    );
}
