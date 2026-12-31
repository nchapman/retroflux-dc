//! Let the CPU run past slice deadlines at which no device does anything.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp, updates devices
//! and polls interrupts every 448 cycles. Most of those updates only count
//! down, so any number of them can be made at once, later, as long as the CPU
//! observes nothing in between. An access that could, or that could start or
//! finish something, stops with `Fault::Clock` before it has any effect.
use super::ram::{AREA, RAM_AREA};
use super::{Access, Board, Bus, Fault};
use crate::sh4::{Cpu, Still, Timing, reios};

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

/// What the interpreter says about the time. As in Flycast, which charges for
/// a block before it runs it, code finds the timers as they are at its end.
#[derive(Clone, Default)]
pub(super) struct Timer {
    /// The cycles from the last update of the devices to `set_clock`.
    start: u32,
    /// Those from there to the end of the part now running.
    end: u32,
    block: Block,
    /// The CPU has stopped to find out which block it is in.
    asked: bool,
}

/// When the current block ends.
#[derive(Clone, Default)]
enum Block {
    /// Nobody keeps the time. Timers are as the last update left them.
    #[default]
    Untimed,
    Unknown,
    /// So many cycles after the last update.
    Ends(u32),
    /// To be worked out from an instruction, the state before it, and when it
    /// starts.
    Goes(u32, Timing, u32),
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
    /// How often the CPU has stopped at a timer read to ask for the time.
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
        self.clock_bios(cycles, false)
    }

    /// The interpreter is about to run, `start` cycles after the last update of
    /// the devices. Says whether it may pass deadlines they have yet to reach.
    pub(crate) fn set_clock(&mut self, ahead: bool, start: u32) {
        self.ahead = ahead;
        self.timer = Timer {
            start,
            block: Block::Unknown,
            ..Timer::default()
        };
    }

    /// Nobody keeps the time from here on.
    pub(crate) fn stop_clock(&mut self) {
        self.ahead = false;
        self.timer = Timer::default();
    }

    /// The CPU is about to run until `end` cycles after `set_clock`.
    pub(crate) fn set_end(&mut self, end: u32) {
        self.timer.end = end;
    }

    /// The cycles from the last update to `left` before that end.
    fn time(&self, left: i32) -> u32 {
        (self.timer.start + self.timer.end).saturating_add_signed(-left)
    }

    /// The CPU goes on with an instruction, `left` cycles before that end. That
    /// is enough to tell when its block ends, until `forget_block`.
    #[inline(always)]
    pub(crate) fn note_step(&mut self, cpu: &Cpu, left: i32) {
        if !matches!(self.timer.block, Block::Untimed) {
            let (pc, timing) = cpu.position();
            self.timer.block = Block::Goes(pc, timing.clone(), self.time(left));
        }
    }

    #[inline(always)]
    pub(crate) fn forget_block(&mut self) {
        if !matches!(self.timer.block, Block::Untimed) {
            self.timer.block = Block::Unknown;
        }
    }

    /// Read a longword in a block that ends `left` cycles before that end. If
    /// it is a timer, there is no need to stop and ask.
    pub(crate) fn read_in_block(&mut self, addr: u32, left: i32) -> Result<u32, Fault> {
        if matches!(self.timer.block, Block::Untimed) {
            return self.read32(addr);
        }
        let end = Block::Ends(self.time(left));
        let known = std::mem::replace(&mut self.timer.block, end);
        let value = self.read32(addr);
        self.timer.block = known;
        value
    }

    /// Whether the CPU has stopped only to ask which block it is in.
    #[inline(always)]
    pub(crate) fn has_asked(&self) -> bool {
        self.timer.asked
    }

    pub(crate) fn take_asked(&mut self) -> bool {
        std::mem::take(&mut self.timer.asked)
    }

    /// The cycles from the last update to the end of the current block, if
    /// anyone keeps the time. Stops the access if only the interpreter's loop
    /// can find out.
    fn block_end(&mut self) -> Result<Option<u32>, Fault> {
        let end = match &self.timer.block {
            Block::Untimed => return Ok(None),
            Block::Unknown => {
                self.timer.asked = true;
                return Err(Fault::Clock);
            }
            Block::Ends(end) => *end,
            Block::Goes(pc, timing, start) => {
                let rest = self.rest_of_block(*pc, timing);
                start + rest.map_or(0, |(cycles, _)| cycles)
            }
        };
        self.timer.block = Block::Ends(end);
        Ok(Some(end))
    }

    /// Read a timer counter as it is at the end of the block.
    pub(super) fn read_count(&mut self, addr: u32) -> Result<u32, Fault> {
        let end = self.block_end();
        #[cfg(test)]
        ASKED.set(ASKED.get() + u32::from(end.is_err()));
        let Some(end) = end? else {
            return Ok(self.chip.read(addr));
        };
        if let Some(count) = self.chip.count_after(addr, end) {
            return Ok(count);
        }
        if self.ahead {
            // The interrupt may be due at a deadline that this block passes.
            self.ahead = false;
            return Err(Fault::Clock);
        }
        self.chip.advance_to(end);
        Ok(self.chip.read(addr))
    }

    /// Bring the timers to the end of the block before a write that changes how
    /// they count.
    pub(super) fn sync_timers(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        if self.chip.sets_count(addr, value)
            && let Some(end) = self.block_end()?
        {
            self.chip.advance_to(end);
        }
        Ok(())
    }

    /// What the rest of a block costs from an instruction on, and which one
    /// ends it. `None` for code outside RAM and behind the MMU.
    fn rest_of_block(&self, pc: u32, timing: &Timing) -> Option<(u32, u16)> {
        Cpu::rest_of_block(self, pc, timing, |addr| {
            let plain = addr & AREA == RAM_AREA && self.direct_mapping(addr);
            plain.then(|| self.ram_opcode(addr))
        })
    }

    /// Whether Flycast drops the rest of a slice when a frame ends before the
    /// block at `pc`. It does if the CPU has to look for that block anew.
    pub(crate) fn drops_slice_at(&self, pc: u32) -> bool {
        self.mmu.translating()
            || self
                .rest_of_block(pc, &Timing::default())
                .is_some_and(|(_, last)| Cpu::loads_status(last))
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
