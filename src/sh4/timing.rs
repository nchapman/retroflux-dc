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
    Alu,
    Transfer,
    Control,
    Fpu,
}

#[derive(Clone, Copy)]
struct Decode {
    timing: u8,
    handler: Handler,
}

// Like Flycast's OpPtr/OpDesc, key dispatch and timing by the fetched word,
// not the PC. Use the checked decoders to build these fields at compile time;
// reserved words still go through the FPU or control illegal-opcode paths.
static DECODE: [Decode; 65536] = {
    let mut table = [Decode {
        timing: 0,
        handler: Handler::Control,
    }; 65536];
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
        table[i] = Decode {
            timing: timing | ((end as u8) << 7),
            handler,
        };
        i += 1;
    }
    table
};

pub(super) fn ends_block(op: u16) -> bool {
    DECODE[usize::from(op)].timing & 128 != 0
}

pub(super) fn handler(op: u16) -> Handler {
    DECODE[usize::from(op)].handler
}

#[cfg(test)]
pub(super) fn defined(op: u16) -> bool {
    class(op) != 0
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Timing {
    // CONTROL also denotes no available partner, including on reset.
    pending_unit: u8,
    memory_charges: u8,
    block_cycles: u32,
}

crate::snapshot::record!(Timing {pending_unit,memory_charges,block_cycles}
 check |t| t.memory_charges<=3 && t.block_cycles<224 => crate::snapshot::invalid("memory issue counter"));

// Each row is an observed timing class. The column is the pending
// execution unit (three bits) followed by the saturating memory charge
// count (two bits). Only the first three memory ops pay two extra cycles;
// pairing consumes the issue slot but does not waive that surcharge.
// Padding to five bits per index keeps the hot lookup bounds-free.
static CHARGE: [[(u8, u8, u8); 32]; 32] = {
    let mut table = [[(0, 0, 0); 32]; 32];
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
            table[i][state] = (
                if paired { CONTROL } else { unit },
                charges + extra,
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
        if end || self.block_cycles >= 224 {
            *self = Self::default();
        }
    }

    /// Charge a completed instruction. A paired instruction can cost zero.
    pub(super) fn charge(&mut self, op: u16) -> u32 {
        let class = DECODE[usize::from(op)].timing & 31;
        // Older snapshots allow any pending byte. Values outside the
        // known units all compare unequal to every hardware unit.
        let state = ((self.pending_unit.min(7) << 2) | self.memory_charges) & 31;
        let (unit, charges, cost) = CHARGE[class as usize][state as usize];
        self.pending_unit = unit;
        self.memory_charges = charges;
        cost as u32
    }
}

#[cfg(test)]
mod tests {
    use super::{Timing, defined};

    #[test]
    fn issue_transitions_match_pairing_and_memory_rules() {
        for op in 0..=u16::MAX {
            let (issue, unit, memory) = super::CLASSES[usize::from(super::class(op))];
            for pending in [0, 1, 2, 3, 4, 5, 255] {
                for charges in 0..=3 {
                    let mut timing = Timing {
                        pending_unit: pending,
                        memory_charges: charges,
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
                    assert_eq!(timing.pending_unit, if paired { 0 } else { unit });
                    assert_eq!(timing.memory_charges, charges + extra);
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
