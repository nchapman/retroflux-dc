//! SH-4 memory-mapped peripherals outside the cache controller.
use crate::sh4::Counter;

#[derive(Clone)]
pub(super) struct OnChip {
    pub(super) dma: [u32; 17],
    pub(super) dma_irq: [bool; 4],
    intc: [u32; 4],
    tmu: [u32; 11],
    phase: u32,
    /// How many cycles the timers are ahead of the other devices, since code
    /// changed one of them within a slice.
    lead: u32,
    bsc: [u32; 19],
    rtc: [u32; 16],
    cpg: [u32; 5],
    sci: [u32; 7],
    scif: [u32; 10],
}

crate::snapshot::record!(OnChip {dma,dma_irq,intc,tmu,phase,lead,bsc,rtc,cpg,sci,scif}
 check |c| c.phase<4096 && c.lead<4096 => crate::snapshot::invalid("timer phase"));

impl Default for OnChip {
    fn default() -> Self {
        let mut bsc = [0; 19];
        bsc[1..5].copy_from_slice(&[0x3ffc, 0x7777_7777, 0xfffe_efff, 0x0777_7777]);
        bsc[10] = 17;
        let mut tmu = [0; 11];
        for timer in tmu[2..].as_chunks_mut::<3>().0 {
            timer[..2].fill(u32::MAX);
        }
        let mut rtc = [0; 16];
        rtc[15] = 9;
        Self {
            dma: [0; 17],
            dma_irq: [false; 4],
            intc: [0; 4],
            tmu,
            phase: 0,
            lead: 0,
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
    matches!(addr, 0xffd8_000c | 0xffd8_0018 | 0xffd8_0024)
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
            0xffd8 if i < 11 => {
                self.tmu[i] = value
                    & match i {
                        0 => 1,
                        1 => 7,
                        4 | 7 => 0x13f,
                        10 => 0x3ff,
                        _ => u32::MAX,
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
        let control = matches!(addr, 0xffd8_0010 | 0xffd8_001c | 0xffd8_0028);
        addr == 0xffd8_0004 || is_count(addr) || control && (self.read(addr) ^ value) & 7 != 0
    }
    /// What a timer counter reads some cycles after the devices were last
    /// updated. `None` if it has underflowed by then.
    pub(super) fn count_after(&self, addr: u32, cycles: u32) -> Option<u32> {
        let i = ((addr as usize & 0xff) - 8) / 12;
        let [_, count, control] = self.tmu.as_slice()[2 + 3 * i..][..3] else {
            unreachable!("three registers for each of three timers")
        };
        let mode = control & 7;
        if self.tmu[1] & (1 << i) == 0 || mode > 4 {
            return Some(count);
        }
        let cycles = cycles.saturating_sub(self.lead);
        let shift = 4 + 2 * mode;
        count.checked_sub(((self.phase + cycles) >> shift) - (self.phase >> shift))
    }
    /// How a counter counts, if it is running off the divider.
    pub(super) fn counter(&self, addr: u32) -> Option<Counter> {
        let i = ((addr as usize & 0xff) - 8) / 12;
        let [_, count, control] = self.tmu.as_slice()[2 + 3 * i..][..3] else {
            unreachable!("three registers for each of three timers")
        };
        let mode = control & 7;
        (self.tmu[1] & (1 << i) != 0 && mode <= 4).then_some(Counter {
            count,
            phase: self.phase,
            lead: self.lead,
            shift: 4 + 2 * mode,
        })
    }
    /// SH-4 cycles from the last update before a running timer can underflow.
    pub(super) fn cycles_to_underflow(&self) -> u32 {
        let mut least = u32::MAX;
        for (i, timer) in self.tmu[2..].as_chunks::<3>().0.iter().enumerate() {
            let mode = timer[2] & 7;
            if self.tmu[1] & (1 << i) != 0 && mode <= 4 {
                let shift = 4 + 2 * mode;
                let end = (u64::from(self.phase >> shift) + u64::from(timer[1]) + 1) << shift;
                least = least.min(u32::try_from(end - u64::from(self.phase)).unwrap_or(u32::MAX));
            }
        }
        least.saturating_add(self.lead)
    }
    /// Update the timers along with the other devices.
    pub(super) fn advance(&mut self, cycles: u32) {
        let rest = cycles.saturating_sub(self.lead);
        self.lead = self.lead.saturating_sub(cycles);
        self.count(rest);
    }
    /// Update only the timers, to some cycles after the last update of all.
    pub(super) fn advance_to(&mut self, cycles: u32) {
        if cycles > self.lead {
            self.count(cycles - self.lead);
            self.lead = cycles;
        }
    }
    fn count(&mut self, cycles: u32) {
        // The prescalers are driven by Pclk (SH-4 / 4). Keep the common
        // divider phase even while a channel's counter is stopped.
        let start = self.phase;
        self.phase = start.wrapping_add(cycles) & 4095;
        let running = self.tmu[1];
        if running == 0 {
            return;
        }
        for (i, timer) in self.tmu[2..].as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let mode = timer[2] & 7;
            if running & (1 << i) == 0 || mode > 4 {
                continue;
            }
            let shift = 4 + 2 * mode;
            let ticks = ((u64::from(start) + u64::from(cycles)) >> shift) as u32 - (start >> shift);
            if ticks <= timer[1] {
                timer[1] -= ticks;
            } else {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::TimerUnderflows, 1);
                timer[2] |= 0x100;
                // Flycast reloads at the sampling deadline and folds in
                // the negative count. A late callback clamps at zero rather
                // than repeatedly wrapping through short reload periods.
                timer[1] = timer[0].saturating_sub(ticks - timer[1]);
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
