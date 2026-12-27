//! TrueHD Atmos to 7.1.4, built from the stream's own lossless channel presentation and steered by its objects, as
//! AetherEngine does since 7.57 (AE#731, `TrueHDObjectAudioDecoder` + `SpatialAudioBridge`).
//!
//! Every access unit is decoded twice: the channel presentation (Dolby's lossless 7.1, or 5.1) and the object
//! presentation (bed elements and dynamic objects with their OAMD). The object signals never reach an output: every
//! output is a per-band linear combination of the channel presentation (`BedRegression`, `W = R · A`), with `A` the
//! regression of the elements on the bed and `R` the elements' layout gains from their positions (`placement`).
//! Elements are point sources: size, snap, zones, screen anchoring and the elevation switch are not read, a z below
//! ear level is ear level, and every update applies at the start of its block without its ramp, as upstream.
//!
//! After a reset the blocks are held until the first metadata (at most 4800 frames, upstream's `ObjectMetadataHold`),
//! so the objects are placed from the first frame. Until metadata arrives, or when an access unit cannot be decoded
//! as a pair, the bed plays on its own speakers. The latency is `BedRegression`'s 2048 frames; the output's first
//! sample is the input's first sample, it only comes out later.
use std::collections::VecDeque;

use truehd::process::decode::{DecodedAccessUnit, Decoder};
use truehd::process::extract::Extractor;
use truehd::process::parse::Parser;
use truehd::process::{MAX_PRESENTATIONS, PresentationMap, PresentationType};
use truehd::structs::channel::ChannelLabel;
use truehd::structs::oamd::{GAIN_MINUS_INFINITY, ObjectAudioMetadataPayload};

use crate::bed_regression::{self, BedRegression};
use crate::placement::{self, Layout, Placement, Role, Speaker, State, Update};

/// The output, in `placement::Layout::L714` order, by the engine's canonical names.
pub const LABELS: [&str; 12] = ["FL", "FR", "FC", "LFE", "SL", "SR", "BL", "BR", "TFL", "TFR", "TBL", "TBR"];
const LAYOUT: Layout = Layout::L714;
const OUTPUT_LFE: usize = 3;
const HOLD_FRAMES: usize = 4800;
const MAX_PENDING_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The stream has no object presentation, or no channel presentation below it: play it as plain TrueHD.
    NotAtmos,
    Framing,
    PendingLimit,
}

pub struct Block {
    pub sample_rate: u32,
    pub planes: Vec<Vec<f32>>,
}

struct Held {
    bed: Vec<Vec<f32>>,
    elements: Vec<Vec<f32>>,
}

pub struct TrueHdAtmos {
    extractor: Extractor,
    parser: Box<Parser>,
    decoder: Box<Decoder>,
    pushed: u64,
    rate: u32,
    bed_id: usize,
    elements_id: usize,
    required: [bool; MAX_PRESENTATIONS],
    eightch: Option<(u16, u16)>,
    sixch: Option<u8>,
    bed_roles: Vec<Role>,
    element_roles: Vec<Role>,
    placement: Option<Placement>,
    regression: Option<BedRegression>,
    held: Vec<Held>,
    held_frames: usize,
    holding: bool,
    out: VecDeque<Block>,
    /// Access units the pair could not be decoded for (the bed played alone, or silence).
    pub damaged: u64,
    /// Access units dropped (before the first major sync, or damaged) and not yet given back as silence: the player
    /// stamps the output from the first packet's time, so every access unit keeps its place.
    gap: usize,
    /// Access units in a row that gave nothing: about a second of them and the stream plays as plain TrueHD.
    failed_run: usize,
    /// The bytes before the first access unit the extractor gives (it skips to a major sync), to count what it skipped.
    head: Option<Vec<u8>>,
    /// Metadata payloads applied.
    pub updates: u64,
}

impl Default for TrueHdAtmos {
    fn default() -> Self {
        Self::new()
    }
}

impl TrueHdAtmos {
    pub fn new() -> Self {
        Self {
            extractor: Extractor::default(),
            parser: Box::new(Parser::default()),
            decoder: Box::new(Decoder::default()),
            pushed: 0,
            rate: 0,
            bed_id: 2,
            elements_id: 3,
            required: [false; MAX_PRESENTATIONS],
            eightch: None,
            sixch: None,
            bed_roles: vec![],
            element_roles: vec![],
            placement: None,
            regression: None,
            held: vec![],
            held_frames: 0,
            holding: true,
            out: VecDeque::new(),
            damaged: 0,
            gap: 0,
            failed_run: 0,
            head: Some(Vec::new()),
            updates: 0,
        }
    }

