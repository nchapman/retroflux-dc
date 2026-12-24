//! Run the sound hardware on a worker thread. Within a field the CPU meets it
//! only at bus accesses, the external interrupt line and CD audio. All are
//! rare, so while the drive is silent the worker runs ahead of the CPU's clock
//! as if there were none, and is taken back to the exact tick of one. While CD
//! audio plays it follows the clock in batches instead. The guest sees the
//! same order of events whatever the host timing.
use super::{Mark, SAMPLE_CLOCKS, Sound};
use crate::snapshot::Field;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

// Ticks per hand-off when following. A register read can wait for one batch.
const BATCH: usize = 4;
// Sleeping and waking cost more than a batch, so poll for a while first.
const SPINS: usize = 4000;
// Ticks between marks. Going back repeats half as many on average.
const STRIDE: u32 = 32;
// Stores that a job may have to take back. Far more than real programs make.
const JOURNAL: usize = 1 << 16;
const SILENCE: [i16; 2] = [0; 2];

/// Run the `inputs`, then up to `Shared::limit` silent ticks ahead.
struct Job {
    sound: Box<Sound>,
    inputs: Vec<[i16; 2]>,
    /// Silent ticks run so far, and the state before every `STRIDE`th.
    ran: u32,
    marks: Vec<Mark>,
}

impl Job {
    fn follow(&mut self) {
        for input in self.inputs.drain(..) {
            self.sound.tick::<true>(input);
        }
    }

    fn run(&mut self, shared: &Shared) {
        self.follow();
        if shared.limit.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.sound.wave.journal(true);
        let line = self.sound.irq();
        shared.publish(0, line, false);
        while self.ran < shared.limit.load(Ordering::Relaxed) {
            if self.ran.is_multiple_of(STRIDE) {
                let index = (self.ran / STRIDE) as usize;
                if index == self.marks.len() {
                    self.marks.push(Mark::default());
                }
                self.sound.mark(&mut self.marks[index]);
            }
            self.sound.tick::<true>(SILENCE);
            self.ran += 1;
            let now = self.sound.irq();
            shared.publish(self.ran, now, now != line);
            // One change is all that `progress` can describe.
            if now != line || self.sound.wave.stores() > JOURNAL {
                break;
            }
        }
    }

    /// Bring the state to exactly `ticks` silent ticks after the inputs.
    fn settle(&mut self, ticks: u32) {
        self.follow();
        if self.ran > ticks {
            self.ran = ticks / STRIDE * STRIDE;
            self.sound.rewind(&self.marks[(ticks / STRIDE) as usize]);
        }
        self.sound.wave.journal(false);
        for _ in self.ran..ticks {
            self.sound.tick::<true>(SILENCE);
        }
        self.ran = 0;
    }
}

/// The one job in flight. The CPU thread takes back a job that has not
/// started, so it never depends on the host scheduling the worker promptly.
enum Slot {
    Idle,
    Ready(Job),
    Running,
    Done(Job),
    Closed,
}

/// The worker panicked and took the sound state with it.
#[derive(Debug)]
struct Failed;

/// Each side polls its flag, not the lock the other needs. Both flags change
/// only under the lock, which alone decides what happens.
struct Shared {
    slot: Mutex<Slot>,
    /// The slot may hold something for the worker.
    posted: AtomicBool,
    /// The worker has the job.
    running: AtomicBool,
    /// How many ticks ahead the job may run. The CPU thread lowers it to
    /// have the job back.
    limit: AtomicU32,
    /// Ticks run ahead and the interrupt line there, once the job has begun
    /// to. See `publish`.
    progress: AtomicU32,
}

const STARTED: u32 = 1 << 31;
const LINE: u32 = 1 << 30;
const CHANGED: u32 = 1 << 29;

struct Worker {
    shared: Arc<Shared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        // Jobs run outside the lock, so a panic cannot leave a slot half written.
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `line` holds after `ran` ticks. If `changed`, it did not before.
    fn publish(&self, ran: u32, line: bool, changed: bool) {
        let flag = |yes, bit| if yes { bit } else { 0 };
        let flags = STARTED | flag(line, LINE) | flag(changed, CHANGED);
        self.progress.store(flags | ran, Ordering::Release);
    }

