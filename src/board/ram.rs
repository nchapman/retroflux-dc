//! Direct access to main RAM, and what decoded code needs to know about writes
//! to it. As in Flycast 6c97987, core/hw/sh4/interpr/sh4_opcodes.cpp built
//! without `STRICT_MODE`, memory is coherent: the operand and instruction
//! caches hold nothing, so an access reaches RAM whatever CCR says and OCBI,
//! OCBP and OCBWB write nothing back. On-chip RAM and store queues remain.
use super::{Board, Bus, Fault};
use crate::sh4::{CODE_PAGE, FOLLOWS};
use std::collections::HashSet;

pub(super) const RAM_SIZE: usize = 16 << 20;
const MASK: usize = RAM_SIZE - 1;

/// An operand or instruction cache line: tag with flags, then contents.
/// Nothing uses these except states saved when the caches were emulated.
pub(super) type CacheLine = (u32, [u8; 32]);
/// Operand cache lines, then instruction cache lines.
pub(super) const CACHE_LINES: usize = 512 + 256;

// The segment and area bits of an address, without the P0/P1/P2 distinction.
pub(super) const AREA: u32 = 0x5c00_0000;
pub(super) const RAM_AREA: u32 = 0x0c00_0000;
/// Set in P1 and P2, which are never translated. With the area bits of RAM, no
/// other segment has it.
const UNTRANSLATED: u32 = 1 << 31;

/// Flycast write-protects the host pages that its blocks come from, of 16 KiB
/// on the machine that made our recordings. The first write to one ends that
/// for good, and with it what `peek_code` allows (blockmanager.cpp).
const PAGE: usize = CODE_PAGE as usize;
/// A block has started in the page.
const RUN: u8 = 1;
/// The page was written to after that.
const WRITTEN: u8 = 2;

/// Decoded code and the shortcut to RAM, both derived from the machine, and
/// which pages of code were written to.
pub(super) struct CodeMap {
    epoch: u32,
    // The bits of an address that tell whether it leads directly to RAM, and
    // what they are then: in P0, P1 and P2, or while the first is translated
    // in the others. Without privilege, a value that no masked address equals.
    direct_bits: u32,
    direct: u32,
    // `RUN` and `WRITTEN`.
    pages: Box<[u8; RAM_SIZE / PAGE]>,
    // One bit per aligned longword that decoded code depends on, and all of
    // those in pages whose first write is still to come.
    words: Box<[u8; RAM_SIZE / 32]>,
    // Longwords that changed after code came to depend on them. They are
    // likely to change again, so code that could copy one reads it instead.
    changing: HashSet<usize>,
    // What generated code comes from, once there is any.
    compiled: Option<Box<retroflux_recompiler::CodeMap>>,
    // Offsets and lengths of what was stored other than by generated code,
    // while someone follows that.
    changes: Option<Vec<(usize, usize)>>,
}

impl CodeMap {
    const INDIRECT: u32 = u32::MAX;

    /// More than any program's own variables among its constants. Beyond
    /// this it is code being overwritten, which needs no remembering.
    const MOST_CHANGING: usize = 4096;

