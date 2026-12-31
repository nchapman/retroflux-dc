//! SH-4 memory-mapped peripherals outside the cache controller.
use crate::sh4::Counter;

#[derive(Clone)]
pub(super) struct OnChip {
    pub(super) dma: [u32; 17],
    pub(super) dma_irq: [bool; 4],
    intc: [u32; 4],
    /// The timer registers, but not the counters.
    tmu: [u32; 11],
    timers: [Channel; 3],
    /// The cycles up to the last update.
    clock: u64,
    /// How long after that the next change to a timer happens: at the end of
    /// a block, or for an update, where the CPU has got to by then.
    late: u32,
    bsc: [u32; 19],
    rtc: [u32; 16],
    cpg: [u32; 5],
    sci: [u32; 7],
    scif: [u32; 10],
}

crate::snapshot::record!(OnChip {dma,dma_irq,intc,tmu,timers,clock,bsc,rtc,cpg,sci,scif}
 skip {late});

/// A timer as in Flycast 6c97987, core/hw/sh4/modules/tmu.cpp.
#[derive(Clone, Copy, Default)]
struct Channel {
    /// The counter, plus all that the divider has counted if it is running.
    base: i64,
    /// The cycles from the last update to when it is looked at. That is early,
    /// as it leaves out what the divider has yet to count.
    due: Option<u32>,
}

crate::snapshot::record!(Channel { base, due });

/// Flycast looks at a timer once a second at least.
const LONGEST_WAIT: i64 = 200_000_000;

impl Default for OnChip {
    fn default() -> Self {
        let mut bsc = [0; 19];
        bsc[1..5].copy_from_slice(&[0x3ffc, 0x7777_7777, 0xfffe_efff, 0x0777_7777]);
        bsc[10] = 17;
        let mut tmu = [0; 11];
        for timer in tmu[2..].as_chunks_mut::<3>().0 {
            timer[0] = u32::MAX;
        }
        let mut rtc = [0; 16];
        rtc[15] = 9;
        Self {
            dma: [0; 17],
            dma_irq: [false; 4],
            intc: [0; 4],
            tmu,
            timers: [Channel {
                base: u32::MAX.into(),
                due: None,
            }; 3],
            clock: 0,
            late: 0,
            bsc,
            rtc,
            cpg: [0; 5],
            sci: [0, 255, 0, 255, 0x84, 0, 0],
            scif: [0, 255, 0, 0, 0x60, 0, 0, 0, 0, 0],
        }
    }
}

// Flycast's RTC, INTC and TMU RegisterBank decoders use the low byte
// within the selected module and reject even byte accesses between slots.
/// Whether this is TCNT0, TCNT1 or TCNT2.
pub(super) fn is_count(addr: u32) -> bool {
    matches!(addr & 0xffff_00ff, 0xffd8_000c | 0xffd8_0018 | 0xffd8_0024)
}

fn timer_index(addr: u32) -> usize {
    ((addr as usize & 0xff) - 8) / 12
}

fn register_index(addr: u32) -> Option<usize> {
    let offset = match addr >> 16 {
        0xffc8 | 0xffd0 | 0xffd8 => {
            if addr & 3 != 0 {
                return None;
            }
            addr & 0xff
        }
        _ => addr & 0xffff,
    };
    Some(offset as usize / 4)
}

