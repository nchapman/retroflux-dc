//! Ratio-one SH-4 issue timing. See docs/sh4-timing.md for scope and provenance.
//! Dispatch reference: Flycast 6c97987, core/hw/sh4/interpr/sh4_interpreter.cpp
//! and sh4_opcode_list.cpp (flyinghead and contributors, GPL v2).

mod observations;

use observations::{CLASSES, PAGES, WORDS};

const CONTROL: u8 = 0;
const MOVE: u8 = 1;

const fn class(op: u16) -> u8 {
    let word = op as usize;
    let page = PAGES[word / 64] as usize;
    WORDS[page * 64 + word % 64]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handler {
    Alu = 0,
    Transfer = 1,
    Control = 2,
    Fpu = 3,
}

// Like Flycast's OpPtr/OpDesc, key dispatch and timing by the fetched word,
// not the PC. Use the checked decoders to build these fields at compile time;
// reserved words still go through the FPU or control illegal-opcode paths.
// One byte per opcode: end flag, five-bit timing class, two-bit handler.
static DECODE: [u8; 65536] = {
    let mut table = [0; 65536];
    let mut i = 0;
    while i < table.len() {
        let op = i as u16;
        let timing = class(op);
        let handler = if op >= 0xf000 {
            Handler::Fpu
        } else if super::Cpu::alu_name(op).is_some() {
            Handler::Alu
        } else if super::Cpu::transfer_name(op).is_some() {
            Handler::Transfer
        } else {
            Handler::Control
        };

        // Non-delayed exits: conditional branch, trap, sleep, REIOS,
        // SR or FPSCR load. Delayed exits are known from the flow.
        let end = matches!(op >> 8, 0x89 | 0x8b | 0xc3)
            || matches!(op, 0x001b | 0x085b)
            || matches!(op & 0xf0ff, 0x400e | 0x4007 | 0x406a | 0x4066);
        assert!(timing < 32);
        table[i] = ((end as u8) << 7) | (timing << 2) | handler as u8;
        i += 1;
    }
    table
};

pub(super) fn ends_block(op: u16) -> bool {
    DECODE[usize::from(op)] & 128 != 0
}

pub(super) fn handler(op: u16) -> Handler {
    match DECODE[usize::from(op)] & 3 {
        0 => Handler::Alu,
        1 => Handler::Transfer,
        2 => Handler::Control,
        _ => Handler::Fpu,
    }
}

/// Whether an instruction has a timing class. Reserved words have none.
pub(super) fn defined(op: u16) -> bool {
    class(op) != 0
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Timing {
    // CONTROL also denotes no available partner, including on reset.
    issue: Issue,
    block_cycles: u32,
}

crate::snapshot::record!(Timing {issue,block_cycles}
 check |t| t.block_cycles<224 => crate::snapshot::invalid("memory issue counter"));

// The low five bits index CHARGE directly. Older snapshots admit any
// pending byte. Keep unknown units verbatim for a round trip, but index
// them as unit 7 (unequal to every real unit) until the next issue.
#[derive(Default, Clone, Debug, PartialEq, Eq, Hash)]
struct Issue(u16);

impl Issue {
    fn new(unit: u8, charges: u8) -> Self {
        let saved = if unit > 7 { u16::from(unit) << 8 } else { 0 };
        Self(saved | u16::from((unit.min(7) << 2) | charges))
    }

    fn unit(&self) -> u8 {
        if self.0 > 31 {
            (self.0 >> 8) as u8
        } else {
            (self.0 >> 2) as u8
        }
    }

    fn charges(&self) -> u8 {
        (self.0 & 3) as u8
    }
}

impl crate::snapshot::Field for Issue {
    fn size(&self) -> usize {
        2
    }

    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&self.unit())?;
        w.write(&self.charges())
    }

    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        let unit = r.read()?;
        let charges = r.read()?;
        if charges > 3 {
            return Err(crate::snapshot::invalid("memory issue counter"));
        }
        *self = Self::new(unit, charges);
        Ok(())
    }
}

// Each row is an observed timing class. The column is the pending
// execution unit (three bits) followed by the saturating memory charge
// count (two bits). Only the first three memory ops pay two extra cycles;
// pairing consumes the issue slot but does not waive that surcharge.
// Padding to five bits per index keeps the hot lookup bounds-free.
static CHARGE: [[(u8, u8); 32]; 32] = {
    let mut table = [[(0, 0); 32]; 32];
    let mut i = 0;
    while i < CLASSES.len() {
        let (issue, unit, memory) = CLASSES[i];
        assert!(unit < 7);
        let mut state = 0;
        while state < 32 {
            let prev = state as u8 >> 2;
            let charges = state as u8 & 3;
            let paired = prev != CONTROL && unit != CONTROL && (unit == MOVE || unit != prev);
            let extra = (memory && charges < 3) as u8;
            let next = if paired { CONTROL } else { unit };
            table[i][state] = (
                (next << 2) | (charges + extra),
                (if paired { 0 } else { issue }) + 2 * extra,
            );
            state += 1;
        }
        i += 1;
    }
    table
};

impl Timing {
    // Flycast dyna/driver.cpp caps a block at half a scheduler slice.
    // The cap is checked before decoding the next non-slot instruction.
    pub(super) fn retire(&mut self, cost: u32, end: bool) {
        self.block_cycles += cost;
        if end || self.reaches_limit(0) {
            *self = Self::default();
        }
    }

    /// Whether the block ends once it has issued `cost` more.
    pub(super) fn reaches_limit(&self, cost: u32) -> bool {
        self.block_cycles + cost >= 224
    }

    /// Cycles issued since the block started, always below the 224 cap.
    pub(super) fn elapsed(&self) -> u32 {
        self.block_cycles
    }