    fn note_change(&mut self, offset: usize) {
        if self.changing.insert(offset & !3) && self.changing.len() > Self::MOST_CHANGING {
            self.changing.clear();
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.words.fill(0);
        for page in 0..self.pages.len() {
            if self.pages[page] == RUN {
                self.watch(page);
            }
        }
    }

    /// Have the next write to any of a page noticed.
    fn watch(&mut self, page: usize) {
        self.words.as_chunks_mut::<{ PAGE / 32 }>().0[page].fill(u8::MAX);
    }

    /// Note a write to a page. Returns whether that is the first since a block
    /// started there, so that decoded code no longer costs the same.
    #[inline(always)]
    fn open_page(&mut self, at: usize) -> bool {
        let page = &mut self.pages[(at & MASK) / PAGE];
        let first = *page == RUN;
        if first {
            *page |= WRITTEN;
        }
        first
    }

    /// Stop keeping track for anyone. Whoever compiles or decodes starts over.
    pub(super) fn forget(&mut self) {
        self.compiled = None;
        self.invalidate();
    }

    /// Bytes that differ were stored in RAM.
    #[inline(always)]
    fn changed(&mut self, at: usize) {
        if let Some(map) = &mut self.compiled {
            map.wrote(at as u32);
        }
        if FOLLOWS && let Some(changes) = &mut self.changes {
            changes.push((at & !3, 4));
        }
    }

    /// Whether `changed` has any use for changes to this aligned burst.
    #[inline(always)]
    fn follows(&self, at: usize) -> bool {
        (FOLLOWS && self.changes.is_some())
            || (self.compiled.as_ref()).is_some_and(|map| map.has_code(at as u32))
    }

    pub(super) fn compiled(&mut self) -> &mut retroflux_recompiler::CodeMap {
        self.compiled
            .get_or_insert_with(|| Box::new(retroflux_recompiler::CodeMap::new(RAM_SIZE)))
    }

    /// Whether decoded code depends on any of `len` bytes at a physical address.
    pub(super) fn covers(&self, start: u32, len: u32) -> bool {
        let mut words = (start & !3..start.saturating_add(len)).step_by(4);
        start & AREA == RAM_AREA && words.any(|addr| self.contains(addr as usize))
    }

    /// Forget decoded code if a device writes over any of it.
    pub(super) fn device_wrote(&mut self, start: u32, len: u32) {
        let known = self.covers(start, len);
        if start & AREA == RAM_AREA {
            for at in (start & !(CODE_PAGE - 1)..start + len).step_by(PAGE) {
                self.open_page(at as usize);
            }
        }
        if known {
            self.invalidate();
        }
        if start & AREA != RAM_AREA {
            return;
        }
        // The follower and the compiler both need contiguous physical spans.
        let mut at = start as usize & MASK;
        let mut left = len as usize;
        while left != 0 {
            let bytes = left.min(RAM_SIZE - at);
            if FOLLOWS && let Some(changes) = &mut self.changes {
                changes.push((at, bytes));
            }
            if let Some(map) = &mut self.compiled {
                map.wrote_range(at as u32, bytes as u32);
            }
            left -= bytes;
            at = 0;
        }
    }

    #[inline(always)]
    fn contains(&self, offset: usize) -> bool {
        self.words[(offset & MASK) >> 5] >> (offset >> 2 & 7) & 1 != 0
    }
}

impl Default for CodeMap {
    fn default() -> Self {
        Self {
            epoch: 1,
            direct_bits: AREA,
            direct: Self::INDIRECT,
            pages: Box::new([0; RAM_SIZE / PAGE]),
            words: vec![0; RAM_SIZE / 32].try_into().unwrap(),
            changing: HashSet::new(),
            compiled: None,
            changes: None,
        }
    }
}

// State restore loads into a clone, which has no decoded code.
impl Clone for CodeMap {
    fn clone(&self) -> Self {
        let mut map = Self {
            pages: self.pages.clone(),
            ..Self::default()
        };
        map.invalidate();
        map
    }
}

// Only the pages are part of the machine: they decide what blocks cost.
impl crate::snapshot::Field for CodeMap {
    fn size(&self) -> usize {
        self.pages.size()
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        self.pages.save(w)
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.pages.load(r)?;
        if self.pages.iter().any(|&page| page > RUN | WRITTEN) {
            return Err(crate::snapshot::invalid("code pages"));
        }
        self.invalidate();
        Ok(())
    }
}

impl Board {
    /// From now on, keep track of stores to RAM other than by generated code.
    pub(crate) fn note_changes(&mut self) {
        self.code.changes = Some(Vec::new());
    }

    /// Offsets and lengths of those since the last time, if that is known.
    pub(crate) fn take_changes(&mut self) -> Option<Vec<(usize, usize)>> {
        self.code.changes.as_mut().map(std::mem::take)
    }

    #[inline(always)]
    pub(crate) fn mark_code_word(&mut self, addr: u32) {
        let offset = addr as usize & MASK;
        self.code.words[offset >> 5] |= 1 << (offset >> 2 & 7);
    }

