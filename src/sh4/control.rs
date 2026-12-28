//! Branch and system instructions. Flycast 6c97987, interpr/sh4_opcodes.cpp.
use super::{BLOCKED, Bus, Cpu, Fault};
use retroflux_cpu::decoder;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Flow {
    Next,
    Delayed {
        target: u32,
        link: Option<u32>,
        restore: bool,
    },
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Push,
    Write,
    Pop,
}

impl Cpu {
    #[decoder(16, identify = control_name)]
    pub(super) fn control(&mut self, op: u16, bus: &mut impl Bus) -> Result<Flow, Fault> {
        let base = self.pc.wrapping_add(2);
        let branch = |target, call: bool| {
            Ok(Flow::Delayed {
                target,
                link: call.then_some(base),
                restore: false,
            })
        };
        match op {
            Branch("101 call:bool disp:s12") => branch(base.wrapping_add(disp << 1), call),
            Relative("0000 n:r4 00 jump:bool 00011") => branch(base.wrapping_add(self.r[n]), !jump),
            Absolute("0100 n:r4 00 jump:bool 01011") => branch(self.r[n], !jump),
            Return(0x000b) => branch(self.pr, false),
            Restore(0x002b) => Ok(Flow::Delayed {
                target: self.spc,
                link: None,
                restore: true,
            }),
            Conditional("1000 1 delayed:bool clear:bool 1 disp:s8") => {
                if (self.sr & 1 != 0) != clear {
                    let target = base.wrapping_add(disp << 1);
                    if delayed {
                        return branch(target, false);
                    }
                    self.pc = target;
                }
                Ok(Flow::Next)
            }
            Trap("11000011 vector:u8") => {
                bus.event(0x20, vector << 2);
                if self.sr & BLOCKED != 0 {
                    return Err(Fault::Unsupported);
                }
                bus.event(0x24, 0x160);
                self.enter(bus, self.pc, 0x100);
                Ok(Flow::Next)
            }
            Sleep(0x001b) => {
                self.sleeping = true;
                Ok(Flow::Next)
            }
            Nop(0x0009) => Ok(Flow::Next),
            NopZero(0x0000) => Ok(Flow::Next),
            Reios(0x085b) => bus.bios(self).map(|()| Flow::Next),
            LoadTlb(0x0038) => bus.cache(op, 0).map(|()| Flow::Next),
            Cache("0000 n:r4 10..0011") => bus.cache(op, self.r[n]).map(|()| Flow::Next),
            Allocate("0000 n:r4 11000011") => {
                bus.write32(self.r[n], self.r[0]).map(|()| Flow::Next)
            }
            ReadControl("0000 n:r4 sel:r4 0010") => self.system(bus, n, sel, false, Access::Read),
            ReadSpecial("0000 n:r4 sel:r4 1010") => self.system(bus, n, sel, true, Access::Read),
            PushControl("0100 n:r4 sel:r4 0011") => self.system(bus, n, sel, false, Access::Push),
            PushSpecial("0100 n:r4 sel:r4 0010") => self.system(bus, n, sel, true, Access::Push),
            PopControl("0100 n:r4 sel:r4 0111") => self.system(bus, n, sel, false, Access::Pop),
            PopSpecial("0100 n:r4 sel:r4 0110") => self.system(bus, n, sel, true, Access::Pop),
            WriteControl("0100 n:r4 sel:r4 1110") => self.system(bus, n, sel, false, Access::Write),
            WriteSpecial("0100 n:r4 sel:r4 1010") => self.system(bus, n, sel, true, Access::Write),
            _ => Err(Fault::Illegal),
        }
    }

    fn system(
        &mut self,
        bus: &mut impl Bus,
        n: usize,
        sel: usize,
        special: bool,
        access: Access,
    ) -> Result<Flow, Fault> {
        if special && matches!(sel, 5 | 6) && self.sr & 0x8000 != 0 {
            return Err(Fault::Disabled);
        }
        let regs = &mut self.regs;
        let reg = match (special, sel) {
            (false, 0) => &mut regs.sr,
            (false, 1) => &mut regs.gbr,
            (false, 2) => &mut regs.vbr,
            (false, 3) => &mut regs.ssr,
            (false, 4) => &mut regs.spc,
            (false, 8..=15) => &mut regs.bank[sel - 8],
            (true, 0) => &mut regs.mach,
            (true, 1) => &mut regs.macl,
            (true, 2) => &mut regs.pr,
            (true, 3) => &mut regs.sgr,
            (true, 5) => &mut regs.fpul,
            (true, 6) => &mut regs.fpscr,
            (true, 15) => &mut regs.dbr,
            _ => return Err(Fault::Illegal),
        };
        match access {
            Access::Read => regs.r[n] = *reg,
            Access::Push => {
                let addr = regs.r[n].wrapping_sub(4);
                bus.write32(addr, *reg)?;
                regs.r[n] = addr;
            }
            Access::Write | Access::Pop => {
                let value = if matches!(access, Access::Pop) {
                    let value = bus.read32(regs.r[n])?;
                    regs.r[n] = regs.r[n].wrapping_add(4);
                    value
                } else {
                    regs.r[n]
                };
                match (special, sel) {
                    (false, 0) => {
                        self.set_sr(value);
                        bus.status(self.sr);
                        self.poll_interrupt(bus);
                    }
                    (true, 6) => self.set_fpscr(value),
                    _ => *reg = value,
                }
            }
        }
        Ok(Flow::Next)
    }
}