    /// Like `charge`, for a guest that maps pages. Memory operations that
    /// pay extra then pay five cycles.
    pub(super) fn charge_mapped(&mut self, op: u16) -> u32 {
        let before = self.issue.charges();
        let cost = self.charge(op);
        cost + 3 * u32::from(self.issue.charges() - before)
    }

    /// Charge a completed instruction. A paired instruction can cost zero.
    pub(super) fn charge(&mut self, op: u16) -> u32 {
        let class = (DECODE[usize::from(op)] >> 2) & 31;
        let (next, cost) = CHARGE[class as usize][usize::from(self.issue.0) & 31];
        self.issue = Issue(u16::from(next));
        cost as u32
    }
}

#[cfg(test)]
mod tests {
    use super::{Timing, defined};

    #[test]
    fn packed_dispatch_keeps_handlers_and_block_boundaries_independent() {
        use super::{Handler, ends_block, handler};
        for (op, expected, end) in [
            (0x7001, Handler::Alu, false),
            (0x6122, Handler::Transfer, false),
            (0xf120, Handler::Fpu, false),
            (0x0009, Handler::Control, false),
            (0x8900, Handler::Control, true),
            (0x8bff, Handler::Control, true),
            (0x8d00, Handler::Control, false), // delayed exit handled by flow
            (0xc312, Handler::Control, true),
            (0x470e, Handler::Control, true),
        ] {
            assert_eq!(handler(op), expected, "{op:04x}");
            assert_eq!(ends_block(op), end, "{op:04x}");
        }
    }

    #[test]
    fn timing_preserves_the_six_byte_snapshot_including_unknown_units() {
        use crate::snapshot::Field;
        use retroflux_state::{Reader, Writer};

        for pending in 0..=u8::MAX {
            for charges in 0..=3 {
                let bytes = [pending, charges, 223, 0, 0, 0];
                let mut timing = Timing::default();
                timing.load(&mut Reader::new(&bytes[..])).unwrap();
                assert_eq!(timing.size(), bytes.len());
                let mut saved = [0; 6];
                timing.save(&mut Writer::new(&mut saved[..])).unwrap();
                assert_eq!(saved, bytes);
                // A pending non-control unit can pair with a move.
                assert_eq!(timing.charge(0x6123), u32::from(pending == 0));
            }
        }
        for bytes in [[0, 4, 0, 0, 0, 0], [0, 0, 224, 0, 0, 0]] {
            assert!(
                Timing::default()
                    .load(&mut Reader::new(&bytes[..]))
                    .is_err()
            );
        }
    }

    #[test]
    fn issue_transitions_match_pairing_and_memory_rules() {
        for op in 0..=u16::MAX {
            let (issue, unit, memory) = super::CLASSES[usize::from(super::class(op))];
            for pending in [0, 1, 2, 3, 4, 5, 255] {
                for charges in 0..=3 {
                    let mut timing = Timing {
                        issue: super::Issue::new(pending, charges),
                        block_cycles: 0,
                    };
                    let paired = match (pending, unit) {
                        (0, _) | (_, 0) => false,
                        (_, 1) => true,
                        (a, b) => a != b,
                    };
                    let extra = u8::from(memory && charges != 3);
                    let cycles = if paired { 0 } else { issue };
                    assert_eq!(timing.charge(op), u32::from(cycles + extra * 2), "{op:04x}");
                    assert_eq!(timing.issue.unit(), if paired { 0 } else { unit });
                    assert_eq!(timing.issue.charges(), charges + extra);
                }
            }
        }
    }

    #[test]
    fn cold_issue_costs_cover_the_entire_word_space() {
        let mut counts = [0; 101];
        for op in 0..=u16::MAX {
            let cost = Timing::default().charge(op);
            assert_eq!(defined(op), cost != 0, "{op:04x}");
            counts[cost as usize] += 1;
        }
        assert_eq!(counts[..8], [6485, 29814, 1601, 25489, 785, 305, 784, 272]);
        assert_eq!(counts[100], 1);
    }

    #[test]
    fn recognizes_extensions_and_sparse_fpu_encodings() {
        for op in [0x0000, 0x085b, 0xf0fd, 0xf1fd, 0xf3fd, 0xfbfd] {
            assert!(defined(op), "{op:04x}");
        }
        for op in [0x0001, 0xf7fd, 0xfffd, 0xffff] {
            assert!(!defined(op), "{op:04x}");
        }
    }

    #[test]
    fn pairs_consume_both_slots_even_for_two_moves() {
        let mut timing = Timing::default();
        let ops = [0x0009, 0x6123, 0x312c, 0x323c, 0xf123, 0xf123];
        assert_eq!(ops.map(|op| timing.charge(op)), [1, 0, 1, 1, 0, 1]);
    }

    #[test]
    fn control_operations_cannot_pair_on_either_side() {
        let mut timing = Timing::default();
        let ops = [0x0009, 0xc300, 0x0009, 0x085b, 0x0009];
        assert_eq!(ops.map(|op| timing.charge(op)), [1, 7, 1, 100, 1]);
    }

    #[test]
    fn first_three_memory_surcharges_survive_pairing_and_checkpoint() {
        let mut timing = Timing::default();
        assert_eq!(timing.charge(0x0038), 3); // LDTLB counts too
        assert_eq!(timing.charge(0x0009), 1);
        let mut restored = timing.clone();
        let loads = [0x6122; 4];
        assert_eq!(loads.map(|op| timing.charge(op)), [2, 3, 1, 1]);
        assert_eq!(loads.map(|op| restored.charge(op)), [2, 3, 1, 1]);
        assert_eq!(timing, restored);
    }
}
