//! Let the CPU run past slice deadlines at which no device does anything.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp, updates devices
//! and polls interrupts every 448 cycles. Most of those updates only count
//! down, so any number of them can be made at once, later, as long as the CPU
//! observes nothing in between. An access that could, or that could start or
//! finish something, stops with `Fault::Clock` before it has any effect.
use super::{Board, Bus, Fault};

/// Whether an access depends on the devices' clock, or can change when they
/// next act. `value` is what a write stores.
pub(super) fn needs_clock(phys: u32, value: Option<u32>) -> bool {
    match phys >> 24 {
        // RAM, both VRAM buses, on-chip RAM, store queues.
        0x04..=0x07 | 0x0c..=0x0f | 0x11 | 0x13 | 0x7c..=0x7f | 0xe0..=0xe3 => false,
        // The boot ROM.
        0x00 => phys >= 0x20_0000,
        // An operand tag write can make a line that writes to a device.
        0xf4 | 0xf5 => value.is_some_and(|v| v & 3 != 0 && v >> 26 & 7 != 3),
        0xf0..=0xf7 => false,
        // The MMU and cache registers. Leave MMUCR to the slice boundary:
        // running ahead relies on translation being off.
        0xff if phys < 0xff01_0000 => {
            value.is_some() && !matches!(phys & 0xffff, 0x1c | 0x38 | 0x3c)
        }
        _ => true,
    }
}

#[cfg(test)]
thread_local! {
    /// Update the devices at every slice instead, for comparison.
    pub(crate) static LOCKSTEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Slices whose updates were made together or late.
    pub(crate) static PASSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

impl Board {
    /// How many of the coming slices of `slice` cycles only count down.
    pub(crate) fn quiet_slices(&mut self, slice: u32) -> u32 {
        #[cfg(test)]
        if LOCKSTEP.get() {
            return 0;
        }
        // Profile builds step single instructions, which cannot stop early.
        if cfg!(feature = "profile")
            || self.interrupt().is_some()
            || self.drive.dma_active()
            || self.mmu.read(0x10) & 1 != 0
        {
            return 0;
        }
        // The first two dispatch in a slice that leaves none of their time,
        // the others in one that uses it up.
        let after = self
            .sound
            .cycles_to_sample()
            .min(self.pvr.cycles_to_callback());
        let maple = if self.holly.reg(0x6c18) == 0 {
            u32::MAX
        } else {
            self.maple_delay
        };
        let within = maple
            .min(self.chip.cycles_to_underflow())
            .min(self.holly.cycles_to_sound_end())
            .min(self.cycles_to_bios());
        let quiet = (after / slice).min(within.saturating_sub(1) / slice);
        if quiet == 0 || self.holds_device_lines() {
            return 0;
        }
        quiet
    }

    /// Make the updates of slices that `quiet_slices` counted.
    pub(crate) fn advance_quiet(&mut self, cycles: u32) -> Result<(), Fault> {
        #[cfg(test)]
        PASSED.set(PASSED.get() + cycles / 448);
        self.advance_devices(cycles, false);
        self.clock_bios(cycles)
    }

    /// Whether the CPU may now pass deadlines the devices have yet to reach.
    #[cfg(not(feature = "profile"))]
    pub(crate) fn set_ahead(&mut self, ahead: bool) {
        self.ahead = ahead;
    }

    #[inline(always)]
    pub(crate) fn is_ahead(&self) -> bool {
        self.ahead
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
