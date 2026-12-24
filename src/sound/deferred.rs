//! Let the sound hardware lag behind the SH-4 on a worker thread. Within a
//! field the two meet only at bus accesses and the external interrupt line,
//! so the CPU thread waits for the backlog exactly when either is observed.
//! The guest sees the same order of events whatever the host timing.
use super::{SAMPLE_CLOCKS, Sound};
use crate::snapshot::Field;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

// Ticks per hand-off. A register read can wait for at most one batch.
const BATCH: usize = 4;
// Sleeping and waking cost more than a batch, so poll for a while first.
const SPINS: usize = 4000;

struct Job {
    sound: Box<Sound>,
    inputs: Vec<[i16; 2]>,
}

impl Job {
    fn run(&mut self) {
        for input in self.inputs.drain(..) {
            self.sound.tick::<true>(input);
        }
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
}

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
                    job.run();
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

    fn submit(&self, job: Job) {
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

pub(crate) struct Deferred {
    // Absent only while the worker owns it.
    sound: Option<Box<Sound>>,
    // The CPU thread's clock. `Sound::phase` catches up on settling.
    phase: u32,
    // CD audio for each tick not yet handed over. The drive stays here.
    pending: Vec<[i16; 2]>,
    spare: Vec<[i16; 2]>,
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
            spare: Vec::new(),
            enabled: false,
            worker: None,
        }
    }

    /// Snapshots and clones are taken only between public execution calls.
    fn home(&self) -> &Sound {
        assert!(self.pending.is_empty(), "sound backlog outside a field");
        self.sound.as_ref().expect("sound worker outside a field")
    }

    pub(crate) fn begin_field(&mut self) {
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

    #[inline(never)]
    fn catch_up(&mut self) -> Result<(), Failed> {
        if self.sound.is_none() {
            let worker = self.worker.as_ref().expect("sound worker");
            let mut polls = 0;
            let mut job = loop {
                if let Some(job) = worker.reclaim()? {
                    break job;
                }
                polls += 1;
                if polls < SPINS {
                    std::hint::spin_loop();
                } else {
                    thread::yield_now();
                }
            };
            job.run();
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
            self.pending.push(external());
        }
        if !self.enabled {
            self.settle();
        } else if self.pending.len() >= BATCH {
            self.hand_off();
        }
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
                worker.submit(job);
                return;
            }
            self.accept(job);
        }
        if self.worker.is_none() {
            self.worker = Worker::spawn().ok();
        }
        let Some(worker) = &self.worker else {
            self.enabled = false;
            self.settle();
            return;
        };
        worker.submit(Job {
            sound: self.sound.take().expect("sound at home"),
            inputs: std::mem::replace(&mut self.pending, std::mem::take(&mut self.spare)),
        });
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
            lagging.begin_field();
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
                field.0.begin_field();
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
            lagging.begin_field();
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
