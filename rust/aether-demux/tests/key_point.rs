//! `Demuxer::key_point`: where a jump would start, using cues or indexed packets, and the same keyframe the seek
//! then chooses. Uses the clip `AETHER_KEYPOINT_CLIP` names; skipped without one.

use aether_demux::{Demuxer, FileSource, TrackKind};

fn clip() -> Option<String> {
    // Any Matroska film over a minute long, with Cues (a 1080p encode was used).
    let path = std::env::var("AETHER_KEYPOINT_CLIP").ok()?;
    std::path::Path::new(&path).exists().then_some(path)
}

#[test]
fn a_jump_starts_where_key_point_says() {
    let Some(path) = clip() else {
        eprintln!("skipped: no test clip");
        return;
    };
    let src = FileSource::open(&path).unwrap();
    let mut d = Demuxer::open_lazy(&src).unwrap();
    let video = d.tracks().iter().find(|t| t.kind == TrackKind::Video).unwrap().id;
    let target = 30_000_000_000i64; // Matroska ticks are nanoseconds
    let (pts, offset) = d.key_point(&src, video, target).expect("the Cues name a keyframe");
    assert!(pts <= target && target - pts < 10_000_000_000, "key point {pts} for {target}");
    assert!(offset > 0);
    let i = d.seek_to(&src, video, target).unwrap();
    let chosen = &d.packets()[i];
    assert!(chosen.pts >= pts && chosen.pts <= target, "seek chose {} after key point {pts}", chosen.pts);
    assert!(chosen.offset >= offset, "the keyframe lies in or after the cluster key_point names");
}
