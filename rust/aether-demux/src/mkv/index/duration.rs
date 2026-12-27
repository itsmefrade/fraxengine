//! AE#1236. In a cut that kept the original timestamps, ffmpeg's Duration can
//! be the source end time. mkvmerge writes the span. Never shift packet or Cue
//! times here: the playback clock already takes care of the stream origin.

use super::{
    ByteSource, ID_CLUSTER, ID_CUES, LEVEL1, MAX_ELEMENT_HEADER_BYTES, MkvLazy, element, element_header, header_at,
    read_exact_at,
};
use crate::{TrackKind, mkv::visit_selected_cluster};

const SECOND: u64 = 1_000_000_000;
const MIN_OFFSET: u64 = 30 * SECOND;
const TAIL_LIMIT: usize = 8 << 20;
const FIRST_READ: usize = 64 << 10;

// A byte pattern in the middle of a block can look like an entire Cluster.
// A terminal Cluster must be followed only by complete segment metadata.
fn terminal_metadata(mut bytes: &[u8]) -> bool {
    for _ in 0..64 {
        if bytes.is_empty() {
            return true;
        }
        let Ok((id, _)) = element(&mut bytes) else { return false };
        if id == u64::from(ID_CLUSTER) || !(LEVEL1.contains(&(id as u32)) || matches!(id, 0xec | 0xbf)) {
            return false;
        }
    }
    bytes.is_empty()
}

impl MkvLazy {
    /// Run once after a contiguous head has been indexed. A failed optional
    /// read leaves the duration and the positions of the index and reader alone.
    pub(crate) fn settle_duration(
        &mut self,
        src: &dyn ByteSource,
        packets: impl DoubleEndedIterator<Item = (u64, i64, u64)> + Clone,
    ) {
        let Some(declared) = self.duration_ns else { return };
        if self.duration_checked || declared <= MIN_OFFSET {
            return;
        }
        let Some(head_end) = self.head_end() else { return };
        let media = |(track, _, _): &(u64, i64, u64)| {
            self.tracks.iter().any(|t| t.id == *track && matches!(t.kind, TrackKind::Audio | TrackKind::Video))
        };
        // Start from packet PTS on the muxer's clock, before CodecDelay or a
        // subtitle that was already visible at the cut shifts the player clock.
        let mut head = packets.clone().take(600).take_while(|p| p.2 < head_end).filter(media);
        let Some((_, mut first, _)) = head.next() else { return };
        self.duration_checked = true;
        if first <= MIN_OFFSET as i64 {
            return;
        }
        for (_, pts, _) in head {
            first = first.min(pts);
        }
        let Ok(start) = u64::try_from(first) else { return };
        if start <= MIN_OFFSET || start >= declared {
            return;
        }

        let near = |t: u64| {
            t >= start && t <= declared.saturating_add(SECOND / 2) && declared.saturating_sub(t) <= 10 * SECOND
        };
        let observed = packets.rev().take(600).filter(media).filter_map(|p| u64::try_from(p.1).ok()).max();
        let end_known = if self.complete {
            observed.is_some_and(near)
        } else {
            let Some(track) = self
                .tracks
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .or_else(|| self.tracks.iter().find(|t| t.kind == TrackKind::Audio))
            else {
                return;
            };
            let id = track.id;
            let mut tail_budget = TAIL_LIMIT;
            // Only pull a bounded, nearby index. Larger indexes can wait for
            // a real seek. A refused read must not stall the open with retries.
            let pending = self.cues_pending.filter(|&at| self.seg_end - at <= FIRST_READ as u64);
            if pending.is_some() {
                if self.ensure_cues(src).is_err() {
                    return;
                }
                tail_budget -= FIRST_READ + 2 * MAX_ELEMENT_HEADER_BYTES;
            }
            if let Some(duration) = self.index_duration(id, start, declared) {
                self.duration_ns = Some(duration);
                return;
            }
            (observed.is_some_and(near) && self.final_cluster_known(src, pending, start, declared))
                || self.tail_time(src, tail_budget).is_some_and(near)
        };
        if end_known {
            self.duration_ns = Some(declared - start);
        }
    }