impl OnChip {
    pub(super) fn read(&self, addr: u32) -> u32 {
        if addr == 0xff80_0030 {
            // Flycast libretro's default TV composite cable drives pins 8–9.
            return 0x300
                | match (self.bsc[11] & 15, self.bsc[12] & 15) {
                    (11, 2) => 0,
                    (8 | 11, _) | (12, 2) => 3,
                    _ => 0,
                };
        }
        if is_count(addr) {
            return self.count(timer_index(addr), 0) as u32;
        }
        let block: &[u32] = match addr >> 16 {
            0xff80 => &self.bsc,
            0xffa0 => &self.dma,
            0xffc0 => &self.cpg,
            0xffc8 => &self.rtc,
            0xffd0 => &self.intc,
            0xffd8 => &self.tmu,
            0xffe0 => &self.sci,
            0xffe8 => &self.scif,
            _ => return 0,
        };
        register_index(addr)
            .and_then(|i| block.get(i))
            .copied()
            .unwrap_or(0)
    }
    pub(super) fn write(&mut self, addr: u32, value: u32) {
        let late = std::mem::take(&mut self.late);
        let Some(i) = register_index(addr) else {
            return;
        };
        match addr >> 16 {
            0xff80 if i < 19 && i != 10 => {
                const MASK: [u32; 19] = [
                    0x033e_fffd,
                    0x3ffd,
                    0x7777_7777,
                    0xfffe_efff,
                    0x0777_7777,
                    0xf8bb_ffff,
                    65535,
                    255,
                    255,
                    255,
                    0,
                    u32::MAX,
                    65535,
                    0,
                    0,
                    0,
                    255,
                    15,
                    65535,
                ];
                self.bsc[i] = value & MASK[i];
            }
            0xffc0 if i < 5 => self.cpg[i] = value & [0xfff, 255, 255, 255, 128][i],
            0xffc8 if i < 16 => {
                self.rtc[i] = value
                    & [
                        0, 127, 127, 63, 7, 63, 31, 65535, 255, 255, 0xbf, 0x87, 0xbf, 0x9f, 0x99,
                        255,
                    ][i]
            }
            0xffd0 if i < 4 => self.intc[i] = value & if i == 0 { 0x4380 } else { 65535 },
            0xffd8 if is_count(addr) => self.set_count(timer_index(addr), late, value.into()),
            0xffd8 if i < 11 => {
                let sets = self.sets_count(addr, value);
                let counts = [0, 1, 2].map(|i| self.count(i, late));
                self.tmu[i] = value
                    & match i {
                        0 => 1,
                        1 => 7,
                        4 | 7 => 0x13f,
                        10 => 0x3ff,
                        _ => u32::MAX,
                    };
                for (timer, count) in counts.into_iter().enumerate() {
                    if sets && (i == 1 || i == 4 + 3 * timer) {
                        self.set_count(timer, late, count);
                    }
                }
            }
            0xffe0 if i < 7 => self.sci[i] = value & 255,
            0xffe8 if i < 10 && !matches!(i, 4 | 5 | 7) => {
                self.scif[i] = value & [0x7b, 255, 0xfa, 255, 0, 0, 255, 0, 255, 1][i]
            }
            _ => (),
        }
    }
    /// Whether a write to a timer register makes a difference to its counter.
    pub(super) fn sets_count(&self, addr: u32, value: u32) -> bool {
        let register = addr & 0xffff_00ff;
        let control = matches!(register, 0xffd8_0010 | 0xffd8_001c | 0xffd8_0028);
        register == 0xffd8_0004 || is_count(addr) || control && (self.read(addr) ^ value) & 7 != 0
    }
    /// The next change to a timer happens so long after the last update, or
    /// after the next, if it is that.
    pub(super) fn set_late(&mut self, cycles: u32) {
        self.late = cycles;
    }
    /// How far to shift the clock for a timer, if it is running.
    fn shift(&self, timer: usize) -> Option<u32> {
        let mode = self.tmu[4 + 3 * timer] & 7;
        (self.tmu[1] & (1 << timer) != 0 && mode <= 4).then_some(4 + 2 * mode)
    }
    /// What the divider has counted for a timer some cycles after the last
    /// update. It does not start with the timer.
    fn divided(&self, timer: usize, cycles: u32) -> i64 {
        let now = self.clock.wrapping_add(cycles.into());
        self.shift(timer).map_or(0, |shift| (now >> shift) as i64)
    }
    /// The counter at that time, below zero if it has underflowed.
    fn count(&self, timer: usize, cycles: u32) -> i64 {
        let base = self.timers[timer].base;
        base.wrapping_sub(self.divided(timer, cycles))
    }
    fn set_count(&mut self, timer: usize, cycles: u32, count: i64) {
        self.timers[timer] = Channel {
            base: count.wrapping_add(self.divided(timer, cycles)),
            // From the last update, whenever this is.
            due: self
                .shift(timer)
                .map(|shift| (count.clamp(0, LONGEST_WAIT) << shift).min(LONGEST_WAIT) as u32),
        };
    }
    /// Start a timer again that has underflowed by then.
    fn reload(&mut self, timer: usize, cycles: u32) {
        let count = self.count(timer, cycles);
        if count < 0 {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::TimerUnderflows, 1);
            self.tmu[4 + 3 * timer] |= 0x100;
            // One that is late by more than a period clamps at zero.
            let next = count.saturating_add(self.tmu[2 + 3 * timer].into());
            self.set_count(timer, cycles, next.max(0));
        }
    }
    /// What a timer counter reads some cycles after the devices were last
    /// updated. `None` if it has underflowed by then.
    pub(super) fn count_after(&self, addr: u32, cycles: u32) -> Option<u32> {
        let count = self.count(timer_index(addr), cycles);
        (count >= 0).then_some(count as u32)
    }
    /// Read a timer counter then, which starts it again if it has underflowed.
    pub(super) fn read_count(&mut self, addr: u32, cycles: u32) -> u32 {
        let timer = timer_index(addr);
        self.reload(timer, cycles);
        self.count(timer, cycles) as u32
    }
    /// How a counter counts, if it is running off the divider.
    pub(super) fn counter(&self, addr: u32) -> Option<Counter> {
        let timer = timer_index(addr);
        Some(Counter {
            shift: self.shift(timer)?,
            // One just set may only fit once the clock gets there.
            count: self.count(timer, 0).try_into().ok()?,
            phase: self.clock as u32 & 4095,
        })
    }
    /// SH-4 cycles from the last update before a timer is looked at. None
    /// underflows before that.
    pub(super) fn cycles_to_timer(&self) -> u32 {
        let due = self.timers.iter().filter_map(|timer| timer.due);
        due.min().unwrap_or(u32::MAX)
    }
    /// Update the timers along with the other devices.
    pub(super) fn advance(&mut self, cycles: u32, dispatch: bool) {
        self.clock = self.clock.wrapping_add(cycles.into());
        let late = std::mem::take(&mut self.late);
        for i in 0..3 {
            match self.timers[i].due {
                Some(due) if dispatch && due <= cycles => {
                    self.reload(i, late);
                    self.set_count(i, late, self.count(i, late));
                }
                due => self.timers[i].due = due.map(|due| due.saturating_sub(cycles)),
            }
        }
    }
    pub(super) fn interrupt(&self, external: Option<(u8, u32)>) -> Option<(u8, u32)> {
        let mut best = external.unwrap_or_default();
        let dma_level = ((self.intc[3] >> 8) & 15) as u8;
        // SIIDRebuild sorts by level then source ID. For equal nonzero
        // priorities, the last source wins (TMU > DMA > external IRL).
        if dma_level != 0 && dma_level >= best.0 {
            if self.dma[16] & 4 != 0 {
                best = (dma_level, 0x6c0);
            } else if let Some(i) = self.dma_irq.iter().rposition(|&pending| pending) {
                // The pinned sh4_if.h gives DMTE1 and DMTE2 the same code.
                best = (dma_level, [0x640, 0x680, 0x680, 0x6a0][i]);
            }
        }
        if self.intc[1] != 0 {
            for i in 0..3 {
                let priority = ((self.intc[1] >> (12 - 4 * i)) & 15) as u8;
                if priority >= best.0 && self.tmu[4 + 3 * i] & 0x120 == 0x120 {
                    best = (priority, 0x400 + i as u32 * 32);
                }
            }
        }
        (best.0 != 0).then_some(best)
    }
}
