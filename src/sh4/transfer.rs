//! SH-4 memory transfers. Behavioral reference: Flycast 6c97987 (flyinghead
//! and contributors, derived from Reicast, GPL v2), core/hw/sh4/{sh4_opcode_list.cpp,
//! interpr/sh4_opcodes.cpp, interpr/sh4_interpreter.cpp}. No separate file notices.

use super::{Bus, Cpu, Fault};
use Width::{Byte, Long, Word};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
enum Width {
    Byte = 1,
    Word = 2,
    Long = 4,
}

impl Width {
    fn read(self, bus: &mut impl Bus, addr: u32) -> Result<u32, Fault> {
        match self {
            Byte => Ok(bus.read8(addr)? as i8 as u32),
            Word => Ok(bus.read16(addr)? as i16 as u32),
            Long => bus.read32(addr),
        }
    }

    fn store(self, bus: &mut impl Bus, addr: u32, value: u32) -> Result<bool, Fault> {
        match self {
            Byte => bus.write8(addr, value as u8)?,
            Word => bus.write16(addr, value as u16)?,
            Long => bus.write32(addr, value)?,
        }
        Ok(true)
    }
}

impl Cpu {
    #[retroflux_cpu::decoder(16, identify = transfer_name)]
    pub(super) fn transfer(&mut self, op: u16, bus: &mut impl Bus) -> Result<bool, Fault> {
        let r0 = self.r[0];
        let indexed = self.gbr.wrapping_add(r0);
        let pc = self.pc.wrapping_add(2);
        match op {
            StoreIndexedB("0000 n:r4 m:r4 0100") => {
                Byte.store(bus, self.r[n].wrapping_add(r0), self.r[m])
            }
            StoreIndexedW("0000 n:r4 m:r4 0101") => {
                Word.store(bus, self.r[n].wrapping_add(r0), self.r[m])
            }
            StoreIndexedL("0000 n:r4 m:r4 0110") => {
                Long.store(bus, self.r[n].wrapping_add(r0), self.r[m])
            }
            LoadIndexedB("0000 n:r4 m:r4 1100") => {
                self.load_mem(bus, Byte, n, self.r[m].wrapping_add(r0))
            }
            LoadIndexedW("0000 n:r4 m:r4 1101") => {
                self.load_mem(bus, Word, n, self.r[m].wrapping_add(r0))
            }
            LoadIndexedL("0000 n:r4 m:r4 1110") => {
                self.load_mem(bus, Long, n, self.r[m].wrapping_add(r0))
            }

            StoreB("0010 n:r4 m:r4 0000") => Byte.store(bus, self.r[n], self.r[m]),
            StoreW("0010 n:r4 m:r4 0001") => Word.store(bus, self.r[n], self.r[m]),
            StoreL("0010 n:r4 m:r4 0010") => Long.store(bus, self.r[n], self.r[m]),
            LoadB("0110 n:r4 m:r4 0000") => self.load_mem(bus, Byte, n, self.r[m]),
            LoadW("0110 n:r4 m:r4 0001") => self.load_mem(bus, Word, n, self.r[m]),
            LoadL("0110 n:r4 m:r4 0010") => self.load_mem(bus, Long, n, self.r[m]),

            StorePreB("0010 n:r4 m:r4 0100") => self.store_pre(bus, Byte, n, m),
            StorePreW("0010 n:r4 m:r4 0101") => self.store_pre(bus, Word, n, m),
            StorePreL("0010 n:r4 m:r4 0110") => self.store_pre(bus, Long, n, m),
            LoadPostB("0110 n:r4 m:r4 0100") => self.load_post(bus, Byte, n, m),
            LoadPostW("0110 n:r4 m:r4 0101") => self.load_post(bus, Word, n, m),
            LoadPostL("0110 n:r4 m:r4 0110") => self.load_post(bus, Long, n, m),

            StoreDispB("1000 0000 n:r4 d:u4") => Byte.store(bus, self.r[n].wrapping_add(d), r0),
            StoreDispW("1000 0001 n:r4 d:u4") => Word.store(bus, self.r[n].wrapping_add(d * 2), r0),
            StoreDispL("0001 n:r4 m:r4 d:u4") => {
                Long.store(bus, self.r[n].wrapping_add(d * 4), self.r[m])
            }
            LoadDispB("1000 0100 m:r4 d:u4") => {
                self.load_mem(bus, Byte, 0, self.r[m].wrapping_add(d))
            }
            LoadDispW("1000 0101 m:r4 d:u4") => {
                self.load_mem(bus, Word, 0, self.r[m].wrapping_add(d * 2))
            }
            LoadDispL("0101 n:r4 m:r4 d:u4") => {
                self.load_mem(bus, Long, n, self.r[m].wrapping_add(d * 4))
            }

            StoreGbrB("1100 0000 d:u8") => Byte.store(bus, self.gbr.wrapping_add(d), r0),
            StoreGbrW("1100 0001 d:u8") => Word.store(bus, self.gbr.wrapping_add(d * 2), r0),
            StoreGbrL("1100 0010 d:u8") => Long.store(bus, self.gbr.wrapping_add(d * 4), r0),
            LoadGbrB("1100 0100 d:u8") => self.load_mem(bus, Byte, 0, self.gbr.wrapping_add(d)),
            LoadGbrW("1100 0101 d:u8") => self.load_mem(bus, Word, 0, self.gbr.wrapping_add(d * 2)),
            LoadGbrL("1100 0110 d:u8") => self.load_mem(bus, Long, 0, self.gbr.wrapping_add(d * 4)),
            LoadPcW("1001 n:r4 d:u8") => self.load_mem(bus, Word, n, pc.wrapping_add(d * 2)),
            LoadPcL("1101 n:r4 d:u8") => self.load_mem(bus, Long, n, (pc & !3).wrapping_add(d * 4)),
            Mova("1100 0111 d:u8") => {
                self.r[0] = (pc & !3).wrapping_add(d * 4);
                Ok(true)
            }

            TstB("1100 1100 mask:b8") => {
                let zero = bus.read8(indexed)? & mask == 0;
                self.sr = (self.sr & !1) | u32::from(zero);
                Ok(true)
            }
            AndB("1100 1101 mask:b8") => {
                let value = bus.read8(indexed)? & mask;
                bus.write8(indexed, value)?;
                Ok(true)
            }
            XorB("1100 1110 mask:b8") => {
                let value = bus.read8(indexed)? ^ mask;
                bus.write8(indexed, value)?;
                Ok(true)
            }
            OrB("1100 1111 mask:b8") => {
                let value = bus.read8(indexed)? | mask;
                bus.write8(indexed, value)?;
                Ok(true)
            }
            TasB("0100 n:r4 0001 1011") => {
                let value = bus.read8(self.r[n])?;
                bus.write8(self.r[n], value | 0x80)?;
                self.sr = (self.sr & !1) | u32::from(value == 0);
                Ok(true)
            }
            // Flycast reads Rm first for MAC.L, but Rn first for MAC.W.
            MacL("0000 n:r4 m:r4 1111") => self.mac_mem(bus, Long, m, n),
            MacW("0100 n:r4 m:r4 1111") => self.mac_mem(bus, Word, n, m),
            _ => Ok(false),
        }
    }

