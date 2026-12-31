//! SH7091 cache controller registers, address spaces and translation arrays.
use super::Fault;
use std::collections::BTreeMap;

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
    instruction,
    pages
} skip {
    tea_before,
    interprets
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
    pages: Pages,
    // TEA before the last fault, in case that is resolved.
    tea_before: u32,
    /// Flycast interprets what is running now, which leaves `Pages::data`
    /// alone. Never so between instructions.
    pub(super) interprets: bool,
}

// Flycast core/hw/sh4/modules/fastmmu.cpp, Copyright 2019 flyinghead,
// GPL-2.0-or-later.
/// Every page that went into the TLB since the last flush. Flycast looks there
/// once a guest uses translation, whatever the TLB itself still holds.
#[derive(Clone, Default)]
struct Pages {
    /// By address, size and address space. The last one counts.
    known: BTreeMap<u32, u32>,
    /// How many there were, repeated ones too. No more fit at some point.
    count: u32,
    /// The last page that was found or went in, of any size.
    last: Option<Entry>,
    /// Where data was found, by page number. Generated code looks here first,
    /// whatever the address space and what it may do there.
    data: DataPages,
    /// The page, address space and entry of the last match in the UTLB, until
    /// any entry there changes.
    matched: Option<(u32, Option<u8>, Entry)>,
    /// Entries that `known` gave lately, by address and address space.
    recent: Recent,
}

/// What `Pages::known` has for pages of 1 KiB, each in one place that others
/// share. Only what was found is here.
#[derive(Clone)]
struct Recent(Box<[Option<Entry>; Self::COUNT]>);

impl Default for Recent {
    fn default() -> Self {
        Self(Box::new([None; Self::COUNT]))
    }
}

impl Recent {
    const COUNT: usize = 256;

    fn place(addr: u32) -> usize {
        (addr >> 10 ^ addr >> 18) as usize % Self::COUNT
    }
}

/// Physical pages by page number, for the lower half of the address space.
#[derive(Clone, Default)]
struct DataPages {
    /// Empty until there is one. The lowest bit tells that a page is there.
    table: Vec<u32>,
    /// Which ones are, in no order.
    used: Vec<u32>,
}

impl DataPages {
    const COUNT: usize = 1 << 19;

    #[inline(always)]
    fn get(&self, page: u32) -> Option<u32> {
        let &phys = self.table.get(page as usize)?;
        (phys != 0).then_some(phys & !1)
    }

    fn insert(&mut self, page: u32, phys: u32) {
        if self.table.is_empty() {
            self.table = vec![0; Self::COUNT];
        }
        let entry = &mut self.table[page as usize];
        if *entry == 0 {
            self.used.push(page);
        }
        *entry = phys | 1;
    }

    /// Forget all pages below one.
    fn forget_below(&mut self, end: u32) {
        let table = &mut self.table;
        self.used.retain(|&page| {
            let stays = page >= end;
            if !stays {
                table[page as usize] = 0;
            }
            stays
        });
    }

    fn sorted(&self) -> Vec<(u32, u32)> {
        let mut used = self.used.clone();
        used.sort_unstable();
        let entry = |page: u32| (page, self.table[page as usize] & !1);
        used.into_iter().map(entry).collect()
    }
}

impl Pages {
    const MOST: u32 = 65536;

    fn key(addr: u32, data: u32, asid: u8) -> u32 {
        let entry = Entry {
            data,
            ..Entry::default()
        };
        let size = (data >> 6 & 2) | (data >> 4 & 1);
        (addr & !entry.offset_mask()) | size << 8 | u32::from(asid)
    }

    fn add(&mut self, entry: Entry) {
        self.last = Some(entry);
        // It leaves pages of 1 KiB to the TLB.
        if entry.data & 0x90 != 0 && self.count < Self::MOST {
            let key = Self::key(entry.tag, entry.data, entry.tag as u8);
            self.known.insert(key, entry.data);
            self.recent = Recent::default();
            self.count += 1;
        }
    }

    #[inline(always)]
    fn find_last(&self, addr: u32, asid: u8) -> Option<Entry> {
        self.last.filter(|last| {
            (last.tag ^ addr) & !last.offset_mask() == 0
                && (last.data & 2 != 0 || last.tag as u8 == asid)
        })
    }

    /// Like `find`, which it remembers.
    fn find_again(&mut self, addr: u32, asid: u8) -> Option<Entry> {
        if let Some(last) = self.find_last(addr, asid) {
            return Some(last);
        }
        let tag = (addr & !1023) | u32::from(asid);
        let place = Recent::place(addr);
        if let Some(entry) = self.recent.0[place].filter(|entry| entry.tag == tag) {
            return Some(entry);
        }
        let found = self.find(addr, asid);
        self.recent.0[place] = found.or(self.recent.0[place]);
        found
    }

