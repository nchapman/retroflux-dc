//! Register-only SH-4 integer instructions. Behavior and encodings guided by
//! Flycast 6c97987 (flyinghead and contributors, GPL v2), core/hw/sh4/
//! interpr/sh4_opcodes.cpp and sh4_opcode_list.cpp (no separate notices).

use super::Cpu;
use retroflux_cpu::Word;

#[cfg(test)]
mod tests;

const T: u32 = 1;
const S: u32 = 2;
const Q: u32 = 1 << 8;
const M: u32 = 1 << 9;

impl Cpu {
    #[allow(
        clippy::cognitive_complexity,
        reason = "One checked decoder row per ALU encoding"
    )]
    #[retroflux_cpu::decoder(16, identify = alu_name)]
    #[inline(always)]
    pub(super) fn alu(&mut self, op: u16) -> bool {
        let t = self.sr & T;
        match op {
            MovImm("1110 n:r4 imm:s8") => self.alu_write(n, imm),
            Mov("0110 n:r4 m:r4 0011") => self.alu_write(n, self.r[m]),
            Movt("0000 n:r4 00101001") => self.alu_write(n, t),
            Sett(0x0018) => self.alu_status(T, T),
            Clrt(0x0008) => self.alu_status(T, 0),
            Sets(0x0058) => self.alu_status(S, S),
            Clrs(0x0048) => self.alu_status(S, 0),
            Clrmac(0x0028) => self.alu_product(0),

            AddImm("0111 n:r4 imm:s8") => self.alu_write(n, self.r[n].wrapping_add(imm)),
            Add("0011 n:r4 m:r4 1100") => self.alu_write(n, self.r[n].wrapping_add(self.r[m])),
            Sub("0011 n:r4 m:r4 1000") => self.alu_write(n, self.r[n].wrapping_sub(self.r[m])),
            Addc("0011 n:r4 m:r4 1110") => {
                let sum = self.r[n].add_flags(self.r[m], t != 0, 0);
                self.alu_flagged(n, sum.value, sum.carry)
            }
            Addv("0011 n:r4 m:r4 1111") => {
                let sum = self.r[n].add_flags(self.r[m], false, 0);
                self.alu_flagged(n, sum.value, sum.overflow)
            }
            Subc("0011 n:r4 m:r4 1010") => {
                let diff = self.r[n].sub_flags(self.r[m], t != 0, 0);
                self.alu_flagged(n, diff.value, diff.borrow)
            }
            Subv("0011 n:r4 m:r4 1011") => {
                let diff = self.r[n].sub_flags(self.r[m], false, 0);
                self.alu_flagged(n, diff.value, diff.overflow)
            }
            Negc("0110 n:r4 m:r4 1010") => {
                let diff = 0u32.sub_flags(self.r[m], t != 0, 0);
                self.alu_flagged(n, diff.value, diff.borrow)
            }
            Neg("0110 n:r4 m:r4 1011") => self.alu_write(n, self.r[m].wrapping_neg()),
            Dt("0100 n:r4 00010000") => {
                self.alu_flagged(n, self.r[n].wrapping_sub(1), self.r[n] == 1)
            }

            Not("0110 n:r4 m:r4 0111") => self.alu_write(n, !self.r[m]),
            And("0010 n:r4 m:r4 1001") => self.alu_write(n, self.r[n] & self.r[m]),
            Or("0010 n:r4 m:r4 1011") => self.alu_write(n, self.r[n] | self.r[m]),
            Xor("0010 n:r4 m:r4 1010") => self.alu_write(n, self.r[n] ^ self.r[m]),
            AndImm("11001001 imm:u8") => self.alu_write(0, self.r[0] & imm),
            OrImm("11001011 imm:u8") => self.alu_write(0, self.r[0] | imm),
            XorImm("11001010 imm:u8") => self.alu_write(0, self.r[0] ^ imm),
            TstImm("11001000 imm:u8") => self.alu_t(self.r[0] & imm == 0),
            Tst("0010 n:r4 m:r4 1000") => self.alu_t(self.r[n] & self.r[m] == 0),
            CmpEqImm("10001000 imm:s8") => self.alu_t(self.r[0] == imm),
            CmpEq("0011 n:r4 m:r4 0000") => self.alu_t(self.r[n] == self.r[m]),
            CmpHs("0011 n:r4 m:r4 0010") => self.alu_t(self.r[n] >= self.r[m]),
            CmpHi("0011 n:r4 m:r4 0110") => self.alu_t(self.r[n] > self.r[m]),
            CmpGe("0011 n:r4 m:r4 0011") => self.alu_t(self.r[n] as i32 >= self.r[m] as i32),
            CmpGt("0011 n:r4 m:r4 0111") => self.alu_t(self.r[n] as i32 > self.r[m] as i32),
            CmpPz("0100 n:r4 00010001") => self.alu_t(self.r[n] as i32 >= 0),
            CmpPl("0100 n:r4 00010101") => self.alu_t(self.r[n] as i32 > 0),
            CmpStr("0010 n:r4 m:r4 1100") => {
                self.alu_t((self.r[n] ^ self.r[m]).to_ne_bytes().contains(&0))
            }

            SwapB("0110 n:r4 m:r4 1000") => {
                let x = self.r[m];
                self.alu_write(n, (x & 0xffff_0000) | (x as u16).swap_bytes() as u32)
            }
            SwapW("0110 n:r4 m:r4 1001") => self.alu_write(n, self.r[m].rotate_left(16)),
            ExtuB("0110 n:r4 m:r4 1100") => self.alu_write(n, self.r[m] & 0xff),
            ExtuW("0110 n:r4 m:r4 1101") => self.alu_write(n, self.r[m] & 0xffff),
            ExtsB("0110 n:r4 m:r4 1110") => self.alu_write(n, self.r[m] as i8 as u32),
            ExtsW("0110 n:r4 m:r4 1111") => self.alu_write(n, self.r[m] as i16 as u32),
            Xtrct("0010 n:r4 m:r4 1101") => self.alu_write(n, self.r[m] << 16 | self.r[n] >> 16),

            Shll("0100 n:r4 00000000") => self.alu_left(n, self.r[n] << 1),
            Shal("0100 n:r4 00100000") => self.alu_left(n, self.r[n] << 1),
            Shlr("0100 n:r4 00000001") => self.alu_right(n, self.r[n] >> 1),
            Shar("0100 n:r4 00100001") => self.alu_right(n, (self.r[n] as i32 >> 1) as u32),
            Rotl("0100 n:r4 00000100") => self.alu_left(n, self.r[n].rotate_left(1)),
            Rotr("0100 n:r4 00000101") => self.alu_right(n, self.r[n].rotate_right(1)),
            Rotcl("0100 n:r4 00100100") => self.alu_left(n, self.r[n] << 1 | t),
            Rotcr("0100 n:r4 00100101") => self.alu_right(n, self.r[n] >> 1 | t << 31),
            Shll2("0100 n:r4 00001000") => self.alu_write(n, self.r[n] << 2),
            Shll8("0100 n:r4 00011000") => self.alu_write(n, self.r[n] << 8),
            Shll16("0100 n:r4 00101000") => self.alu_write(n, self.r[n] << 16),
            Shlr2("0100 n:r4 00001001") => self.alu_write(n, self.r[n] >> 2),
            Shlr8("0100 n:r4 00011001") => self.alu_write(n, self.r[n] >> 8),
            Shlr16("0100 n:r4 00101001") => self.alu_write(n, self.r[n] >> 16),
            Shad("0100 n:r4 m:r4 1100") => self.alu_shift(n, self.r[m], true),
            Shld("0100 n:r4 m:r4 1101") => self.alu_shift(n, self.r[m], false),

            MulL("0000 n:r4 m:r4 0111") => self.alu_low(self.r[n].wrapping_mul(self.r[m])),
            MuluW("0010 n:r4 m:r4 1110") => {
                self.alu_low((self.r[n] & 0xffff) * (self.r[m] & 0xffff))
            }
            MulsW("0010 n:r4 m:r4 1111") => {
                self.alu_low((self.r[n] as i16 as i32 * self.r[m] as i16 as i32) as u32)
            }
            DmuluL("0011 n:r4 m:r4 0101") => self.alu_product(self.r[n] as u64 * self.r[m] as u64),
            DmulsL("0011 n:r4 m:r4 1101") => {
                self.alu_product((self.r[n] as i32 as i64 * self.r[m] as i32 as i64) as u64)
            }
            Div0u(0x0019) => self.alu_status(Q | M | T, 0),
            Div0s("0010 n:r4 m:r4 0111") => {
                let q = self.r[n] >> 31;
                let m = self.r[m] >> 31;
                self.alu_status(Q | M | T, (q * Q) | (m * M) | (q ^ m))
            }
            Div1("0011 n:r4 m:r4 0100") => self.alu_div1(n, self.r[m]),
            _ => false,
        }
    }

    // Writeback completes a recognized instruction, regardless of its result or flags.
    fn alu_write(&mut self, n: usize, value: u32) -> bool {
        self.r[n] = value;
        true
    }

    fn alu_status(&mut self, mask: u32, value: u32) -> bool {
        self.sr = (self.sr & !mask) | value;
        true
    }

    fn alu_t(&mut self, flag: bool) -> bool {
        self.alu_status(T, flag as u32)
    }

    fn alu_flagged(&mut self, n: usize, value: u32, flag: bool) -> bool {
        self.r[n] = value;
        self.alu_t(flag)
    }

    fn alu_left(&mut self, n: usize, result: u32) -> bool {
        self.alu_flagged(n, result, self.r[n].high_bit())
    }

    fn alu_right(&mut self, n: usize, result: u32) -> bool {
        self.alu_flagged(n, result, self.r[n] & 1 != 0)
    }

    fn alu_shift(&mut self, n: usize, count: u32, arithmetic: bool) -> bool {
        let x = self.r[n];
        // Negative counts shift right by 1..=32, including 32 for a zero low field.
        let value = if !count.high_bit() {
            x.wrapping_shl(count)
        } else {
            let distance = 32 - (count & 31);
            if arithmetic {
                (x as i32 as i64 >> distance) as u32
            } else {
                (x as u64 >> distance) as u32
            }
        };
        self.alu_write(n, value)
    }

    fn alu_low(&mut self, value: u32) -> bool {
        self.macl = value;
        true
    }

    fn alu_product(&mut self, value: u64) -> bool {
        self.mach = (value >> 32) as u32;
        self.alu_low(value as u32)
    }

    fn alu_div1(&mut self, n: usize, divisor: u32) -> bool {
        let m = self.sr & M != 0;
        let old_q = self.sr & Q != 0;
        let dividend = self.r[n];
        let shifted = dividend << 1 | (self.sr & T);
        let (result, crossed) = if old_q == m {
            shifted.overflowing_sub(divisor)
        } else {
            shifted.overflowing_add(divisor)
        };
        // A carry or borrow flips the shifted-out sign; M selects its polarity.
        let q = dividend.high_bit() ^ crossed ^ m;
        self.r[n] = result;
        self.alu_status(Q | T, (q as u32 * Q) | (q == m) as u32)
    }
}