    // Reject one-point, sparse or partial indexes. Two independent positions
    // past Duration identify a span even if a single Cue has a bad time.
    fn index_duration(&self, track: u64, start: u64, declared: u64) -> Option<u64> {
        if self.cues_cut {
            return None;
        }
        let mut times = self.cues.iter().filter(|c| c.track == track).map(|c| c.time_ns as u64);
        let first = times.next()?;
        let mut last = first;
        let mut gap = 0;
        for time in times {
            if last > declared && time > last {
                return Some(declared);
            }
            gap = gap.max(time - last);
            last = time;
        }
        let tolerance = MIN_OFFSET.max(gap.saturating_mul(2));
        (first >= start
            && last > first
            && last <= declared
            && start > tolerance
            && declared - last <= tolerance
            && last - first >= (declared - start).div_ceil(2))
        .then_some(declared - start)
    }

    // A single large GOP can already be proved to be the last cluster. Even
    // its largest signed block timestamp must be far short of start + span.
    fn final_cluster_known(&self, src: &dyn ByteSource, pending: Option<u64>, start: u64, declared: u64) -> bool {
        let Some((_, c)) = self.clusters.last_key_value() else { return false };
        let latest = (c.ts + i128::from(i16::MAX)).checked_mul(i128::from(self.layout.scale));
        if c.unknown || latest.is_none_or(|t| t >= i128::from(start) + i128::from(declared) - i128::from(MIN_OFFSET)) {
            return false;
        }
        if c.end == self.seg_end {
            return true;
        }
        pending == Some(c.end)
            && !self.cues_cut
            && !self.cues.is_empty()
            && header_at(src, c.end, self.seg_end).is_ok_and(|h| {
                h.id == ID_CUES && h.payload_range(c.end, self.seg_end).is_ok_and(|r| r.end == self.seg_end)
            })
    }

    /// One GOP or no Cues. Read a suffix, then extend backwards up to 8 MiB.
    /// Search only the new bytes and the three seam bytes. The existing EBML
    /// parser checks cluster and block sizes, signed times, lacing and scale.
    fn tail_time(&self, src: &dyn ByteSource, budget: usize) -> Option<u64> {
        let limit = (self.seg_end - self.origin).min(budget as u64) as usize;
        let mut bytes = Vec::new();
        let mut candidates = 0;
        while bytes.len() < limit {
            let old = bytes.len();
            let size = limit.min(if old == 0 { FIRST_READ } else { (old * 2).max(1 << 20) });
            let added = size - old;
            bytes.resize(size, 0);
            bytes.copy_within(..old, added);
            read_exact_at(src, self.seg_end - size as u64, &mut bytes[..added]).ok()?;
            let search = &bytes[..size.min(added + 3)];
            // If two whole terminal clusters overlap, only the enclosing one can
            // be a segment child. The inner header belongs to a packet.
            let mut found = None;
            for (at, window) in search.windows(4).enumerate().rev() {
                if window != ID_CLUSTER.to_be_bytes() {
                    continue;
                }
                candidates += 1;
                if candidates > 8 {
                    return found;
                }
                let candidate = &bytes[at..];
                let Ok(header) = element_header(candidate) else { continue };
                if found.is_some() && header.payload_bytes.is_none() {
                    continue;
                }
                let body = &candidate[header.header_bytes..];
                let length = header.payload_bytes.unwrap_or(body.len() as u64);
                let Some(cluster) = usize::try_from(length).ok().and_then(|n| body.get(..n)) else { continue };
                if !terminal_metadata(&body[cluster.len()..]) {
                    continue;
                }
                let mut last = None;
                let valid = visit_selected_cluster(
                    cluster,
                    self.layout.scale,
                    |id| self.layout.defaults.iter().find(|(t, _)| *t == id).and_then(|x| x.1),
                    |id| {
                        self.tracks.iter().any(|t| t.id == id && matches!(t.kind, TrackKind::Video | TrackKind::Audio))
                    },
                    |p| last = Some(last.map_or(p.timestamp_ns, |t: i64| t.max(p.timestamp_ns))),
                );
                if let (Ok(()), Some(t)) = (valid, last) {
                    found = u64::try_from(t).ok();
                }
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }
}