    // Neither looks at whether the page is valid, nor at who may use it.
    fn find(&self, addr: u32, asid: u8) -> Option<Entry> {
        if let Some(last) = self.find_last(addr, asid) {
            return Some(last);
        }
        [0x10, 0x80, 0x90].into_iter().find_map(|size| {
            let &data = self.known.get(&Self::key(addr, size, asid))?;
            Some(Entry {
                tag: (addr & !1023) | u32::from(asid),
                data,
                assistance: 0,
            })
        })
    }
}

impl crate::snapshot::Field for Pages {
    fn size(&self) -> usize {
        12 + self.last.size() + 8 * (self.known.len() + self.data.used.len())
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        self.last.save(w)?;
        w.write(&self.count)?;
        w.write(&(self.known.len() as u32))?;
        w.write(&(self.data.used.len() as u32))?;
        let known = self.known.iter().map(|(&key, &data)| (key, data));
        for (key, value) in known.chain(self.data.sorted()) {
            w.write(&key)?;
            w.write(&value)?;
        }
        Ok(())
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.last.load(r)?;
        self.count = r.read()?;
        let known = r.read::<u32>()?;
        let found = r.read::<u32>()?;
        if known > self.count || self.count > Self::MOST || found > 1 << 19 {
            return Err(crate::snapshot::invalid("mapped page count"));
        }
        self.known.clear();
        for _ in 0..known {
            let (key, data) = (r.read()?, r.read::<u32>()?);
            let ordered = self
                .known
                .last_key_value()
                .is_none_or(|(&last, _)| last < key);
            if !ordered || key != Self::key(key, data, key as u8) || data & 0x90 == 0 {
                return Err(crate::snapshot::invalid("mapped page"));
            }
            self.known.insert(key, data);
        }
        self.data = DataPages::default();
        self.matched = None;
        self.recent = Recent::default();
        for _ in 0..found {
            let (page, phys) = (r.read()?, r.read::<u32>()?);
            let ordered = self.data.used.last().is_none_or(|&last| last < page);
            if !ordered || page >> 19 != 0 || phys & 0xfff != 0 {
                return Err(crate::snapshot::invalid("data page"));
            }
            self.data.insert(page, phys);
        }
        Ok(())
    }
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
            pages: Pages::default(),
            tea_before: 0,
            interprets: false,
        }
    }
}