    /// Frames between a sample going in and coming out (`BedRegression`'s window).
    pub const LATENCY: usize = 2048;

    pub fn push(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let pending = self.pushed.saturating_sub(self.extractor.stream_position()) as usize;
        if pending + bytes.len() > MAX_PENDING_BYTES {
            return Err(Error::PendingLimit);
        }
        if let Some(h) = &mut self.head {
            if h.len() < MAX_PENDING_BYTES {
                h.extend_from_slice(&bytes[..bytes.len().min(MAX_PENDING_BYTES - h.len())]);
            }
        }
        self.extractor.push_bytes(bytes);
        self.pushed += bytes.len() as u64;
        Ok(())
    }

    /// The next 7.1.4 block, or `None` when more input is needed.
    pub fn pull(&mut self) -> Result<Option<Block>, Error> {
        loop {
            if let Some(b) = self.out.pop_front() {
                return Ok(Some(b));
            }
            if !self.step()? {
                return Ok(None);
            }
        }
    }

    /// Decodes one access unit into the regression. False when more input is needed.
    fn step(&mut self) -> Result<bool, Error> {
        let gap = self.gap;
        let more = self.step_inner()?;
        if self.gap > gap {
            self.failed_run += 1;
            if self.is_atmos() && self.failed_run > 1200 {
                return Err(Error::NotAtmos);
            }
        } else if more {
            self.failed_run = 0;
        }
        Ok(more)
    }

    fn step_inner(&mut self) -> Result<bool, Error> {
        let frame = match self.extractor.next() {
            Some(Ok(frame)) => frame,
            Some(Err(truehd::utils::errors::ExtractError::InsufficientData)) | None => return Ok(false),
            Some(Err(_)) => return Err(Error::Framing),
        };
        if let Some(head) = self.head.take() {
            self.gap += access_units_in(&head[..(frame.offset as usize).min(head.len())]);
        }
        let Ok(au) = self.parser.parse(&frame) else {
            self.damaged += 1;
            self.gap += 1;
            return Ok(true);
        };
        drop(self.parser.take_branches());
        if let Some(sync) = &au.major_sync_info {
            let map = PresentationMap::for_format_sync(sync.format_sync, sync.substream_info, sync.extended_substream_info);
            let types: [PresentationType; MAX_PRESENTATIONS] = std::array::from_fn(|i| map.presentation_type_by_index(i));
            let elements = (0..MAX_PRESENTATIONS).rev().find(|&i| types[i] == PresentationType::Independent && i >= 3);
            let Some(elements) = elements else { return Err(Error::NotAtmos) };
            // The channel presentation: 7.1 (index 2) or 5.1 (1); one that is a copy of another is that other, as lib.rs reads it.
            let resolve = |i: usize| match types[i] {
                PresentationType::Invalid => None,
                PresentationType::CopyOf(j) if j < MAX_PRESENTATIONS && j < elements => Some(j),
                PresentationType::CopyOf(_) => None,
                _ => Some(i),
            };
            let bed = [2usize, 1].into_iter().find_map(resolve).ok_or(Error::NotAtmos)?;
            if sync.format_sync != truehd::structs::sync::MAJOR_SYNC_FBB {
                self.eightch = Some((sync.format_info.eightch_decoder_channel_assignment, sync.flags));
                self.sixch = Some(sync.format_info.sixch_decoder_channel_assignment);
            }
            if (bed, elements) != (self.bed_id, self.elements_id) || !self.required[bed] {
                self.bed_id = bed;
                self.elements_id = elements;
                self.required = [false; MAX_PRESENTATIONS];
                self.required[bed] = true;
                self.required[elements] = true;
                self.parser.set_required_presentations(&self.required);
                self.parser.set_check_fifo(false);
            }
        }
        if !self.required[self.bed_id] {
            self.gap += 1; // before the first major sync: nothing to decode it with
            return Ok(true);
        }
        let Ok(mut decoded) = self.decoder.decode_presentations(&au, &self.required) else {
            self.damaged += 1;
            self.gap += 1;
            return Ok(true);
        };
        let (Some(bed), elements) = (decoded[self.bed_id].take(), decoded[self.elements_id].take()) else {
            self.damaged += 1;
            self.gap += 1;
            return Ok(true);
        };
        if bed.channel_count == 0 || bed.channel_count > 16 || bed.sample_length == 0 || bed.sampling_frequency == 0 {
            self.damaged += 1;
            self.gap += 1;
            return Ok(true);
        }
        self.rate = bed.sampling_frequency;
        let bed_roles = self.bed_roles_of(&bed);
        if bed_roles.is_empty() {
            self.damaged += 1;
            self.gap += 1;
            return Ok(true);
        }
        let frames = bed.sample_length;
        if self.gap > 0 {
            // Every access unit of a stream is the same length: the dropped ones come back as that much silence (up to 2 s).
            let n = self.gap.min(2 * self.rate as usize / frames.max(1)) * frames;
            self.gap = 0;
            self.admit(bed_roles.clone(), vec![vec![0.; n]; bed.channel_count], vec![], &[]);
        }
        let bed_planes = planes(&bed);
        let (element_planes, metadata) = match elements {
            Some(e) if e.sample_length == frames && e.channel_count > 0 && e.channel_count <= 16 => {
                (planes(&e), e.oamd.clone())
            }
            _ => {
                self.damaged += 1;
                (vec![], vec![])
            }
        };
        self.admit(bed_roles, bed_planes, element_planes, &metadata);
        Ok(true)
    }

