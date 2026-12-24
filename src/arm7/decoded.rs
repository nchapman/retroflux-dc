//! Instructions as last decoded at each address, so a loop is decoded once.
//! Every fetch compares the word, so nothing has to notice code changing.
use super::{Arm7, Bus, timing};
use crate::snapshot::Field;
use retroflux_cpu::Word;

const ENTRIES: usize = 1024;

/// Forms worth their own path. None of them reads the shifter carry, uses R15
/// as a destination or shifts by a register, unless it says otherwise.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    MovImm,
    MovReg,
    AddImm,
    AddReg,
    SubImm,
    SubReg,
    AndImm,
    AndReg,
    OrrImm,
    OrrReg,
    BicImm,
    CmpImm,
    CmpReg,
    /// TST with an immediate that leaves the carry alone.
    TstImm,
    SubsImm,
    /// Any other data processing.
    Data,
    /// Loads and stores without writeback.
    LoadImm,
    LoadReg,
    LoadByteImm,
    LoadByteReg,
    StoreImm,
    StoreByteImm,
    /// Any other transfer with an immediate offset.
    Single,
    Block,
    Branch,
    BranchLink,
    Other,
}

#[derive(Clone, Copy)]
pub(super) struct Decoded {
    pub(super) op: u32,
    /// Immediate, signed offset or shift distance.
    value: u32,
    kind: Kind,
    rn: u8,
    rd: u8,
    /// Clocks to charge, with those `run` reports added if `measured`.
    clocks: u8,
    measured: bool,
    pub(super) ends: bool,
}

impl Decoded {
    fn new(op: u32) -> Self {
        // No instruction costs this much, so it shows where it was added.
        const MEASURED: u32 = 1 << 16;
        let (clocks, ends) = timing::issue(op, MEASURED);
        let (kind, value) = classify(op);
        Self {
            op,
            value,
            kind,
            rn: (op >> 16 & 15) as u8,
            rd: (op >> 12 & 15) as u8,
            clocks: (clocks % MEASURED) as u8,
            measured: clocks >= MEASURED,
            ends,
        }
    }

    pub(super) fn clocks(&self, interpreted: u32) -> u32 {
        u32::from(self.clocks) + if self.measured { interpreted } else { 0 }
    }
}

fn classify(op: u32) -> (Kind, u32) {
    let to_pc = op >> 12 & 15 == 15;
    match op >> 25 & 7 {
        0 if op & 0x90 == 0x90 => (Kind::Other, 0),
        0 | 1 if op & 0x0190_0000 == 0x0100_0000 => (Kind::Other, 0),
        0 | 1 => {
            let immediate = op & 1 << 25 != 0;
            // A distance of zero means RRX, or 32 for LSR and ASR.
            let plain = immediate || (op & 16 == 0 && (op & 0x60 == 0 || op & 0xf80 != 0));
            let value = if immediate {
                Arm7::immediate(op)
            } else {
                op >> 7 & 31
            };
            let kind = match (op >> 20 & 31, immediate) {
                _ if to_pc || !plain => Kind::Data,
                (0x00, true) => Kind::AndImm,
                (0x00, false) => Kind::AndReg,
                (0x04, true) => Kind::SubImm,
                (0x04, false) => Kind::SubReg,
                (0x05, true) => Kind::SubsImm,
                (0x08, true) => Kind::AddImm,
                (0x08, false) => Kind::AddReg,
                (0x11, true) if op & 0xf00 == 0 => Kind::TstImm,
                (0x15, true) => Kind::CmpImm,
                (0x15, false) => Kind::CmpReg,
                (0x18, true) => Kind::OrrImm,
                (0x18, false) => Kind::OrrReg,
                (0x1a, true) => Kind::MovImm,
                (0x1a, false) => Kind::MovReg,
                (0x1c, true) => Kind::BicImm,
                _ => Kind::Data,
            };
            (kind, value)
        }
        2 => {
            let offset = op & 4095;
            let up = op & 1 << 23 != 0;
            // P set and W clear.
            if op & 0x0120_0000 != 0x0100_0000 || to_pc {
                return (Kind::Single, offset);
            }
            let kind = match (op & 1 << 20 != 0, op & 1 << 22 != 0) {
                (true, false) => Kind::LoadImm,
                (true, true) => Kind::LoadByteImm,
                (false, false) => Kind::StoreImm,
                (false, true) => Kind::StoreByteImm,
            };
            (kind, if up { offset } else { offset.wrapping_neg() })
        }
        3 => {
            let shifts = op & 16 == 0 && (op & 0x60 == 0 || op & 0xf80 != 0);
            // P, U and L set, W clear.
            if op & 0x01b0_0000 != 0x0190_0000 || to_pc || !shifts {
                (Kind::Other, 0)
            } else if op & 1 << 22 != 0 {
                (Kind::LoadByteReg, op >> 7 & 31)
            } else {
                (Kind::LoadReg, op >> 7 & 31)
            }
        }
        4 => (Kind::Block, 0),
        5 => {
            // Relative to the next instruction, not the one after.
            let displacement = (((op << 8) as i32) >> 6) as u32;
            let kind = if op & 1 << 24 != 0 {
                Kind::BranchLink
            } else {
                Kind::Branch
            };
            (kind, displacement.wrapping_add(4))
        }
        _ => (Kind::Other, 0),
    }
}

