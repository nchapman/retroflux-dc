//! Holly G1 GD-DMA. The bus completion edge and drive INTRQ are independent.
mod state;

use super::{Drive, PAUSE, Phase};
const BURST: u32 = 10240;
#[derive(Default, Clone)]
pub(super) struct Dma {
    start: u32,
    length: u32,
    to_ram: bool,
    enabled: bool,
    active: bool,
    addr: u32,
    done: u32,
    ticks: u32,
}
impl Dma {
    pub(super) fn latch(&mut self, value: u32) {
        self.addr = value;
    }
    pub fn read(&self, reg: u32) -> u32 {
        match reg {
            0x7404 => self.start,
            0x7408 => self.length,
            0x740c => self.to_ram.into(),
            0x7414 => self.enabled.into(),
            0x7418 => self.active.into(),
            0x74f4 => self.addr,
            0x74f8 => self.done & 0x01ff_ffe0,
            _ => 0,
        }
    }
    pub fn write(&mut self, reg: u32, value: u32) {
        match reg {
            0x7404 => self.start = value & 0x1fff_ffe0,
            0x7408 => self.length = value & 0x01ff_ffff,
            0x740c => self.to_ram = value & 1 != 0,
            0x7414 => {
                self.enabled = value & 1 != 0;
                if !self.enabled {
                    self.stop();
                }
            }
            0x7418
                if value & 1 != 0
                    && self.enabled
                    && !self.active
                    && self.length & 31 == 0
                    && self.to_ram =>
            {
                self.addr = self.start;
                self.active = true;
                self.done = 0;
                self.schedule();
                // GDROM_DmaStart services sub-slice transfers synchronously.
                // The board can flush this event with advance(0, ram).
                if self.ticks < 448 {
                    self.ticks = 0;
                }
            }
            _ => {}
        }
    }
    pub fn stop(&mut self) {
        self.active = false;
        self.ticks = 0;
    }
    fn left(&self) -> u32 {
        let length = if self.length == 0 {
            0x0200_0000
        } else {
            self.length
        };
        length.saturating_sub(self.done)
    }
    fn schedule(&mut self) {
        // SH-4 cycles: large bursts at drive speed, the tail at G1 speed.
        self.ticks = if self.left() > BURST {
            (200_000_000u64 * u64::from(BURST) / 1_800_000) as u32
        } else {
            self.left() * 8
        };
    }
}
impl Drive {
    #[inline(always)]
    pub(crate) fn dma_active(&self) -> bool {
        self.dma.active
    }

    /// Where the transfer has reached in memory.
    #[inline(always)]
    pub(crate) fn dma_address(&self) -> u32 {
        self.dma.addr
    }

    /// Advance SH-4 cycles. True is a Holly normal bit 14 edge; external bit 0
    /// must be sampled separately with command_irq after advance and MMIO.
    pub(crate) fn advance(&mut self, mut cycles: u32, ram: &mut [u8]) -> bool {
        if self.spin_up > 0 {
            self.spin_up = self.spin_up.saturating_sub(cycles);
            if self.spin_up == 0 {
                self.sense = [6, 0x28, 0];
                self.unit = PAUSE;
            }
        }
        while self.dma.active && self.phase == Phase::Dma {
            if cycles < self.dma.ticks {
                self.dma.ticks -= cycles;
                break;
            }
            cycles -= self.dma.ticks;
            let mut budget = self.dma.left().min(BURST) as usize;
            while budget > 0 {
                if ram.is_empty()
                    || !(0x0c..=0x0f).contains(&(self.dma.addr >> 24))
                    || !self.dma.to_ram
                {
                    self.dma.stop();
                    self.fail(5, 0x24);
                    return false;
                }
                if self.pos == self.buffer.len() {
                    if self.remaining == 0 {
                        break;
                    }
                    self.fill_sectors(true);
                    if self.phase != Phase::Dma {
                        return false;
                    }
                }
                let offset = (self.dma.addr as usize & 0xff_ffff) % ram.len();
                let size = budget
                    .min(self.buffer.len() - self.pos)
                    .min(ram.len() - offset);
                ram[offset..offset + size].copy_from_slice(&self.buffer[self.pos..self.pos + size]);
                self.pos += size;
                self.dma.addr += size as u32;
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::DmaGdromBytes, size as u64);
                self.dma.done += size as u32;
                budget -= size;
            }
            let complete = self.dma.left() == 0;
            if self.remaining == 0 && self.pos == self.buffer.len() {
                self.finish();
                self.dma.stop();
                return complete;
            }
            if complete {
                self.dma.stop();
                return true;
            }
            self.dma.schedule();
        }
        false
    }
}
