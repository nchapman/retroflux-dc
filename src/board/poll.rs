//! Fold repeated CPU states only within an interval with no device advances.
//! Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp (see docs/sh4-timing.md)
//! checks scheduled devices and interrupts at the slice boundary. This is
//! an interpreter optimization, not a change to the guest issue model.
use super::{Access, Board, Bus, Fault, get};
use crate::sh4::Cpu;

// A shared reference rules out CPU-visible writes even on failed probes.
// Only ordinary, directly mapped RAM reads can succeed. Cache fills, TLB
// walks, status changes and MMIO require normal execution.
struct Probe<'a> {
    board: &'a Board,
    changed: bool,
}
impl Probe<'_> {
    fn read(&self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let b = self.board;
        let phys = addr & 0x1fff_ffff;
        if phys & 0x1c00_0000 != 0x0c00_0000
            || addr as usize & (size - 1) != 0
            || !b.direct_mapping(addr)
        {
            return Err(Fault::Unsupported);
        }
        if let Some(index) = b.caches.index(b.mmu.ccr(), addr, 8, access) {
            if !b.caches.hit(index, phys) {
                return Err(Fault::Unsupported);
            }
            Ok(b.caches.read(index, phys, size))
        } else {
            Ok(get(&b.ram, phys as usize & 0xff_ffff, size))
        }
    }
}
impl Bus for Probe<'_> {
    #[cfg(feature = "profile")]
    fn count_dispatch(&self) {
        crate::profile::add(crate::profile::Counter::ProbeInstructions, 1);
    }
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        Ok(self.read(addr, 2, Access::Fetch)? as u16)
    }
    fn peek_code(&self, addr: u32) -> Option<u16> {
        self.board.peek_code(addr)
    }
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        Ok(self.read(addr, 1, Access::Read)? as u8)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        Ok(self.read(addr, 2, Access::Read)? as u16)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        self.read(addr, 4, Access::Read)
    }
    fn read64(&mut self, _: u32) -> Result<u64, Fault> {
        Err(Fault::Unsupported)
    }
    fn write8(&mut self, _: u32, _: u8) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn write16(&mut self, _: u32, _: u16) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn write32(&mut self, _: u32, _: u32) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn status(&mut self, _: u32) {
        self.changed = true;
    }
    fn event(&mut self, _: u32, _: u32) {
        self.changed = true;
    }
}
impl Board {
    pub(crate) fn fold_poll(&self, cpu: &Cpu, budget: u64) -> u64 {
        if cpu.sleeping || budget < 2 {
            return 0;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::PollProbes, 1);
        let mut trial = cpu.clone();
        let mut bus = Probe {
            board: self,
            changed: false,
        };
        let mut duration = 0;
        for _ in 0..32 {
            let Ok(cost) = trial.step_decoded(&mut bus) else {
                return 0;
            };
            duration += u64::from(cost);
            if bus.changed || trial.sleeping {
                return 0;
            }
            if trial.pc == cpu.pc {
                // Include the timing state, banked registers and delay-slot effects.
                // Stay strictly before the deadline: the last issue may be paired
                // and cost zero, in which case a real slice stops before that issue.
                if duration > 0 && trial == *cpu {
                    let turns = (budget - 1) / duration;
                    #[cfg(feature = "profile")]
                    {
                        use crate::profile::{Counter, add};
                        add(Counter::PollTurns, turns);
                        add(Counter::PollCycles, turns * duration);
                    }
                    return turns * duration;
                }
                return 0;
            }
        }
        0
    }
}
