//! Pass over loops that only wait or count, as `sh4::lap` finds them.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp (see docs/sh4-timing.md)
//! checks scheduled devices and interrupts at the slice boundary. This is
//! an interpreter optimization, not a change to the guest issue model.
use super::{Access, Board, Bus, Fault, get, onchip::is_count};
use crate::sh4::{Counter, Cpu, Deadlines, Lap, Place, Still, reios::Answer};

// Only main and on-chip RAM, without a TLB walk. Nothing but the CPU touches
// them between deadlines, and loads and stores there do nothing else.
impl Still for Board {
    fn look(&self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault> {
        if addr as usize & (size - 1) != 0 {
            return Err(Fault::Unsupported);
        }
        if addr >> 26 == 31 && access != Access::Fetch && self.mmu.ocr_enabled() {
            let offset = self.mmu.ocr_offset(addr);
            return Ok((0x7c00_0000 | offset as u32, get(&self.ocr, offset, size)));
        }
        if addr & 0x1c00_0000 != 0x0c00_0000 || !self.direct_mapping(addr) {
            return Err(Fault::Unsupported);
        }
        let offset = addr as usize & 0xff_ffff;
        Ok((offset as u32, get(&self.ram[..], offset, size)))
    }
    fn look_ahead(&self, addr: u32) -> Option<u16> {
        self.peek_code(addr)
    }
    fn answer(&self, cpu: &Cpu) -> Option<Answer> {
        self.bios_answer(cpu)
    }
    fn timer(&self, addr: u32) -> Option<Counter> {
        if !is_count(addr) || !self.mmu.privileged {
            return None;
        }
        self.chip.counter(addr)
    }
}

impl Board {
    /// Everything that `Still` covers.
    #[cfg(test)]
    pub(crate) fn memory(&self) -> (&[u8], &[u8]) {
        (&self.ram[..], &self.ocr[..])
    }

    /// Pass over whole laps of the loop the CPU is in, as many as end within
    /// `budget`. Returns the cycles they take.
    #[cfg(test)]
    pub(crate) fn fold_poll(&mut self, cpu: &mut Cpu, budget: u64) -> u64 {
        self.lap(cpu, Deadlines::NEVER)
            .map_or(0, |lap| self.turn(cpu, &lap, budget))
    }

    /// The loop the CPU is in, if it is one to pass over.
    pub(crate) fn lap(&self, cpu: &Cpu, deadlines: Deadlines) -> Option<Lap> {
        if cpu.sleeping {
            return None;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::PollProbes, 1);
        Lap::find(cpu, self, deadlines)
    }

    /// Pass over as many whole laps as end within `budget`. Returns the cycles
    /// that takes.
    pub(crate) fn turn(&mut self, cpu: &mut Cpu, lap: &Lap, budget: u64) -> u64 {
        let place = (lap.whole(budget), 0);
        if place.0 == 0 {
            return 0;
        }
        self.arrive(cpu, lap, place);
        let cycles = lap.elapsed(place);
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter, add};
            add(Counter::PollTurns, place.0);
            add(Counter::PollCycles, cycles);
        }
        cycles
    }

    /// Leave the CPU and memory as the loop has them somewhere. Returns what
    /// is in the places it stores to.
    pub(crate) fn arrive(
        &mut self,
        cpu: &mut Cpu,
        lap: &Lap,
        place: Place,
    ) -> Vec<(u32, usize, u32)> {
        let (after, stored) = lap.settle(self, place);
        *cpu = after;
        for &(addr, size, value) in &stored {
            let done = match size {
                1 => self.write8(addr, value as u8),
                2 => self.write16(addr, value as u16),
                _ => self.write32(addr, value),
            };
            done.expect("the loop stores to plain memory only");
        }
        stored
    }

    /// Whether a device may use main memory within some cycles.
    pub(crate) fn uses_memory(&self, cycles: u32) -> bool {
        self.drive.dma_active()
            || self.cycles_to_bios() <= cycles
            || self.cycles_to_maple() <= cycles
            // Vertical blank can start a request, which is read at once.
            || self.holly.reg(0x6c14) != 0 && self.pvr.cycles_to_callback() <= cycles
    }

    /// Whether the loop would still do the same: the BIOS would answer as it
    /// did, and the timer has only counted on.
    pub(crate) fn undisturbed(&self, lap: &Lap, place: Place) -> bool {
        lap.count(place)
            .is_none_or(|(addr, count)| self.chip.read(addr) == count)
            && lap
                .calls()
                .iter()
                .all(|(cpu, answer)| self.answer(cpu).as_ref() == Some(answer))
    }

    /// Whether memory still is as the loop left it and reads it.
    pub(crate) fn untouched(&self, lap: &Lap, stored: &[(u32, usize, u32)]) -> bool {
        lap.reads()
            .iter()
            .chain(stored)
            .all(|&(addr, size, value)| {
                let now = self.look(addr, size, Access::Read);
                now.is_ok_and(|(_, now)| now == value)
            })
    }
}
