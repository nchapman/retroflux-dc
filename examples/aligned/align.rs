//! Replay a recording on a machine whose timing is not that of the reference.
//!
//! A game that loads a frame later gets every later press a frame too early.
//! So find out which reference frame the picture belongs to, and give the
//! press that the reference got there. Nothing here depends on the console.
use std::ops::Range;

use retroflux_recording::Frame;
use retroflux_sdk::host::VideoFrame;
use serde::Serialize;

/// How far to look for the picture, in frames either way.
pub const BAND: usize = 600;
/// What a frame of slip costs, in mean color difference.
const PACE: f32 = 2.0;
/// The least that an unequal picture costs, so that equal ones win.
const FLOOR: f32 = 1.0;
/// The most that a picture costs. A wrong one is wrong, however bright.
const CAP: f32 = 20.0;
const FAR: f32 = 1e9;

/// Presses up to this long keep their length, as games time them.
const TAP: usize = 15;
/// Press again if the game has not moved on for this long, up to `TRIES` times.
const RETRY: usize = 30;
const TRIES: u32 = 3;
const LIFT: usize = 4;
/// Go on to the next press after this long at the latest.
const SLACK: usize = 90;

/// A picture is off if the mean or the worst area differs by more than this.
const MEAN_OFF: f32 = 12.0;
const WORST_OFF: f32 = 25.0;

const COLUMNS: usize = 64;
const ROWS: usize = 48;
const AREAS: usize = 8 * 6;
const FINE: usize = COLUMNS * ROWS * 3;
const COARSE: usize = FINE / 4;

/// Enough of a picture to tell how much it is like another.
#[derive(Clone, PartialEq)]
pub struct Picture {
    hash: u64,
    fine: [u8; FINE],
    coarse: [u8; COARSE],
}

impl Default for Picture {
    fn default() -> Self {
        Self {
            hash: 0,
            fine: [0; FINE],
            coarse: [0; COARSE],
        }
    }
}

impl Picture {
    /// Of XRGB8888 pixels.
    pub fn new(frame: &VideoFrame<'_>) -> Self {
        let (width, height) = (frame.width as usize, frame.height as usize);
        let columns: Vec<usize> = (0..width).map(|x| x * COLUMNS / width).collect();
        let mut hash = 0xcbf2_9ce4_8422_2325 ^ width as u64 ^ ((height as u64) << 32);
        let mut cells = vec![[0u32; 4]; COLUMNS * ROWS];
        for (y, line) in frame.data.chunks(frame.pitch).take(height).enumerate() {
            let row = &mut cells[y * ROWS / height * COLUMNS..][..COLUMNS];
            for (&[b, g, r, _], &column) in line.as_chunks().0.iter().zip(&columns) {
                hash = (hash ^ u64::from(u32::from_le_bytes([b, g, r, 0])))
                    .wrapping_mul(0x100_0000_01b3);
                for (sum, n) in row[column].iter_mut().zip([r, g, b, 1]) {
                    *sum += u32::from(n);
                }
            }
        }
        let mut picture = Self {
            hash,
            ..Self::default()
        };
        let mut quarters = vec![[0u32; 4]; COLUMNS * ROWS / 4];
        for (i, cell) in cells.iter().enumerate() {
            let quarter = &mut quarters[i / COLUMNS / 2 * (COLUMNS / 2) + i % COLUMNS / 2];
            for (sum, n) in quarter.iter_mut().zip(cell) {
                *sum += n;
            }
        }
        average(&cells, &mut picture.fine);
        average(&quarters, &mut picture.coarse);
        picture
    }

    /// Mean difference of the colors, 0 to 255.
    fn mean(&self, other: &Self) -> f32 {
        if self.hash == other.hash {
            return 0.0;
        }
        let pairs = self.coarse.iter().zip(&other.coarse);
        let sum: u32 = pairs.map(|(a, b)| u32::from(a.abs_diff(*b))).sum();
        sum as f32 / COARSE as f32
    }

