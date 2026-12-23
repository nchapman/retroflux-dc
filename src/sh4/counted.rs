//! Prove a constant increment per loop turn, not just an unchanged CPU.
//! The ordinary interpreter supplies the results and costs. The whitelist
//! below checks only the algebra of the operations (Flycast 6c97987,
//! core/hw/sh4/interpr/sh4_opcodes.cpp, flyinghead and contributors, GPL v2).

use super::{Bus, Cpu};

fn project(first: u32, second: u32, turns: u32) -> u32 {
    first.wrapping_add(second.wrapping_sub(first).wrapping_mul(turns))
}

// Register arithmetic is modulo 2^32. A signed comparison is linear only
// while neither operand crosses the signed boundary over the skipped turns.
fn endpoint(first: u32, second: u32, last: u32) -> Option<i32> {
    let delta = i64::from(second.wrapping_sub(first) as i32);
    i32::try_from(i64::from(first as i32) + delta * i64::from(last)).ok()
}

#[derive(Clone, Copy, Default)]
struct Inputs {
    pc: u32,
    n: u32,
    m: u32,
}

impl Inputs {
    fn stable(self, next: Self, op: u16, last: u32) -> Option<()> {
        if self.pc != next.pc {
            return None;
        }
        match op {
            // NOP, ADD immediate, PC-relative loads, MOV immediate, BT/BF.
            0x0009
            | 0x7000..=0x7fff
            | 0x9000..=0x9fff
            | 0xd000..=0xefff
            | 0x8900..=0x89ff
            | 0x8b00..=0x8bff => Some(()),
            // Longword stores and loads require invariant base registers.
            0x1000..=0x1fff if self.n == next.n => Some(()),
            0x5000..=0x5fff if self.m == next.m => Some(()),
            _ => match op & 0xf00f {
                0x6003 | 0x300c | 0x3008 => Some(()), // MOV, ADD, SUB
                0x6002 if self.m == next.m => Some(()),
                0x2002 if self.n == next.n => Some(()),
                0x3003 | 0x3007 => {
                    let n = endpoint(self.n, next.n, last)?;
                    let m = endpoint(self.m, next.m, last)?;
                    // The difference is affine, so agreement at both ends
                    // proves CMP/GE or CMP/GT sets the same T throughout.
                    let compare = |a: i32, b: i32| if op & 4 == 0 { a >= b } else { a > b };
                    (compare(self.n as i32, self.m as i32) == compare(n, m)).then_some(())
                }
                _ => None,
            },
        }
    }
}

impl Cpu {
    // The caller supplies a private, forwarding bus with immutable code and
    // a single writable word. No speculative mutation escapes on rejection.
    pub(crate) fn counted(
        &mut self,
        bus: &mut impl Bus,
        slot: u32,
        word: u32,
        budget: u64,
    ) -> Option<(u64, u32)> {
        let mut trial = self.clone();
        let mut trace = [Inputs::default(); 16];
        let mut cost = 0;
        let mut turns = 0;
        let mut first = self.r;
        let mut first_word = word;
        for pass in 0..2 {
            for row in &mut trace {
                let op = bus.fetch(trial.pc).ok()?;
                let inputs = Inputs {
                    pc: trial.pc,
                    n: trial.r[usize::from(op >> 8 & 15)],
                    m: trial.r[usize::from(op >> 4 & 15)],
                };
                if pass == 0 {
                    inputs.stable(inputs, op, 0)?;
                    *row = inputs;
                } else {
                    row.stable(inputs, op, turns - 1)?;
                }
                let cycles = trial.step_decoded(bus).ok()?;
                if pass == 0 {
                    cost += u64::from(cycles);
                }
                if trial.pc == self.pc {
                    break;
                }
            }
            if trial.pc != self.pc
                || trial.timing != self.timing
                || trial.sr != self.sr
                || cost == 0
            {
                return None;
            }
            let next = bus.read32(slot).ok()?;
            if pass == 0 {
                turns = u32::try_from((budget - 1) / cost).ok()?;
                if turns < 3 {
                    return None;
                }
                first = trial.r;
                first_word = next;
            } else if next != project(word, first_word, 2) {
                return None;
            }
        }
        // For an affine turn F, F(x + d) = F(x) + d proves the same delta
        // for every step along d, subject to the branch guards above.
        let mut result = self.r;
        for (i, value) in result.iter_mut().enumerate() {
            if trial.r[i] != project(*value, first[i], 2) {
                return None;
            }
            *value = project(*value, first[i], turns);
        }
        self.r = result;
        let cycles = cost * u64::from(turns);
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter, add};
            add(Counter::PollTurns, u64::from(turns));
            add(Counter::PollCycles, cycles);
        }
        Some((cycles, project(word, first_word, turns)))
    }
}
