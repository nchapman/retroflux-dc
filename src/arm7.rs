//! AICA ARM7DI. Flycast interpreter reference, timing and notices: docs/arm7.md.

use crate::snapshot::{invalid, record};

mod alu;
mod decoded;
#[cfg(test)]
mod tests;
mod timing;
mod transfer;

pub(crate) trait Bus {
    fn read8(&mut self, addr: u32) -> u8;
    fn read32(&mut self, addr: u32) -> u32;
    fn write8(&mut self, addr: u32, value: u8);
    fn write32(&mut self, addr: u32, value: u32);
}

const N: u32 = 1 << 31;
const Z: u32 = 1 << 30;
const C: u32 = 1 << 29;
const V: u32 = 1 << 28;
const I: u32 = 1 << 7;
const F: u32 = 1 << 6;
const USER: u32 = 0x10;
const FIQ: u32 = 0x11;
const IRQ: u32 = 0x12;
const SVC: u32 = 0x13;
const ABORT: u32 = 0x17;
const UNDEFINED: u32 = 0x1b;
const SYSTEM: u32 = 0x1f;
const MODE: u32 = 31;

#[derive(Clone)]
pub(crate) struct Arm7 {
    // r15 is the visible pipeline value; pc is the next fetch address.
    r: [u32; 16],
    pc: u32,
    cpsr: u32,
    // User and system share slot zero. Active SP/LR live in r instead.
    bank: usize,
    stacks: [[u32; 2]; 6],
    saved: [u32; 6],
    other_high: [u32; 5],
    halted: bool,
    decoded: decoded::Cache,
}

record!(Arm7 { r, pc, cpsr, bank, stacks, saved, other_high, halted, decoded }
    check |cpu| cpu.cpsr & !(N | Z | C | V | I | F | MODE) == 0
        && Arm7::status_bank(cpu.cpsr) == Some(cpu.bank) => invalid("ARM7 status or register bank")
);

impl Default for Arm7 {
    fn default() -> Self {
        let mut r = [0; 16];
        r[13] = 0x0300_7f00;
        r[15] = 4;
        let mut stacks = [[0; 2]; 6];
        stacks[2][0] = 0x0300_7fa0;
        Self {
            r,
            pc: 0,
            cpsr: F | SVC,
            bank: 3,
            stacks,
            saved: [0; 6],
            other_high: [0; 5],
            halted: false,
            decoded: decoded::Cache::default(),
        }
    }
}

impl Arm7 {
    /// Copy everything but decoded instructions, which always check memory.
    pub(crate) fn copy_state(&mut self, from: &Self) {
        let Self {
            r,
            pc,
            cpsr,
            bank,
            stacks,
            saved,
            other_high,
            halted,
            decoded: _,
        } = from;
        self.r = *r;
        self.pc = *pc;
        self.cpsr = *cpsr;
        self.bank = *bank;
        self.stacks = *stacks;
        self.saved = *saved;
        self.other_high = *other_high;
        self.halted = *halted;
    }

    fn status_bank(value: u32) -> Option<usize> {
        Some(match value & MODE {
            USER | SYSTEM => 0,
            FIQ => 1,
            IRQ => 2,
            SVC => 3,
            ABORT => 4,
            UNDEFINED => 5,
            _ => return None,
        })
    }

    fn set_status(&mut self, value: u32) {
        let Some(next) = Self::status_bank(value) else {
            self.halted = true;
            return;
        };
        if next != self.bank {
            if next == 1 || self.bank == 1 {
                self.r[8..13].swap_with_slice(&mut self.other_high);
            }
            self.stacks[self.bank].copy_from_slice(&self.r[13..15]);
            self.r[13..15].copy_from_slice(&self.stacks[next]);
            self.bank = next;
        }
        self.cpsr = value & (N | Z | C | V | I | F | MODE);
    }

    fn exception(&mut self, mode: u32, vector: u32) {
        let old = self.cpsr;
        // Flycast's synchronous mode switch takes flags from the outgoing
        // SPSR before replacing the destination SPSR. FIQ keeps live NZCV.
        let entry = if mode == FIQ {
            old | F
        } else if self.bank == 0 {
            old
        } else {
            self.saved[self.bank]
        };
        self.set_status((entry & !MODE) | mode | I);
        self.saved[self.bank] = old;
        // FIQ is sampled before fetch. Synchronous traps see the advanced PC.
        self.r[14] = self.pc.wrapping_add(4);
        self.pc = vector;
    }

    fn undefined(&mut self) -> u32 {
        self.exception(UNDEFINED, 4);
        0
    }

    #[inline(always)]
    fn condition(&self, cond: u32) -> bool {
        // For each NZCV, the conditions it satisfies. The last always holds
        // and its opposite never does.
        const PASSES: [u16; 16] = {
            let mut passes = [0; 16];
            let mut flags = 0;
            while flags < 16 {
                let (n, z) = (flags & 8 != 0, flags & 4 != 0);
                let (c, v) = (flags & 2 != 0, flags & 1 != 0);
                let holds = [z, c, n, v, c && !z, n == v, !z && n == v, true];
                let mut i = 0;
                while i < 8 {
                    passes[flags] |= if holds[i] { 1 } else { 2 } << (2 * i);
                    i += 1;
                }
                flags += 1;
            }
            passes
        };
        PASSES[(self.cpsr >> 28) as usize] >> cond & 1 != 0
    }