    /// A block starts at an address, or goes on there in another page.
    pub(crate) fn note_block(&mut self, pc: u32) {
        let phys = match self.code_phys(pc) {
            Some(phys) if phys & 0x1c00_0001 == RAM_AREA => phys,
            _ => return,
        };
        self.protect_page(phys);
    }

    /// Notice the first write to the page of a block, unless there was one.
    pub(super) fn protect_page(&mut self, phys: u32) {
        let page = (phys as usize & MASK) / PAGE;
        // Boot RAM is not write-protected.
        if phys >> 16 != 0x0c00 && self.code.pages[page] == 0 {
            self.code.pages[page] = RUN;
            self.code.watch(page);
        }
    }

    /// Whether a page of code was written to since a block started there.
    pub(super) fn is_rewritten(&self, phys: u32) -> bool {
        self.code.pages[(phys as usize & MASK) / PAGE] & WRITTEN != 0
    }

    /// Whether what a write does to the page does not matter any more, and for
    /// code whether starting a block there does not. Generated code always costs
    /// the same, and nobody marks its pages.
    pub(super) fn is_page_settled(&self, at: usize, access: super::Access) -> bool {
        if self.code.compiled.is_some() {
            return true;
        }
        let page = self.code.pages[(at & MASK) / PAGE];
        match access {
            super::Access::Fetch => page != 0 || at >> 16 == 0,
            super::Access::Write => page != RUN,
            _ => true,
        }
    }

    #[inline(always)]
    pub(crate) fn global_code_epoch(&self) -> u32 {
        self.code.epoch
    }

    /// Note whether RAM accesses may skip translation. Call this after any
    /// change of privilege or MMUCR, and after cloning a board.
    pub(crate) fn refresh_direct_ram(&mut self) {
        (self.code.direct_bits, self.code.direct) = if !self.mmu.privileged {
            (AREA, CodeMap::INDIRECT)
        } else if self.mmu.translating() {
            (AREA | UNTRANSLATED, RAM_AREA | UNTRANSLATED)
        } else {
            (AREA, RAM_AREA)
        };
    }

    /// Whether neither RAM, at any of its addresses, nor store queues need
    /// translation or a privilege check.
    #[inline(always)]
    pub(super) fn maps_directly(&self) -> bool {
        self.code.direct == RAM_AREA
    }

    #[inline(always)]
    pub(super) fn ram_opcode(&self, phys: u32) -> u16 {
        debug_assert_eq!(phys & 1, 0);
        u16::from_le_bytes(self.ram.as_chunks().0[(phys as usize & MASK) / 2])
    }

    /// Store 32 aligned bytes from a store queue, as `store_ram` would.
    #[inline]
    pub(super) fn store_burst(&mut self, addr: u32, queue: usize) {
        let burst = self.queues[queue..queue + 32].try_into().expect("32 bytes");
        self.store_line(addr, burst);
    }

    /// Store any bytes in RAM, as `store_ram` would.
    pub(super) fn store_ram_all(&mut self, addr: u32, bytes: &[u8]) {
        let before = (addr.wrapping_neg() & 31) as usize;
        let (first, rest) = bytes.split_at(before.min(bytes.len()));
        let (lines, last) = rest.as_chunks::<32>();
        let mut addr = addr;
        for &byte in first {
            self.store_ram(addr, 1, byte.into());
            addr += 1;
        }
        for &line in lines {
            self.store_line(addr, line);
            addr += 32;
        }
        for &byte in last {
            self.store_ram(addr, 1, byte.into());
            addr += 1;
        }
    }

