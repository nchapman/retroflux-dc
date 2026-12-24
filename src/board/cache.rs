//! Direct-mapped 16 KiB operand and 8 KiB instruction caches. Reference:
//! Flycast 6c97987 core/hw/sh4/sh4_cache.h (Copyright 2020 flyinghead,
//! GPL-2.0-or-later), and core/hw/sh4/interpr/sh4_opcodes.cpp.
use super::{Access, Board, Fault, get, put};

pub(crate) const TAG: u32 = 0x1fff_fc00;
pub(crate) const VALID: u32 = 1;
pub(crate) const DIRTY: u32 = 2;
pub(crate) const INSTRUCTIONS: usize = 512;
const LINES: usize = INSTRUCTIONS + 256;

#[derive(Clone)]
pub(crate) struct Caches {
    pub(crate) tags: Box<[u32; LINES]>,
    pub(crate) data: Box<[[u8; 32]; LINES]>,
}

impl Default for Caches {
    fn default() -> Self {
        Self {
            tags: Box::new([0u32; LINES]),
            data: Box::new([[0u8; 32]; LINES]),
        }
    }
}

// Preserve exact snapshot wire format: fixed-length slice of 768 (u32, [u8; 32]) entries.
impl crate::snapshot::Field for Caches {
    fn size(&self) -> usize {
        LINES * (4 + 32)
    }

    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        for i in 0..LINES {
            w.write(&self.tags[i])?;
            w.write(&self.data[i])?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        for i in 0..LINES {
            self.tags[i] = r.read()?;
            self.data[i] = r.read()?;
        }
        Ok(())
    }
}

impl Caches {
    pub(crate) fn index(&self, ccr: u32, addr: u32, policy: u32, access: Access) -> Option<usize> {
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
    #[inline(always)]
    pub(crate) fn hit(&self, index: usize, phys: u32) -> bool {
        self.tags[index] & (TAG | VALID) == (phys & TAG) | VALID
    }
    pub(super) fn invalidate(&mut self, ccr: u32) {
        if ccr & 8 != 0 {
            for tag in &mut self.tags[..INSTRUCTIONS] {
                *tag &= TAG;
            }
        }
        if ccr & 0x800 != 0 {
            for tag in &mut self.tags[INSTRUCTIONS..] {
                *tag &= TAG;
            }
        }
    }
    #[inline(always)]
    pub(super) fn read(&self, index: usize, phys: u32, size: usize) -> u32 {
        get(&self.data[index], (phys & 31) as usize, size)
    }
    #[inline(always)]
    pub(super) fn write(&mut self, index: usize, phys: u32, size: usize, value: u32, dirty: bool) {
        put(&mut self.data[index], (phys & 31) as usize, size, value);
        if dirty {
            self.tags[index] |= DIRTY;
        }
    }
    pub(super) fn array(&self, addr: u32) -> u32 {
        let index = array_index(addr);
        if addr & 0x0100_0000 != 0 {
            self.read(index, addr & !3, 4)
        } else {
            self.tags[index]
        }
    }
}

fn array_index(addr: u32) -> usize {
    let index = addr as usize >> 5;
    if matches!(addr >> 24, 0xf0 | 0xf1) {
        INSTRUCTIONS + (index & 255)
    } else {
        index & 511
    }
}

/// Recently used operand cache lines, by line index. Each entry is the line's
/// virtual base, so one comparison covers the address range, the tag and, as
/// the base has no low bits, the access alignment.
pub(super) struct Hits(Box<[u32; INSTRUCTIONS]>);

impl Default for Hits {
    fn default() -> Self {
        Self(Box::new([Self::NONE; INSTRUCTIONS]))
    }
}

impl Hits {
    // An access never compares equal to this: its offset bits are masked off.
    const NONE: u32 = u32::MAX;

    /// The offset in line `index` of an aligned access of `size` bytes.
    #[inline(always)]
    pub(super) fn find(&self, index: usize, addr: u32, size: u32) -> Option<usize> {
        let offset = addr & (32 - size);
        (self.0[index & (INSTRUCTIONS - 1)] == addr - offset).then_some(offset as usize)
    }

