//! SH-4 execution. Flycast 6c97987, core/hw/sh4/{interpr,sh4_core_regs.cpp,
//! sh4_interrupts.cpp,sh4_if.h}. See PLAN.md for attribution and license.

mod alu;
mod control;
#[cfg(test)]
mod differential;
mod fpu;
pub(crate) mod reios;
#[cfg(test)]
mod tests;
mod timing;
mod transfer;

use control::Flow;
use timing::Timing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Fault {
    TlbRead = 0x40,
    TlbWrite = 0x60,
    InitialWrite = 0x80,
    ProtectionRead = 0xa0,
    ProtectionWrite = 0xc0,
    Read = 0xe0,
    Write = 0x100,
    Illegal = 0x180,
    SlotIllegal = 0x1a0,
    Disabled = 0x800,
    SlotDisabled = 0x820,
    FatalReturnSlot = 0xffff_fffe,
    Unsupported = 0xffff_ffff,
}

crate::snapshot::record!(Cpu {pc,r,bank,sr,ssr,spc,sgr,gbr,vbr,dbr,pr,mach,macl,fr,xf,fpul,fpscr,timing,sleeping}
 check |c| c.sr & !SR_MASK == 0 => crate::snapshot::invalid("reserved SH-4 status bits"));

impl Fault {
    fn in_slot(self) -> Self {
        match self {
            Self::Illegal => Self::SlotIllegal,
            Self::Disabled => Self::SlotDisabled,
            fault => fault,
        }
    }
}

pub(crate) trait Bus {
    fn read8(&mut self, addr: u32) -> Result<u8, Fault>;
    fn read16(&mut self, addr: u32) -> Result<u16, Fault>;
    fn read32(&mut self, addr: u32) -> Result<u32, Fault>;
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault>;
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault>;
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault>;
    fn read64(&mut self, addr: u32) -> Result<u64, Fault> {
        let lo = self.read32(addr)?;
        let hi = self.read32(addr.wrapping_add(4))?;
        Ok(u64::from(hi) << 32 | u64::from(lo))
    }
    fn write64(&mut self, addr: u32, value: u64) -> Result<(), Fault> {
        self.write32(addr, value as u32)?;
        self.write32(addr.wrapping_add(4), (value >> 32) as u32)
    }
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        self.read16(addr)
    }
    fn cache(&mut self, _op: u16, _addr: u32) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn bios(&mut self, _cpu: &mut Cpu) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn gd_start(&mut self, value: u32) -> Result<(), Fault> {
        self.write32(0xa05f_74f4, value)
    }
    fn interrupt(&self) -> Option<(u8, u32)> {
        None
    }
    fn event(&mut self, _offset: u32, _value: u32) {}
    fn status(&mut self, _sr: u32) {}
}

const BLOCKED: u32 = 1 << 28;
const PRIVILEGED_BANK: u32 = 3 << 29;
const SR_MASK: u32 = 0x7000_83f3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cpu {
    pub(crate) pc: u32,
    r: [u32; 16],
    bank: [u32; 8],
    sr: u32,
    ssr: u32,
    spc: u32,
    sgr: u32,
    gbr: u32,
    vbr: u32,
    dbr: u32,
    pr: u32,
    mach: u32,
    macl: u32,
    fr: [u32; 16],
    xf: [u32; 16],
    fpul: u32,
    fpscr: u32,
    timing: Timing,
    pub(crate) sleeping: bool,
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            pc: 0xa000_0000,
            r: [0; 16],
            bank: [0; 8],
            sr: 0x7000_00f0,
            ssr: 0,
            spc: 0,
            sgr: 0,
            gbr: 0,
            vbr: 0,
            dbr: 0,
            pr: 0,
            mach: 0,
            macl: 0,
            fr: [0; 16],
            xf: [0; 16],
            fpul: 0,
            fpscr: 0x40001,
            timing: Timing::default(),
            sleeping: false,
        }
    }
}

impl Cpu {
    fn set_sr(&mut self, value: u32) {
        let old = self.sr;
        self.sr = value & SR_MASK;
        self.update_bank(old);
    }

