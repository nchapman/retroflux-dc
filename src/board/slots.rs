//! Slots of branches at the end of a page, for guests that map pages. Flycast
//! 6c97987, core/hw/sh4/dyna/{decoder,driver,blockmanager}.cpp and
//! core/rec-ARM64/rec_arm64.cpp, flyinghead and contributors, looks for the
//! next page when it compiles such a block, and not again while that lasts.
use super::{Board, Bus, Fault, ram::RAM_AREA};
use crate::sh4::Cpu;
use std::collections::BTreeMap;

const PAGE: u32 = 4096;

#[derive(Clone, Default)]
pub(super) struct Slots {
    /// By the physical address of the block: what it was compiled from, and
    /// the instruction in the slot.
    known: BTreeMap<u32, (u64, u32)>,
    /// The slot of the block that is running, if it is in the next page.
    current: Option<u32>,
}

impl crate::snapshot::Field for Slots {
    fn size(&self) -> usize {
        self.current.size() + 4 + 16 * self.known.len()
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        self.current.save(w)?;
        w.write(&(self.known.len() as u32))?;
        for (at, (source, slot)) in &self.known {
            w.write(at)?;
            w.write(source)?;
            w.write(slot)?;
        }
        Ok(())
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.current.load(r)?;
        self.known.clear();
        for _ in 0..r.read::<u32>()? {
            let at = r.read()?;
            let entry = (r.read()?, r.read()?);
            let last = self.known.last_key_value();
            if last.is_some_and(|(&last, _)| last >= at) {
                return Err(crate::snapshot::invalid("order of compiled slots"));
            }
            self.known.insert(at, entry);
        }
        Ok(())
    }
}

impl Board {
    /// A block starts, whose page has been found. Look for the slot of its last
    /// branch, if that is in the next page.
    pub(super) fn find_slot(&mut self, pc: u32) -> Result<(), Fault> {
        self.slots.current = None;
        if self.direct_mapping(pc) {
            return Ok(());
        }
        let Some(phys) = self.code_phys(pc).filter(|at| at >> 26 == RAM_AREA >> 26) else {
            return Ok(());
        };
        let end = phys | (PAGE - 2);
        if !Cpu::is_delayed(self.ram_opcode(end)) || !Cpu::reaches_page_end(self, pc) {
            return Ok(());
        }
        let source = self.block_source(pc, phys, end + 2);
        if let Some(&(known, slot)) = self.slots.known.get(&phys)
            && known == source
        {
            self.slots.current = Some(slot);
            return Ok(());
        }
        let slot = self.fetch((pc | (PAGE - 1)).wrapping_add(1))?.into();
        self.slots.known.insert(phys, (source, slot));
        // Flycast protects all pages of a block, or none.
        if !self.is_rewritten(phys) {
            self.protect_page(end + 2);
        }
        self.slots.current = Some(slot);
        Ok(())
    }

    pub(super) fn slot(&self) -> Option<u16> {
        self.slots.current.map(|slot| slot as u16)
    }

    /// A digest of all that makes Flycast compile a block again: where it runs,
    /// its bytes, taken as one piece of RAM, and the first write to its pages.
    fn block_source(&self, pc: u32, start: u32, slot: u32) -> u64 {
        let words = (start..=slot).step_by(2).map(|at| self.ram_opcode(at));
        let written = [start, slot].map(|at| u16::from(self.is_rewritten(at)));
        let place = [pc as u16, (pc >> 16) as u16];
        let all = place.into_iter().chain(written).chain(words);
        all.fold(0xcbf2_9ce4_8422_2325, |sum, word| {
            (sum ^ u64::from(word)).wrapping_mul(0x100_0000_01b3)
        })
    }
}
