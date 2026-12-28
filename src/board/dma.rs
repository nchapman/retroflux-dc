//! SH-4 manual DMA and Holly direct data transfers. Device DMA uses physical
//! memory endpoints only; a programmed destination cannot recursively start
//! another DMA through its control registers.
use super::{Board, Holly};

const DMAOR: usize = 16;
const ADDRESS_ERROR: u32 = 4;
const COMPLETE: u32 = 2;
/// Bytes that DMA copies at once.
const PIECE: usize = 1024;

fn memory(addr: u32) -> bool {
    matches!(
        addr,
        0x0080_0000..=0x00ff_ffff
            | 0x0280_0000..=0x02ff_ffff
            | 0x0400_0000..=0x07ff_ffff
            | 0x0c00_0000..=0x0fff_ffff
            | 0x1100_0000..=0x11ff_ffff
            | 0x1300_0000..=0x13ff_ffff
    )
}

fn step(addr: u32, mode: u32, size: u32) -> u32 {
    match mode & 3 {
        1 => addr.wrapping_add(size),
        2 => addr.wrapping_sub(size),
        _ => addr,
    }
}

impl Board {
    pub(super) fn write_dmac(&mut self, offset: u32, value: u32) {
        let index = (offset / 4) as usize;
        if index > DMAOR {
            return;
        }
        let mask = match index {
            DMAOR => 0x8307,
            2 | 6 | 10 | 14 => 0xffffff,
            3 | 7 => 0xff0ffff7,
            11 | 15 => 0xff0afff7,
            _ => u32::MAX,
        };
        self.chip.dma[index] = value & mask;
        // Flycast samples DME on a channel-control write, not vice versa.
        // IRQ state remains latched across DE=0 until the next enabled start.
        if index % 4 == 3 && value & 3 == 1 && self.chip.dma[DMAOR] & 7 == 1 {
            if value & 0xf00 == 0x400 {
                self.manual_dma(index - 3);
            }
            self.chip.dma_irq[index / 4] = self.chip.dma[index] & 6 == 6;
        }
    }
    fn manual_dma(&mut self, base: usize) {
        let ctrl = self.chip.dma[base + 3];
        // TS=4 transfers eight *individually stepped* words per count.
        let (size, beats) = match (ctrl >> 4) & 7 {
            0 => (8, 1),
            1 => (1, 1),
            2 => (2, 1),
            4 => (4, 8),
            _ => (4, 1),
        };
        let mut src = self.chip.dma[base];
        let mut dst = self.chip.dma[base + 1];
        let mut left = self.chip.dma[base + 2];
        'transfer: while left != 0 {
            for _ in 0..beats {
                let from = src & 0x1fff_ffff;
                let to = dst & 0x1fff_ffff;
                if (from | to) & (size - 1) != 0 || !memory(from) || !memory(to) {
                    self.chip.dma[DMAOR] |= ADDRESS_ERROR;
                    break 'transfer;
                }
                let width = size.min(4) as usize;
                for offset in (0..size).step_by(width) {
                    let value = self.load(from + offset, width);
                    self.store(to + offset, width, value);
                }
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::DmaManualBytes, size.into());
                src = step(src, ctrl >> 12, size);
                dst = step(dst, ctrl >> 14, size);
            }
            left -= 1;
        }
        self.chip.dma[base..base + 3].copy_from_slice(&[src, dst, left]);
        if left == 0 {
            self.chip.dma[base + 3] |= COMPLETE;
        }
    }
    pub(super) fn write_system(&mut self, addr: u32, value: u32) {
        if matches!(addr, 0x6914 | 0x6924 | 0x6934) && value & 2 != 0 {
            // An RTE in this slice can already deliver a pending line.
            self.update_sound_irq();
        }
        let h = &mut self.holly;
        let data = match addr {
            0x6800 => 0x1000_0000 | (value & 0x03ff_ffe0),
            0x6804 | 0x7c08 => value & 0xff_ffe0,
            0x6810 | 0x6814 => 0x0800_0000 | (value & 0x07ff_ffe0),
            0x6818 | 0x681c | 0x6840 => value & 1,
            0x6820 => {
                if value & 1 != 0 {
                    self.sort_dma();
                }
                return;
            }
            0x6844 => value & 31,
            0x6848 => value & 15,
            0x684c => value & 3,
            0x68a0 => value & 0x8000_0000,
            0x6808 | 0x7c18 => {
                if value & 1 != 0 {
                    h.set(addr, 1);
                    if self.chip.dma[DMAOR] & 0x8201 == 0x8201 {
                        if addr == 0x6808 {
                            self.texture_dma();
                        } else {
                            self.pvr_dma();
                        }
                    }
                }
                return;
            }
            0x6884 | 0x6888 | 0x780c | 0x7814 | 0x7c0c | 0x7c10 | 0x7c14 => value & 1,
            0x6900 | 0x6908 => h.reg(addr) & !value,
            0x6910 | 0x6914 | 0x6918 | 0x6920 | 0x6924 | 0x6928 | 0x6930 | 0x6934 | 0x6938 => value,
            0x6940 | 0x6950 => value & 0x003f_ffff,
            0x6944 | 0x6954 => value & 15,
            0x7800 | 0x7804 | 0x7c00 | 0x7c04 => value & 0x1fff_ffe0,
            0x7808 => value & 0x81ff_ffe0,
            0x7810 => value & 7,
            0x7818 => {
                if value & 1 != 0 && h.reg(0x7814) != 0 && h.reg(addr) == 0 {
                    self.sound_dma();
                }
                return;
            }
            0x781c | 0x783c | 0x785c | 0x787c => (h.reg(addr) & 16) | (value & 1),
            _ => return,
        };
        h.set(addr, data);
    }
    fn texture_dma(&mut self) {
        let src = self.chip.dma[8] & 0x1fff_ffe0;
        let dst = self.holly.reg(0x6800);
        let length = self.holly.reg(0x6804);
        if src >> 26 != 3 {
            self.chip.dma[DMAOR] |= ADDRESS_ERROR;
            self.holly.raise(1 << 19);
            return;
        }
        if dst & 0x0100_0000 != 0 {
            let path = if dst & 0x0200_0000 == 0 {
                0x6884
            } else {
                0x6888
            };
            let target = (0x0400_0000 | (self.holly.reg(path) << 24)) | (dst & 0xff_ffff);
            // Both go on at the start of their 16 MiB.
            let mut done = 0;
            while done < length {
                let [from, to] = [src, target].map(|at| (at + done) & 0xff_ffff);
                let most = 0x100_0000 - from.max(to);
                let len = most.min(length - done).min(PIECE as u32);
                self.copy_from_ram(from, target & !0xff_ffff | to, len as usize);
                done += len;
            }
            self.holly.set(0x6800, 0xa000_0000 | (target + length));
        } else {
            self.submit_ta(dst, src, length as usize);
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::DmaChannel2Bytes, length.into());
        self.chip.dma[11] |= COMPLETE;
        self.chip.dma[10] = 0;
        self.holly.set(0x6804, 0);
        self.holly.set(0x6808, 0);
        self.holly.raise(1 << 19);
    }
    fn submit_ta(&mut self, dst: u32, src: u32, mut remaining: usize) {
        let mut start = (src & 0xff_ffff) as usize;
        while remaining != 0 {
            let n = remaining.min(self.ram.len() - start);
            self.holly.raise(
                self.pvr
                    .ta(dst, &self.ram[start..start + n], &mut self.vram),
            );
            remaining -= n;
            start = 0;
        }
    }

    // Each start-table entry heads a chain of 32-byte TA packets. Link 1
    // requests another table entry; link 2 ends the whole transfer.
    fn sort_dma(&mut self) {
        let table = self.holly.reg(0x6810);
        let base = self.holly.reg(0x6814);
        let width = if self.holly.reg(0x6818) == 0 { 2 } else { 4 };
        let shifted = self.holly.reg(0x681c) != 0;
        let mut index = 0;
        let mut link = 1;
        // Bound malformed chains, including zero-length cycles, to one RAM
        // image worth of packets. Report PVRIF overrun instead of hanging.
        let mut budget = self.ram.len() / 32;
        loop {
            if link == 1 {
                let slot = (table + index * width) & 0xff_ffff;
                link = super::get(&self.ram[..], slot as usize, width as usize);
                index += 1;
                self.holly.set(0x6860, index);
            }
            if link == 2 {
                break;
            }
            let offset = if shifted { link << 5 } else { link & !31 };
            let src = base.wrapping_add(offset) & 0xff_ffff;
            let count = super::get(&self.ram[..], src as usize + 24, 4) as usize;
            let next = super::get(&self.ram[..], src as usize + 28, 4);
            if count.max(1) > budget || (next == link && link != 1) {
                self.holly.set(0x6908, self.holly.reg(0x6908) | (1 << 7));
                return;
            }
            budget -= count.max(1);
            self.submit_ta(0x1000_0000, src, count * 32);
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::DmaSortBytes, (count * 32) as u64);
            link = next;
        }
        self.holly.set(0x6810, table.wrapping_add(32));
        self.holly.raise(1 << 20);
    }
    fn block_dma(&mut self, base: u32, length: u32) -> bool {
        let mut src = self.holly.reg(base + 4);
        let mut dst = self.holly.reg(base);
        if self.holly.reg(base + 12) != 0 {
            std::mem::swap(&mut src, &mut dst);
        }
        #[cfg(feature = "profile")]
        let channel = if base == 0x7c00 {
            crate::profile::Counter::DmaPvrBytes
        } else {
            crate::profile::Counter::DmaSoundBytes
        };
        let mut done = 0;
        // Areas are larger than a piece, so its ends tell where all of it is.
        while length - done >= PIECE as u32 {
            let [from, to] = [src, dst].map(|at| at + done);
            let is_ram = |at: u32| at >> 26 == 3;
            let last = PIECE as u32 - 1;
            let leaves_ram =
                is_ram(from) && is_ram(from + last) && !is_ram(to) && !is_ram(to + last);
            if !leaves_ram || !memory(to) || !memory(to + last) {
                break;
            }
            self.copy_from_ram(from, to, PIECE);
            #[cfg(feature = "profile")]
            crate::profile::add(channel, PIECE as u64);
            done += PIECE as u32;
        }
        for i in (done..length).step_by(4) {
            if !memory(src + i) || !memory(dst + i) {
                return false;
            }
            let value = self.load(src + i, 4);
            self.store(dst + i, 4, value);
            #[cfg(feature = "profile")]
            crate::profile::add(channel, 4);
        }
        true
    }
    /// Copy up to a piece from RAM to physical addresses elsewhere.
    fn copy_from_ram(&mut self, from: u32, to: u32, len: usize) {
        let mut piece = [0; PIECE];
        let piece = &mut piece[..len];
        let at = from as usize & 0xff_ffff;
        if let Some(bytes) = self.ram.get(at..at + len) {
            piece.copy_from_slice(bytes);
            self.store_all(to, piece);
            return;
        }
        for i in (0..len as u32).step_by(4) {
            let value = self.load(from + i, 4);
            self.store(to + i, 4, value);
        }
    }
    fn pvr_dma(&mut self) {
        let length = self.holly.reg(0x7c08);
        if !self.block_dma(0x7c00, length) {
            self.chip.dma[DMAOR] |= ADDRESS_ERROR;
            return;
        }
        self.chip.dma[0] = self.holly.reg(0x7c04) + length;
        self.chip.dma[3] |= COMPLETE;
        self.chip.dma[2] = 0;
        self.holly.set(0x7c18, 0);
        self.holly.raise(1 << 11);
    }
    fn sound_dma(&mut self) {
        let length = self.holly.reg(0x7808) & 0x01ff_ffff;
        if !self.block_dma(0x7800, length) {
            self.holly.set(0x7814, 0);
            self.holly.set(0x6908, self.holly.reg(0x6908) | (1 << 15));
            return;
        }
        self.holly.set(0x7818, 1);
        self.holly.set(0x781c, self.holly.reg(0x781c) & !16);
        // G2 transfers a halfword per 25 MHz cycle. As in Flycast, data is
        // already visible; only long transfers defer completion and IRQ.
        if length <= 128 {
            self.holly.finish_sound();
        } else {
            // UpdateSystem_INTC dispatches only after crossing the deadline.
            self.holly.sound_delay = length * 4 + 1;
        }
    }
}
impl Holly {
    pub(super) fn finish_sound(&mut self) {
        let length = self.reg(0x7808);
        self.set(0x7814, u32::from(length >> 31 == 0));
        for addr in [0x7800, 0x7804] {
            self.set(addr, self.reg(addr) + (length & 0x01ff_ffff));
        }
        self.set(0x7808, 0);
        self.set(0x7818, 0);
        self.set(0x781c, self.reg(0x781c) | 16);
        self.raise(1 << 15);
    }
}
