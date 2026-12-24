//! Let the sound hardware lag behind the SH-4 on a worker thread. Within a
//! field the two meet only at bus accesses and the external interrupt line,
//! so the CPU thread waits for the backlog exactly when either is observed.
//! The guest sees the same order of events whatever the host timing.
use super::{SAMPLE_CLOCKS, Sound};
use crate::snapshot::Field;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread;

// Ticks per hand-off: long enough to pay for waking a sleeping thread,
// short enough that a register poll does not wait on much work.
const BATCH: usize = 16;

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

/// Spin briefly before sleeping: a wake-up costs more than a whole batch.
fn receive(channel: &Receiver<Job>) -> Option<Job> {
    for _ in 0..SPINS {
        match channel.try_recv() {
            Ok(job) => return Some(job),
            Err(TryRecvError::Disconnected) => return None,
            Err(TryRecvError::Empty) => std::hint::spin_loop(),
        }
    }
    channel.recv().ok()
}

struct Worker {
    jobs: Option<Sender<Job>>,
    done: Receiver<Job>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    fn spawn() -> std::io::Result<Self> {
        let (jobs, inbox) = channel::<Job>();
        let (outbox, done) = channel();
        let thread = thread::Builder::new()
            .name("dc-sound".into())
            .spawn(move || {
                while let Some(mut job) = receive(&inbox) {
                    job.run();
                    if outbox.send(job).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // An export may be unloaded as soon as the machine is destroyed.
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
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

    pub(crate) fn end_field(&mut self) {
        self.enabled = false;
        // A failed worker has already reported itself. Don't panic again
        // while unwinding from it.
        if self.sound.is_some() || !thread::panicking() {
            self.settle();
        }
    }

    /// Finish every elapsed tick before the caller observes sound state.
    #[inline]
    pub(crate) fn settle(&mut self) -> &mut Sound {
        if self.sound.is_none() || !self.pending.is_empty() {
            self.catch_up();
        }
        let sound = self.sound.as_mut().expect("settled sound");
        sound.phase = self.phase;
        sound
    }

    #[inline(never)]
    fn catch_up(&mut self) {
        if self.sound.is_none() {
            let done = self
                .worker
                .as_ref()
                .and_then(|worker| receive(&worker.done));
            self.accept(done.expect("sound worker failed"));
        }
        let sound = self.sound.as_mut().expect("returned sound");
        for input in self.pending.drain(..) {
            sound.tick::<true>(input);
        }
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
            let done = self.worker.as_ref().map(|worker| worker.done.try_recv());
            match done {
                Some(Ok(job)) => self.accept(job),
                Some(Err(TryRecvError::Empty)) => return,
                _ => panic!("sound worker failed"),
            }
        }
        if self.worker.is_none() {
            self.worker = Worker::spawn().ok();
        }
        let Some(jobs) = self.worker.as_ref().and_then(|w| w.jobs.as_ref()) else {
            self.enabled = false;
            self.settle();
            return;
        };
        let job = Job {
            sound: self.sound.take().expect("sound at home"),
            inputs: std::mem::replace(&mut self.pending, std::mem::take(&mut self.spare)),
        };
        if let Err(lost) = jobs.send(job) {
            self.accept(lost.0);
            panic!("sound worker failed");
        }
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
