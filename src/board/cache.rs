//! Direct-mapped 16 KiB operand and 8 KiB instruction caches. Reference:
//! Flycast 6c97987 core/hw/sh4/sh4_cache.h (Copyright 2020 flyinghead,
//! GPL-2.0-or-later), and core/hw/sh4/interpr/sh4_opcodes.cpp.
use super::{Access, Board, Fault, get, put};

const TAG: u32 = 0x1fff_fc00;
const VALID: u32 = 1;
const DIRTY: u32 = 2;
const INSTRUCTIONS: usize = 512;

#[derive(Clone, Copy, Default)]
struct Line {
    address: u32,
    data: [u8; 32],
}

#[derive(Clone)]
pub(super) struct Caches(Box<[Line]>);
crate::snapshot::record!(Line { address, data });
crate::snapshot::record!(Caches {0} skip {..});

impl Default for Caches {
    fn default() -> Self {
        Self(vec![Line::default(); INSTRUCTIONS + 256].into_boxed_slice())
    }
}

impl Caches {
    pub(super) fn index(&self, ccr: u32, addr: u32, policy: u32, access: Access) -> Option<usize> {
        let fetch = access == Access::Fetch;
        let enable = if fetch { 0x100 } else { 1 };
        if ccr & enable == 0 || policy & 8 == 0 || matches!(addr >> 29, 5 | 7) {
            return None;
        }
        let mut index = (addr as usize >> 5) & if fetch { 255 } else { 511 };
        // In index mode the most significant set bit comes from VA[25].
        if ccr & if fetch { 0x8000 } else { 0x80 } != 0 {
            let high = if fetch { 128 } else { 256 };
            index = (index & !high) | if addr & (1 << 25) != 0 { high } else { 0 };
        }
        if fetch {
            index += INSTRUCTIONS;
        } else if ccr & 32 != 0 {
            index &= !128;
        }
        Some(index)
    }
    pub(super) fn hit(&self, index: usize, phys: u32) -> bool {
        self.0[index].address & (TAG | VALID) == (phys & TAG) | VALID
    }
    pub(super) fn invalidate(&mut self, ccr: u32) {
        if ccr & 8 != 0 {
            for line in &mut self.0[..INSTRUCTIONS] {
                line.address &= TAG;
            }
        }
        if ccr & 0x800 != 0 {
            for line in &mut self.0[INSTRUCTIONS..] {
                line.address &= TAG;
            }
        }
    }
    pub(super) fn read(&self, index: usize, phys: u32, size: usize) -> u32 {
        get(&self.0[index].data, (phys & 31) as usize, size)
    }
    pub(super) fn write(&mut self, index: usize, phys: u32, size: usize, value: u32, dirty: bool) {
        let line = &mut self.0[index];
        put(&mut line.data, (phys & 31) as usize, size, value);
        if dirty {
            line.address |= DIRTY;
        }
    }
    pub(super) fn array(&self, addr: u32) -> u32 {
        let index = array_index(addr);
        if addr & 0x0100_0000 != 0 {
            self.read(index, addr & !3, 4)
        } else {
            self.0[index].address
        }
    }
}

fn array_index(addr: u32) -> usize {
    let index = (addr >> 5) as usize;
    if addr & 0x0400_0000 != 0 {
        index & 511
    } else {
        INSTRUCTIONS + (index & 255)
    }
}

// A one-line shortcut for repeated fetches from directly mapped, cached
// main RAM. No extra bus reads: copy only the line that the emulated
// I-cache has already filled. Operand writes must NOT refresh this copy.
pub(super) struct FetchLine {
    base: u32,
    bytes: [u8; 32],
}

impl Default for FetchLine {
    fn default() -> Self {
        Self {
            base: u32::MAX,
            bytes: [0; 32],
        }
    }
}

// State restore loads into a clone. Never carry this derived view across
// that boundary; the serialized cache lines are the source of truth.
impl Clone for FetchLine {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl FetchLine {
    pub(super) fn invalidate(&mut self) {
        self.base = u32::MAX;
    }

    #[inline(always)]
    pub(super) fn get(&self, addr: u32) -> Option<u16> {
        // Keep bit zero in the comparison so odd addresses still fault.
        (addr & !0x1e == self.base).then(|| self.word(addr))
    }