    fn bed_roles_of(&self, bed: &DecodedAccessUnit) -> Vec<Role> {
        let mut labels: Vec<ChannelLabel> = bed.channel_labels.iter().copied().take(bed.channel_count).collect();
        if labels.len() != bed.channel_count {
            labels = match (self.bed_id, self.eightch, self.sixch) {
                (2, Some((a, f)), _) => ChannelLabel::from_eightch_channel(a, f).unwrap_or_default(),
                (1, _, Some(a)) => ChannelLabel::from_sixch_channel(a).unwrap_or_default(),
                _ => vec![],
            };
        }
        if labels.len() != bed.channel_count {
            return vec![];
        }
        let roles: Vec<Role> = labels.iter().map(|l| speaker_role(*l)).collect();
        if roles.iter().filter(|r| **r == Role::Lfe).count() > 1 { vec![] } else { roles }
    }

    fn admit(&mut self, bed_roles: Vec<Role>, bed: Vec<Vec<f32>>, elements: Vec<Vec<f32>>, metadata: &[ObjectAudioMetadataPayload]) {
        // A new configuration of either presentation: what the old regression holds comes out first.
        let roles = element_roles(metadata, elements.len());
        let element_count_changed = !self.element_roles.is_empty() && elements.len() != self.element_roles.len() && !elements.is_empty();
        if bed_roles != self.bed_roles || roles.as_ref().is_some_and(|r| *r != self.element_roles) || element_count_changed {
            self.release_held();
            self.drain();
            if bed_roles != self.bed_roles || element_count_changed {
                self.placement = None;
                self.element_roles = vec![];
                self.holding = true;
            }
            self.bed_roles = bed_roles;
            if let Some(r) = &roles {
                self.element_roles = r.clone();
                self.placement = Placement::new(LAYOUT, r.clone()).ok();
            }
            self.regression = None;
        }
        let updates = updates(metadata, &self.element_roles);
        if self.holding {
            self.held_frames += bed[0].len();
            self.held.push(Held { bed, elements });
            if !updates.is_empty() {
                // The first metadata places the elements from the first held frame (upstream prepends it at frame 0).
                self.holding = false;
                self.apply(&updates);
                self.release_held();
            } else if self.held_frames > HOLD_FRAMES {
                self.holding = false;
                self.release_held();
            }
            return;
        }
        self.apply(&updates);
        self.process(&bed, &elements);
    }

    fn apply(&mut self, updates: &[Update]) {
        if let Some(p) = &mut self.placement {
            if p.apply(updates).is_ok() {
                self.updates += updates.len() as u64;
            }
        }
    }

    fn release_held(&mut self) {
        let held = std::mem::take(&mut self.held);
        self.held_frames = 0;
        for h in held {
            self.process(&h.bed, &h.elements);
        }
    }