    #[inline]
    fn store_line(&mut self, addr: u32, burst: [u8; 32]) {
        let at = addr as usize & MASK;
        if self.code.words[at >> 5] != 0 {
            for (i, word) in (0..).step_by(4).zip(burst.as_chunks().0) {
                self.store_ram(addr + i, 4, u32::from_le_bytes(*word));
            }
            return;
        }
        let ram = &mut self.ram[at..at + 32];
        if !self.code.follows(at) {
            // Nor is there a need to fetch what was there.
            ram.copy_from_slice(&burst);
            return;
        }
        let words = ram.as_chunks::<4>().0.iter().zip(burst.as_chunks::<4>().0);
        for (i, (old, new)) in words.enumerate() {
            if old != new {
                self.code.changed(at + i * 4);
            }
        }
        ram.copy_from_slice(&burst);
    }

    /// Store in RAM. Decoded code goes only if its bytes change: a longword
    /// can hold both code and data.
    #[inline]
    pub(super) fn store_ram(&mut self, addr: u32, size: usize, value: u32) {
        let at = addr as usize & MASK;
        let differs = super::get(&self.ram[..], at, size) != value & low_bits(size);
        if self.code.contains(at) {
            let first = self.code.open_page(at);
            if differs {
                self.code.note_change(at);
            }
            if differs || first {
                self.code.invalidate();
            }
        }
        if differs {
            self.code.changed(at);
        }
        super::put(&mut self.ram[..], at, size, value);
    }

    /// As if a device had written the last 16 bytes of RAM and the first.
    #[cfg(test)]
    pub(crate) fn wrote_past_the_end(&mut self) {
        self.ram[RAM_SIZE - 16..].fill(1);
        self.ram[..16].fill(1);
        self.code.device_wrote(0x0cff_fff0, 32);
    }

    #[cfg(test)]
    pub(crate) fn set_cache_line(&mut self, index: usize, tag: u32, data: [u8; 32]) {
        self.caches[index] = (tag, data);
    }

    /// Empty the caches of a restored state. RAM may lack what its dirty
    /// operand lines hold, since they were saved when caches were emulated.
    /// So may VRAM. Lines of device registers are dropped.
    pub(crate) fn drain_restored_caches(&mut self) {
        const VALID_DIRTY: u32 = 3;
        let empty = vec![CacheLine::default(); CACHE_LINES].into_boxed_slice();
        let lines = std::mem::replace(&mut self.caches, empty);
        for (i, (tag, data)) in lines[..512].iter().enumerate() {
            let base = tag & 0x1fff_fc00 | (i as u32 & 31) << 5;
            // Half of the cache can serve as on-chip RAM instead.
            let is_cache = !self.mmu.ocr_enabled() || i & 128 == 0;
            let is_memory = matches!(base >> 24, 0x04..=0x07 | 0x0c..=0x0f);
            if tag & VALID_DIRTY == VALID_DIRTY && is_cache && is_memory {
                for (at, word) in (base..).step_by(4).zip(data.as_chunks().0) {
                    self.store(at, 4, u32::from_le_bytes(*word));
                }
            }
        }
    }
}

fn low_bits(size: usize) -> u32 {
    u32::MAX >> (32 - 8 * size)
}

/// What the threaded SH-4 uses in place of `Bus` when an access is direct.
#[cfg_attr(
    feature = "profile",
    allow(dead_code, reason = "profile builds step single instructions")
)]
impl Board {
    /// The physical address of code that can be decoded into blocks: main RAM.
    /// Translated code has to belong to a guest that maps ordinary pages, whose
    /// blocks are looked up by where they are and end with their page.
    #[inline(always)]
    pub(crate) fn code_ram_phys(&self, addr: u32) -> Option<u32> {
        if addr & 1 != 0 || addr >= 0xc000_0000 {
            return None;
        }
        if self.mmu.translating() && addr < 0x8000_0000 {
            if !self.mmu.mapped() {
                return None;
            }
            let phys = match self.mmu.in_last_page(addr) {
                Some(phys) => phys,
                None => self.mmu.code_page(addr)?,
            };
            return (phys >> 26 == RAM_AREA >> 26).then_some(phys);
        }
        // Only a fetch can raise the address error. Privilege is part of what
        // identifies a block, so none decoded with it runs without.
        if addr >= 0x8000_0000 && !self.mmu.privileged {
            return None;
        }
        (addr & AREA == RAM_AREA).then_some(addr & 0x1fff_ffff)
    }