    fn update_bank(&mut self, old: u32) {
        let banked = |sr: u32| sr & PRIVILEGED_BANK == PRIVILEGED_BANK;
        if banked(old) != banked(self.sr) {
            self.r[..8].swap_with_slice(&mut self.bank);
        }
    }

    fn set_fpscr(&mut self, value: u32) {
        if (value ^ self.fpscr) & (1 << 21) != 0 {
            std::mem::swap(&mut self.fr, &mut self.xf);
        }
        // Flycast clears cause bits at status writes rather than on the next FPU op.
        self.fpscr = value & !0x3f000;
    }

    fn enter(&mut self, bus: &mut impl Bus, return_pc: u32, vector: u32) {
        self.ssr = self.sr;
        self.spc = return_pc;
        self.sgr = self.r[15];
        self.set_sr(self.sr | BLOCKED | PRIVILEGED_BANK);
        bus.status(self.sr);
        self.pc = self.vbr.wrapping_add(vector);
        self.sleeping = false;
    }

    pub(crate) fn poll_interrupt(&mut self, bus: &mut impl Bus) {
        if let Some((level, event)) = bus.interrupt()
            && self.sr & BLOCKED == 0
            && u32::from(level) > (self.sr >> 4) & 15
        {
            bus.event(0x28, event);
            self.enter(bus, self.pc, 0x600);
        }
    }

    fn fetch(&mut self, bus: &mut impl Bus) -> Result<u16, Fault> {
        if self.pc & 1 != 0 {
            return Err(Fault::Read);
        }
        let op = bus.fetch(self.pc)?;
        self.pc = self.pc.wrapping_add(2);
        Ok(op)
    }

    fn execute(&mut self, bus: &mut impl Bus, op: u16) -> Result<Flow, Fault> {
        if op >= 0xf000 {
            if self.sr & 0x8000 != 0 && Self::fpu_name(op).is_some() {
                return Err(Fault::Disabled);
            }
            self.fpu(op, bus)?;
        } else if !self.alu(op) && !self.transfer(op, bus)? {
            return self.control(op, bus);
        }
        Ok(Flow::Next)
    }

    // A delayed branch and its slot retire as one scheduling unit. Flycast
    // charges the slot first and commits a call's PR only after it succeeds.
    fn issue(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        let op = self.fetch(bus)?;
        let mut cycles = 0;
        if let Flow::Delayed {
            target,
            link,
            restore,
        } = self.execute(bus, op)?
        {
            let old = self.sr;
            // Flycast's ExecuteDelayslot_RTE treats slot exceptions as fatal.
            // Fetch with the old privilege, then expose SSR without swapping banks.
            let slot = self.fetch(bus).map_err(|fault| {
                if restore {
                    Fault::FatalReturnSlot
                } else {
                    fault.in_slot()
                }
            })?;
            if restore {
                self.sr = self.ssr & SR_MASK;
                bus.status(self.sr);
            }
            self.execute(bus, slot)
                .and_then(|flow| match flow {
                    Flow::Next => Ok(()),
                    _ => Err(Fault::SlotIllegal),
                })
                .map_err(|fault| {
                    if restore {
                        self.sr = old;
                        bus.status(old);
                        Fault::FatalReturnSlot
                    } else {
                        fault.in_slot()
                    }
                })?;
            cycles = self.timing.charge(slot);
            self.pc = target;
            if let Some(address) = link {
                self.pr = address;
            }
            if restore {
                self.update_bank(old);
                self.poll_interrupt(bus);
            }
        }
        Ok(cycles + self.timing.charge(op))
    }

    pub(crate) fn step(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        let pc = self.pc;
        match self.issue(bus) {
            Ok(cycles) => Ok(cycles),
            Err(fault)
                if self.sr & BLOCKED != 0
                    || matches!(fault, Fault::Unsupported | Fault::FatalReturnSlot) =>
            {
                Err(fault)
            }
            Err(fault) => {
                bus.event(0x24, fault as u32);
                let miss = matches!(fault, Fault::TlbRead | Fault::TlbWrite);
                self.enter(bus, pc, if miss { 0x400 } else { 0x100 });
                Ok(5)
            }
        }
    }
}