    fn regression(&mut self) -> Option<&mut BedRegression> {
        if self.regression.is_none() {
            let bed_lfe = self.bed_roles.iter().position(|r| *r == Role::Lfe);
            let fallback = placement::bed_fallback_matrix(LAYOUT, &self.bed_roles).ok()?;
            let cfg = bed_regression::Config {
                bed_channels: self.bed_roles.len(),
                bed_lfe,
                outputs: LABELS.len(),
                output_lfe: OUTPUT_LFE,
                fallback,
                elements: self.element_roles.len(),
                folds: vec![],
            };
            self.regression = BedRegression::new(cfg).ok();
        }
        self.regression.as_mut()
    }

    fn process(&mut self, bed: &[Vec<f32>], elements: &[Vec<f32>]) {
        let frames = bed[0].len();
        let snapshot = self.placement.as_ref().map(|p| p.snapshot());
        let roles = self.element_roles.clone();
        let rate = self.rate;
        let Some(reg) = self.regression() else {
            self.out.push_back(Block { sample_rate: rate, planes: vec![vec![0.; frames]; LABELS.len()] });
            return;
        };
        if let Some(s) = snapshot {
            let placed = s.positions.iter().zip(&roles).map(|(p, r)| p.is_some() && *r != Role::Lfe).collect();
            let _ = reg.set_gains(bed_regression::Snapshot { placed, gains: s.layout_gains });
        }
        let silent = vec![0f32; frames];
        let bed_refs: Vec<&[f32]> = bed.iter().map(|p| p.as_slice()).collect();
        // A block whose object presentation could not be decoded adds nothing to the statistics.
        let element_refs: Vec<&[f32]> = (0..roles.len())
            .map(|i| elements.get(i).filter(|p| p.len() == frames).map_or(silent.as_slice(), |p| p.as_slice()))
            .collect();
        match reg.process(&bed_refs, &element_refs) {
            Ok(planes) if !planes[0].is_empty() => self.out.push_back(Block { sample_rate: rate, planes }),
            Ok(_) => {}
            Err(_) => self.out.push_back(Block { sample_rate: rate, planes: vec![vec![0.; frames]; LABELS.len()] }),
        }
    }

    fn drain(&mut self) {
        let rate = self.rate;
        if let Some(reg) = &mut self.regression {
            if let Ok(planes) = reg.drain() {
                if !planes[0].is_empty() {
                    self.out.push_back(Block { sample_rate: rate, planes });
                }
            }
        }
    }

    /// True once a major sync has shown an object presentation and a channel presentation below it.
    pub fn is_atmos(&self) -> bool {
        self.required[self.bed_id]
    }

    /// End of stream: everything held comes out.
    pub fn finish(&mut self) {
        self.holding = false;
        self.release_held();
        self.drain();
        self.regression = None;
    }
}

/// Access units in a run of whole ones: each starts with a check nibble and its length in 16-bit words.
pub(crate) fn access_units_in(bytes: &[u8]) -> usize {
    let (mut at, mut n) = (0, 0);
    while at + 4 <= bytes.len() {
        let words = (usize::from(bytes[at] & 0x0f) << 8) | usize::from(bytes[at + 1]);
        if words < 2 {
            break;
        }
        at += words * 2;
        n += 1;
    }
    n
}

fn planes(d: &DecodedAccessUnit) -> Vec<Vec<f32>> {
    (0..d.channel_count)
        .map(|c| d.pcm_data.iter().take(d.sample_length).map(|row| row[c] as f32 / 8_388_608.0).collect())
        .collect()
}

/// Upstream's `role(forSpeaker:)`: the room model's speakers route discretely, the others sit at their nominal place.
fn speaker_role(l: ChannelLabel) -> Role {
    use ChannelLabel as C;
    use Speaker as S;
    match l {
        C::LFE | C::LFE2 => Role::Lfe,
        C::L => Role::Bed(S::Left),
        C::R => Role::Bed(S::Right),
        C::C => Role::Bed(S::Center),
        C::Ls => Role::Bed(S::SideLeft),
        C::Rs => Role::Bed(S::SideRight),
        C::Lb => Role::Bed(S::RearLeft),
        C::Rb => Role::Bed(S::RearRight),
        C::Lw => Role::Bed(S::WideLeft),
        C::Rw => Role::Bed(S::WideRight),
        C::Tfl => Role::Bed(S::TopFrontLeft),
        C::Tfr => Role::Bed(S::TopFrontRight),
        C::Tsl => Role::Bed(S::TopMiddleLeft),
        C::Tsr => Role::Bed(S::TopMiddleRight),
        C::Tbl => Role::Bed(S::TopRearLeft),
        C::Tbr => Role::Bed(S::TopRearRight),
        C::Lsc => Role::Fixed([0.25, 0., 0.]),
        C::Rsc => Role::Fixed([0.75, 0., 0.]),
        C::Cb => Role::Fixed([0.5, 1., 0.]),
        C::Lsd => Role::Fixed(S::SideLeft.position()),
        C::Rsd => Role::Fixed(S::SideRight.position()),
        C::Tc => Role::Fixed([0.5, 0.5, 1.]),
        C::Tfc => Role::Fixed([0.5, 0.25, 1.]),
    }
}