    fn word(&self, addr: u32) -> u16 {
        u16::from_le_bytes(self.bytes.as_chunks::<2>().0[(addr as usize >> 1) & 15])
    }
}

impl Board {
    #[inline(never)]
    pub(super) fn fetch_miss(&mut self, addr: u32) -> Result<u16, Fault> {
        // Even a translated fetch can evict the line behind the shortcut.
        self.fetch_line.invalidate();
        let phys = addr & 0x1fff_ffff;
        if phys & 0x1c00_0001 == 0x0c00_0000 && self.direct_mapping(addr) {
            if let Some(index) = self.caches.index(self.mmu.ccr(), addr, 8, Access::Fetch) {
                self.fetch_line.bytes = *self.fill(index, phys);
                self.fetch_line.base = addr & !31;
                return Ok(self.fetch_line.word(addr));
            }
            return Ok(self.ram_opcode(phys));
        }
        Ok(self.read(addr, 2, Access::Fetch)? as u16)
    }

    fn write_back(&mut self, index: usize) {
        let line = self.caches.0[index];
        if line.address & 3 != 3 || self.mmu.ocr_enabled() && index & 128 != 0 {
            return;
        }
        let base = (line.address & TAG) | ((index as u32 & 31) << 5);
        self.caches.0[index].address &= !DIRTY;
        for (i, bytes) in line.data.as_chunks::<4>().0.iter().enumerate() {
            self.store(base + i as u32 * 4, 4, u32::from_le_bytes(*bytes));
        }
    }
    #[inline]
    pub(super) fn read_cached(&mut self, index: usize, phys: u32, size: usize) -> u32 {
        get(self.fill(index, phys), (phys & 31) as usize, size)
    }
    // Return the line we just checked so hits need no second lookup. Keep
    // eviction and device dispatch out of the instruction fetch hot path.
    #[inline]
    pub(super) fn fill(&mut self, index: usize, phys: u32) -> &[u8; 32] {
        if self.caches.hit(index, phys) {
            &self.caches.0[index].data
        } else {
            self.refill(index, phys)
        }
    }
    #[inline(never)]
    fn refill(&mut self, index: usize, phys: u32) -> &[u8; 32] {
        self.write_back(index);
        let mut line = Line {
            address: (phys & TAG) | VALID,
            ..Line::default()
        };
        if matches!(phys >> 24, 0x0c..=0x0f) {
            // Aligned lines cannot straddle the 16 MiB RAM mirror.
            let base = phys as usize & 0xff_ffe0;
            line.data.copy_from_slice(&self.ram[base..base + 32]);
        } else {
            // Device reads may have side effects; preserve word order.
            for (i, bytes) in line.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *bytes = self.load((phys & !31) + i as u32 * 4, 4).to_le_bytes();
            }
        }
        self.caches.0[index] = line;
        &self.caches.0[index].data
    }
    pub(super) fn prefetch(&mut self, addr: u32) {
        // A speculative miss must not set TEA or disturb the exception VPN.
        if let Ok((phys, policy)) = self.mmu.resolve(addr & !31, 1, Access::Read)
            && let Some(index) = self
                .caches
                .index(self.mmu.ccr(), addr, policy, Access::Read)
        {
            self.fill(index, phys);
        }
    }
    pub(super) fn maintain(&mut self, op: u8, addr: u32) -> Result<(), Fault> {
        let (phys, policy) = self.mmu.translate(addr, 1, Access::Write)?;
        if let Some(index) = self
            .caches
            .index(self.mmu.ccr(), addr, policy, Access::Write)
            && self.caches.hit(index, phys)
        {
            if op != 0x93 {
                self.write_back(index);
            }
            if op != 0xb3 {
                self.caches.0[index].address &= TAG;
            }
        }
        Ok(())
    }
    pub(super) fn write_cache_array(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        let index = array_index(addr);
        let instruction = index >= INSTRUCTIONS;
        if instruction {
            self.fetch_line.invalidate();
        }
        if addr & 0x0100_0000 != 0 {
            self.caches.write(index, addr & !3, 4, value, false);
            return Ok(());
        }
        let associative = addr & 8 != 0;
        let tag = if associative {
            let access = if instruction {
                Access::Fetch
            } else {
                Access::Read
            };
            let phys = match self.mmu.resolve(value & !1023, 1, access) {
                Ok((phys, _)) => phys,
                Err(Fault::TlbRead) => return Ok(()),
                Err(e) => return Err(e),
            };
            if !self.caches.hit(index, phys) {
                return Ok(());
            }
            phys & TAG
        } else {
            value & TAG
        };
        if !instruction && (!associative || value & 3 != 0) {
            self.write_back(index);
        }
        let flags = value & if instruction { 1 } else { 3 };
        self.caches.0[index].address = tag | flags;
        Ok(())
    }
}