    /// The arm64 dispatcher samples FIQ between blocks, not between words.
    pub(crate) fn run_block(&mut self, bus: &mut impl Bus, fiq: bool) -> u32 {
        let mut elapsed = 0;
        for index in 0..32 {
            let (clocks, end) = self.issue(bus, fiq && index == 0);
            elapsed += clocks;
            if end || self.halted {
                break;
            }
        }
        elapsed
    }

    /// Sample the latched FIQ line, then execute one instruction. Return ARM clocks.
    pub(crate) fn step(&mut self, bus: &mut impl Bus, fiq: bool) -> u32 {
        if self.halted {
            return 6;
        }
        let op = self.fetch(bus, fiq);
        if self.condition(op >> 28) {
            6 + self.execute(op, bus)
        } else {
            6
        }
    }

    /// Execute one instruction. Return its clocks within a compiled block,
    /// and whether it ends one.
    #[inline(always)]
    fn issue(&mut self, bus: &mut impl Bus, fiq: bool) -> (u32, bool) {
        if self.halted {
            return (6, true);
        }
        let op = self.fetch(bus, fiq);
        let decoded = self.decoded.get(self.pc, op);
        let cost = if self.condition(op >> 28) {
            6 + self.execute_decoded(&decoded, bus)
        } else {
            6
        };
        (decoded.clocks(cost), decoded.ends)
    }

    #[inline(always)]
    fn fetch(&mut self, bus: &mut impl Bus, fiq: bool) -> u32 {
        if fiq && self.cpsr & F == 0 {
            self.exception(FIQ, 0x1c);
        }
        let addr = self.pc & 0x1f_ffff;
        let op = if addr & 3 == 0 {
            bus.read32(addr)
        } else {
            // Plain LDM can leave the fetch pointer unaligned. Unlike a data
            // read, the interpreter fetches consecutive bytes, not a rotation.
            u32::from_le_bytes(std::array::from_fn(|i| {
                bus.read8((addr + i as u32) & 0x1f_ffff)
            }))
        };
        self.r[15] = self.pc.wrapping_add(8);
        self.pc = self.pc.wrapping_add(4);
        op
    }

    // Handlers return the surcharge above the six clocks charged even for NV.
    #[retroflux_cpu::decoder(32)]
    fn execute(&mut self, op: u32, bus: &mut impl Bus) -> u32 {
        match op {
            Data(".... 00 ...... rn:r4 rd:r4 ............") => {
                if op & 0x0200_0090 == 0x90 {
                    self.extension(op, bus)
                } else if op & 0x0190_0000 == 0x0100_0000 {
                    self.status(op)
                } else {
                    self.data(op, rn, rd)
                }
            }
            Single(".... 01 reg:bool ..... rn:r4 rd:r4 offset:u12") => {
                let delta = if reg {
                    if offset & 16 != 0 {
                        return self.undefined();
                    }
                    self.shift_operand(offset).0
                } else {
                    offset
                };
                self.single(bus, op, rn, rd, delta)
            }
            Block(".... 100 ..... rn:r4 list:u16") => self.block(bus, op, rn, list),
            Branch(".... 101 link:bool displacement:s24") => {
                if link {
                    self.r[14] = self.pc;
                }
                self.pc = self.r[15].wrapping_add(displacement << 2);
                3
            }
            Swi(".... 1111 ........................") => {
                self.exception(SVC, 8);
                3
            }
            _ => self.undefined(),
        }
    }

    #[retroflux_cpu::decoder(32)]
    fn extension(&mut self, op: u32, bus: &mut impl Bus) -> u32 {
        match op {
            Multiply(".... 000000 .. hi:r4 lo:r4 rs:r4 1001 rm:r4") => {
                self.multiply(op, hi, lo, rs, rm)
            }
            MultiplyLong(".... 00001 ... hi:r4 lo:r4 rs:r4 1001 rm:r4") => {
                self.multiply(op, hi, lo, rs, rm)
            }
            Swap(".... 00010 byte:bool 00 rn:r4 rd:r4 0000 1001 rm:r4") => {
                self.swap(bus, byte, rn, rd, rm);
                0
            }
            SignedLoad(".... 000 .. immediate:bool . 1 rn:r4 rd:r4 high:u4 11 . 1 low:r4") => {
                let delta = if immediate {
                    (high << 4) | low as u32
                } else {
                    self.r[low]
                };
                self.single(bus, op, rn, rd, delta)
            }
            _ => self.undefined(),
        }
    }

    #[retroflux_cpu::decoder(32)]
    fn status(&mut self, op: u32) -> u32 {
        match op {
            Mrs(".... 00010 saved:bool 00 1111 rd:r4 000000000000") => {
                self.r[rd] = if saved {
                    self.saved[self.bank]
                } else {
                    self.cpsr
                };
                0
            }
            Msr(".... 00 immediate:bool 10 saved:bool 10 fields:u4 1111 operand:u12") => {
                let value = if immediate {
                    Self::immediate(operand)
                } else if operand < 16 {
                    self.r[operand as usize]
                } else {
                    return self.undefined();
                };
                let mut mask = 0;
                for i in 0..4 {
                    if fields & (1 << i) != 0 {
                        mask |= 0xff << (8 * i);
                    }
                }
                if saved {
                    if self.bank != 0 {
                        let saved = &mut self.saved[self.bank];
                        *saved = (*saved & !mask) | (value & mask);
                    }
                } else {
                    if self.cpsr & MODE == USER {
                        mask &= N | Z | C | V;
                    }
                    self.set_status((self.cpsr & !mask) | (value & mask) | 0x10);
                }
                0
            }
            _ => self.undefined(),
        }
    }
}
