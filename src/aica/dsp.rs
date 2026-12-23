//! AICA programmable effects. All indices into the register image count halfwords.

use crate::snapshot::record;

#[derive(Clone)]
pub(super) struct Effects {
    pub(super) inputs: [i32; 16],
    temp: [i32; 128],
    memory: [i32; 32],
    reads: [i32; 4],
    cursor: usize,
    base: usize,
    length: usize,
    populated: usize,
}

record!(Effects {
    inputs,
    temp,
    memory,
    reads,
    cursor,
    base,
    length,
    populated
});

impl Default for Effects {
    fn default() -> Self {
        Self {
            inputs: [0; 16],
            temp: [0; 128],
            memory: [0; 32],
            reads: [0; 4],
            cursor: 1,
            base: 0,
            length: 32768,
            populated: 0,
        }
    }
}

#[derive(Default)]
struct Pipeline {
    accumulator: i32,
    fraction: i32,
    y: i32,
    address: usize,
}

impl Effects {
    pub(super) fn valid_state(&self, regs: &[u16]) -> bool {
        let control = regs[0x2804 / 2];
        // Before the first ring write the length is 32768. Reprogramming
        // the ring does not reset the cursor until its next wrap.
        let program = &regs[0x3400 / 2..0x3c00 / 2];
        (1..=65536).contains(&self.cursor)
            && self.base == usize::from(control & 0xfff) * 2048
            && (self.length == 8192 << (control >> 13 & 3)
                || (control == 0 && self.length == 32768))
            && self.populated == program.iter().step_by(2).filter(|&&word| word != 0).count()
    }

    pub(super) fn ring(&mut self, control: u16) {
        self.base = usize::from(control & 0xfff) * 2048;
        self.length = 8192 << (control >> 13 & 3);
    }

    pub(super) fn program_write(&mut self, before: u16, after: u16) {
        self.populated = self.populated + usize::from(after != 0) - usize::from(before != 0);
    }

    // CPU access splits a signed register across two ports, with the
    // residual bits in the lower-addressed port (nibble for the mix bus).
    fn port(&self, a: usize) -> (i32, u32) {
        match a {
            ..0x4400 => (self.temp[(a - 0x4000) / 8], 8),
            0x4400..0x4500 => (self.memory[(a - 0x4400) / 8], 8),
            _ => (self.inputs[(a - 0x4500) / 8], 4),
        }
    }

    pub(super) fn read(&self, a: usize) -> u16 {
        let (value, lo) = self.port(a);
        match a & 6 {
            0 => value as u16 & ((1 << lo) - 1),
            4 => (value >> lo) as u16,
            _ => 0,
        }
    }

    pub(super) fn write(&mut self, a: usize, mask: u16, bits: u16) {
        let (old, lo) = self.port(a);
        let field = self.read(a) & !mask | bits;
        let low_mask = (1 << lo) - 1;
        let result = match a & 6 {
            0 => old & !low_mask | i32::from(field) & low_mask,
            4 => old & low_mask | (i32::from(field as i16) << lo),
            _ => return,
        };
        match a {
            ..0x4400 => self.temp[(a - 0x4000) / 8] = result,
            0x4400..0x4500 => self.memory[(a - 0x4400) / 8] = result,
            _ => self.inputs[(a - 0x4500) / 8] = result,
        }
    }

