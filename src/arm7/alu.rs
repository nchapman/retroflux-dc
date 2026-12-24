//! Data processing and multiplier. Reference and notices: docs/arm7.md.
use super::{Arm7, C, N, V, Z};
use retroflux_cpu::Word;

impl Arm7 {
    pub(super) fn immediate(op: u32) -> u32 {
        (op & 255).rotate_right((op >> 7) & 30)
    }

    pub(super) fn shift_operand(&mut self, op: u32) -> (u32, bool) {
        let carry = self.cpsr & C != 0;
        let by_register = op & 16 != 0;
        let count = if by_register {
            let rs = self.r[(op >> 8 & 15) as usize];
            // Rs sees PC+8; Rm and Rn are sampled one cycle later.
            self.r[15] = self.r[15].wrapping_add(4);
            rs & 255
        } else {
            op >> 7 & 31
        };
        let x = self.r[(op & 15) as usize];
        if by_register && count == 0 {
            // Flycast samples bit 31 even for a zero register ROR.
            return (
                x,
                if op & 0x60 == 0x60 {
                    x.high_bit()
                } else {
                    carry
                },
            );
        }
        match (op >> 5 & 3, count) {
            (0, 0) => (x, carry),
            (0, 1..=32) => (
                x.checked_shl(count).unwrap_or(0),
                x >> (32 - count) & 1 != 0,
            ),
            (0, _) => (0, false),
            (1, 0 | 32) => (0, x.high_bit()),
            (1, 1..32) => (x >> count, x >> (count - 1) & 1 != 0),
            (1, _) => (0, false),
            (2, 1..32) => (((x as i32) >> count) as u32, x >> (count - 1) & 1 != 0),
            (2, _) => (((x as i32) >> 31) as u32, x.high_bit()),
            (_, 0) => (x >> 1 | (u32::from(carry) << 31), x & 1 != 0),
            _ => {
                let result = x.rotate_right(count);
                (result, result.high_bit())
            }
        }
    }

    #[inline(always)]
    pub(super) fn nz(&mut self, negative: bool, zero: bool) {
        self.cpsr = (self.cpsr & !(N | Z)) | (u32::from(negative) << 31) | (u32::from(zero) << 30);
    }

    pub(super) fn data(&mut self, op: u32, rn: usize, rd: usize) -> u32 {
        let kind = op >> 21 & 15;
        let carry = self.cpsr & C != 0;
        let mut extra = 0;
        let (b, mut c) = if op & (1 << 25) != 0 {
            let value = Self::immediate(op);
            (
                value,
                if op & 0xf00 == 0 {
                    carry
                } else {
                    value.high_bit()
                },
            )
        } else {
            extra = op >> 4 & 1;
            self.shift_operand(op)
        };
        let a = self.r[rn];
        let mut v = self.cpsr & V != 0;
        let result = match kind {
            0 | 8 => a & b,
            1 | 9 => a ^ b,
            2 | 3 | 6 | 7 | 10 => {
                let (lhs, rhs) = if kind & 1 == 0 { (a, b) } else { (b, a) };
                let diff = lhs.sub_flags(rhs, matches!(kind, 6 | 7) && !carry, 0);
                c = !diff.borrow;
                v = diff.overflow;
                diff.value
            }
            4 | 5 | 11 => {
                let sum = a.add_flags(b, kind == 5 && carry, 0);
                c = sum.carry;
                v = sum.overflow;
                sum.value
            }
            12 => a | b,
            13 => b,
            14 => a & !b,
            _ => !b,
        };
        let set = op & (1 << 20) != 0;
        if !(8..=11).contains(&kind) {
            self.r[rd] = result;
            if rd == 15 {
                self.pc = result & !3;
                if set {
                    self.set_status(self.saved[self.bank]);
                }
                return extra + u32::from(set);
            }
        }
        if set {
            self.nz(result.high_bit(), result == 0);
            self.cpsr = (self.cpsr & !(C | V)) | (u32::from(c) << 29) | (u32::from(v) << 28);
        }
        extra
    }

    pub(super) fn multiply(&mut self, op: u32, hi: usize, lo: usize, rs: usize, rm: usize) -> u32 {
        let long = op & (1 << 23) != 0;
        let signed = !long || op & (1 << 22) != 0;
        let accumulate = op & (1 << 21) != 0;
        let set = op & (1 << 20) != 0;
        let x = self.r[rm];
        let y = self.r[rs];
        let mut product = if signed {
            (x as i32 as i64 * y as i32 as i64) as u64
        } else {
            u64::from(x) * u64::from(y)
        };
        if accumulate {
            let addend = (u64::from(self.r[hi]) << 32) | u64::from(self.r[lo]);
            product = product.wrapping_add(addend);
        }
        if long {
            self.r[lo] = product as u32;
            self.r[hi] = (product >> 32) as u32;
            if set {
                self.nz(product >> 63 != 0, product == 0);
            }
        } else {
            self.r[hi] = product as u32;
            if set {
                self.nz(self.r[hi].high_bit(), self.r[hi] == 0);
            }
        }
        let magnitude = if signed && y.high_bit() { !y } else { y };
        5 - (magnitude.leading_zeros() / 8).min(3) + u32::from(accumulate)
    }
}