    #[inline(always)]
    pub(crate) fn fetch_ram_word(&mut self, addr: u32) -> Option<u16> {
        let phys = self.code_ram_phys(addr)?;
        self.mark_code_word(phys);
        Some(self.ram_opcode(phys))
    }

    /// Decoded code depends on the instruction at an address, if it is in RAM.
    pub(crate) fn depend_on_code(&mut self, addr: u32) {
        if let Some(phys) = self.code_ram_phys(addr) {
            self.mark_code_word(phys);
        }
    }

    /// From now on, have misses resolved at once for a thread of Windows CE, or
    /// raised.
    #[inline(always)]
    pub(crate) fn walk_for(&mut self, thread: Option<u32>) {
        self.walks_for = thread;
    }

    /// Where a constant is that can become part of generated code. That takes
    /// no account of whether it changed before: code that stores to its own
    /// constants takes another time if it holds them, and a loaded state does
    /// not know what changed.
    pub(crate) fn constant(&self, addr: u32, size: u32) -> Option<u32> {
        self.direct_ram(addr, size).map(|at| at as u32)
    }

    pub(crate) fn ram_value(&self, at: u32, size: u32) -> u32 {
        super::get(&self.ram[..], at as usize, size as usize)
    }

    /// The instruction at an address for which `code_ram_phys` gives one.
    pub(crate) fn code_word(&self, addr: u32) -> u16 {
        self.ram_opcode(addr & !1)
    }

    /// The value of a constant that decoded code may hold: it is dropped if
    /// the constant changes, so not one that has before.
    pub(crate) fn literal(&mut self, addr: u32, size: u32) -> Option<u32> {
        let at = self.direct_ram(addr, size)?;
        if self.code.changing.contains(&(at & !3)) {
            return None;
        }
        self.mark_code_word(at as u32);
        Some(super::get(&self.ram[..], at, size as usize))
    }

    /// Whether accesses to this address, if aligned, go straight to RAM.
    #[inline(always)]
    pub(crate) fn is_direct(&self, addr: u32) -> bool {
        self.direct_ram(addr, 1).is_some()
    }

    /// The RAM offset of an aligned access of `size` bytes, if it is direct.
    #[inline(always)]
    pub(super) fn direct_ram(&self, addr: u32, size: u32) -> Option<usize> {
        (addr & (self.code.direct_bits | (size - 1)) == self.code.direct)
            .then_some(addr as usize & MASK)
    }

    /// Like `direct_ram`, for data only: also through a page where some was found.
    #[inline(always)]
    fn data_ram(&self, addr: u32, size: u32) -> Option<usize> {
        if let Some(at) = self.direct_ram(addr, size) {
            return Some(at);
        }
        let phys = self.mmu.found_data(addr)?;
        (phys & (AREA | UNTRANSLATED | (size - 1)) == RAM_AREA).then_some(phys as usize & MASK)
    }

    /// Like `data_ram`, but only if no decoded code can change.
    #[inline(always)]
    fn data_ram_mut(&self, addr: u32, size: u32) -> Option<usize> {
        let at = self.data_ram(addr, size)?;
        let words = if size == 8 { 3 } else { 1 };
        (self.code.words[at >> 5] >> (at >> 2 & 7) & words == 0).then_some(at)
    }

    #[inline(always)]
    pub(crate) fn try_read8(&self, addr: u32) -> Option<u8> {
        Some(self.ram[self.data_ram(addr, 1)?])
    }

    #[inline(always)]
    pub(crate) fn try_read16(&self, addr: u32) -> Option<u16> {
        let at = self.data_ram(addr, 2)?;
        Some(u16::from_le_bytes(self.ram.as_chunks().0[at / 2]))
    }

    #[inline(always)]
    pub(crate) fn try_read32(&self, addr: u32) -> Option<u32> {
        let at = self.data_ram(addr, 4)?;
        Some(u32::from_le_bytes(self.ram.as_chunks().0[at / 4]))
    }

