//! Upstream placement and panner (AetherEngine ObjectAudioPlacement, AllocentricPanner, SpatialSpeakerLayout), ported
//! from AetherEngine 74db82a2b02d3e282d8f04a415578e34e936c346 and compared with the compiled Swift (34 cases, within 1.2e-7).
use std::collections::VecDeque;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Speaker {
    Left,
    Right,
    Center,
    Lfe,
    SurroundLeft,
    SurroundRight,
    SideLeft,
    SideRight,
    RearLeft,
    RearRight,
    WideLeft,
    WideRight,
    TopFrontLeft,
    TopFrontRight,
    TopMiddleLeft,
    TopMiddleRight,
    TopRearLeft,
    TopRearRight,
}
impl Speaker {
    pub fn position(self) -> [f32; 3] {
        use Speaker::*;
        match self {
            Left => [0., 0., 0.],
            Right => [1., 0., 0.],
            Center | Lfe => [0.5, 0., 0.],
            SurroundLeft | SideLeft => [0., 0.5, 0.],
            SurroundRight | SideRight => [1., 0.5, 0.],
            RearLeft => [0., 1., 0.],
            RearRight => [1., 1., 0.],
            WideLeft => [0., 0.25, 0.],
            WideRight => [1., 0.25, 0.],
            TopFrontLeft => [0.25, 0.25, 1.],
            TopFrontRight => [0.75, 0.25, 1.],
            TopMiddleLeft => [0.25, 0.5, 1.],
            TopMiddleRight => [0.75, 0.5, 1.],
            TopRearLeft => [0.25, 0.75, 1.],
            TopRearRight => [0.75, 0.75, 1.],
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    L512,
    L514,
    L712,
    L714,
    L916,
}
impl Layout {
    pub fn speakers(self) -> Vec<Speaker> {
        use Speaker::*;
        match self {
            Self::L512 => vec![
                Left,
                Right,
                Center,
                Lfe,
                SurroundLeft,
                SurroundRight,
                TopMiddleLeft,
                TopMiddleRight,
            ],
            Self::L514 => vec![
                Left,
                Right,
                Center,
                Lfe,
                SurroundLeft,
                SurroundRight,
                TopFrontLeft,
                TopFrontRight,
                TopRearLeft,
                TopRearRight,
            ],
            Self::L712 => vec![
                Left,
                Right,
                Center,
                Lfe,
                SideLeft,
                SideRight,
                RearLeft,
                RearRight,
                TopMiddleLeft,
                TopMiddleRight,
            ],
            Self::L714 => vec![
                Left,
                Right,
                Center,
                Lfe,
                SideLeft,
                SideRight,
                RearLeft,
                RearRight,
                TopFrontLeft,
                TopFrontRight,
                TopRearLeft,
                TopRearRight,
            ],
            Self::L916 => vec![
                Left,
                Right,
                Center,
                Lfe,
                SideLeft,
                SideRight,
                RearLeft,
                RearRight,
                WideLeft,
                WideRight,
                TopFrontLeft,
                TopFrontRight,
                TopMiddleLeft,
                TopMiddleRight,
                TopRearLeft,
                TopRearRight,
            ],
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    Bed(Speaker),
    Fixed([f32; 3]),
    Lfe,
    Object,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct State {
    pub position: [f32; 3],
    pub gain: f32,
}
impl Default for State {
    fn default() -> Self {
        Self {
            position: [0.5, 0.5, 0.],
            gain: 1.,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub frame_offset: usize,
    pub states: Vec<Option<State>>,
    pub ramp_frames: usize,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidLayout,
    InvalidRole,
    InvalidState,
    UnsupportedRamp,
    InvalidUpdate,
    StaleGeneration,
    Limit,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub layout_gains: Vec<f32>,
    pub positions: Vec<Option<[f32; 3]>>,
    pub gains: Vec<f32>,
}
fn valid_position(p: [f32; 3]) -> bool {
    p.iter().all(|v| v.is_finite())
}
fn balance(values: &[f32], x: f32) -> Vec<(usize, f32)> {
    if values.len() == 1 || x <= values[0] {
        return vec![(0, 1.)];
    }
    let last = values.len() - 1;
    if x >= values[last] {
        return vec![(last, 1.)];
    }
    let mut u = 1;
    while values[u] < x {
        u += 1
    }
    let t = (x - values[u - 1]) / (values[u] - values[u - 1]);
    let a = t * std::f32::consts::PI / 2.;
    vec![(u - 1, a.cos()), (u, a.sin())]
}
/// Exact upstream allocentric dual-balance panner; excluded-all falls back to all speakers.
pub fn point_gains(layout: Layout, p: [f32; 3], excluded: &[Speaker]) -> Result<Vec<f32>, Error> {
    if !valid_position(p) {
        return Err(Error::InvalidState);
    }
    let speakers = layout.speakers();
    let mut usable: Vec<(usize, Speaker)> = speakers
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, s)| *s != Speaker::Lfe && !excluded.contains(s))
        .collect();
    if usable.is_empty() {
        usable = speakers
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, s)| *s != Speaker::Lfe)
            .collect()
    }
    let p = p.map(|v| v.clamp(0., 1.));
    let mut z: Vec<f32> = usable.iter().map(|(_, s)| s.position()[2]).collect();
    z.sort_by(|a, b| a.total_cmp(b));
    z.dedup();
    let mut out = vec![0.; speakers.len()];
    for (zi, zg) in balance(&z, p[2]) {
        let plane: Vec<_> = usable
            .iter()
            .filter(|(_, s)| s.position()[2] == z[zi])
            .collect();
        let mut y: Vec<f32> = plane.iter().map(|(_, s)| s.position()[1]).collect();
        y.sort_by(|a, b| a.total_cmp(b));
        y.dedup();
        for (yi, yg) in balance(&y, p[1]) {
            let mut row: Vec<_> = plane
                .iter()
                .filter(|(_, s)| s.position()[1] == y[yi])
                .collect();
            row.sort_by(|a, b| a.1.position()[0].total_cmp(&b.1.position()[0]));
            let x: Vec<f32> = row.iter().map(|(_, s)| s.position()[0]).collect();
            for (xi, xg) in balance(&x, p[0]) {
                out[row[xi].0] += zg * yg * xg
            }
        }
    }
    Ok(out)
}
fn role_valid(r: &Role) -> bool {
    match r {
        Role::Bed(Speaker::Lfe) => false,
        Role::Fixed(p) => valid_position(*p),
        _ => true,
    }
}
fn target(s: Speaker, ls: &[Speaker]) -> Option<usize> {
    use Speaker::*;
    let s = match s {
        SideLeft | RearLeft => SurroundLeft,
        SideRight | RearRight => SurroundRight,
        SurroundLeft => SideLeft,
        SurroundRight => SideRight,
        _ => return None,
    };
    ls.iter().position(|x| *x == s)
}
fn static_gains(layout: Layout, role: &Role, gain: f32) -> Vec<f32> {
    let ls = layout.speakers();
    let mut g = vec![0.; ls.len()];
    match role {
        Role::Lfe => g[3] = gain,
        Role::Bed(s) => {
            if let Some(i) = ls.iter().position(|x| x == s).or_else(|| target(*s, &ls)) {
                g[i] = gain
            } else {
                g = point_gains(layout, s.position(), &[]).unwrap();
                for x in &mut g {
                    *x *= gain
                }
            }
        }
        Role::Fixed(p) => {
            g = point_gains(layout, *p, &[]).unwrap();
            for x in &mut g {
                *x *= gain
            }
        }
        Role::Object => {}
    }
    g
}
/// BedRegression's D: direct if available, otherwise panned; unlike placement, no surround downmix shortcut.
pub fn bed_fallback_matrix(layout: Layout, roles: &[Role]) -> Result<Vec<f32>, Error> {
    if roles.is_empty()
        || roles.len() > 16
        || roles
            .iter()
            .any(|r| !role_valid(r) || matches!(r, Role::Object))
    {
        return Err(Error::InvalidRole);
    }
    let ls = layout.speakers();
    let non: Vec<_> = roles.iter().filter(|r| **r != Role::Lfe).collect();
    if non.is_empty() || roles.iter().filter(|r| **r == Role::Lfe).count() > 1 {
        return Err(Error::InvalidRole);
    }
    let mut d = vec![0.; ls.len() * non.len()];
    for (j, r) in non.iter().enumerate() {
        let g = match r {
            Role::Bed(s) => {
                if let Some(i) = ls.iter().position(|x| x == s) {
                    let mut g = vec![0.; ls.len()];
                    g[i] = 1.;
                    g
                } else {
                    point_gains(layout, s.position(), &[])?
                }
            }
            Role::Fixed(p) => point_gains(layout, *p, &[])?,
            _ => unreachable!(),
        };
        for c in 0..ls.len() {
            d[c * non.len() + j] = g[c]
        }
    }
    Ok(d)
}
pub struct Placement {
    layout: Layout,
    roles: Vec<Role>,
    current: Vec<Vec<f32>>,
    states: Vec<Option<State>>,
}
impl Placement {
    pub fn new(layout: Layout, roles: Vec<Role>) -> Result<Self, Error> {
        if roles.is_empty()
            || roles.len() > 64
            || roles.iter().any(|r| !role_valid(r))
            || roles.iter().filter(|r| **r == Role::Lfe).count() > 1
        {
            return Err(Error::InvalidRole);
        }
        let current = roles.iter().map(|r| static_gains(layout, r, 1.)).collect();
        let n = roles.len();
        Ok(Self {
            layout,
            roles,
            current,
            states: vec![None; n],
        })
    }
    pub fn reset(&mut self) {
        for i in 0..self.roles.len() {
            self.states[i] = None;
            self.current[i] = static_gains(self.layout, &self.roles[i], 1.)
        }
    }
    pub fn apply(&mut self, updates: &[Update]) -> Result<(), Error> {
        for u in updates {
            if u.ramp_frames != 0 {
                return Err(Error::UnsupportedRamp);
            }
            if u.states.len() > self.roles.len()
                || u.states.iter().flatten().any(|s| {
                    !valid_position(s.position) || !s.gain.is_finite() || s.gain.abs() > 16.
                })
            {
                return Err(Error::InvalidState);
            }
        }
        for u in updates {
            for (i, s) in u.states.iter().enumerate() {
                if let Some(s) = s {
                    match self.roles[i] {
                        Role::Object => {
                            self.states[i] = Some(*s);
                            let mut g = point_gains(self.layout, s.position, &[])?;
                            for x in &mut g {
                                *x *= s.gain
                            }
                            self.current[i] = g
                        }
                        _ => self.current[i] = static_gains(self.layout, &self.roles[i], s.gain),
                    }
                }
            }
        }
        Ok(())
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut p = Vec::new();
        let mut gains = Vec::new();
        for (i, r) in self.roles.iter().enumerate() {
            match r {
                Role::Object => {
                    p.push(self.states[i].map(|s| s.position));
                    gains.push(self.states[i].map_or(0., |s| s.gain))
                }
                Role::Bed(s) => {
                    p.push(Some(s.position()));
                    gains.push(1.)
                }
                Role::Fixed(x) => {
                    p.push(Some(*x));
                    gains.push(1.)
                }
                Role::Lfe => {
                    p.push(None);
                    gains.push(0.)
                }
            }
        }
        Snapshot {
            layout_gains: self.current.iter().flatten().copied().collect(),
            positions: p,
            gains,
        }
    }
}

/// Caller-owned data; hold bounds frames and count, while the caller bounds payload size.
#[derive(Debug)]
pub struct Block<T> {
    pub generation: u64,
    pub frames: usize,
    pub roles: Vec<Role>,
    pub updates: Vec<Update>,
    pub payload: T,
}
pub struct MetadataHold<T> {
    armed: bool,
    generation: Option<u64>,
    held: VecDeque<Block<T>>,
    released: VecDeque<Block<T>>,
    held_frames: usize,
    queued_frames: usize,
}
impl<T> Default for MetadataHold<T> {
    fn default() -> Self {
        Self {
            armed: true,
            generation: None,
            held: VecDeque::new(),
            released: VecDeque::new(),
            held_frames: 0,
            queued_frames: 0,
        }
    }
}
impl<T> MetadataHold<T> {
    pub const MAX_HELD_FRAMES: usize = 4800;
    pub const MAX_BLOCK_FRAMES: usize = 4096;
    pub const MAX_QUEUE_FRAMES: usize = 16384;
    pub const MAX_QUEUE_BLOCKS: usize = 256;
    pub fn arm(&mut self) {
        self.armed = true;
        self.held.clear();
        self.released.clear();
        self.held_frames = 0;
        self.queued_frames = 0
    }
    fn release_held(&mut self) {
        self.released.append(&mut self.held);
        self.held_frames = 0
    }
    pub fn release_all(&mut self) {
        if !self.held.is_empty() {
            self.armed = false;
            self.release_held()
        }
    }
    pub fn next_released(&mut self) -> Option<Block<T>> {
        let x = self.released.pop_front()?;
        self.queued_frames -= x.frames;
        Some(x)
    }
    pub fn admit(
        &mut self,
        block: Block<T>,
        first_states: Option<Vec<Option<State>>>,
    ) -> Result<Option<Block<T>>, Error> {
        if block.frames == 0
            || block.frames > Self::MAX_BLOCK_FRAMES
            || block.roles.is_empty()
            || block.roles.len() > 64
            || block.roles.iter().any(|r| !role_valid(r))
            || block.updates.len() > 256
        {
            return Err(Error::Limit);
        }
        for u in &block.updates {
            validate_update(u, block.frames, block.roles.len())?
        }
        if let Some(s) = &first_states {
            validate_update(
                &Update {
                    frame_offset: 0,
                    states: s.clone(),
                    ramp_frames: 0,
                },
                block.frames,
                block.roles.len(),
            )?
        }
        if self.generation.is_some_and(|g| block.generation < g) {
            return Err(Error::StaleGeneration);
        }
        let config_change = self.generation.is_some_and(|g| g != block.generation);
        let armed = self.armed || config_change;
        let direct = !armed && self.released.is_empty();
        if !direct
            && (self.held.len() + self.released.len() >= Self::MAX_QUEUE_BLOCKS
                || self
                    .queued_frames
                    .checked_add(block.frames)
                    .is_none_or(|n| n > Self::MAX_QUEUE_FRAMES))
        {
            return Err(Error::Limit);
        }
        if config_change {
            self.release_held();
            self.armed = true
        }
        self.generation = Some(block.generation);
        if !self.armed {
            if self.released.is_empty() {
                return Ok(Some(block));
            }
            self.queued_frames += block.frames;
            self.released.push_back(block);
            return Ok(None);
        }
        let has_objects = block.roles.iter().any(|r| matches!(r, Role::Object));
        self.held_frames += block.frames;
        self.queued_frames += block.frames;
        self.held.push_back(block);
        if has_objects && first_states.is_some() {
            self.held.front_mut().unwrap().updates.insert(
                0,
                Update {
                    frame_offset: 0,
                    states: first_states.unwrap(),
                    ramp_frames: 0,
                },
            );
            self.armed = false;
            self.release_held()
        } else if !has_objects || self.held_frames > Self::MAX_HELD_FRAMES {
            self.armed = false;
            self.release_held()
        }
        Ok(None)
    }
}
fn validate_update(u: &Update, frames: usize, roles: usize) -> Result<(), Error> {
    if u.ramp_frames != 0 {
        return Err(Error::UnsupportedRamp);
    }
    if u.frame_offset >= frames || u.states.len() > roles {
        return Err(Error::InvalidUpdate);
    }
    if u.states
        .iter()
        .flatten()
        .any(|s| !valid_position(s.position) || !s.gain.is_finite() || s.gain.abs() > 16.)
    {
        return Err(Error::InvalidState);
    }
    Ok(())
}
