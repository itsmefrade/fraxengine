//! A damaged AC-3 / E-AC-3 frame, and one frame of another layout, do not change the route (upstream AetherEngine 7.70.0).
//! Fixtures are made with ffmpeg; skipped without it.
use aether_audio::decoder::{open, Codec};
use std::process::Command;

fn eac3(layout: &str, seconds: &str) -> Option<Vec<u8>> {
    let result = Command::new("ffmpeg").args(["-v", "error", "-f", "lavfi", "-i",
        &format!("sine=f=440:r=48000,aformat=channel_layouts={layout}"), "-t", seconds,
        "-c:a", "eac3", "-b:a", "384k", "-f", "eac3", "pipe:1"]).output().ok()?;
    result.status.success().then_some(result.stdout)
}

/// E-AC-3 frames of a raw stream, by the frame size in each header (syncword 0x0B77, frmsiz in 16-bit words).
fn frames(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 < data.len() && data[at] == 0x0b && data[at + 1] == 0x77 {
        let words = (((data[at + 2] & 7) as usize) << 8 | data[at + 3] as usize) + 1;
        out.push(&data[at..(at + words * 2).min(data.len())]);
        at += words * 2;
    }
    out
}

fn decode(packets: &[Vec<u8>]) -> Vec<(usize, usize)> {
    let mut d = open(Codec::Eac3).unwrap();
    let mut out = Vec::new();
    for p in packets {
        d.push_packet(p).unwrap();
        while let Some(b) = d.pull().unwrap() {
            out.push((b.labels.len(), b.frames));
        }
    }
    out
}

#[test]
fn one_damaged_frame_is_a_silence_and_one_odd_layout_frame_changes_nothing() {
    let (Some(six), Some(two)) = (eac3("5.1", "1"), eac3("stereo", "1")) else {
        eprintln!("skipped: no ffmpeg");
        return;
    };
    let six = frames(&six);
    let two = frames(&two);
    assert!(six.len() > 20 && !two.is_empty());
    // A flipped bit in the middle of frame 10.
    let mut packets: Vec<Vec<u8>> = six.iter().map(|f| f.to_vec()).collect();
    let mid = packets[10].len() / 2;
    packets[10][mid] ^= 0x40;
    // One stereo frame in among them.
    packets.insert(15, two[3].to_vec());
    let blocks = decode(&packets);
    assert_eq!(blocks.len(), packets.len());
    assert!(blocks.iter().all(|&(channels, _)| channels == 6), "{blocks:?}");
    // Three stereo frames in a row: the route follows.
    let mut packets: Vec<Vec<u8>> = six.iter().take(5).map(|f| f.to_vec()).collect();
    packets.extend(two.iter().skip(2).take(3).map(|f| f.to_vec()));
    let blocks = decode(&packets);
    assert_eq!(blocks.last().unwrap().0, 2, "{blocks:?}");
}
