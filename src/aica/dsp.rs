//! AICA programmable effects. All indices into the register image count halfwords.

use crate::snapshot::{Field, record};
use crate::sound::WaveRam;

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
    program: Program,
}

record!(Effects {
    inputs,
    temp,
    memory,
    reads,
    cursor,
    base,
    length,
    populated,
    program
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
            program: Program::default(),
        }
    }
}

/// One step of the program, with every choice made in advance. Those in the
/// arithmetic are masks, all ones for yes, so that it runs without branches.
#[derive(Clone, Copy, Default)]
struct Step {
    /// `Y` if it is the coefficient, else zero.
    coefficient: i32,
    y_fraction: i32,
    y_high: i32,
    /// The bits of the latch to use.
    y_low: i32,
    x_input: i32,
    add_temp: i32,
    add_accumulator: i32,
    negate: i32,
    saturate: i32,
    latch: i32,
    keep: i32,
    keep_low: i32,
    double: u32,
    base: u32,
    stores: u16,
    temp: u8,
    source: u8,
    memory: u8,
    temp_out: u8,
    output: u8,
}

fn mask(yes: bool) -> i32 {
    -i32::from(yes)
}

#[inline(always)]
fn pick(mask: i32, yes: i32, no: i32) -> i32 {
    no ^ (yes ^ no) & mask
}

impl Step {
    const MEMORY: u16 = 1;
    const TEMP: u16 = 2;
    const READ: u16 = 4;
    const WRITE: u16 = 8;
    const INDEXED: u16 = 16;
    const FIXED: u16 = 32;
    const ADDRESS: u16 = 64;
    const ADDRESS_RESULT: u16 = 128;
    const OUTPUT: u16 = 256;

    fn new(regs: &[u16], pc: usize) -> Self {
        let start = 0x3400 / 2 + 8 * pc;
        let [t, src, op, addr] = [0, 2, 4, 6].map(|n| regs[start + n]);
        let shift = op >> 4 & 3;
        let y = src >> 13 & 3;
        let coefficient = i32::from(regs[0x3000 / 2 + pc * 2] as i16) >> 3;
        let base = regs[0x3200 / 2 + usize::from(addr >> 9 & 63) * 2];
        // Only odd steps reach wave memory.
        let external = pc & 1 != 0;
        let stores = [
            (Self::MEMORY, src & 64 != 0),
            (Self::TEMP, t & 0x100 != 0),
            (Self::READ, external && op & 0x2000 != 0),
            (Self::WRITE, external && op & 0x4000 != 0),
            (Self::INDEXED, external && addr & 0x100 != 0),
            (Self::FIXED, external && op & 0x8000 != 0),
            (Self::ADDRESS, op & 128 != 0),
            (Self::ADDRESS_RESULT, op & 128 != 0 && shift == 3),
            (Self::OUTPUT, op & 0x1000 != 0),
        ];
        Self {
            coefficient: coefficient & mask(y == 1),
            y_fraction: mask(y == 0),
            y_high: mask(y == 2),
            y_low: 4095 & mask(y == 3),
            x_input: mask(src & 0x8000 != 0),
            add_temp: mask(op & 3 == 0),
            add_accumulator: mask(op & 3 == 1),
            negate: mask(op & 4 != 0),
            saturate: mask(shift < 2),
            latch: mask(op & 8 != 0),
            keep: mask(op & 64 != 0),
            keep_low: mask(shift == 3),
            double: u32::from(shift == 1 || shift == 2),
            base: u32::from(base) + u32::from(addr >> 7 & 1),
            stores: stores
                .iter()
                .map(|&(bit, yes)| if yes { bit } else { 0 })
                .sum(),
            temp: (t >> 9) as u8,
            source: (src >> 7 & 63) as u8,
            memory: (src >> 1 & 31) as u8,
            temp_out: (t >> 1 & 127) as u8,
            output: (op >> 8 & 15) as u8,
        }
    }
}

/// The program as decoded from the registers, up to its last step that is
/// not blank. A blank one leaves nothing that outlives the sample.
#[derive(Clone)]
struct Program {
    steps: Box<[Step; 128]>,
    length: usize,
    stale: bool,
}

impl Default for Program {
    fn default() -> Self {
        Self {
            steps: Box::new([Step::default(); 128]),
            length: 0,
            stale: true,
        }
    }
}

impl Program {
    #[inline]
    fn refresh(&mut self, regs: &[u16]) {
        if self.stale {
            self.decode(regs);
        }
    }

