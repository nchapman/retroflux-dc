//! What generated code needs of the board. It says when it accesses a device,
//! so that those can catch up first, instead of stopping at each deadline as
//! in Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp.
use super::onchip::is_count;
use super::{
    Board, Fault,
    ahead::needs_clock,
    ram::{AREA, RAM_AREA},
};
use retroflux_recompiler::{CodeMap, Receives};

const TA: u32 = 0x1000_0000;

/// How far the CPU can go before a device does more than count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Horizon {
    /// The first deadline that devices have not reached.
    pub next: u64,
    /// How many deadlines from there on are only for counting.
    pub quiet: u32,
    /// Cycles between them.
    pub slice: u32,
    /// How often generated code has read a timer.
    pub timed: u32,
}

impl Horizon {
    /// How many deadlines that are only for counting are due.
    fn passed(&self, now: u64) -> u32 {
        if self.quiet == 0 || now < self.next {
            return 0;
        }
        let due = (now - self.next) / u64::from(self.slice) + 1;
        due.min(self.quiet.into()) as u32
    }
}

impl Board {
    /// RAM, store queues, and what is compiled.
    #[inline(always)]
    pub(crate) fn parts(&mut self) -> (&mut [u8], &mut [u8], &mut CodeMap) {
        (
            &mut self.ram[..],
            &mut self.queues[..],
            self.code.compiled(),
        )
    }

    /// Memory is about to be used by something that knows no code from it.
    pub(crate) fn forget_code(&mut self) {
        self.code.forget();
    }

    /// Whether code can reach memory without translation or a privilege check.
    #[inline(always)]
    pub(crate) fn runs_directly(&self) -> bool {
        self.maps_directly()
    }

    /// Whether an access depends on what devices have done until now, or
    /// changes what they do next. `value` is what a write stores.
    #[inline(always)]
    pub(crate) fn is_timed(&self, addr: u32, value: Option<u32>) -> bool {
        needs_clock(physical(addr), value)
    }

    /// Whether a write changes how addresses are translated.
    pub(crate) fn is_translation(addr: u32) -> bool {
        // MMUCR.
        physical(addr) & 0x1fff_fffc == 0x1f00_0010
    }

    /// Whether an address is one of RAM that generated code does not know.
    pub(crate) fn is_other_mirror(addr: u32) -> bool {
        addr < 0x8000_0000 && physical(addr) >> 26 == 3 && addr & AREA != RAM_AREA
    }

    /// Whether an address leads to the memory of the sound chip, which it has
    /// to have caught up for. A write to it changes no deadline.
    pub(crate) fn is_sound_memory(addr: u32) -> bool {
        matches!(physical(addr) >> 23, 1)
    }

    /// Where a store queue goes.
    pub(crate) fn burst_target(&self, addr: u32) -> u32 {
        self.queue_target(addr)
    }

    /// Where both store queues lead now. The lists of the TA share an area with
    /// its YUV converter, and the address tells which it is.
    #[inline]
    pub(crate) fn queues_lead_to(&self) -> Receives {
        match [0, 32].map(|addr| self.queue_target(addr) >> 26) {
            [4, 4] => Receives::Later,
            [3, 3] => Receives::Copies,
            _ => Receives::Calls,
        }
    }

    /// Take bursts for the lists of the TA. None of them ends a list.
    pub(crate) fn fill_lists(&mut self, bursts: &[[u8; 32]]) {
        if !self.pvr.keep_bursts(bursts) {
            for burst in bursts {
                self.holly.raise(self.pvr.ta(TA, burst, &mut self.vram));
            }
        }
    }

    /// Send the store queue at `addr` if that only adds to a list of the TA or
    /// goes to RAM, as nearly all do.
    #[inline]
    pub(crate) fn send_simple_burst(&mut self, addr: u32) -> bool {
        let dst = self.queue_target(addr);
        if dst >> 26 == RAM_AREA >> 26 {
            self.store_burst(dst, (dst & 32) as usize);
            return true;
        }
        matches!(dst >> 24, 0x10 | 0x12) && {
            let (bursts, _) = self.queues.as_chunks::<32>();
            let burst = &bursts[(dst & 32) as usize / 32];
            !self.pvr.ta_may_raise(dst, burst) && self.pvr.keep_bursts(std::slice::from_ref(burst))
        }
    }

    /// Whether sending the store queue at `addr` is such an access.
    pub(crate) fn burst_is_timed(&self, addr: u32) -> bool {
        let dst = self.queue_target(addr);
        let queue = (dst & 32) as usize;
        if matches!(dst >> 24, 0x10 | 0x12) {
            return self.pvr.ta_may_raise(dst, &self.queues[queue..queue + 32]);
        }
        needs_clock(dst, Some(0))
    }

    /// Bring devices up to `now`, as far as they only count until then.
    #[inline]
    pub(crate) fn settle(&mut self, horizon: &mut Horizon, now: u64) -> Result<(), Fault> {
        let passed = horizon.passed(now);
        if passed == 0 {
            return Ok(());
        }
        horizon.next += u64::from(passed) * u64::from(horizon.slice);
        horizon.quiet -= passed;
        self.advance_quiet(passed * horizon.slice)
    }

    /// What a timer counter reads once devices are up to `now`, without
    /// bringing them there. `None` if `addr` is not one. No timer underflows
    /// before the horizon.
    #[inline]
    pub(crate) fn count_at(&self, horizon: &Horizon, now: u64, addr: u32) -> Option<u32> {
        is_count(addr).then(|| {
            self.chip
                .count_after(addr, horizon.passed(now) * horizon.slice)
        })
    }
}

fn physical(addr: u32) -> u32 {
    if addr >= 0xe000_0000 {
        addr
    } else {
        addr & 0x1fff_ffff
    }
}
