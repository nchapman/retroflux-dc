//! Let the CPU run past slice deadlines at which no device does anything.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp, updates devices
//! and polls interrupts every 448 cycles. Most of those updates only count
//! down, so any number of them can be made at once, later, as long as the CPU
//! observes nothing in between. An access that could, or that could start or
//! finish something, stops with `Fault::Clock` before it has any effect.
use super::{Access, Board, Bus, Fault};
use crate::sh4::{Cpu, Still, reios};

/// Whether this is a register that suspends DMA of the sound hardware or of
/// another device on its bus. Games write them all before each access to sound
/// memory. As in Flycast, that keeps a bit and suspends nothing.
pub(super) fn suspends_dma(phys: u32) -> bool {
    matches!(phys, 0x5f_781c | 0x5f_783c | 0x5f_785c | 0x5f_787c)
}

/// Whether an access depends on the devices' clock, or can change when they
/// next act. `value` is what a write stores.
pub(super) fn needs_clock(phys: u32, value: Option<u32>) -> bool {
    match phys >> 24 {
        // RAM, both VRAM buses, on-chip RAM, store queues.
        0x04..=0x07 | 0x0c..=0x0f | 0x11 | 0x13 | 0x7c..=0x7f | 0xe0..=0xe3 => false,
        // The boot ROM, and what only keeps a bit.
        0x00 => phys >= 0x20_0000 && !(value.is_some() && suspends_dma(phys)),
        0xf0..=0xf7 => false,
        // The MMU and cache registers. Leave MMUCR to the slice boundary:
        // running ahead relies on translation being off.
        0xff if phys < 0xff01_0000 => {
            value.is_some() && !matches!(phys & 0xffff, 0x1c | 0x38 | 0x3c)
        }
        _ => true,
    }
}

/// Where the deadlines are that the CPU may pass.
#[derive(Clone, Default)]
pub(super) struct Timer {
    past: i64,
    slice: u32,
    /// The cycles from `set_ahead` to the end of the part now running.
    end: u32,
    /// Those to the start of the current instruction, while known.
    now: Option<i64>,
    /// The cycles of the slices that the CPU has passed, while known.
    passed: Option<u32>,
    /// The CPU has stopped to find that out.
    asked: bool,
}

impl Timer {
    /// The cycles of the slices that the CPU has passed some time after
    /// `set_ahead`.
    fn passed_at(&self, elapsed: i64) -> u32 {
        // An instruction that starts at a deadline comes after it.
        let passed = (self.past + elapsed).div_euclid(self.slice.into()) + 1;
        passed.max(0) as u32 * self.slice
    }
}

