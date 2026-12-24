//! AICA memory transfers. Reference and notices: docs/arm7.md.
use super::{Arm7, Bus};

#[inline(always)]
pub(super) fn read_word(bus: &mut impl Bus, addr: u32) -> u32 {
    if addr & 0x80_0000 == 0 {
        bus.read32(addr & !3).rotate_right(8 * (addr & 3))
    } else {
        bus.read32(addr)
    }
}

#[inline(always)]
pub(super) fn write_word(bus: &mut impl Bus, addr: u32, value: u32) {
    bus.write32(
        if addr & 0x80_0000 == 0 {
            addr & !3
        } else {
            addr
        },
        value,
    );
}

impl Arm7 {
    pub(super) fn swap(&mut self, bus: &mut impl Bus, byte: bool, rn: usize, rd: usize, rm: usize) {
        let addr = self.r[rn];
        self.r[rd] = if byte {
            let old = bus.read8(addr);
            bus.write8(addr, self.r[rm] as u8);
            u32::from(old)
        } else {
            let old = read_word(bus, addr);
            write_word(bus, addr, self.r[rm]);
            old
        };
    }

    pub(super) fn single(
        &mut self,
        bus: &mut impl Bus,
        op: u32,
        rn: usize,
        rd: usize,
        delta: u32,
    ) -> u32 {
        let pre = op & (1 << 24) != 0;
        let up = op & (1 << 23) != 0;
        let signed = op & (1 << 26) == 0;
        let byte = op & (1 << 22) != 0;
        let writeback = !pre || op & (1 << 21) != 0;
        let base = self.r[rn];
        let updated = if up {
            base.wrapping_add(delta)
        } else {
            base.wrapping_sub(delta)
        };
        let addr = if pre { updated } else { base };
        if op & (1 << 20) != 0 {
            self.r[rd] = if signed && op & 32 != 0 {
                // AICA register words expose a single 16-bit register; don't
                // split a read with side effects into two byte accesses.
                if addr & 0x80_0000 != 0 {
                    bus.read32(addr) as i16 as u32
                } else {
                    let aligned = addr & !1;
                    i16::from_le_bytes([bus.read8(aligned), bus.read8(aligned + 1)]) as u32
                }
            } else if signed {
                bus.read8(addr) as i8 as u32
            } else if byte {
                u32::from(bus.read8(addr))
            } else {
                read_word(bus, addr)
            };
            if writeback && rn != rd {
                self.r[rn] = updated;
            }
            if rd == 15 && !byte && !signed {
                self.pc = self.r[rd] & !3;
                6
            } else {
                4
            }
        } else {
            if pre && writeback {
                self.r[rn] = updated;
            }
            if byte {
                bus.write8(addr, self.r[rd] as u8);
            } else {
                write_word(bus, addr, self.r[rd]);
            }
            if !pre {
                self.r[rn] = updated;
            }
            3
        }
    }

    fn transfer_register(&mut self, index: usize, user: bool) -> &mut u32 {
        match index {
            8..=12 if user && self.bank == 1 => &mut self.other_high[index - 8],
            13..=14 if user && self.bank != 0 => &mut self.stacks[0][index - 13],
            _ => &mut self.r[index],
        }
    }

    pub(super) fn block(&mut self, bus: &mut impl Bus, op: u32, rn: usize, mut list: u32) -> u32 {
        let pre = op & (1 << 24) != 0;
        let up = op & (1 << 23) != 0;
        let special = op & (1 << 22) != 0;
        let writeback = op & (1 << 21) != 0;
        let load = op & (1 << 20) != 0;
        let load_pc = load && list & 0x8000 != 0;
        let user = special && !load_pc;
        let count = list.count_ones();
        let base = self.r[rn];
        let updated = if up {
            base.wrapping_add(4 * count)
        } else {
            base.wrapping_sub(4 * count)
        };
        let start = if up { base } else { updated };
        let mut addr = start.wrapping_add(if up == pre { 4 } else { 0 }) & !3;
        let load_writeback = writeback && list & (1 << rn) == 0;
        let mut first = true;
        while list != 0 {
            let index = list.trailing_zeros() as usize;
            list &= list - 1;
            let register = self.transfer_register(index, user);
            if load {
                *register = bus.read32(addr);
            } else {
                let value = if index == 15 {
                    register.wrapping_add(4)
                } else {
                    *register
                };
                bus.write32(addr, value);
                // If the base is not first in the list, STM stores the updated base.
                if first && writeback {
                    self.r[rn] = updated;
                }
            }
            first = false;
            addr = addr.wrapping_add(4);
        }
        if load && load_writeback {
            self.r[rn] = updated;
        }
        if load_pc {
            self.pc = self.r[15];
            if special {
                self.pc &= !3;
                self.set_status(self.saved[self.bank]);
            }
        }
        2 + 2 * count + u32::from(load_pc)
    }
}