    fn load_mem(
        &mut self,
        bus: &mut impl Bus,
        width: Width,
        n: usize,
        addr: u32,
    ) -> Result<bool, Fault> {
        self.r[n] = width.read(bus, addr)?;
        Ok(true)
    }

    fn store_pre(
        &mut self,
        bus: &mut impl Bus,
        width: Width,
        n: usize,
        m: usize,
    ) -> Result<bool, Fault> {
        let addr = self.r[n].wrapping_sub(width as u32);
        width.store(bus, addr, self.r[m])?;
        self.r[n] = addr;
        Ok(true)
    }

    fn load_post(
        &mut self,
        bus: &mut impl Bus,
        width: Width,
        n: usize,
        m: usize,
    ) -> Result<bool, Fault> {
        self.r[n] = width.read(bus, self.r[m])?;
        if m != n {
            self.r[m] = self.r[m].wrapping_add(width as u32);
        }
        Ok(true)
    }

    fn mac_mem(
        &mut self,
        bus: &mut impl Bus,
        width: Width,
        first: usize,
        second: usize,
    ) -> Result<bool, Fault> {
        // Defer both increments until both reads succeed, even for a shared pointer.
        let step = width as u32;
        let next = self.r[first].wrapping_add(step);
        let addr = if first == second {
            next
        } else {
            self.r[second]
        };
        let lhs = width.read(bus, self.r[first])? as i32 as i64;
        let rhs = width.read(bus, addr)? as i32 as i64;
        self.r[first] = next;
        self.r[second] = addr.wrapping_add(step);

        let product = lhs * rhs;
        let acc = (i64::from(self.mach) << 32) | i64::from(self.macl);
        // The pinned interpreter only implements S=0. In saturation mode
        // MAC.W leaves MACH untouched; MAC.L uses a signed 48-bit accumulator.
        let result = match (self.sr & 2, width) {
            (2, Word) => {
                self.macl = (self.macl as i32).saturating_add(product as i32) as u32;
                return Ok(true);
            }
            (2, Long) => ((acc << 16 >> 16) + product).clamp(-(1 << 47), (1 << 47) - 1),
            _ => acc.wrapping_add(product),
        };
        self.mach = (result >> 32) as u32;
        self.macl = result as u32;
        Ok(true)
    }
}