    /// The interrupt line after `ticks` ticks, if the job got that far.
    fn line(&self, ticks: u32) -> Option<bool> {
        let progress = self.progress.load(Ordering::Acquire);
        let ran = progress & !(STARTED | LINE | CHANGED);
        (progress & STARTED != 0 && ran >= ticks)
            .then_some((progress & LINE != 0) != (progress & CHANGED != 0 && ran > ticks))
    }

    fn post(&self, slot: &mut Slot, message: Slot) {
        *slot = message;
        self.posted.store(true, Ordering::Release);
    }

    fn take(&self) -> Slot {
        let mut slot = self.lock();
        self.posted.store(false, Ordering::Relaxed);
        if matches!(*slot, Slot::Ready(_)) {
            self.running.store(true, Ordering::Relaxed);
            return std::mem::replace(&mut *slot, Slot::Running);
        }
        // Reclaimed before it started, or closed.
        if matches!(*slot, Slot::Closed) {
            Slot::Closed
        } else {
            Slot::Idle
        }
    }

    fn finish(&self, result: Slot) {
        let mut slot = self.lock();
        *slot = result;
        self.running.store(false, Ordering::Release);
    }
}

fn serve(shared: &Shared) {
    // Leave `Closed` behind on any exit, including a panic in the job.
    struct Close<'a>(&'a Shared);
    impl Drop for Close<'_> {
        fn drop(&mut self) {
            self.0.finish(Slot::Closed);
        }
    }
    let close = Close(shared);
    let mut idle = 0;
    loop {
        if close.0.posted.load(Ordering::Acquire) {
            match close.0.take() {
                Slot::Ready(mut job) => {
                    job.run(close.0);
                    close.0.finish(Slot::Done(job));
                }
                Slot::Closed => return,
                _ => (),
            }
            idle = 0;
        } else if idle < SPINS {
            idle += 1;
            std::hint::spin_loop();
        } else {
            // A token from `unpark` makes this return at once, so a job
            // published after the check above is not missed.
            thread::park();
            idle = 0;
        }
    }
}