    pub(super) fn step(&mut self, regs: &mut [u16], wave: &mut [u8]) {
        if self.populated == 0 {
            return;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::AicaDspSteps, 1);
        let mut pipe = Pipeline::default();
        for pc in 0..128 {
            let start = 0x3400 / 2 + 8 * pc;
            let [t, src, op, addr] = [0, 2, 4, 6].map(|n| regs[start + n]);
            let temp = self.temp[(self.cursor + usize::from(t >> 9)) & 127];
            let input = match usize::from(src >> 7 & 63) {
                i @ 0..32 => self.memory[i],
                i @ 32..48 => self.inputs[i - 32] << 4,
                i @ 48..50 => i32::from(regs[0x45c0 / 2 + 2 * (i - 48)] as i16) << 8,
                _ => 0,
            };
            if src & 64 != 0 {
                self.memory[usize::from(src >> 1 & 31)] = self.reads[pc & 3];
            }
            let coefficient = regs[0x3000 / 2 + pc * 2] as i16;
            let result = pipe.mac(temp, input, src, op, coefficient);
            if t & 0x100 != 0 {
                self.temp[(self.cursor + usize::from(t >> 1 & 127)) & 127] = result;
            }
            if pc & 1 != 0 && op & 0x6000 != 0 {
                let base = regs[0x3200 / 2 + usize::from(addr >> 9 & 63) * 2];
                let mut word = usize::from(base) + usize::from(addr >> 7 & 1);
                if addr & 0x100 != 0 {
                    word += pipe.address & 4095;
                }
                word = if op & 0x8000 == 0 {
                    (word + self.cursor) & (self.length - 1)
                } else {
                    word & 0xffff
                };
                let byte = (self.base + 2 * word) & (wave.len() - 1);
                if op & 0x2000 != 0 {
                    self.reads[(pc + 2) & 3] =
                        expand(u16::from_le_bytes([wave[byte], wave[byte + 1]]));
                }
                if op & 0x4000 != 0 {
                    wave[byte..byte + 2].copy_from_slice(&compress(result).to_le_bytes());
                }
            }
            if op & 128 != 0 {
                pipe.address = if op & 48 == 48 {
                    result >> 12
                } else {
                    input >> 16
                } as usize;
            }
            if op & 0x1000 != 0 {
                regs[0x4580 / 2 + usize::from(op >> 8 & 15) * 2] = (result >> 8) as u16;
            }
        }
        self.cursor -= 1;
        if self.cursor == 0 {
            self.cursor = self.length;
        }
    }
}

impl Pipeline {
    // All destinations see the preceding MAC. Only modes 0/1 saturate;
    // modes 2/3 keep the wide result for feedback.
    fn mac(&mut self, temp: i32, input: i32, src: u16, op: u16, coef: i16) -> i32 {
        let shift = op >> 4 & 3;
        let doubled = self.accumulator.wrapping_mul(2);
        let out = match shift {
            0 => self.accumulator.clamp(-0x800000, 0x7fffff),
            1 => doubled.clamp(-0x800000, 0x7fffff),
            2 => doubled,
            _ => self.accumulator,
        };
        let x = if src & 0x8000 == 0 { temp } else { input };
        let y = match src >> 13 & 3 {
            0 => self.fraction,
            1 => i32::from(coef) >> 3,
            2 => self.y >> 11,
            _ => self.y >> 4 & 4095,
        };
        let mut bias = match op & 3 {
            0 => temp,
            1 => self.accumulator,
            _ => 0,
        };
        if op & 4 != 0 {
            bias = bias.wrapping_neg();
        }
        self.accumulator = bias.wrapping_add(((i64::from(x) * i64::from(y)) >> 12) as i32);
        if op & 8 != 0 {
            self.y = input;
        }
        if op & 64 != 0 {
            self.fraction = if shift == 3 { out & 4095 } else { out >> 11 };
        }
        out
    }
}

// The delay line has a sign, a count of redundant sign bits, and 11
// fraction bits. Exponents 12..15 omit the implicit leading transition.
fn compress(value: i32) -> u16 {
    let signed = value << 8;
    let exponent = ((signed ^ (signed >> 31)).leading_zeros() - 1).min(12);
    let mantissa = (value >> (11 - exponent.min(11))) as u16 & 2047;
    ((signed as u32 >> 16) as u16 & 0x8000) | ((exponent as u16) << 11) | mantissa
}

fn expand(word: u16) -> i32 {
    let exponent = word >> 11 & 15;
    let sign = if word & 0x8000 != 0 { -1 } else { 0 };
    let mut top = sign << 22;
    if exponent < 12 {
        top ^= 1 << 22;
    }
    (top | (i32::from(word & 2047) << 11)) >> exponent.min(11)
}

#[cfg(test)]
#[test]
fn canonical_delay_words_round_trip() {
    for word in 0..=u16::MAX {
        let sample = expand(word);
        assert_eq!(expand(compress(sample)), sample);
    }
}
