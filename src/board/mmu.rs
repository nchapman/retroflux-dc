//! SH7091 cache controller registers, address spaces and translation arrays.
use super::Fault;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Access {
    Read,
    Write,
    Fetch,
    Flush,
}

#[derive(Default, Clone, Copy)]
struct Entry {
    tag: u32,
    data: u32,
    assistance: u32,
}

crate::snapshot::record!(Entry {
    tag,
    data,
    assistance
});
crate::snapshot::record!(Mmu {
    privileged,
    registers,
    unified,
    instruction
});

impl Entry {
    fn offset_mask(self) -> u32 {
        match self.data & 0x90 {
            0 => 0x3ff,
            0x10 => 0xfff,
            0x80 => 0xffff,
            _ => 0xfffff,
        }
    }
    fn matches(self, addr: u32, asid: Option<u8>) -> bool {
        self.data & 0x100 != 0
            && (self.tag ^ addr) & !self.offset_mask() == 0
            && (self.data & 2 != 0 || asid.is_none_or(|id| id == self.tag as u8))
    }
    fn set_tag(&mut self, value: u32, unified: bool) {
        self.tag = value & 0xffff_fcff;
        self.data = (self.data & !0x100) | (value & 0x100);
        if unified {
            self.data = (self.data & !4) | ((value >> 7) & 4);
        }
    }
}

#[derive(Clone)]
pub(super) struct Mmu {
    pub(super) privileged: bool,
    registers: [u32; 16],
    unified: [Entry; 64],
    instruction: [Entry; 4],
}

impl Default for Mmu {
    fn default() -> Self {
        let mut registers = [0; 16];
        registers[12] = 0x0402_05c1;
        Self {
            privileged: true,
            registers,
            unified: [Entry::default(); 64],
            instruction: [Entry::default(); 4],
        }
    }
}

const PTEH: usize = 0;
const TEA: usize = 3;
const MMUCR: usize = 4;
const CCR: usize = 7;
/// Kept in a bit of MMUCR that hardware reserves, which the guest never sees:
/// an ordinary page has been mapped since translation was turned on, or
/// Windows CE turned it on.
const MAPPED: u32 = 2;

impl Mmu {
    pub(super) fn read(&self, offset: u32) -> u32 {
        let value = self.registers.get((offset / 4) as usize);
        let value = value.copied().unwrap_or(0);
        if offset == 0x10 {
            value & !MAPPED
        } else {
            value
        }
    }
    pub(super) fn write(&mut self, offset: u32, value: u32) {
        let mask = match offset {
            0 => 0xffff_fcff,
            4 => 0x1fff_fdff,
            8 | 12 => u32::MAX,
            0x10 => {
                if value & 4 != 0 {
                    for slot in self.unified.iter_mut().chain(&mut self.instruction) {
                        slot.data &= !0x100;
                    }
                }
                0xfcfc_ff01
            }
            0x14 | 0x18 => 255,
            0x1c => 0x81a7,
            0x20 => 0x3fc,
            0x24 | 0x28 => 0xfff,
            0x34 => 15,
            0x38 | 0x3c => 0x1c,
            _ => return,
        };
        let mut value = value & mask;
        if offset == 0x10 && value & 1 != 0 {
            value |= self.registers[MMUCR] & MAPPED;
        }
        self.registers[(offset / 4) as usize] = value;
    }
    pub(super) fn ocr_enabled(&self) -> bool {
        self.registers[CCR] & 32 != 0
    }
    pub(super) fn ocr_offset(&self, addr: u32) -> usize {
        let shift = if self.registers[CCR] & 128 != 0 {
            13
        } else {
            1
        };
        ((addr & 4095) | ((addr >> shift) & 4096)) as usize
    }
    pub(super) fn ldtlb(&mut self) -> Result<(), Fault> {
        if !self.privileged {
            return Err(Fault::Illegal);
        }
        let index = (self.registers[MMUCR] >> 10) & 63;
        self.unified[index as usize] = Entry {
            tag: self.registers[PTEH],
            data: self.registers[1],
            assistance: self.registers[13],
        };
        self.note_mapping(index as usize);
        Ok(())
    }
    fn asid(&self) -> Option<u8> {
        (!self.privileged || self.registers[MMUCR] & 0x100 == 0)
            .then_some(self.registers[PTEH] as u8)
    }
    pub(super) fn array(&self, addr: u32) -> u32 {
        let i = (addr >> 8) as usize;
        let unified = addr & 0x0400_0000 != 0;
        let entry = if unified {
            self.unified[i & 63]
        } else {
            self.instruction[i & 3]
        };
        if addr & 0x0100_0000 == 0 {
            let dirty = if unified { (entry.data & 4) << 7 } else { 0 };
            entry.tag | (entry.data & 256) | dirty
        } else if addr & 0x0080_0000 == 0 {
            entry.data
        } else {
            entry.assistance
        }
    }
    pub(super) fn write_array(&mut self, addr: u32, value: u32) {
        let i = (addr >> 8) as usize;
        let unified = addr & 0x0400_0000 != 0;
        if addr >> 24 == 0xf6 && addr & 128 != 0 {
            let asid = self.asid();
            for entry in self.unified.iter_mut().chain(&mut self.instruction) {
                if entry.matches(value, asid) {
                    entry.set_tag((value & 0x300) | entry.tag, true);
                }
            }
            return;
        }
        let entry = if unified {
            &mut self.unified[i & 63]
        } else {
            &mut self.instruction[i & 3]
        };
        if addr & 0x0100_0000 == 0 {
            entry.set_tag(value, unified);
        } else if addr & 0x0080_0000 == 0 {
            entry.data = value & 0x1fff_fdff;
        } else {
            entry.assistance = value & 15;
        }
        if unified {
            self.note_mapping(i & 63);
        }
    }