#[derive(Clone)]
pub(super) struct Cache(Box<[Decoded; ENTRIES]>);

impl Default for Cache {
    fn default() -> Self {
        Self(Box::new([Decoded::new(0); ENTRIES]))
    }
}

/// Follows from memory, so a snapshot has nothing to record.
impl Field for Cache {
    fn size(&self) -> usize {
        0
    }
    fn save(&self, _: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        Ok(())
    }
    fn load(&mut self, _: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        Ok(())
    }
}

impl Cache {
    #[inline(always)]
    pub(super) fn get(&mut self, pc: u32, op: u32) -> Decoded {
        let entry = &mut self.0[pc as usize / 4 % ENTRIES];
        if entry.op != op {
            *entry = Decoded::new(op);
        }
        *entry
    }
}

impl Arm7 {
    /// Rm shifted by a constant other than RRX and 32.
    #[inline(always)]
    fn shifted(&self, d: &Decoded) -> u32 {
        let x = self.r[(d.op & 15) as usize];
        match d.op >> 5 & 3 {
            0 => x << (d.value & 31),
            1 => x >> (d.value & 31),
            2 => ((x as i32) >> (d.value & 31)) as u32,
            _ => x.rotate_right(d.value),
        }
    }

    /// The same as `execute`, which decodes from nothing.
    #[inline(always)]
    pub(super) fn execute_decoded(&mut self, d: &Decoded, bus: &mut impl Bus) -> u32 {
        let (rn, rd) = (usize::from(d.rn & 15), usize::from(d.rd & 15));
        let a = self.r[rn];
        let at = a.wrapping_add(d.value);
        match d.kind {
            Kind::MovImm => self.r[rd] = d.value,
            Kind::MovReg => self.r[rd] = self.shifted(d),
            Kind::AddImm => self.r[rd] = at,
            Kind::AddReg => self.r[rd] = a.wrapping_add(self.shifted(d)),
            Kind::SubImm => self.r[rd] = a.wrapping_sub(d.value),
            Kind::SubReg => self.r[rd] = a.wrapping_sub(self.shifted(d)),
            Kind::AndImm => self.r[rd] = a & d.value,
            Kind::AndReg => self.r[rd] = a & self.shifted(d),
            Kind::OrrImm => self.r[rd] = a | d.value,
            Kind::OrrReg => self.r[rd] = a | self.shifted(d),
            Kind::BicImm => self.r[rd] = a & !d.value,
            Kind::CmpImm => self.compare(a, d.value),
            Kind::CmpReg => self.compare(a, self.shifted(d)),
            Kind::TstImm => {
                let result = a & d.value;
                self.nz(result.high_bit(), result == 0);
            }
            Kind::SubsImm => {
                self.compare(a, d.value);
                self.r[rd] = a.wrapping_sub(d.value);
            }
            Kind::Data => return self.data(d.op, rn, rd),
            Kind::LoadImm => {
                self.r[rd] = super::transfer::read_word(bus, at);
                return 4;
            }
            Kind::LoadReg => {
                let addr = a.wrapping_add(self.shifted(d));
                self.r[rd] = super::transfer::read_word(bus, addr);
                return 4;
            }
            Kind::LoadByteImm => {
                self.r[rd] = bus.read8(at).into();
                return 4;
            }
            Kind::LoadByteReg => {
                self.r[rd] = bus.read8(a.wrapping_add(self.shifted(d))).into();
                return 4;
            }
            Kind::StoreImm => {
                super::transfer::write_word(bus, at, self.r[rd]);
                return 3;
            }
            Kind::StoreByteImm => {
                bus.write8(at, self.r[rd] as u8);
                return 3;
            }
            Kind::Single => return self.single(bus, d.op, rn, rd, d.value),
            Kind::Block => return self.block(bus, d.op, rn, d.op & 0xffff),
            Kind::Branch => {
                self.pc = self.pc.wrapping_add(d.value);
                return 3;
            }
            Kind::BranchLink => {
                self.r[14] = self.pc;
                self.pc = self.pc.wrapping_add(d.value);
                return 3;
            }
            Kind::Other => return self.execute(d.op, bus),
        }
        0
    }

    #[inline(always)]
    fn compare(&mut self, a: u32, b: u32) {
        let diff = a.sub_flags(b, false, 0);
        self.cpsr = self.cpsr & 0x0fff_ffff
            | u32::from(diff.value.high_bit()) << 31
            | u32::from(diff.value == 0) << 30
            | u32::from(!diff.borrow) << 29
            | u32::from(diff.overflow) << 28;
    }
}