impl Worker {
    fn spawn() -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::Idle),
            posted: AtomicBool::new(false),
            running: AtomicBool::new(false),
            limit: AtomicU32::new(0),
            progress: AtomicU32::new(0),
        });
        let theirs = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("dc-sound".into())
            .spawn(move || serve(&theirs))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    fn submit(&self, job: Job, limit: u32) {
        // Published by the lock that hands over the job.
        self.shared.limit.store(limit, Ordering::Relaxed);
        self.shared.progress.store(0, Ordering::Relaxed);
        self.shared.post(&mut self.shared.lock(), Slot::Ready(job));
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    /// Take the job back unless it is running right now.
    fn reclaim(&self) -> Result<Option<Job>, Failed> {
        if self.shared.running.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut slot = self.shared.lock();
        match std::mem::replace(&mut *slot, Slot::Idle) {
            Slot::Ready(job) | Slot::Done(job) => Ok(Some(job)),
            Slot::Running => {
                *slot = Slot::Running;
                Ok(None)
            }
            Slot::Idle | Slot::Closed => {
                *slot = Slot::Closed;
                Err(Failed)
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // An export may be unloaded as soon as the machine is destroyed.
        if let Some(thread) = self.thread.take() {
            self.shared.limit.store(0, Ordering::Relaxed);
            // A running job overwrites this with `Done`; close again then.
            while !thread.is_finished() {
                let mut slot = self.shared.lock();
                if !matches!(*slot, Slot::Running) {
                    self.shared.post(&mut slot, Slot::Closed);
                }
                drop(slot);
                thread.thread().unpark();
                thread::yield_now();
            }
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Ahead {
    /// Ticks by the CPU's clock since the job was handed over.
    elapsed: u32,
    /// How many ticks the job may run.
    limit: u32,
    /// The interrupt line at the start.
    line: bool,
}

pub(crate) struct Deferred {
    // Absent only while the worker owns it.
    sound: Option<Box<Sound>>,
    // The CPU thread's clock. `Sound::phase` catches up on settling.
    phase: u32,
    // CD audio for each tick not yet handed over. The drive stays here.
    pending: Vec<[i16; 2]>,
    /// Describes a job that may run ahead. None for one that follows.
    ahead: Option<Ahead>,
    /// Ticks until the field is expected to end.
    left: u32,
    /// Ticks to follow before running ahead again. Marking, going back and
    /// waking the worker cost more than they save when the CPU soon returns.
    wary: u32,
    // Allocations to use again.
    spare: Vec<[i16; 2]>,
    marks: Vec<Mark>,
    enabled: bool,
    worker: Option<Worker>,
}

impl Default for Deferred {
    fn default() -> Self {
        Self::new(Box::default())
    }
}

impl Clone for Deferred {
    fn clone(&self) -> Self {
        Self::new(Box::new(self.home().clone()))
    }
}

impl Field for Deferred {
    fn size(&self) -> usize {
        self.home().size()
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        self.home().save(w)
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.settle().load(r)?;
        self.phase = self.home().phase;
        Ok(())
    }
}

impl Deferred {
    fn new(sound: Box<Sound>) -> Self {
        Self {
            phase: sound.phase,
            sound: Some(sound),
            pending: Vec::new(),
            ahead: None,
            left: 0,
            wary: 0,
            spare: Vec::new(),
            marks: Vec::new(),
            enabled: false,
            worker: None,
        }
    }

    /// Snapshots and clones are taken only between public execution calls.
    fn home(&self) -> &Sound {
        assert!(self.pending.is_empty(), "sound backlog outside a field");
        self.sound.as_ref().expect("sound worker outside a field")
    }

    /// `cycles` is when the field should end. A wrong guess costs only time.
    pub(crate) fn begin_field(&mut self, cycles: u32) {
        self.left = (self.phase + cycles) / SAMPLE_CLOCKS;
        self.wary = 0;
        // Work counters belong to the stepping thread.
        self.enabled = !cfg!(feature = "profile");
    }

    /// Whether elapsed ticks may still be outstanding between slices.
    pub(crate) fn may_lag(&self) -> bool {
        self.enabled
    }

    /// Bring the state home, whatever ended the field. Returns false if it
    /// is lost, which is only possible while unwinding.
    pub(crate) fn end_field(&mut self) -> bool {
        self.enabled = false;
        if let Err(failure) = self.catch_up() {
            // A second panic would abort instead of reporting the first.
            assert!(thread::panicking(), "sound worker: {failure:?}");
            return false;
        }
        self.settle();
        true
    }

    /// Finish every elapsed tick before the caller observes sound state.
    #[inline]
    pub(crate) fn settle(&mut self) -> &mut Sound {
        if self.sound.is_none() || !self.pending.is_empty() {
            self.catch_up().expect("sound worker");
        }
        let sound = self.sound.as_mut().expect("settled sound");
        sound.phase = self.phase;
        sound
    }

    /// The external interrupt line now.
    pub(crate) fn irq(&mut self) -> bool {
        if let (Some(ahead), Some(worker)) = (self.ahead, &self.worker) {
            if ahead.elapsed == 0 {
                return ahead.line;
            }
            let mut polls = 0;
            loop {
                if let Some(line) = worker.shared.line(ahead.elapsed) {
                    return line;
                }
                if !worker.shared.running.load(Ordering::Acquire) {
                    // Not started, or stopped short.
                    break;
                }
                pause(&mut polls);
            }
        }
        self.settle().irq()
    }

    #[inline(never)]
    fn catch_up(&mut self) -> Result<(), Failed> {
        if self.sound.is_none() {
            let worker = self.worker.as_ref().expect("sound worker");
            let ahead = self.ahead.take();
            let elapsed = ahead.map_or(0, |ahead| ahead.elapsed);
            if ahead.is_some() && elapsed < STRIDE {
                self.wary = STRIDE;
            }
            worker.shared.limit.store(elapsed, Ordering::Relaxed);
            let mut polls = 0;
            let mut job = loop {
                if let Some(job) = worker.reclaim()? {
                    break job;
                }
                pause(&mut polls);
            };
            job.settle(elapsed);
            self.accept(job);
        }
        let sound = self.sound.as_mut().expect("returned sound");
        for input in self.pending.drain(..) {
            sound.tick::<true>(input);
        }
        Ok(())
    }

    fn accept(&mut self, job: Job) {
        self.sound = Some(job.sound);
        self.spare = job.inputs;
        self.marks = job.marks;
    }

    pub(crate) fn cycles_to_sample(&self) -> u32 {
        SAMPLE_CLOCKS - self.phase
    }

    pub(crate) fn advance_scheduled(
        &mut self,
        cycles: u32,
        dispatch: bool,
        mut external: impl FnMut() -> [i16; 2],
    ) {
        self.phase += cycles;
        if !dispatch {
            if !self.enabled {
                self.settle();
            }
            return;
        }
        while self.phase >= SAMPLE_CLOCKS {
            self.phase -= SAMPLE_CLOCKS;
            self.left = self.left.saturating_sub(1);
            self.wary = self.wary.saturating_sub(1);
            let input = external();
            match &mut self.ahead {
                Some(ahead) if input == SILENCE && ahead.elapsed < ahead.limit => {
                    ahead.elapsed += 1;
                }
                Some(_) => {
                    self.settle();
                    self.pending.push(input);
                }
                None => self.pending.push(input),
            }
        }
        if !self.enabled {
            self.settle();
        } else if self.pending.len() >= BATCH || self.can_lead() {
            self.hand_off();
        }
    }

    /// Whether the worker could run ahead if given the backlog now.
    fn can_lead(&self) -> bool {
        self.left > 0
            && self.wary == 0
            && !self.pending.is_empty()
            && self.pending.iter().all(|i| *i == SILENCE)
    }

    fn hand_off(&mut self) {
        if self.sound.is_none() {
            let worker = self.worker.as_ref().expect("sound worker");
            let Some(mut job) = worker.reclaim().expect("sound worker") else {
                return;
            };
            if !job.inputs.is_empty() {
                // Not started yet. Grow the job instead of waiting for it.
                job.inputs.append(&mut self.pending);
                worker.submit(job, 0);
                return;
            }
            self.accept(job);
        }
        let mut limit = 0;
        if self.can_lead() {
            // Marks cannot bring back audio that the queue had to drop.
            let room = self
                .sound
                .as_ref()
                .map_or(0, |sound| sound.aica.queue_room())
                .saturating_sub(self.pending.len());
            limit = self.left.min(room as u32);
            if limit == 0 {
                self.wary = STRIDE;
                if self.pending.len() < BATCH {
                    return;
                }
            }
        }
        if self.worker.is_none() {
            self.worker = Worker::spawn().ok();
        }
        let Some(worker) = &self.worker else {
            self.enabled = false;
            self.settle();
            return;
        };
        let mut sound = self.sound.take().expect("sound at home");
        if limit > 0 {
            // Finish the backlog here. Then the interrupt line is known, and
            // polling it does not take the job back before it has started.
            for input in self.pending.drain(..) {
                sound.tick::<true>(input);
            }
        }
        self.ahead = (limit > 0).then(|| Ahead {
            elapsed: 0,
            limit,
            line: sound.irq(),
        });
        let job = Job {
            sound,
            inputs: std::mem::replace(&mut self.pending, std::mem::take(&mut self.spare)),
            ran: 0,
            marks: std::mem::take(&mut self.marks),
        };
        worker.submit(job, limit);
    }
}

fn pause(polls: &mut usize) {
    *polls += 1;
    if *polls < SPINS {
        std::hint::spin_loop();
    } else {
        thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(sound: &impl Field) -> Vec<u8> {
        let mut bytes = vec![0; sound.size()];
        let mut writer = retroflux_state::Writer::new(&mut bytes[..]);
        sound.save(&mut writer).unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn lagging_sound_matches_immediate_execution_at_every_observation() {
        // LDR R1,[PC,#8]; loop: ADD R0,R0,#1; STR R0,[R1]; B loop
        let program = [
            0xe59f_1008_u32,
            0xe280_0001,
            0xe581_0000,
            0xeaff_fffc,
            0,
            0x100,
        ];
        let mut direct = Sound::default();
        for (dst, op) in direct.wave.as_chunks_mut::<4>().0.iter_mut().zip(program) {
            *dst = op.to_le_bytes();
        }
        let mut lagging = Deferred::new(Box::new(direct.clone()));
        direct.write(0x2c00, 4, 0);
        lagging.settle().write(0x2c00, 4, 0);
        for field in 0..6 {
            lagging.begin_field(4000 * 448);
            let mut cd = (0..).map(|i: i16| [i, -i]);
            let mut other = cd.clone();
            for slice in 0..4000 {
                let due = direct.cycles_to_sample() < 448;
                assert_eq!(lagging.cycles_to_sample() < 448, due);
                direct.advance_scheduled(448, due, || cd.next().unwrap());
                lagging.advance_scheduled(448, due, || other.next().unwrap());
                if slice % (311 * (field + 1)) == 0 {
                    assert_eq!(
                        lagging.settle().wave[0x100..0x104],
                        direct.wave[0x100..0x104]
                    );
                    direct.write(0x2800, 4, slice & 15);
                    lagging.settle().write(0x2800, 4, slice & 15);
                }
            }
            lagging.end_field();
            assert_eq!(bytes(&lagging), bytes(&direct));
        }
        assert!(lagging.worker.is_some() || cfg!(feature = "profile"));
    }

    /// Counts at 0x100, and now and then raises the main CPU's interrupt and
    /// copies sound registers to 0x3000 by DMA.
    fn signalling() -> Sound {
        // LDR R1,[PC,#32]; MOV R0,#0; MOV R2,#32; LDR R5,[PC,#24];
        // loop: ADD R0,R0,#1;
        // STR R0,[R2,#0xe0]; ANDS R3,R0,#0xff0; STREQ R2,[R1];
        // STREQ R5,[R1,#-0x2c]; B loop
        let program = [
            0xe59f_1020_u32,
            0xe3a0_0000,
            0xe3a0_2020,
            0xe59f_5018,
            0xe280_0001,
            0xe582_00e0,
            0xe210_3eff,
            0x0581_2000,
            0x0501_502c,
            0xeaff_fff9,
            0x0080_28b8,
            0x8041,
        ];
        let mut sound = Sound::default();
        for (dst, op) in sound.wave.as_chunks_mut::<4>().0.iter_mut().zip(program) {
            *dst = op.to_le_bytes();
        }
        // A looping voice through an effect that writes a delay line.
        sound.wave[0x1000..0x1100].fill(0x35);
        for (reg, value) in [
            (0x28b4, 32),
            (0x2890, 0x700),
            (0x2884, 0x3000),
            (0x2888, 0x2800),
            (0x2800, 15),
            (0x2804, 8),
            (4, 0x1000),
            (12, 0x70),
            (0x18, 0x123),
            (0x20, 0xf3),
            (0x24, 0xf0f),
            (0x28, 0x60),
            (0x3000, 0x4000),
            (0x3404, 0xa180),
            (0x3408, 2),
            (0x3418, 0x5500),
            (0x2014, 0xf0f),
            (0, 0xc200),
            (0x2c00, 0),
        ] {
            sound.write(reg, 4, value);
        }
        sound
    }

    /// Let a job that may run ahead go as far as it can.
    fn wait_for_worker(lagging: &Deferred) {
        if let (Some(_), Some(worker)) = (lagging.ahead, &lagging.worker) {
            while matches!(*worker.shared.lock(), Slot::Ready(_) | Slot::Running) {
                thread::yield_now();
            }
        }
    }

    #[test]
    fn running_ahead_is_never_seen_by_any_access() {
        let mut direct = signalling();
        let mut lagging = Deferred::new(Box::new(direct.clone()));
        let mut seed = 1_u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let (mut rises, mut rewinds, mut watch) = (0, 0, 0);
        for field in 0..80 {
            // Expect the end too early, too late or not at all.
            let slices = 7000 + random() % 1000;
            lagging.begin_field([slices * 448, 0, 20_000 * 448, 90 * 448][field % 4]);
            let mut line = direct.irq();
            for slice in 0..slices {
                let due = direct.cycles_to_sample() < 448;
                // A little CD audio in some fields.
                let loud = field % 5 == 4 && slice / 1500 % 2 == 1;
                let cd = if loud { [slice as i16, 7] } else { SILENCE };
                direct.advance_scheduled(448, due, || cd);
                lagging.advance_scheduled(448, due, || cd);
                if field % 2 == 0 || random() % 64 == 0 {
                    assert_eq!(lagging.irq(), direct.irq(), "field {field} slice {slice}");
                    rises += u32::from(direct.irq() && !line);
                    line = direct.irq();
                }
                if random() % 256 == 0 {
                    wait_for_worker(&lagging);
                }
                if watch > 0 {
                    watch -= 1;
                    assert_eq!(lagging.settle().read(0x2814, 4), direct.read(0x2814, 4));
                }
                let action = random() % 4000;
                if action < 7 && slice % 4 != 0 {
                    wait_for_worker(&lagging);
                    rewinds += u32::from(lagging.ahead.is_some_and(|ahead| {
                        let shared = &lagging.worker.as_ref().unwrap().shared;
                        shared.line(ahead.elapsed + 1).is_some()
                    }));
                }
                match action {
                    0..4 => {
                        direct.write(0x28bc, 4, 32);
                        lagging.settle().write(0x28bc, 4, 32);
                    }
                    4 => {
                        let at = 0x1000 + random() as usize % 0x100;
                        direct.wave[at] = slice as u8;
                        lagging.settle().wave[at] = slice as u8;
                    }
                    5 => assert_eq!(lagging.settle().wave[..], direct.wave[..]),
                    6 => {
                        for reg in (0..0x8000).step_by(4) {
                            assert_eq!(lagging.settle().read(reg, 4), direct.read(reg, 4));
                        }
                    }
                    7..10 => {
                        let (reg, value) = match random() % 6 {
                            0 => (0, 0x8200 | (random() & 0x4000)),
                            1 => (0x3000, random() & 0xffff),
                            2 => (0x3404, random() & 0xffff),
                            3 => (0x2c00, 1),
                            _ => (0x2c00, 0),
                        };
                        direct.write(reg, 4, value);
                        lagging.settle().write(reg, 4, value);
                    }
                    // Look at every tick for a while.
                    10 => watch = 300,
                    _ => (),
                }
            }
            lagging.end_field();
            assert!(bytes(&lagging) == bytes(&direct), "field {field}");
            // Now and then let the queue fill up.
            if field % 10 < 4 {
                let audio: Vec<_> = direct.drain_audio().collect();
                assert!(audio.iter().any(|frame| *frame != SILENCE));
                assert!(lagging.settle().drain_audio().eq(audio));
            }
        }
        assert!(direct.wave[0x3000..0x3040].iter().any(|&b| b != 0));
        assert!(rises > 50, "{rises}");
        assert!(rewinds > 50 || cfg!(feature = "profile"), "{rewinds}");
    }

    #[test]
    fn a_full_queue_or_a_busy_cpu_makes_the_worker_follow() {
        for full in [false, true] {
            let mut lagging = Deferred::default();
            for _ in 0..if full { 5000 } else { 0 } {
                lagging.advance_scheduled(SAMPLE_CLOCKS, true, || SILENCE);
            }
            lagging.begin_field(700 * SAMPLE_CLOCKS);
            let mut led = 0;
            for _ in 0..700 {
                lagging.advance_scheduled(SAMPLE_CLOCKS, true, || SILENCE);
                led += u32::from(lagging.ahead.is_some());
                if !full {
                    lagging.settle();
                }
            }
            lagging.end_field();
            assert!(led <= 700 / STRIDE + 1, "{led}");
        }
    }

    #[test]
    fn unwinding_from_another_panic_brings_the_sound_state_home() {
        struct Leave<'a>(&'a mut Deferred);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.0.end_field();
            }
        }
        for ticks in [16, 17, 200] {
            let mut direct = Sound::default();
            let mut lagging = Deferred::default();
            for _ in 0..ticks {
                direct.advance_scheduled(SAMPLE_CLOCKS, true, || [3; 2]);
            }
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let field = Leave(&mut lagging);
                field.0.begin_field(1000 * SAMPLE_CLOCKS);
                for _ in 0..ticks {
                    field.0.advance_scheduled(SAMPLE_CLOCKS, true, || [3; 2]);
                }
                panic!("renderer failed");
            }));
            assert!(unwound.is_err());
            assert_eq!(bytes(&lagging), bytes(&direct));
        }
    }

    #[test]
    fn dropping_a_busy_machine_joins_its_worker() {
        for ticks in [16, 17, 200] {
            let mut lagging = Deferred::default();
            lagging.begin_field(4000 * 448);
            for _ in 0..ticks {
                lagging.advance_scheduled(SAMPLE_CLOCKS, true, || [0; 2]);
            }
            let slot = lagging.worker.as_ref().map(|w| Arc::downgrade(&w.shared));
            drop(lagging);
            assert!(slot.is_none_or(|slot| slot.upgrade().is_none()));
        }
    }

    #[test]
    fn restore_discards_the_previous_clock_phase() {
        let mut sound = Sound::default();
        sound.advance_scheduled(1234, false, || [0; 2]);
        let mut restored = Deferred::default();
        restored.advance_scheduled(448, false, || [0; 2]);
        let saved = bytes(&sound);
        restored
            .load(&mut retroflux_state::Reader::new(&saved[..]))
            .unwrap();
        assert_eq!(restored.cycles_to_sample(), sound.cycles_to_sample());
        assert_eq!(bytes(&restored), saved);
    }
}