    fn lookup(&mut self, addr: u32, write: bool) -> Result<Entry, Fault> {
        let control = self.registers[MMUCR];
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::UtlbLookups, 1);
        let next = ((control >> 10) + 1) & 63;
        let boundary = (control >> 18) & 63;
        self.registers[MMUCR] = (control & !0xfc00) | if next == boundary { 0 } else { next << 10 };
        let asid = self.asid();
        let mut matches = self.unified.iter().filter(|e| e.matches(addr, asid));
        let entry = matches.next().ok_or(if write {
            Fault::TlbWrite
        } else {
            Fault::TlbRead
        })?;
        if matches.next().is_some() {
            return Err(Fault::Unsupported);
        }
        Ok(*entry)
    }

    fn fetch_entry(&mut self, addr: u32) -> Result<Entry, Fault> {
        // LRUI encodes the relative age of each pair of ITLB slots. A hit
        // changes only the three comparisons involving the accessed slot.
        const PAIRS: [u32; 4] = [0x38, 0x26, 0x15, 0x0b];
        const NEWEST: [u32; 4] = [0, 0x20, 0x14, 0x0b];
        let age = self.registers[MMUCR] >> 26;
        let index = if let Some(i) = self
            .instruction
            .iter()
            .position(|e| e.matches(addr, self.asid()))
        {
            i
        } else {
            let slot = (0..4)
                .find(|&i| (age ^ NEWEST[i]) & PAIRS[i] == PAIRS[i])
                .unwrap_or(0);
            self.instruction[slot] = self.lookup(addr, false)?;
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::ItlbFills, 1);
            slot
        };
        let age = (age & !PAIRS[index]) | NEWEST[index];
        self.registers[MMUCR] = (self.registers[MMUCR] & 0x03ff_ffff) | (age << 26);
        Ok(self.instruction[index])
    }

    /// Translate the address of code without a trace. `None` if that faults,
    /// or needs no TLB.
    pub(super) fn code_page(&self, addr: u32) -> Option<u32> {
        let mapped = addr < 0x7c00_0000 || addr >> 29 == 6 && self.privileged;
        if !mapped || !self.translating() {
            return None;
        }
        let asid = self.asid();
        let mut entries = self.instruction.iter().chain(&self.unified);
        let entry = entries.find(|e| e.matches(addr, asid))?;
        let mask = entry.offset_mask();
        (self.privileged || entry.data & 64 != 0).then_some((entry.data & !mask) | (addr & mask))
    }

    /// Flycast takes a guest to use translation once it maps a page other than
    /// a store queue's, or two that some games map without needing them.
    fn note_mapping(&mut self, index: usize) {
        let Entry { tag, data, .. } = self.unified[index];
        let ordinary = tag >> 26 != 0x38 && !matches!(tag >> 10, 0x3_0000 | 0x3_0040);
        if self.translating() && data & 0x100 != 0 && ordinary {
            self.set_mapped();
        }
    }

    pub(super) fn set_mapped(&mut self) {
        self.registers[MMUCR] |= MAPPED;
    }

    /// Whether memory operations take longer, for the pages they go through.
    #[inline(always)]
    pub(super) fn mapped(&self) -> bool {
        self.registers[MMUCR] & MAPPED != 0
    }

    pub(super) fn translating(&self) -> bool {
        self.registers[MMUCR] & 1 != 0
    }

    pub(super) fn translate(
        &mut self,
        addr: u32,
        size: usize,
        access: Access,
    ) -> Result<u32, Fault> {
        let result = self.resolve(addr, size, access);
        if result.is_err() {
            self.registers[TEA] = addr;
            self.registers[PTEH] = (addr & !1023) | (self.registers[PTEH] & 255);
        }
        result
    }
    fn resolve(&mut self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let write = access == Access::Write;
        let bad = if write { Fault::Write } else { Fault::Read };
        let queue = addr >> 26 == 0x38 && (write || access == Access::Flush);
        let control = self.registers[MMUCR];
        if addr as usize & (size - 1) != 0 || (queue && size != 4) {
            return Err(bad);
        }
        if !self.privileged && addr >> 31 != 0 && (!queue || control & 512 != 0) {
            return Err(bad);
        }
        if queue {
            if control & 1 == 0 {
                let area = self.registers[14 + ((addr >> 5) & 1) as usize] << 24;
                return Ok(if write {
                    addr
                } else {
                    area | (addr & 0x03ff_ffe0)
                });
            }
        } else {
            match addr >> 29 {
                7 if access == Access::Fetch => return Err(bad),
                7 => return Ok(addr),
                3 if addr >= 0x7c00_0000 => return Ok(addr),
                4 | 5 => return Ok(addr & 0x1fff_ffff),
                _ if control & 1 == 0 => return Ok(addr & 0x1fff_ffff),
                _ => (),
            }
        }
        let entry = if access == Access::Fetch {
            self.fetch_entry(addr)?
        } else {
            self.lookup(addr, write)?
        };
        if (!self.privileged && entry.data & 64 == 0) || (write && entry.data & 32 == 0) {
            return Err(if write {
                Fault::ProtectionWrite
            } else {
                Fault::ProtectionRead
            });
        }
        if write && entry.data & 4 == 0 {
            return Err(Fault::InitialWrite);
        }
        if queue && write {
            return Ok(addr);
        }
        let mask = entry.offset_mask();
        let phys = (entry.data & !mask) | (addr & mask);
        Ok(if phys >= 0x1c00_0000 {
            phys | 0xe000_0000
        } else {
            phys
        })
    }
}