    #[cold]
    fn decode(&mut self, regs: &[u16]) {
        let program = &regs[0x3400 / 2..0x3c00 / 2];
        let last = program.iter().rposition(|&word| word != 0);
        self.length = last.map_or(0, |i| i / 8 + 1);
        for (pc, step) in self.steps[..self.length].iter_mut().enumerate() {
            *step = Step::new(regs, pc);
        }
        self.stale = false;
    }
}

/// Follows from the registers, so a snapshot has nothing to record.
impl Field for Program {
    fn size(&self) -> usize {
        0
    }
    fn save(&self, _: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        Ok(())
    }
    fn load(&mut self, _: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.stale = true;
        Ok(())
    }
}

impl Effects {
    /// Copy everything but the decoded program, which is then decoded again.
    pub(super) fn copy_state(&mut self, from: &Self) {
        let Self {
            inputs,
            temp,
            memory,
            reads,
            cursor,
            base,
            length,
            populated,
            program: _,
        } = from;
        self.inputs = *inputs;
        self.temp = *temp;
        self.memory = *memory;
        self.reads = *reads;
        self.cursor = *cursor;
        self.base = *base;
        self.length = *length;
        self.populated = *populated;
        self.forget_program();
    }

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
        if after != before {
            self.forget_program();
        }
    }

    /// The program, a coefficient or an address constant changed.
    pub(super) fn forget_program(&mut self) {
        self.program.stale = true;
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

    pub(super) fn step(&mut self, regs: &mut [u16], wave: &mut impl WaveRam) {
        if self.populated == 0 {
            return;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::AicaDspSteps, 1);
        self.program.refresh(regs);
        // Nothing here changes during a sample but `memory`.
        let mut sources = [0; 64];
        sources[..32].copy_from_slice(&self.memory);
        for (source, input) in sources[32..48].iter_mut().zip(self.inputs) {
            *source = input << 4;
        }
        sources[48] = i32::from(regs[0x45c0 / 2] as i16) << 8;
        sources[49] = i32::from(regs[0x45c4 / 2] as i16) << 8;

        let mut accumulator = 0_i32;
        let mut fraction = 0;
        let mut latch = 0;
        let mut address = 0;
        for (pc, step) in self.program.steps[..self.program.length].iter().enumerate() {
            let temp = self.temp[(self.cursor + usize::from(step.temp)) & 127];
            let input = sources[usize::from(step.source) & 63];
            // All destinations see the preceding MAC. Only modes 0/1
            // saturate; modes 2/3 keep the wide result for feedback.
            let wide = accumulator.wrapping_shl(step.double);
            let result = pick(step.saturate, wide.clamp(-0x80_0000, 0x7f_ffff), wide);
            let x = pick(step.x_input, input, temp);
            let y = step.coefficient
                | fraction & step.y_fraction
                | latch >> 11 & step.y_high
                | latch >> 4 & step.y_low;
            let bias = temp & step.add_temp | accumulator & step.add_accumulator;
            let bias = (bias ^ step.negate).wrapping_sub(step.negate);
            accumulator = bias.wrapping_add(((i64::from(x) * i64::from(y)) >> 12) as i32);
            latch = pick(step.latch, input, latch);
            let kept = pick(step.keep_low, result & 4095, result >> 11);
            fraction = pick(step.keep, kept, fraction);

            if step.stores == 0 {
                continue;
            }
            if step.stores & Step::MEMORY != 0 {
                sources[usize::from(step.memory) & 31] = self.reads[pc & 3];
            }
            if step.stores & Step::TEMP != 0 {
                self.temp[(self.cursor + usize::from(step.temp_out)) & 127] = result;
            }
            if step.stores & (Step::READ | Step::WRITE) != 0 {
                let mut word = step.base as usize;
                if step.stores & Step::INDEXED != 0 {
                    word += address & 4095;
                }
                word = if step.stores & Step::FIXED == 0 {
                    (word + self.cursor) & (self.length - 1)
                } else {
                    word & 0xffff
                };
                let byte = (self.base + 2 * word) & (wave.len() - 1);
                if step.stores & Step::READ != 0 {
                    self.reads[(pc + 2) & 3] =
                        expand(u16::from_le_bytes([wave[byte], wave[byte + 1]]));
                }
                if step.stores & Step::WRITE != 0 {
                    wave.store(byte, compress(result).to_le_bytes());
                }
            }
            if step.stores & Step::ADDRESS != 0 {
                address = if step.stores & Step::ADDRESS_RESULT != 0 {
                    result >> 12
                } else {
                    input >> 16
                } as usize;
            }
            if step.stores & Step::OUTPUT != 0 {
                regs[0x4580 / 2 + usize::from(step.output) * 2] = (result >> 8) as u16;
            }
        }
        self.memory.copy_from_slice(&sources[..32]);
        self.cursor -= 1;
        if self.cursor == 0 {
            self.cursor = self.length;
        }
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
mod tests {
    use super::*;

    #[test]
    fn canonical_delay_words_round_trip() {
        for word in 0..=u16::MAX {
            let sample = expand(word);
            assert_eq!(expand(compress(sample)), sample);
        }
    }

    // The program run directly from the registers, one field at a time.
    #[derive(Default)]
    struct Pipeline {
        accumulator: i32,
        fraction: i32,
        y: i32,
        address: usize,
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

    fn run_undecoded(effects: &mut Effects, regs: &mut [u16], wave: &mut [u8]) {
        let mut pipe = Pipeline::default();
        for pc in 0..128 {
            let start = 0x3400 / 2 + 8 * pc;
            let [t, src, op, addr] = [0, 2, 4, 6].map(|n| regs[start + n]);
            let temp = effects.temp[(effects.cursor + usize::from(t >> 9)) & 127];
            let input = match usize::from(src >> 7 & 63) {
                i @ 0..32 => effects.memory[i],
                i @ 32..48 => effects.inputs[i - 32] << 4,
                i @ 48..50 => i32::from(regs[0x45c0 / 2 + 2 * (i - 48)] as i16) << 8,
                _ => 0,
            };
            if src & 64 != 0 {
                effects.memory[usize::from(src >> 1 & 31)] = effects.reads[pc & 3];
            }
            let coefficient = regs[0x3000 / 2 + pc * 2] as i16;
            let result = pipe.mac(temp, input, src, op, coefficient);
            if t & 0x100 != 0 {
                effects.temp[(effects.cursor + usize::from(t >> 1 & 127)) & 127] = result;
            }
            if pc & 1 != 0 && op & 0x6000 != 0 {
                let base = regs[0x3200 / 2 + usize::from(addr >> 9 & 63) * 2];
                let mut word = usize::from(base) + usize::from(addr >> 7 & 1);
                if addr & 0x100 != 0 {
                    word += pipe.address & 4095;
                }
                word = if op & 0x8000 == 0 {
                    (word + effects.cursor) & (effects.length - 1)
                } else {
                    word & 0xffff
                };
                let byte = (effects.base + 2 * word) & (wave.len() - 1);
                if op & 0x2000 != 0 {
                    effects.reads[(pc + 2) & 3] =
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
        effects.cursor -= 1;
        if effects.cursor == 0 {
            effects.cursor = effects.length;
        }
    }

    #[test]
    fn a_decoded_program_does_what_its_registers_say() {
        let mut seed = 1_u32;
        let mut random = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 8
        };
        for round in 0..200 {
            let mut effects = Effects::default();
            effects.ring((random() & 0x7fff) as u16);
            let mut regs = vec![0_u16; 0x4000];
            let mut wave = vec![0_u8; 1 << 16];
            wave.fill_with(|| random() as u8);
            for i in (0x3000 / 2..0x3400 / 2).step_by(2) {
                regs[i] = random() as u16;
            }
            for _ in 0..round * 2 {
                let i = 0x3400 / 2 + 2 * (random() as usize % 512);
                let word = random() as u16;
                effects.program_write(regs[i], word);
                regs[i] = word;
            }
            for v in effects.temp.iter_mut().chain(&mut effects.memory) {
                *v = random() as i32 >> (random() % 24);
            }
            let (mut other, mut other_regs) = (effects.clone(), regs.clone());
            let mut other_wave = wave.clone();
            for sample in 0..12 {
                effects.inputs.fill_with(|| random() as i32 >> 4);
                other.inputs = effects.inputs;
                for i in [0x45c0 / 2, 0x45c4 / 2] {
                    regs[i] = random() as u16;
                    other_regs[i] = regs[i];
                }
                if sample == 6 {
                    // A coefficient and an address constant.
                    for i in [0x3000 / 2, 0x3200 / 2] {
                        let i = i + 2 * (random() as usize % 64);
                        regs[i] = !regs[i];
                        other_regs[i] = regs[i];
                    }
                    effects.forget_program();
                }
                effects.step(&mut regs, &mut wave);
                if other.populated != 0 {
                    run_undecoded(&mut other, &mut other_regs, &mut other_wave);
                }
                assert_eq!(effects.temp, other.temp);
                assert_eq!(effects.memory, other.memory);
                assert_eq!(effects.reads, other.reads);
                assert_eq!(effects.cursor, other.cursor);
                assert!(regs == other_regs && wave == other_wave, "{round}");
            }
        }
    }
}