    /// The same for the worst of 8 by 6 areas. A missing fighter hardly
    /// changes the mean.
    fn worst(&self, other: &Self) -> f32 {
        if self.hash == other.hash {
            return 0.0;
        }
        let mut areas = [0u32; AREAS];
        for (i, (a, b)) in self.fine.iter().zip(&other.fine).enumerate() {
            let (x, y) = (i / 3 % COLUMNS, i / 3 / COLUMNS);
            areas[y / 8 * 8 + x / 8] += u32::from(a.abs_diff(*b));
        }
        let most = areas.into_iter().max().unwrap_or(0);
        most as f32 / (FINE / AREAS) as f32
    }
}

fn average(cells: &[[u32; 4]], out: &mut [u8]) {
    for (&[r, g, b, count], out) in cells.iter().zip(out.as_chunks_mut::<3>().0) {
        *out = [r, g, b].map(|sum| (sum / count.max(1)) as u8);
    }
}

/// Finds the way through the reference with the least total difference, where
/// moving off the even pace costs too. One picture proves little: a loading
/// screen looks like itself for seconds.
#[derive(Default)]
struct Locator {
    /// Of ending at each reference frame from `first` on.
    costs: Vec<f32>,
    first: usize,
    at: Option<usize>,
}

impl Locator {
    /// The reference frame that is due.
    fn due(&self) -> usize {
        self.at.map_or(0, |at| at + 1)
    }

    fn locate(&mut self, now: &Picture, reference: &[Picture]) -> usize {
        let last = reference.len() - 1;
        let due = self.due().min(last);
        let first = due.saturating_sub(BAND);
        let range = first..(due + BAND).min(last) + 1;
        let mut costs: Vec<f32> = range
            .clone()
            .map(|frame| match self.at {
                None => PACE * frame as f32,
                Some(_) => frame
                    .checked_sub(self.first + 1)
                    .and_then(|i| self.costs.get(i).copied())
                    .unwrap_or(FAR),
            })
            .collect();
        for i in 1..costs.len() {
            costs[i] = costs[i].min(costs[i - 1] + PACE);
        }
        for i in (1..costs.len()).rev() {
            costs[i - 1] = costs[i - 1].min(costs[i] + PACE);
        }
        for (cost, picture) in costs.iter_mut().zip(&reference[range]) {
            if picture.hash != now.hash {
                *cost += now.mean(picture).clamp(FLOOR, CAP);
            }
        }
        let best = costs.iter().copied().fold(FAR, f32::min);
        for cost in &mut costs {
            *cost -= best;
        }
        let at = (0..costs.len())
            .filter(|&i| costs[i] <= 1e-4)
            .map(|i| first + i)
            .min_by_key(|at| at.abs_diff(due))
            .unwrap_or(due);
        self.costs = costs;
        self.first = first;
        self.at = Some(at);
        at
    }
}

/// Gives each press of the recording once and in order, when it is due.
pub struct Presses<'a> {
    script: &'a [Frame],
    /// The frames of the recording with what is held now.
    run: Range<usize>,
    since: usize,
    /// The furthest that the game got during this press, and since when.
    furthest: usize,
    still: usize,
    lifted: Option<usize>,
    tries: u32,
    pub retried: u32,
    pub forced: u32,
}

impl<'a> Presses<'a> {
    pub fn new(script: &'a [Frame]) -> Self {
        Self {
            script,
            run: 0..run_end(script, 0),
            since: 0,
            furthest: 0,
            still: 0,
            lifted: None,
            tries: 0,
            retried: 0,
            forced: 0,
        }
    }

    /// What to hold for frame `now` when frame `due` of the reference is next.
    pub fn hold(&mut self, now: usize, due: usize) -> Frame {
        if now > 0 && self.run.end < self.script.len() {
            self.advance(now, due);
        }
        if self.lifted.is_some_and(|at| now - at < LIFT) {
            return Frame::default();
        }
        self.script[self.run.start]
    }

    fn advance(&mut self, now: usize, due: usize) {
        let (length, held) = (self.run.len(), now - self.since);
        let down = pressed(&self.script[self.run.start]);
        let tap = down && length <= TAP;
        if held == 1 || due > self.furthest {
            self.furthest = due;
            self.still = now;
        }
        let early = due < self.run.end;
        if down && !tap && early && self.tries < TRIES && now - self.still >= RETRY {
            self.lifted = Some(now);
            self.since = now;
            self.still = now;
            self.tries += 1;
            self.retried += 1;
        }
        let held = now - self.since;
        let force = !tap && early && held >= length + SLACK;
        let done = if tap {
            held >= length
        } else {
            !early && held >= length.min(4)
        };
        self.forced += u32::from(force);
        if force || done {
            self.run = self.run.end..run_end(self.script, self.run.end);
            self.since = now;
            self.furthest = due;
            self.still = now;
            self.lifted = None;
            self.tries = 0;
        }
    }
}

