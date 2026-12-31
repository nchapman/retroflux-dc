//! Pass over loops that only wait or count, as `sh4::lap` finds them.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp (see docs/sh4-timing.md)
//! checks scheduled devices and interrupts at the slice boundary. This is
//! an interpreter optimization, not a change to the guest issue model.
use super::{Access, Board, Bus, Fault, get, onchip::is_count};
use crate::sh4::{Counter, Cpu, Lap, Place, Still, reios::Answer};
use std::cell::Cell;

// Only main and on-chip RAM, without a TLB walk, or for code in the page found
// last. Nothing but the CPU touches them between deadlines, and loads and
// stores there do nothing else.
impl Still for Board {
    fn look(&self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault> {
        if addr as usize & (size - 1) != 0 {
            return Err(Fault::Unsupported);
        }
        if addr >> 26 == 31 && access != Access::Fetch && self.mmu.ocr_enabled() {
            let offset = self.mmu.ocr_offset(addr);
            return Ok((0x7c00_0000 | offset as u32, get(&self.ocr, offset, size)));
        }
        let phys = if self.direct_mapping(addr) {
            addr & 0x1fff_ffff
        } else if access == Access::Fetch && self.mmu.is_last_page(addr) {
            self.mmu.code_page(addr).ok_or(Fault::Unsupported)?
        } else {
            return Err(Fault::Unsupported);
        };
        if phys & 0x1c00_0000 != 0x0c00_0000 {
            return Err(Fault::Unsupported);
        }
        let offset = phys as usize & 0xff_ffff;
        // Laps are not to change what code costs. Running this once does.
        if !self.is_page_settled(offset, access) {
            return Err(Fault::Unsupported);
        }
        Ok((offset as u32, get(&self.ram[..], offset, size)))
    }
    fn look_ahead(&self, addr: u32) -> Option<u16> {
        self.peek_code(addr)
    }
    fn mapped(&self) -> bool {
        self.mmu.mapped()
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

/// The board to look for a loop that waits for a device.
struct Watched<'a> {
    board: &'a Board,
    /// The interrupt line of the sound hardware, if that has caught up.
    line: Option<bool>,
    /// The loop reads that line.
    asks: Cell<bool>,
    /// The loop reads memory that the sound hardware has yet to catch up with.
    lags: Cell<bool>,
}

impl<'a> Watched<'a> {
    fn new(board: &'a Board, line: Option<bool>) -> Self {
        Self {
            board,
            line,
            asks: Cell::new(false),
            lags: Cell::new(false),
        }
    }

    /// `None` if the sound hardware has to catch up first.
    fn sound(&self, addr: u32, size: usize) -> Option<u32> {
        if matches!(addr, 0x5f_6900 | 0x5f_6904) {
            self.asks.set(true);
            let line = u32::from(self.line?) << 1;
            let known = self.board.holly.reg(0x6904) & 2 == line;
            // A read updates the register, so one more look will do.
            return known.then(|| self.board.holly.look(addr & 0xffff));
        }
        let sound = self.board.sound.ready();
        self.lags.set(self.lags.get() || sound.is_none());
        Some(get(&sound?.wave, addr as usize & 0x1f_ffff, size))
    }
}

impl Still for Watched<'_> {
    fn look(&self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault> {
        self.board.look(addr, size, access)
    }
    fn look_ahead(&self, addr: u32) -> Option<u16> {
        self.board.look_ahead(addr)
    }
    fn mapped(&self) -> bool {
        self.board.mmu.mapped()
    }
    fn answer(&self, cpu: &Cpu) -> Option<Answer> {
        self.board.answer(cpu)
    }
    fn timer(&self, addr: u32) -> Option<Counter> {
        self.board.timer(addr)
    }
    // Registers of the video hardware and the system bus, and sound memory.
    fn device(&self, addr: u32, size: usize) -> Option<u32> {
        if addr as usize & (size - 1) != 0 || !self.board.direct_mapping(addr) {
            return None;
        }
        let addr = addr & 0x1fff_ffff;
        match addr {
            0x5f_6900 | 0x5f_6904 | 0x80_0000..=0xff_ffff => self.sound(addr, size),
            _ => self.board.shown(addr, size),
        }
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
        self.lap(cpu, 0)
            .map_or(0, |lap| self.turn(cpu, &lap, budget))
    }

    /// The loop the CPU is in, if it is one to pass over.
    #[cfg(test)]
    pub(crate) fn lap(&self, cpu: &Cpu, since: u64) -> Option<Lap> {
        if cpu.sleeping {
            return None;
        }
        Lap::find(cpu, &Watched::new(self, None), since).filter(|lap| self.lets_go_on(lap))
    }

    /// Whether no interrupt can come up inside of a lap.
    pub(crate) fn lets_go_on(&self, lap: &Lap) -> bool {
        !lap.loads_status() || self.interrupt().is_none()
    }

    /// The loop the CPU is in, if it is one to pass over. The sound hardware
    /// catches up if the loop looks at it.
    pub(crate) fn lap_with_sound(&mut self, cpu: &Cpu, since: u64) -> Option<Lap> {
        if cpu.sleeping {
            return None;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::PollProbes, 1);
        // It only catches up for a loop that needs it to, because that takes
        // its work back from the other thread.
        let mut line = None;
        loop {
            let board = Watched::new(self, line);
            let lap = Lap::find(cpu, &board, since);
            let (asks, lags) = (board.asks.get() && line.is_none(), board.lags.get());
            if lap.is_some() || !(asks || lags) {
                return lap.filter(|lap| self.lets_go_on(lap));
            }
            if asks {
                line = Some(self.sound.irq());
            }
            if lags {
                self.sound.settle();
            }
        }
    }

    /// Whether devices show the loop what they did. It reads them again soon,
    /// so what a read does besides makes no difference.
    pub(crate) fn shows_the_same(&mut self, lap: &Lap) -> bool {
        lap.devices()
            .iter()
            .all(|&(addr, size, value)| self.load(addr & 0x1fff_ffff, size) == value)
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

    /// Whether the loop would still do the same, with the devices updated for
    /// `passed` cycles since it was found: the BIOS would answer as it did, and
    /// the timer has only counted on.
    pub(crate) fn undisturbed(&self, lap: &Lap, passed: u64) -> bool {
        lap.count(passed)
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
                // Code can be where the loop could not load from.
                let now = self
                    .look(addr, size, Access::Read)
                    .or_else(|_| self.look(addr, size, Access::Fetch));
                now.is_ok_and(|(_, now)| now == value)
            })
    }
}