const PTEH: usize = 0;
const PTEL: usize = 1;
const TEA: usize = 3;
const MMUCR: usize = 4;
const CCR: usize = 7;
const PTEA: usize = 13;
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
                    let mut data = std::mem::take(&mut self.pages.data);
                    data.forget_below(u32::MAX);
                    self.pages = Pages {
                        data,
                        ..Pages::default()
                    };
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
        if offset == 0 && (value ^ self.registers[PTEH]) & 255 != 0 {
            // Below 32 MiB, each address space has its own pages.
            self.pages.data.forget_below(32 << 8);
        }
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
        self.pages.matched = None;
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
        self.pages.matched = None;
        let i = (addr >> 8) as usize;
        let unified = addr & 0x0400_0000 != 0;
        if addr >> 24 == 0xf6 && addr & 128 != 0 {
            let asid = self.asid();
            for entry in &mut self.instruction {
                if entry.matches(value, asid) {
                    entry.set_tag((value & 0x300) | entry.tag, true);
                }
            }
            for i in 0..self.unified.len() {
                let entry = &mut self.unified[i];
                if entry.matches(value, asid) {
                    entry.set_tag((value & 0x300) | entry.tag, true);
                    self.note_mapping(i);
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

    /// Every look at the UTLB moves on which entry LDTLB replaces.
    #[inline(always)]
    fn count_lookup(&mut self) {
        let control = self.registers[MMUCR];
        let next = ((control >> 10) + 1) & 63;
        let boundary = (control >> 18) & 63;
        self.registers[MMUCR] = (control & !0xfc00) | if next == boundary { 0 } else { next << 10 };
    }

    /// Look for the page of a store queue, for an aligned store there. Returns
    /// whether that is allowed because the last match allows it. If not,
    /// nothing has happened.
    #[inline(always)]
    pub(super) fn finds_queue(&mut self, addr: u32) -> bool {
        if !self.translating() || !self.privileged {
            return false;
        }
        if self.mapped() {
            return true;
        }
        const WRITABLE: u32 = 0x20 | 4;
        let found = self.pages.matched.is_some_and(|(page, space, entry)| {
            (page, space) == (addr >> 10, self.asid()) && entry.data & WRITABLE == WRITABLE
        });
        if found {
            self.count_lookup();
        }
        found
    }

    fn lookup(&mut self, addr: u32, write: bool) -> Result<Entry, Fault> {
        if self.mapped() {
            let miss = if write {
                Fault::TlbWrite
            } else {
                Fault::TlbRead
            };
            let found = self.pages.find_again(addr, self.registers[PTEH] as u8);
            self.pages.last = found.or(self.pages.last);
            return found.ok_or(miss);
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::UtlbLookups, 1);
        self.count_lookup();
        let asid = self.asid();
        // Pages of 1 KiB are the smallest.
        if let Some((page, space, entry)) = self.pages.matched
            && (page, space) == (addr >> 10, asid)
        {
            return Ok(entry);
        }
        let mut matches = self.unified.iter().filter(|e| e.matches(addr, asid));
        let entry = matches.next().ok_or(if write {
            Fault::TlbWrite
        } else {
            Fault::TlbRead
        })?;
        if matches.next().is_some() {
            return Err(Fault::Unsupported);
        }
        self.pages.matched = Some((addr >> 10, asid, *entry));
        Ok(*entry)
    }

    fn fetch_entry(&mut self, addr: u32) -> Result<Entry, Fault> {
        if self.mapped() {
            return self.lookup(addr, false);
        }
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

    /// Whether code is in the page that was found last, so that looking for it
    /// succeeds and changes nothing.
    pub(super) fn is_last_page(&self, addr: u32) -> bool {
        self.in_last_page(addr).is_some()
    }

    /// Where code is, if that is in the page that was found last.
    #[inline(always)]
    pub(super) fn in_last_page(&self, addr: u32) -> Option<u32> {
        if addr >= 0x7c00_0000 || !self.translating() || !self.mapped() {
            return None;
        }
        let entry = self.pages.find_last(addr, self.registers[PTEH] as u8)?;
        let mask = entry.offset_mask();
        Some((entry.data & !mask) | (addr & mask))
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
        let entry = if self.mapped() {
            self.pages.find(addr, self.registers[PTEH] as u8)?
        } else {
            let entry = entries.find(|e| e.matches(addr, asid))?;
            if !self.privileged && entry.data & 64 == 0 {
                return None;
            }
            *entry
        };
        let mask = entry.offset_mask();
        Some((entry.data & !mask) | (addr & mask))
    }

    /// Flycast takes a guest to use translation once it maps a page other than
    /// a store queue's, or two that some games map without needing them.
    fn note_mapping(&mut self, index: usize) {
        self.pages.add(self.unified[index]);
        let Entry { tag, data, .. } = self.unified[index];
        let ordinary = tag >> 26 != 0x38 && !matches!(tag >> 10, 0x3_0000 | 0x3_0040);
        if self.translating() && data & 0x100 != 0 && ordinary {
            self.set_mapped();
        }
    }

    /// The address of the last fault.
    pub(super) fn missed(&self) -> u32 {
        self.registers[TEA]
    }

    /// Map the page of the last fault, which then has not happened.
    pub(super) fn fill_missed(&mut self, data: u32) {
        let addr = std::mem::replace(&mut self.registers[TEA], self.tea_before);
        self.fill(addr, data);
    }

    /// Where the guest has mapped an address, for a look that raises nothing.
    pub(super) fn find(&mut self, addr: u32) -> Option<u32> {
        let entry = self.lookup(addr, false).ok()?;
        let mask = entry.offset_mask();
        Some((entry.data & !mask) | (addr & mask))
    }

    /// Map the page of an address.
    pub(super) fn fill(&mut self, addr: u32, data: u32) {
        let mut entry = Entry {
            tag: 0,
            data,
            assistance: 0,
        };
        entry.tag = (addr & !entry.offset_mask()) | (self.registers[PTEH] & 255);
        self.registers[PTEH] = entry.tag;
        self.registers[PTEL] = data;
        self.registers[PTEA] = 0;
        self.pages.matched = None;
        self.unified[(self.registers[MMUCR] >> 10 & 63) as usize] = entry;
        self.pages.add(entry);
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

    /// Where data at an aligned address is, if its page was found before, so
    /// that `translate` changes nothing.
    #[inline(always)]
    pub(super) fn found_data(&self, addr: u32) -> Option<u32> {
        if !self.mapped() || self.interprets {
            return None;
        }
        Some(self.pages.data.get(addr >> 12)? | addr & 0xfff)
    }

    pub(super) fn translate(
        &mut self,
        addr: u32,
        size: usize,
        access: Access,
    ) -> Result<u32, Fault> {
        let data = matches!(access, Access::Read | Access::Write)
            && addr >> 31 == 0
            && addr as usize & (size - 1) == 0
            && self.mapped()
            && !self.interprets;
        if data && let Some(page) = self.pages.data.get(addr >> 12) {
            return Ok(page | (addr & 0xfff));
        }
        let result = self.resolve(addr, size, access);
        if data && let Ok(phys) = result {
            self.pages.data.insert(addr >> 12, phys & !0xfff);
        }
        if result.is_err() {
            self.tea_before = std::mem::replace(&mut self.registers[TEA], addr);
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
            if write && self.mapped() {
                return Ok(addr);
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
        let checked = !self.mapped();
        if checked && (!self.privileged && entry.data & 64 == 0 || write && entry.data & 32 == 0) {
            return Err(if write {
                Fault::ProtectionWrite
            } else {
                Fault::ProtectionRead
            });
        }
        if checked && write && entry.data & 4 == 0 {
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