/// OAMD bed assignment index (L R C LFE Ls Rs Lb Rb Tfl Tfr Tml Tmr Tbl Tbr Lw Rw LFE2) as a role.
fn bed_index_role(i: usize) -> Option<Role> {
    use Speaker as S;
    Some(match i {
        0 => Role::Bed(S::Left),
        1 => Role::Bed(S::Right),
        2 => Role::Bed(S::Center),
        3 | 16 => Role::Lfe,
        4 => Role::Bed(S::SideLeft),
        5 => Role::Bed(S::SideRight),
        6 => Role::Bed(S::RearLeft),
        7 => Role::Bed(S::RearRight),
        8 => Role::Bed(S::TopFrontLeft),
        9 => Role::Bed(S::TopFrontRight),
        10 => Role::Bed(S::TopMiddleLeft),
        11 => Role::Bed(S::TopMiddleRight),
        12 => Role::Bed(S::TopRearLeft),
        13 => Role::Bed(S::TopRearRight),
        14 => Role::Bed(S::WideLeft),
        15 => Role::Bed(S::WideRight),
        _ => return None,
    })
}

/// The element roles a payload's program assignment states: its bed elements, then ISF elements (in the room's
/// centre, upstream), then the dynamic objects. None when no payload says, or what it says does not fit.
fn element_roles(metadata: &[ObjectAudioMetadataPayload], channels: usize) -> Option<Vec<Role>> {
    let p = metadata.iter().find(|p| p.object_element.is_some())?;
    let program = &p.program_assignment;
    let mut roles: Vec<Role> = program.bed_assignment.iter().flat_map(|b| b.to_index_vec()).map(bed_index_role).collect::<Option<_>>()?;
    let lfes = roles.iter().filter(|r| **r == Role::Lfe).count();
    if lfes > 1 {
        // A second LFE (LFE2) is placed as nothing: one LFE plane is all the layout has.
        let mut seen = false;
        for r in &mut roles {
            if *r == Role::Lfe {
                if seen {
                    *r = Role::Fixed([0.5, 0., 0.]);
                }
                seen = true;
            }
        }
    }
    roles.extend(std::iter::repeat_n(Role::Fixed([0.5, 0.5, 0.5]), program.num_isf_objects));
    roles.extend(std::iter::repeat_n(Role::Object, program.num_dynamic_objects));
    (roles.len() == channels && channels > 0).then_some(roles)
}

/// Each update a payload carries, as point-source states for every element; ramps and offsets are not read.
fn updates(metadata: &[ObjectAudioMetadataPayload], roles: &[Role]) -> Vec<Update> {
    let mut out = vec![];
    for p in metadata {
        let Some(element) = &p.object_element else { continue };
        if element.object_data.len() != roles.len() {
            continue;
        }
        let blocks = element.md_update_info.num_obj_info_blocks;
        for b in 0..blocks {
            let states = element
                .object_data
                .iter()
                .enumerate()
                .map(|(i, data)| {
                    let d = data.get(b)?;
                    let mut position = d.object_render_info.pos3d;
                    if let Some(ext) = p.extended_object_element.as_ref().and_then(|e| e.ext_prec_pos_block.get(i)).and_then(|e| e.get(b)) {
                        position[0] += ext.ext_prec_pos3d_x;
                        position[1] += ext.ext_prec_pos3d_y;
                        position[2] += ext.ext_prec_pos3d_z;
                    }
                    let gain = if d.b_object_not_active || d.object_basic_info.object_gain == GAIN_MINUS_INFINITY {
                        0.
                    } else {
                        10f32.powf(d.object_basic_info.object_gain as f32 / 20.)
                    };
                    Some(State { position: position.map(|v| v.clamp(0., 1.) as f32), gain })
                })
                .collect();
            out.push(Update { frame_offset: 0, states, ramp_frames: 0 });
        }
    }
    out
}