/// Whether either of the first two pads has a button down.
fn pressed(frame: &Frame) -> bool {
    [0, 1, 10, 11].iter().any(|&i| frame.0[i] != 0)
}

fn run_end(script: &[Frame], start: usize) -> usize {
    let rest = &script[start..];
    start + rest.iter().take_while(|pad| **pad == rest[0]).count()
}

/// How a run compares. Frames count from one.
#[derive(Debug, Default, Serialize)]
pub struct Score {
    pub frames: usize,
    /// Frames whose picture is off, by the mean and by the worst area.
    pub mean_off: usize,
    pub worst_off: usize,
    /// Frames with exactly the picture of the reference frame they belong to.
    pub exact: usize,
    /// Frames unlike the same frame of the reference. None: the run is equal.
    pub unlike: usize,
    /// The most frames ahead or behind, and where the run ended up.
    pub slip: usize,
    pub end_slip: i64,
    pub first_unlike: Option<usize>,
    pub first_off: Option<usize>,
    /// Whether the game got to the end of the recording.
    pub reached: bool,
    /// Presses given up on, and pressed again. Both may hide an input bug.
    pub forced: u32,
    pub retried: u32,
}

/// Where one frame of a run belongs.
#[derive(Debug, Serialize)]
pub struct Row {
    pub frame: usize,
    pub reference: usize,
    pub mean: f32,
    pub worst: f32,
    pub buttons: u16,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Input {
    Follow,
    /// Press nothing. A route that passes like this proves nothing.
    Mute,
}

/// Run a machine from power-on until it gets to the end of the reference.
/// `step` runs a frame with the given pads and returns its picture.
pub fn replay<E>(
    script: &[Frame],
    reference: &[Picture],
    input: Input,
    mut step: impl FnMut(Frame) -> Result<Picture, E>,
    mut log: impl FnMut(Row) -> Result<(), E>,
) -> Result<Score, E> {
    assert!(!script.is_empty() && script.len() == reference.len());
    let (mut locator, mut presses) = (Locator::default(), Presses::new(script));
    let mut score = Score::default();
    for now in 0..reference.len() + BAND {
        let pad = match input {
            Input::Follow => presses.hold(now, locator.due()),
            Input::Mute => Frame::default(),
        };
        let picture = step(pad)?;
        let at = locator.locate(&picture, reference);
        let row = Row {
            frame: now + 1,
            reference: at + 1,
            mean: picture.mean(&reference[at]),
            worst: picture.worst(&reference[at]),
            buttons: u16::from_le_bytes([pad.0[0], pad.0[1]]),
        };
        score.add(&row, picture.hash == reference[at].hash);
        if reference.get(now).is_none_or(|r| r.hash != picture.hash) {
            score.unlike += 1;
            score.first_unlike.get_or_insert(now + 1);
        }
        log(row)?;
        if at + 1 == reference.len() {
            score.reached = true;
            break;
        }
    }
    score.forced = presses.forced;
    score.retried = presses.retried;
    Ok(score)
}

impl Score {
    fn add(&mut self, row: &Row, exact: bool) {
        self.frames = row.frame;
        self.exact += usize::from(exact);
        self.end_slip = row.reference as i64 - row.frame as i64;
        self.slip = self.slip.max(row.reference.abs_diff(row.frame));
        let off = [row.mean > MEAN_OFF, row.worst > WORST_OFF];
        self.mean_off += usize::from(off[0]);
        self.worst_off += usize::from(off[1]);
        if off.contains(&true) {
            self.first_off.get_or_insert(row.frame);
        }
    }

    /// Whether every frame equals the same frame of the reference.
    pub fn perfect(&self) -> bool {
        self.reached && self.unlike + self.slip == 0 && self.forced + self.retried == 0
    }
}