#[cfg(test)]
thread_local! {
    /// Update the devices at every slice instead, for comparison.
    pub(crate) static LOCKSTEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Slices whose updates were made together or late.
    pub(crate) static PASSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// How many deadlines passed while code only waited for time.
    pub(crate) static STOOD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Deadlines that an idle loop was carried over.
    pub(crate) static HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Cycles of loops that were passed over, unless in lockstep.
    pub(crate) static CARRIED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How often the CPU has stopped to ask for the time.
    pub(crate) static ASKED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// BIOS calls made while ahead of the devices.
    pub(crate) static ANSWERED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn note_carried(cycles: u64) {
    if !LOCKSTEP.get() {
        CARRIED.set(CARRIED.get() + cycles);
    }
}

impl Board {
    /// How many of the coming slices of `slice` cycles only count down. Sound
    /// goes on during them for less than `samples` samples.
    pub(crate) fn quiet_slices(&mut self, slice: u32, samples: u32) -> u32 {
        #[cfg(test)]
        if LOCKSTEP.get() {
            return 0;
        }
        // Profile builds step single instructions, which cannot stop early.
        if cfg!(feature = "profile")
            || self.interrupt().is_some()
            || self.drive.dma_active()
            || self.mmu.translating()
        {
            return 0;
        }
        // The first two dispatch in a slice that leaves none of their time,
        // the others in one that uses it up.
        let after = self
            .sound
            .cycles_to_samples(samples)
            .min(self.pvr.cycles_to_callback());
        let within = self
            .cycles_to_maple()
            .min(self.chip.cycles_to_underflow())
            .min(self.holly.cycles_to_sound_end())
            .min(self.cycles_to_bios());
        (after / slice).min(within.saturating_sub(1) / slice)
    }

    /// Make the updates of slices that `quiet_slices` counted.
    pub(crate) fn advance_quiet(&mut self, cycles: u32) -> Result<(), Fault> {
        #[cfg(test)]
        PASSED.set(PASSED.get() + cycles / 448);
        self.advance_devices(cycles, false);
        self.clock_bios(cycles)
    }

    /// Whether the CPU may now pass deadlines the devices have yet to reach,
    /// which are `slice` cycles apart. It is `past` the first of them, or
    /// that far short of it if negative.
    #[cfg(not(feature = "profile"))]
    pub(crate) fn set_ahead(&mut self, ahead: bool, past: i64, slice: u32) {
        self.ahead = ahead;
        self.timer = Timer {
            past,
            slice,
            end: 0,
            now: None,
            passed: None,
            asked: false,
        };
    }

    /// Whether the CPU has stopped only to ask how far it has got. If so, it
    /// has issued `elapsed` cycles since `set_ahead`. Timers read the same
    /// until the next deadline, so returns when that is.
    pub(crate) fn asks_time(&mut self, elapsed: u32) -> Option<u32> {
        if !std::mem::take(&mut self.timer.asked) {
            return None;
        }
        let passed = self.timer.passed_at(elapsed.into());
        self.timer.passed = Some(passed);
        let next = i64::from(passed) - self.timer.past;
        Some(u32::try_from(next).unwrap_or(u32::MAX))
    }

    /// The CPU is about to run until `end` cycles after `set_ahead`.
    pub(crate) fn set_end(&mut self, end: u32) {
        self.timer.end = end;
    }

    /// Read a longword in an instruction that starts `left` cycles before
    /// that end. If it is a timer, there is no need to stop and ask.
    pub(crate) fn read_at(&mut self, addr: u32, left: i32) -> Result<u32, Fault> {
        self.timer.now = Some(i64::from(self.timer.end) - i64::from(left));
        let value = self.read32(addr);
        self.timer.now = None;
        value
    }

    /// The CPU has got to the deadline `asks_time` told.
    pub(crate) fn forget_time(&mut self) {
        self.timer.passed = None;
    }

    /// Whether the CPU has stopped at a timer read.
    #[inline(always)]
    pub(crate) fn asked_time(&self) -> bool {
        self.timer.asked
    }

    /// Read a timer counter as it will be once the devices have caught up.
    /// Unless this comes from `read_at`, only the interpreter's loop knows how
    /// far the CPU has got. Then stop to ask, but stay ahead: no other device
    /// has to act.
    pub(super) fn count_ahead(&mut self, addr: u32) -> Result<u32, Fault> {
        let now = self.timer.now.map(|now| self.timer.passed_at(now));
        let Some(passed) = now.or(self.timer.passed) else {
            self.timer.asked = true;
            #[cfg(test)]
            ASKED.set(ASKED.get() + 1);
            return Err(Fault::Clock);
        };
        Ok(self.chip.count_after(addr, passed))
    }

    #[inline(always)]
    pub(crate) fn is_ahead(&self) -> bool {
        self.ahead
    }

    /// Whether the next instruction is a BIOS call that changes nothing, and
    /// stores its answer to RAM. What the answer depends on only changes when
    /// the devices act.
    pub(crate) fn answers_ahead(&self, cpu: &Cpu) -> bool {
        let next = self.look(cpu.pc, 2, Access::Fetch);
        if !next.is_ok_and(|(_, word)| word == u32::from(reios::OPCODE)) {
            return false;
        }
        let Some(answer) = self.next_bios_answer(cpu) else {
            return false;
        };
        let stores = answer.result.is_none_or(|(addr, words)| {
            (0..words.len() as u32).all(|i| {
                let addr = addr.wrapping_add(4 * i);
                self.look(addr, 4, Access::Write).is_ok()
            })
        });
        #[cfg(test)]
        ANSWERED.set(ANSWERED.get() + u32::from(stores));
        stores
    }

    /// Stop an access that has to wait for the devices to catch up.
    #[inline(always)]
    pub(super) fn sync(&mut self, phys: u32, value: Option<u32>) -> Result<(), Fault> {
        if self.ahead && needs_clock(phys, value) {
            self.ahead = false;
            return Err(Fault::Clock);
        }
        Ok(())
    }

    /// Like `sync`, for a store queue burst.
    #[inline(always)]
    pub(super) fn sync_burst(&mut self, dst: u32, queue: usize) -> Result<(), Fault> {
        let waits = self.ahead
            && if matches!(dst >> 24, 0x10 | 0x12) {
                let burst = &self.queues[queue..queue + 32];
                self.pvr.ta_may_raise(dst, burst)
            } else {
                needs_clock(dst, Some(0))
            };
        if waits {
            self.ahead = false;
            return Err(Fault::Clock);
        }
        Ok(())
    }
}