    fn insert(&mut self, addr: u32, index: usize) {
        self.0[index & (INSTRUCTIONS - 1)] = addr & !31;
    }

    fn remove(&mut self, index: usize) {
        if index < INSTRUCTIONS {
            self.0[index] = Self::NONE;
        }
    }
}

// A one-line shortcut for repeated fetches from directly mapped, cached
// main RAM, plus what the static block cache needs to notice changed code.
pub(super) struct FetchLine {
    base: u32,
    bytes: [u8; 32],
    pub(crate) global_epoch: u32,
    pub(crate) fast_ocache: u8,
    // Brings the address bit that picks the operand cache half to bit 8.
    half_shift: u8,
    // Operand cache hits by virtual address, for plain mapped copy-back
    // accesses. `writes` holds only lines that are already dirty.
    pub(super) reads: Hits,
    pub(super) writes: Hits,
    // Whether a cached line may hold device registers. Its writeback is a
    // device access that no instruction shows in advance.
    pub(super) device_lines: bool,
    // One bit per aligned longword, grouped by the operand writeback unit.
    code_words: Box<[u8]>,
}

impl Default for FetchLine {
    fn default() -> Self {
        Self {
            base: u32::MAX,
            bytes: [0; 32],
            global_epoch: 1,
            fast_ocache: 0,
            half_shift: 5,
            reads: Hits::default(),
            writes: Hits::default(),
            device_lines: true,
            code_words: vec![0; 0x100_0000 / 32].into_boxed_slice(),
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
    /// The operand line that `addr` maps to while `fast_ocache` is set.
    #[inline(always)]
    pub(super) fn operand_line(&self, addr: u32) -> usize {
        (addr >> 5 & 255 | addr >> (self.half_shift & 31) & 256) as usize
    }
    pub(super) fn clear_last(&mut self) {
        self.base = u32::MAX;
    }

    pub(super) fn invalidate(&mut self) {
        self.base = u32::MAX;
        self.global_epoch = self.global_epoch.wrapping_add(1).max(1);
        self.code_words.fill(0);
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
    #[inline(always)]
    pub(crate) fn mark_code_word(&mut self, addr: u32) {
        let offset = addr as usize & 0xff_ffff;
        self.fetch_line.code_words[offset >> 5] |= 1 << ((offset >> 2) & 7);
    }

    #[inline(always)]
    pub(super) fn is_code_word(&self, offset: usize) -> bool {
        self.fetch_line.code_words[offset >> 5] & (1 << ((offset >> 2) & 7)) != 0
    }

    /// Resolve `addr` to a RAM physical address when MMU is off and `addr` is in
    /// P0/P1/P2 main RAM (`0x0c00_0000..=0x0fff_ffff`). Works whether I-cache is ON or OFF!
    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn code_ram_phys(&self, addr: u32) -> Option<u32> {
        if addr & 1 != 0 || self.mmu.read(0x10) & 1 != 0 || addr >= 0xc000_0000 {
            return None;
        }
        // Only a fetch can raise the address error. Changing mode drops every
        // block, so none decoded with privilege outlives it.
        if addr >= 0x8000_0000 && !self.mmu.privileged {
            return None;
        }
        let phys = addr & 0x1fff_ffff;
        if !matches!(phys >> 24, 0x0c..=0x0f) {
            return None;
        }
        Some(phys)
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn fetch_ram_word(&mut self, addr: u32) -> Option<u16> {
        let phys = self.code_ram_phys(addr)?;
        let ccr = self.mmu.ccr();
        if ccr & 0x100 != 0 && (addr >> 29) != 5 {
            let line = self.caches.index(ccr, addr, 8, Access::Fetch)?;
            // Decoding must not change guest state. Only a retired fetch or a
            // threaded I-cache touch may bring a missing line into the cache.
            let word = self.ram_opcode(phys);
            // An incoherent line can be refilled without any RAM write to
            // drop the block. Leave its code to single steps.
            if self.caches.hit(line, phys) && self.caches.read(line, phys, 2) as u16 != word {
                return None;
            }
            self.mark_code_word(phys);
            return Some(word);
        }
        self.mark_code_word(phys);
        Some(self.ram_opcode(phys))
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn icache_enabled(&self) -> bool {
        self.mmu.ccr() & 0x100 != 0
    }

    #[inline(always)]
    pub(crate) fn global_code_epoch(&self) -> u32 {
        self.fetch_line.global_epoch
    }

    /// The line that an instruction at `addr` occupies when it is cached.
    pub(crate) fn icache_line(&self, addr: u32) -> Option<u8> {
        let index = self.caches.index(self.mmu.ccr(), addr, 8, Access::Fetch)?;
        Some((index - INSTRUCTIONS) as u8)
    }

    /// The instruction cache holds something other than RAM for `addr`, and
    /// may drop it without any write to notice.
    pub(crate) fn is_stale_code(&self, addr: u32) -> bool {
        crate::sh4::Bus::peek_code(self, addr)
            .is_some_and(|word| word != self.ram_opcode(addr & 0x1fff_ffff))
    }

    /// Forget decoded code if a device wrote over any of it.
    pub(super) fn device_wrote(&mut self, start: u32, len: u32) {
        let first = start & !3;
        let mut words = (first..start.saturating_add(len)).step_by(4);
        if words.any(|addr| self.is_code_word(addr as usize & 0xff_ffff)) {
            self.fetch_line.invalidate();
        }
    }

    #[inline(always)]
    pub(crate) fn icache_tag_matches(&self, line: u8, phys: u32) -> bool {
        let idx = INSTRUCTIONS + usize::from(line);
        let tag = self.caches.tags[idx];
        (tag & VALID != 0) && ((tag ^ phys) & TAG == 0)
    }

    /// The control bits that decide how an operand access finds its line:
    /// address translation, and CCR's operand cache enable, write policies,
    /// RAM mode and index mode.
    pub(super) fn operand_control(&self) -> (u32, u32) {
        (self.mmu.read(0x10) & 1, self.mmu.ccr() & 0xa7)
    }

    pub(crate) fn refresh_fast_ocache(&mut self) {
        let ccr = self.mmu.ccr();
        let mode = if self.mmu.privileged
            && self.mmu.read(0x10) & 1 == 0
            && (ccr & (1 | 2 | 4 | 32)) == (1 | 4)
        {
            if ccr & 0x80 == 0 { 1 } else { 2 }
        } else {
            0
        };
        self.fetch_line.fast_ocache = mode;
        self.fetch_line.half_shift = if mode == 2 { 25 - 8 } else { 5 };
        self.fetch_line.reads.0.fill(Hits::NONE);
        self.fetch_line.writes.0.fill(Hits::NONE);
    }

    /// Let the next access to a present operand line skip the lookup.
    #[inline]
    pub(super) fn remember_line(&mut self, index: usize, addr: u32, dirty: bool) {
        if self.fetch_line.fast_ocache == 0 || (addr >= 0x7c00_0000 && addr >> 29 != 4) {
            return;
        }
        self.fetch_line.reads.insert(addr, index);
        if dirty {
            self.fetch_line.writes.insert(addr, index);
        }
    }

    fn forget_line(&mut self, index: usize) {
        self.fetch_line.reads.remove(index);
        self.fetch_line.writes.remove(index);
    }

    /// Fill the I-cache line for `phys` and return its 32 bytes.
    #[inline]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn fill_icache_line(&mut self, line: u8, phys: u32) -> [u8; 32] {
        *self.fill(INSTRUCTIONS + usize::from(line), phys)
    }

    #[inline(never)]
    pub(super) fn fetch_miss(&mut self, addr: u32) -> Result<u16, Fault> {
        // Even a translated fetch can evict the line behind the shortcut.
        self.fetch_line.base = u32::MAX;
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
        let tag = self.caches.tags[index];
        if tag & (VALID | DIRTY) != VALID | DIRTY || (self.mmu.ocr_enabled() && index & 128 != 0) {
            return;
        }
        let base = (tag & TAG) | ((index as u32 & 31) << 5);
        self.caches.tags[index] &= !DIRTY;
        self.fetch_line.writes.remove(index);
        let data = self.caches.data[index];
        if matches!(base >> 24, 0x0c..=0x0f) {
            // A dirty operand line can contain unchanged instructions alongside
            // modified data. Only changed code words invalidate decoded blocks.
            let offset = base as usize & 0xff_ffe0;
            let mut mask = self.fetch_line.code_words[offset >> 5];
            let ram = &mut self.ram[offset..offset + 32];
            while mask != 0 {
                let i = mask.trailing_zeros() as usize * 4;
                if ram[i..i + 4] != data[i..i + 4] {
                    self.fetch_line.invalidate();
                    break;
                }
                mask &= mask - 1;
            }
            ram.copy_from_slice(&data);
            return;
        }
        // Device writes must still be issued in order.
        for (i, bytes) in data.as_chunks::<4>().0.iter().enumerate() {
            self.store(base + i as u32 * 4, 4, u32::from_le_bytes(*bytes));
        }
    }
    pub(super) fn read_cached(&mut self, index: usize, phys: u32, size: usize) -> u32 {
        get(self.fill(index, phys), (phys & 31) as usize, size)
    }
    // Return the line we just checked so hits need no second lookup. Keep
    // eviction and device dispatch out of the instruction fetch hot path.
    #[inline]
    pub(super) fn fill(&mut self, index: usize, phys: u32) -> &[u8; 32] {
        if self.caches.hit(index, phys) {
            return &self.caches.data[index];
        }
        self.refill(index, phys)
    }
    #[inline(never)]
    fn refill(&mut self, index: usize, phys: u32) -> &[u8; 32] {
        if index < INSTRUCTIONS {
            self.write_back(index);
        } else {
            self.fetch_line.base = u32::MAX;
        }
        self.forget_line(index);
        self.caches.tags[index] = (phys & TAG) | VALID;
        if matches!(phys >> 24, 0x0c..=0x0f) {
            // Aligned lines cannot straddle the 16 MiB RAM mirror.
            let base = phys as usize & 0xff_ffe0;
            self.caches.data[index].copy_from_slice(&self.ram[base..base + 32]);
        } else {
            self.fetch_line.device_lines = true;
            // Device reads may have side effects; preserve word order.
            for i in 0..8 {
                let word = self.load((phys & !31) + i as u32 * 4, 4).to_le_bytes();
                self.caches.data[index][i * 4..i * 4 + 4].copy_from_slice(&word);
            }
        }
        &self.caches.data[index]
    }
    /// Whether an operand line's writeback could reach a device register.
    pub(super) fn holds_device_lines(&mut self) -> bool {
        if self.fetch_line.device_lines {
            self.fetch_line.device_lines = self.caches.tags[..INSTRUCTIONS]
                .iter()
                .any(|tag| tag & VALID != 0 && super::ahead::needs_clock(tag & TAG, Some(0)));
        }
        self.fetch_line.device_lines
    }
    pub(super) fn prefetch(&mut self, addr: u32) -> Result<(), Fault> {
        // A speculative miss must not set TEA or disturb the exception VPN.
        if let Ok((phys, policy)) = self.mmu.resolve(addr & !31, 1, Access::Read)
            && let Some(index) = self
                .caches
                .index(self.mmu.ccr(), addr, policy, Access::Read)
        {
            self.sync(phys, None)?;
            self.fill(index, phys);
        }
        Ok(())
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
                self.caches.tags[index] &= TAG;
                self.forget_line(index);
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
        self.fetch_line.device_lines = true;
        self.caches.tags[index] = tag | flags;
        self.forget_line(index);
        Ok(())
    }
}