    #[inline(always)]
    pub(crate) fn try_read64(&self, addr: u32) -> Option<u64> {
        let at = self.data_ram(addr, 8)?;
        Some(u64::from_le_bytes(self.ram.as_chunks().0[at / 8]))
    }

    #[inline(always)]
    pub(crate) fn try_write8(&mut self, addr: u32, value: u8) -> bool {
        let Some(at) = self.data_ram_mut(addr, 1) else {
            return false;
        };
        self.ram[at] = value;
        true
    }

    #[inline(always)]
    pub(crate) fn try_write16(&mut self, addr: u32, value: u16) -> bool {
        let Some(at) = self.data_ram_mut(addr, 2) else {
            return false;
        };
        self.ram.as_chunks_mut().0[at / 2] = value.to_le_bytes();
        true
    }

    #[inline(always)]
    pub(crate) fn try_write32(&mut self, addr: u32, value: u32) -> bool {
        if let Some(at) = self.data_ram_mut(addr, 4) {
            self.ram.as_chunks_mut().0[at / 4] = value.to_le_bytes();
            return true;
        }
        if addr >> 26 == 0x38 && addr & 3 == 0 && self.maps_directly() {
            self.queues.as_chunks_mut().0[(addr as usize & 63) / 4] = value.to_le_bytes();
            return true;
        }
        false
    }

    #[inline(always)]
    pub(crate) fn try_write64(&mut self, addr: u32, value: u64) -> bool {
        if let Some(at) = self.data_ram_mut(addr, 8) {
            self.ram.as_chunks_mut().0[at / 8] = value.to_le_bytes();
            return true;
        }
        if addr >> 26 == 0x38 && addr & 7 == 0 && self.maps_directly() {
            self.queues.as_chunks_mut().0[(addr as usize & 63) / 8] = value.to_le_bytes();
            return true;
        }
        false
    }

    /// Where an aligned store is in the store queues, if it may go there.
    #[inline(always)]
    fn queue_mut(&mut self, addr: u32, size: u32) -> Option<usize> {
        let leads = addr >> 26 == 0x38
            && addr & (size - 1) == 0
            && (self.maps_directly() || self.mmu.finds_queue(addr));
        leads.then_some(addr as usize & 63)
    }

    // Stores to the queues. Only what has found that an address is not in RAM
    // tries them, so that code for RAM stays short.
    #[inline(always)]
    pub(crate) fn try_queue32(&mut self, addr: u32, value: u32) -> bool {
        let Some(at) = self.queue_mut(addr, 4) else {
            return false;
        };
        self.queues.as_chunks_mut().0[at / 4] = value.to_le_bytes();
        true
    }

    #[inline(always)]
    pub(crate) fn write_aside32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        if self.try_queue32(addr, value) {
            return Ok(());
        }
        self.write32(addr, value)
    }

    #[inline(always)]
    pub(crate) fn try_queue64(&mut self, addr: u32, value: u64) -> bool {
        let Some(at) = self.queue_mut(addr, 8) else {
            return false;
        };
        self.queues.as_chunks_mut().0[at / 8] = value.to_le_bytes();
        true
    }

    #[inline(always)]
    pub(crate) fn write_aside64(&mut self, addr: u32, value: u64) -> Result<(), Fault> {
        if self.try_queue64(addr, value) {
            return Ok(());
        }
        self.write64(addr, value)
    }

    #[inline(always)]
    pub(crate) fn pref_fast(&mut self, addr: u32) -> Result<(), Fault> {
        if addr >> 26 != 0x38 {
            return Ok(());
        }
        if !self.maps_directly() {
            return self.cache(0x0083, addr);
        }
        self.flush_queue(self.queue_target(addr))
    }

    /// Where the store queue at `addr` goes without translation.
    #[inline(always)]
    pub(super) fn queue_target(&self, addr: u32) -> u32 {
        let qacr = self.mmu.read(if addr & 32 == 0 { 0x38 } else { 0x3c });
        (qacr & 0x1c) << 24 | addr & 0x03ff_ffe0
    }
}
