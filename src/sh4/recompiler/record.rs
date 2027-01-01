//! Says what each SH-4 instruction does, for the toolkit to generate code from.
//!
//! What an instruction computes follows the interpreter beside this, and so
//! Flycast 6c97987 (flyinghead and contributors, GPL v2). Anything left out
//! here is interpreted.
use super::*;
use crate::sh4::division::{self, Pair};
use crate::sh4::timing::{self, Handler, Timing};
use retroflux_cpu::{Word, decoder};
use retroflux_recompiler::{
    Access, Builder, FloatMode, FloatOp, Flow, Guest, Here, Int, Source, Step, Sym, Width,
};

/// No block goes on after so many cycles. Flycast's end at half a slice too.
const LONGEST: u32 = 224;

/// Fewer steps of a division than this are quicker one by one.
const DIVISION: u32 = 8;

pub(super) struct Recorder<'a> {
    pub board: &'a mut Board,
    /// Registers as the block is first entered. They only decide which memory
    /// to try first, which makes no difference to the guest.
    pub live: [u32; SLOTS],
    pub counting: Counting,
    pub timing: Timing,
    /// The instruction that was last charged for, and what was known before.
    pub last: Option<(u32, Timing)>,
}

impl Recorder<'_> {
    // The toolkit can ask for the same instruction again.
    fn charge(&mut self, pc: u32, op: u16) -> u32 {
        match &self.last {
            Some((last, before)) if *last == pc => self.timing = before.clone(),
            _ => self.last = Some((pc, self.timing.clone())),
        }
        self.timing.charge(op)
    }

    /// The registers and the number of steps, if a division goes on at `pc`.
    fn division(&self, builder: &Builder, pc: u32) -> Option<(Pair, u32)> {
        let Source::Ram(first) = self.source(pc) else {
            return None;
        };
        if !division::is_rotate(self.board.code_word(pc)) {
            return None;
        }
        let decode = |step: u32| {
            let at = pc.wrapping_add(4 * step);
            let words = [at, at.wrapping_add(2)].map(|at| self.board.code_word(at));
            Pair::decode(words)
        };
        let pair = decode(0);
        let goes_on = |&step: &u32| pair.is_some() && decode(step) == pair;
        let steps = (0..32).take_while(goes_on).count() as u32;
        // The block depends on where it ends too, even if it stops before that.
        let looked = 4 * (steps + 1).min(32);
        builder.source(first, (first + looked).min(RAM_SIZE));
        // All of it has to be in one piece of memory.
        let last = 4 * steps.max(1) - 2;
        let whole = self.source(pc.wrapping_add(last)) == Source::Ram(first + last);
        pair.filter(|_| steps >= DIVISION && whole)
            .map(|pair| (pair, steps))
    }

    /// Whether a division at `pc` starts with DIV0U and nothing in `high`.
    fn is_plain(&self, builder: &Builder, pc: u32, high: usize) -> bool {
        // T is only known if this block has run what is before the division.
        self.board.code_word(pc.wrapping_sub(2)) == 0x0019
            && builder.get(T).known() == Some(0)
            && builder.get(R + high).known() == Some(0)
    }

    fn divide<'b>(&mut self, builder: &'b Builder, here: &Here<'b>, pair: Pair, steps: u32) -> u32 {
        let Pair { low, high, divisor } = pair;
        if steps == 32 && self.is_plain(builder, here.pc, high) {
            divide_plainly(builder, here, pair);
        } else {
            let arg = steps << 12 | (low << 8 | high << 4 | divisor) as u32;
            let changes = [R + low, R + high, SR, T];
            let reads = [R + low, R + high, SR, T, R + divisor];
            builder.call_with(DIVIDE, imm(arg), here.clock, &reads, &changes);
        }
        if self.counting == Counting::AsTime {
            return 2 * steps;
        }
        let first = self.charge(here.pc, self.board.code_word(here.pc));
        let rest = (1..2 * steps).map(|i| {
            let op = self.board.code_word(here.pc.wrapping_add(2 * i));
            self.timing.charge(op)
        });
        first + rest.sum::<u32>()
    }
}

/// 32 steps from DIV0U on, with nothing in the upper half of the dividend. As
/// `Division::steps`, with what is known about these put in.
fn divide_plainly<'b>(builder: &'b Builder, here: &Here<'b>, pair: Pair) {
    let [dividend, divisor] = [pair.low, pair.divisor].map(|n| builder.get(R + n));
    here.interpret_if(divisor.is_zero());
    let (quotient, rest) = dividend.divide(divisor, false);
    let odd = quotient & imm(1);
    // The last step takes too much away if that bit is zero.
    let excess = divisor & odd.wrapping_sub(imm(1));
    let sr = builder.get(SR) & imm(!Q_BIT);
    builder.set(R + pair.low, quotient.shr(imm(1)));
    builder.set(R + pair.high, rest.wrapping_sub(excess));
    builder.set(SR, sr | (odd ^ imm(1)).wrapping_shl(8));
    builder.set(T, odd);
}

impl Guest for Recorder<'_> {
    fn source(&self, pc: u32) -> Source {
        match self.board.code_ram_phys(pc) {
            Some(phys) => Source::Ram(phys & (RAM_SIZE - 1)),
            None => Source::Unknown,
        }
    }

    fn translate<'b>(&mut self, builder: &'b Builder, here: &Here<'b>) -> Step<'b> {
        let division = if here.in_slot {
            None
        } else {
            self.division(builder, here.pc)
        };
        if let Some((pair, steps)) = division {
            let cost = self.divide(builder, here, pair, steps);
            let long = here.clock + cost >= LONGEST;
            return Step {
                size: 4 * steps,
                cost,
                flow: if long { Flow::End } else { Flow::Next },
            };
        }
        let op = self.board.code_word(here.pc);
        let cost = match self.counting {
            Counting::None => self.charge(here.pc, op),
            Counting::AsTime => 1,
        };
        let mut one = Instruction {
            b: builder,
            here,
            board: self.board,
            live: &self.live,
        };
        let off = builder.context() & NO_FPU != 0;
        let flow = match timing::handler(op) {
            Handler::Alu => one.alu(op),
            Handler::Transfer => one.transfer(op),
            Handler::Control => one.control(op),
            Handler::Fpu if off => None,
            Handler::Fpu => one.fpu(op),
        };
        let flow = match flow {
            Some(Flow::Next) if here.clock + cost >= LONGEST && !here.in_slot => Flow::End,
            Some(flow) => flow,
            None => Flow::Interpret,
        };
        Step {
            size: 2,
            cost,
            flow,
        }
    }
}

struct Instruction<'a, 'b> {
    b: &'b Builder,
    here: &'a Here<'b>,
    board: &'a mut Board,
    live: &'a [u32; SLOTS],
}

type Value<'b> = Sym<'b>;
type Done<'b> = Option<Flow<'b>>;

const fn imm<'b>(n: u32) -> Value<'b> {
    Sym::Imm(n)
}

/// General registers.
impl<'b> Instruction<'_, 'b> {
    fn r(&self, n: usize) -> Value<'b> {
        self.b.get(R + n)
    }

    fn set(&self, slot: usize, value: Value<'b>) -> Done<'b> {
        self.b.set(slot, value);
        Some(Flow::Next)
    }

    fn set_t(&self, flag: <Value<'b> as Word>::Flag) -> Done<'b> {
        self.set(T, Sym::from_flag(flag))
    }

    fn set_both(&self, n: usize, value: Value<'b>, t: Value<'b>) -> Done<'b> {
        self.b.set(R + n, value);
        self.set(T, t)
    }

    fn set_flagged(&self, n: usize, value: Value<'b>, flag: <Value<'b> as Word>::Flag) -> Done<'b> {
        self.set_both(n, value, Sym::from_flag(flag))
    }

    fn change_status(&self, clear: u32, set: Value<'b>) -> Done<'b> {
        self.set(SR, self.b.get(SR) & imm(!clear) | set)
    }

    fn set_product(&self, (low, high): (Value<'b>, Value<'b>)) -> Done<'b> {
        self.b.set(MACH, high);
        self.set(MACL, low)
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one checked decoder row per encoding"
    )]
    #[decoder(16)]
    fn alu(&mut self, op: u16) -> Done<'b> {
        let t = self.b.get(T);
        let carry = !t.is_zero();
        match op {
            MovImm("1110 n:r4 value:s8") => self.set(R + n, imm(value)),
            Mov("0110 n:r4 m:r4 0011") => self.set(R + n, self.r(m)),
            Movt("0000 n:r4 00101001") => self.set(R + n, t),
            Sett(0x0018) => self.set(T, imm(1)),
            Clrt(0x0008) => self.set(T, imm(0)),
            Sets(0x0058) => self.change_status(S_BIT, imm(S_BIT)),
            Clrs(0x0048) => self.change_status(S_BIT, imm(0)),
            Clrmac(0x0028) => self.set_product((imm(0), imm(0))),

            AddImm("0111 n:r4 value:s8") => self.set(R + n, self.r(n).wrapping_add(imm(value))),
            Add("0011 n:r4 m:r4 1100") => self.set(R + n, self.r(n).wrapping_add(self.r(m))),
            Sub("0011 n:r4 m:r4 1000") => self.set(R + n, self.r(n).wrapping_sub(self.r(m))),
            Addc("0011 n:r4 m:r4 1110") => {
                let sum = self.r(n).add_flags(self.r(m), carry, 0);
                self.set_flagged(n, sum.value, sum.carry)
            }
            Addv("0011 n:r4 m:r4 1111") => {
                let (sum, overflow) = self.r(n).overflowing_signed_add(self.r(m));
                self.set_flagged(n, sum, overflow)
            }
            Subc("0011 n:r4 m:r4 1010") => {
                let diff = self.r(n).sub_flags(self.r(m), carry, 0);
                self.set_flagged(n, diff.value, diff.borrow)
            }
            Subv("0011 n:r4 m:r4 1011") => {
                let (diff, overflow) = self.r(n).overflowing_signed_sub(self.r(m));
                self.set_flagged(n, diff, overflow)
            }
            Negc("0110 n:r4 m:r4 1010") => {
                let diff = imm(0).sub_flags(self.r(m), carry, 0);
                self.set_flagged(n, diff.value, diff.borrow)
            }
            Neg("0110 n:r4 m:r4 1011") => self.set(R + n, imm(0).wrapping_sub(self.r(m))),
            Dt("0100 n:r4 00010000") => {
                let left = self.r(n).wrapping_sub(imm(1));
                self.set_flagged(n, left, left.is_zero())
            }

            Not("0110 n:r4 m:r4 0111") => self.set(R + n, self.r(m).not()),
            And("0010 n:r4 m:r4 1001") => self.set(R + n, self.r(n) & self.r(m)),
            Or("0010 n:r4 m:r4 1011") => self.set(R + n, self.r(n) | self.r(m)),
            Xor("0010 n:r4 m:r4 1010") => self.set(R + n, self.r(n) ^ self.r(m)),
            AndImm("11001001 value:u8") => self.set(R, self.r(0) & imm(value)),
            OrImm("11001011 value:u8") => self.set(R, self.r(0) | imm(value)),
            XorImm("11001010 value:u8") => self.set(R, self.r(0) ^ imm(value)),
            TstImm("11001000 value:u8") => self.set_t((self.r(0) & imm(value)).is_zero()),
            Tst("0010 n:r4 m:r4 1000") => self.set_t((self.r(n) & self.r(m)).is_zero()),
            CmpEqImm("10001000 value:s8") => self.set_t(self.r(0).equals(imm(value))),
            CmpEq("0011 n:r4 m:r4 0000") => self.set_t(self.r(n).equals(self.r(m))),
            CmpHs("0011 n:r4 m:r4 0010") => self.set_t(!self.r(n).less_unsigned(self.r(m))),
            CmpHi("0011 n:r4 m:r4 0110") => self.set_t(self.r(m).less_unsigned(self.r(n))),
            CmpGe("0011 n:r4 m:r4 0011") => self.set_t(!self.r(n).less_signed(self.r(m))),
            CmpGt("0011 n:r4 m:r4 0111") => self.set_t(self.r(m).less_signed(self.r(n))),
            CmpPz("0100 n:r4 00010001") => self.set_t(!self.r(n).high_bit()),
            CmpPl("0100 n:r4 00010101") => self.set_t(imm(0).less_signed(self.r(n))),
            CmpStr("0010 n:r4 m:r4 1100") => {
                // A byte that is zero is the lowest to borrow.
                let x = self.r(n) ^ self.r(m);
                let borrows = x.wrapping_sub(imm(0x0101_0101)) & x.not() & imm(0x8080_8080);
                self.set_t(!borrows.is_zero())
            }

            SwapB("0110 n:r4 m:r4 1000") => {
                let x = self.r(m);
                let low = x.wrapping_shl(8) & imm(0xff00) | x.shr(imm(8)) & imm(0xff);
                self.set(R + n, x & imm(0xffff_0000) | low)
            }
            SwapW("0110 n:r4 m:r4 1001") => self.set(R + n, self.r(m).rotate_left(16)),
            ExtuB("0110 n:r4 m:r4 1100") => self.set(R + n, self.r(m) & imm(0xff)),
            ExtuW("0110 n:r4 m:r4 1101") => self.set(R + n, self.r(m) & imm(0xffff)),
            ExtsB("0110 n:r4 m:r4 1110") => self.set(R + n, extend(self.r(m), 24)),
            ExtsW("0110 n:r4 m:r4 1111") => self.set(R + n, extend(self.r(m), 16)),
            Xtrct("0010 n:r4 m:r4 1101") => {
                self.set(R + n, self.r(m).wrapping_shl(16) | self.r(n).shr(imm(16)))
            }

            Shll("0100 n:r4 00000000") => self.left(n, imm(0)),
            Shal("0100 n:r4 00100000") => self.left(n, imm(0)),
            Rotl("0100 n:r4 00000100") => self.left(n, self.r(n).shr(imm(31))),
            Rotcl("0100 n:r4 00100100") => self.left(n, t),
            Shlr("0100 n:r4 00000001") => self.right(n, self.r(n).shr(imm(1))),
            Shar("0100 n:r4 00100001") => self.right(n, self.r(n).sar(imm(1))),
            Rotr("0100 n:r4 00000101") => self.right(n, self.r(n).rotate_left(31)),
            Rotcr("0100 n:r4 00100101") => {
                self.right(n, self.r(n).shr(imm(1)) | t.wrapping_shl(31))
            }
            Shll2("0100 n:r4 00001000") => self.set(R + n, self.r(n).wrapping_shl(2)),
            Shll8("0100 n:r4 00011000") => self.set(R + n, self.r(n).wrapping_shl(8)),
            Shll16("0100 n:r4 00101000") => self.set(R + n, self.r(n).wrapping_shl(16)),
            Shlr2("0100 n:r4 00001001") => self.set(R + n, self.r(n).shr(imm(2))),
            Shlr8("0100 n:r4 00011001") => self.set(R + n, self.r(n).shr(imm(8))),
            Shlr16("0100 n:r4 00101001") => self.set(R + n, self.r(n).shr(imm(16))),
            Shad("0100 n:r4 m:r4 1100") => self.shift(n, m, true),
            Shld("0100 n:r4 m:r4 1101") => self.shift(n, m, false),

            MulL("0000 n:r4 m:r4 0111") => self.set(MACL, self.r(n).multiply(self.r(m), true).0),
            MuluW("0010 n:r4 m:r4 1110") => {
                let (a, b) = (self.r(n) & imm(0xffff), self.r(m) & imm(0xffff));
                self.set(MACL, a.multiply(b, false).0)
            }
            MulsW("0010 n:r4 m:r4 1111") => {
                let (a, b) = (extend(self.r(n), 16), extend(self.r(m), 16));
                self.set(MACL, a.multiply(b, true).0)
            }
            DmuluL("0011 n:r4 m:r4 0101") => self.set_product(self.r(n).multiply(self.r(m), false)),
            DmulsL("0011 n:r4 m:r4 1101") => self.set_product(self.r(n).multiply(self.r(m), true)),
            Div0u(0x0019) => {
                self.b.set(T, imm(0));
                self.change_status(Q_BIT | M_BIT, imm(0))
            }
            Div0s("0010 n:r4 m:r4 0111") => {
                let (q, m) = (self.r(n).shr(imm(31)), self.r(m).shr(imm(31)));
                self.b.set(T, q ^ m);
                self.change_status(Q_BIT | M_BIT, q.wrapping_shl(8) | m.wrapping_shl(9))
            }
            Div1("0011 n:r4 m:r4 0100") => self.divide_step(n, self.r(m)),
            _ => None,
        }
    }

    fn left(&self, n: usize, low: Value<'b>) -> Done<'b> {
        let x = self.r(n);
        self.set_both(n, x.wrapping_shl(1) | low, x.shr(imm(31)))
    }

    fn right(&self, n: usize, result: Value<'b>) -> Done<'b> {
        self.set_both(n, result, self.r(n) & imm(1))
    }

    fn shift(&self, n: usize, m: usize, signed: bool) -> Done<'b> {
        let (x, count) = (self.r(n), self.r(m));
        // To the right it goes by 1 to 32, in two parts since hosts stop at 31.
        let (most, one) = (count.not(), imm(1));
        let right = if signed {
            x.sar(most).sar(one)
        } else {
            x.shr(most).shr(one)
        };
        self.set(R + n, Sym::select(count.high_bit(), right, x.shl(count)))
    }

    fn divide_step(&self, n: usize, divisor: Value<'b>) -> Done<'b> {
        let (sr, dividend) = (self.b.get(SR), self.r(n));
        let m = sr.shr(imm(9)) & imm(1);
        let adds = !((sr.shr(imm(8)) ^ m) & imm(1)).is_zero();
        let shifted = dividend.wrapping_shl(1) | self.b.get(T);
        let sum = shifted.wrapping_add(divisor);
        let result = Sym::select(adds, sum, shifted.wrapping_sub(divisor));
        let carry = Sym::from_flag(sum.less_unsigned(divisor));
        let borrow = Sym::from_flag(shifted.less_unsigned(divisor));
        let crossed = Sym::select(adds, carry, borrow);
        let q = dividend.shr(imm(31)) ^ crossed ^ m;
        self.b.set(SR, sr & imm(!Q_BIT) | q.wrapping_shl(8));
        self.set_both(n, result, q ^ m ^ imm(1))
    }
}

/// The value of the bits below `32 - above`, with their sign.
fn extend(x: Value<'_>, above: u32) -> Value<'_> {
    x.wrapping_shl(above).sar(imm(above))
}

/// Memory.
impl<'b> Instruction<'_, 'b> {
    fn access(&self, addr: Value<'b>, width: Width, write: bool) -> Access {
        // The queues refuse to be written in any smaller parts.
        let refused = write && width != Width::Word;
        let region = match self.b.estimate(addr, self.live) {
            Some(addr) => [RAM, QUEUES].into_iter().find(|&region| {
                let region = REGIONS[usize::from(region)];
                addr & region.mask == region.value
            }),
            None => Some(RAM),
        }
        .filter(|&region| !(refused && region == QUEUES));
        Access {
            width,
            region,
            // One program copies to RAM and to the queues with the same loop.
            extra: (write && !refused).then_some([0; 3]),
            clock: self.here.clock,
            note: 0,
            retry: Some(self.here.retry(false)),
        }
    }

    fn load(&self, addr: Value<'b>, width: Width) -> Value<'b> {
        self.b.load(addr, true, self.access(addr, width, false))
    }

    fn store(&self, addr: Value<'b>, value: Value<'b>, width: Width) -> Done<'b> {
        self.b.store(addr, value, self.access(addr, width, true));
        Some(Flow::Next)
    }

    fn load_to(&self, slot: usize, addr: Value<'b>, width: Width) -> Done<'b> {
        self.set(slot, self.load(addr, width))
    }

    fn load_post(&self, n: usize, m: usize, width: Width) -> Done<'b> {
        let addr = self.r(m);
        let value = self.load(addr, width);
        self.b.set(R + m, addr.wrapping_add(imm(width.bytes())));
        self.set(R + n, value)
    }

    fn store_pre(&self, n: usize, slot: usize, width: Width) -> Done<'b> {
        let addr = self.r(n).wrapping_sub(imm(width.bytes()));
        self.store(addr, self.b.get(slot), width);
        self.set(R + n, addr)
    }

    /// A constant beside the code. Blocks go if it changes, or read it if it
    /// does so all the time.
    fn literal(&mut self, n: usize, addr: u32, width: Width) -> Done<'b> {
        let Some(at) = self.board.constant(addr, width.bytes()) else {
            return self.load_to(R + n, imm(addr), width);
        };
        let word = at & !3;
        let value = self.b.constant(word, self.board.ram_value(word, 4));
        let value = match (width, at & 2) {
            (Width::Half, 0) => extend(value, 16),
            (Width::Half, _) => value.sar(imm(16)),
            _ => value,
        };
        self.set(R + n, value)
    }

    fn change_byte(&self, change: impl FnOnce(Value<'b>) -> Value<'b>) -> Done<'b> {
        let addr = self.b.get(GBR).wrapping_add(self.r(0));
        let value = change(self.load(addr, Width::Byte));
        self.store(addr, value, Width::Byte)
    }

    fn accumulate(&self, first: usize, second: usize, width: Width) -> Done<'b> {
        // It saturates with S.
        let saturates = !(self.b.get(SR) & imm(S_BIT)).is_zero();
        self.here.interpret_if(saturates);
        let step = imm(width.bytes());
        let from = self.r(first);
        let next = from.wrapping_add(step);
        let other = if first == second {
            next
        } else {
            self.r(second)
        };
        let (low, high) = {
            let first = self.load(from, width);
            first.multiply(self.load(other, width), true)
        };
        self.b.set(R + first, next);
        self.b.set(R + second, other.wrapping_add(step));
        let sum = self.b.get(MACL).wrapping_add(low);
        let carry = Sym::from_flag(sum.less_unsigned(low));
        let high = self.b.get(MACH).wrapping_add(high).wrapping_add(carry);
        self.set_product((sum, high))
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one checked decoder row per encoding"
    )]
    #[decoder(16)]
    fn transfer(&mut self, op: u16) -> Done<'b> {
        use Width::{Byte, Half, Word as Long};
        let pc = self.here.pc.wrapping_add(4);
        let at = |slot: usize, offset: u32| self.b.get(slot).wrapping_add(imm(offset));
        let indexed = |n: usize| self.r(n).wrapping_add(self.r(0));
        match op {
            StoreIndexedB("0000 n:r4 m:r4 0100") => self.store(indexed(n), self.r(m), Byte),
            StoreIndexedW("0000 n:r4 m:r4 0101") => self.store(indexed(n), self.r(m), Half),
            StoreIndexedL("0000 n:r4 m:r4 0110") => self.store(indexed(n), self.r(m), Long),
            LoadIndexedB("0000 n:r4 m:r4 1100") => self.load_to(R + n, indexed(m), Byte),
            LoadIndexedW("0000 n:r4 m:r4 1101") => self.load_to(R + n, indexed(m), Half),
            LoadIndexedL("0000 n:r4 m:r4 1110") => self.load_to(R + n, indexed(m), Long),

            StoreB("0010 n:r4 m:r4 0000") => self.store(self.r(n), self.r(m), Byte),
            StoreW("0010 n:r4 m:r4 0001") => self.store(self.r(n), self.r(m), Half),
            StoreL("0010 n:r4 m:r4 0010") => self.store(self.r(n), self.r(m), Long),
            LoadB("0110 n:r4 m:r4 0000") => self.load_to(R + n, self.r(m), Byte),
            LoadW("0110 n:r4 m:r4 0001") => self.load_to(R + n, self.r(m), Half),
            LoadL("0110 n:r4 m:r4 0010") => self.load_to(R + n, self.r(m), Long),

            StorePreB("0010 n:r4 m:r4 0100") => self.store_pre(n, R + m, Byte),
            StorePreW("0010 n:r4 m:r4 0101") => self.store_pre(n, R + m, Half),
            StorePreL("0010 n:r4 m:r4 0110") => self.store_pre(n, R + m, Long),
            LoadPostB("0110 n:r4 m:r4 0100") => self.load_post(n, m, Byte),
            LoadPostW("0110 n:r4 m:r4 0101") => self.load_post(n, m, Half),
            LoadPostL("0110 n:r4 m:r4 0110") => self.load_post(n, m, Long),

            StoreDispB("1000 0000 n:r4 d:u4") => self.store(at(R + n, d), self.r(0), Byte),
            StoreDispW("1000 0001 n:r4 d:u4") => self.store(at(R + n, d * 2), self.r(0), Half),
            StoreDispL("0001 n:r4 m:r4 d:u4") => self.store(at(R + n, d * 4), self.r(m), Long),
            LoadDispB("1000 0100 m:r4 d:u4") => self.load_to(R, at(R + m, d), Byte),
            LoadDispW("1000 0101 m:r4 d:u4") => self.load_to(R, at(R + m, d * 2), Half),
            LoadDispL("0101 n:r4 m:r4 d:u4") => self.load_to(R + n, at(R + m, d * 4), Long),

            StoreGbrB("1100 0000 d:u8") => self.store(at(GBR, d), self.r(0), Byte),
            StoreGbrW("1100 0001 d:u8") => self.store(at(GBR, d * 2), self.r(0), Half),
            StoreGbrL("1100 0010 d:u8") => self.store(at(GBR, d * 4), self.r(0), Long),
            LoadGbrB("1100 0100 d:u8") => self.load_to(R, at(GBR, d), Byte),
            LoadGbrW("1100 0101 d:u8") => self.load_to(R, at(GBR, d * 2), Half),
            LoadGbrL("1100 0110 d:u8") => self.load_to(R, at(GBR, d * 4), Long),
            LoadPcW("1001 n:r4 d:u8") => self.literal(n, pc.wrapping_add(d * 2), Half),
            LoadPcL("1101 n:r4 d:u8") => self.literal(n, (pc & !3).wrapping_add(d * 4), Long),
            Mova("1100 0111 d:u8") => self.set(R, imm((pc & !3).wrapping_add(d * 4))),

            TstB("1100 1100 mask:u8") => {
                let value = self.load(at(GBR, 0).wrapping_add(self.r(0)), Byte);
                self.set_t((value & imm(mask)).is_zero())
            }
            AndB("1100 1101 mask:u8") => self.change_byte(|x| x & imm(mask)),
            XorB("1100 1110 mask:u8") => self.change_byte(|x| x ^ imm(mask)),
            OrB("1100 1111 mask:u8") => self.change_byte(|x| x | imm(mask)),
            TasB("0100 n:r4 0001 1011") => {
                let value = self.load(self.r(n), Byte);
                self.store(self.r(n), value | imm(0x80), Byte);
                self.set_t(value.is_zero())
            }
            MacL("0000 n:r4 m:r4 1111") => self.accumulate(m, n, Long),
            MacW("0100 n:r4 m:r4 1111") => self.accumulate(n, m, Half),
            _ => None,
        }
    }
}

/// Branches and system registers.
impl<'b> Instruction<'_, 'b> {
    #[decoder(16)]
    fn control(&mut self, op: u16) -> Done<'b> {
        let base = self.here.pc.wrapping_add(4);
        let jump = |target, call: bool| {
            if call {
                self.b.set(PR, imm(base));
            }
            Some(Flow::Jump { target, slot: true })
        };
        match op {
            Branch("101 call:bool disp:s12") => jump(imm(base.wrapping_add(disp << 1)), call),
            Relative("0000 n:r4 00 jumps:bool 00011") => {
                jump(imm(base).wrapping_add(self.r(n)), !jumps)
            }
            Absolute("0100 n:r4 00 jumps:bool 01011") => jump(self.r(n), !jumps),
            Return(0x000b) => jump(self.b.get(PR), false),
            Conditional("1000 1 slot:bool clear:bool 1 disp:s8") => {
                let zero = self.b.get(T).is_zero();
                Some(Flow::Branch {
                    taken: if clear { zero } else { !zero },
                    target: base.wrapping_add(disp << 1),
                    more: 0,
                    slot,
                })
            }
            Nop(0x0009) => Some(Flow::Next),
            NopZero(0x0000) => Some(Flow::Next),
            Prefetch("0000 n:r4 10000011") => {
                self.b.prefetch(FLUSH, self.r(n), self.here.clock);
                Some(Flow::Next)
            }
            // These write back lines of a cache that holds nothing. Leave any
            // address that can fail.
            Maintain("0000 n:r4 10 0 1 0011") => self.maintain(n),
            Purge("0000 n:r4 10 1 0 0011") => self.maintain(n),
            WriteBack("0000 n:r4 10 1 1 0011") => self.maintain(n),
            Allocate("0000 n:r4 11000011") => self.store(self.r(n), self.r(0), Width::Word),
            ReadControl("0000 n:r4 sel:u4 0010") => {
                self.set(R + n, self.read_system(system(sel, false)?))
            }
            ReadSpecial("0000 n:r4 sel:u4 1010") => {
                self.set(R + n, self.read_system(self.usable(system(sel, true)?)?))
            }
            PushControl("0100 n:r4 sel:u4 0011") => self.push(n, system(sel, false)?),
            PushSpecial("0100 n:r4 sel:u4 0010") => self.push(n, self.usable(system(sel, true)?)?),
            PopControl("0100 n:r4 sel:u4 0111") => self.pop(n, system(sel, false)?),
            PopSpecial("0100 n:r4 sel:u4 0110") => self.pop(n, self.usable(system(sel, true)?)?),
            WriteControl("0100 n:r4 sel:u4 1110") => {
                self.write_system(system(sel, false)?, self.r(n))
            }
            WriteSpecial("0100 n:r4 sel:u4 1010") => {
                self.write_system(self.usable(system(sel, true)?)?, self.r(n))
            }
            _ => None,
        }
    }

    fn maintain(&self, n: usize) -> Done<'b> {
        self.require_ram(self.r(n));
        Some(Flow::Next)
    }

    fn require_ram(&self, addr: Value<'b>) {
        let ram = REGIONS[usize::from(RAM)];
        let elsewhere = !(addr & imm(ram.mask)).equals(imm(ram.value));
        self.here.interpret_if(elsewhere);
    }

    /// Whether this is in the slot of a call.
    fn is_called(&self) -> bool {
        let before = self.board.code_word(self.here.pc.wrapping_sub(2));
        self.here.in_slot && (before >> 12 == 11 || matches!(before & 0xf0ff, 0x0003 | 0x400b))
    }

    /// Fails if the interpreter has to raise an exception, or for PR in the
    /// slot of a call, which only changes it afterwards.
    fn usable(&self, slot: usize) -> Option<usize> {
        let floats = matches!(slot, FPUL | FPSCR);
        let off = floats && self.b.context() & NO_FPU != 0;
        (!off && !(slot == PR && self.is_called())).then_some(slot)
    }

    fn read_system(&self, slot: usize) -> Value<'b> {
        let value = self.b.get(slot);
        if slot == SR {
            return value | self.b.get(T);
        }
        value
    }

    fn push(&self, n: usize, slot: usize) -> Done<'b> {
        let addr = self.r(n).wrapping_sub(imm(4));
        self.store(addr, self.read_system(slot), Width::Word);
        self.set(R + n, addr)
    }

    fn pop(&self, n: usize, slot: usize) -> Done<'b> {
        let addr = self.r(n);
        // A status or mode change retries the whole instruction. Don't read
        // a device before the interpreter gets to it.
        if matches!(slot, SR | FPSCR) {
            self.require_ram(addr);
        }
        let value = self.load(addr, Width::Word);
        match slot {
            SR => self.check_status(value),
            FPSCR => self.check_mode(value),
            _ => (),
        }
        self.b.set(R + n, addr.wrapping_add(imm(4)));
        self.write_system(slot, value)
    }

    fn write_system(&self, slot: usize, value: Value<'b>) -> Done<'b> {
        match slot {
            SR => {
                self.check_status(value);
                self.b.set(T, value & imm(1));
                self.set(SR, value & imm(SR_MASK & !1))
            }
            FPSCR => {
                self.check_mode(value);
                if let Some(value) = value.known() {
                    let rest = self.b.context() & NO_FPU;
                    self.b.set_context(rest | of_fpscr(value));
                }
                self.set(FPSCR, value & imm(!CAUSES))
            }
            _ => self.set(slot, value),
        }
    }

    /// Leave it to the interpreter to swap registers, change what code can do
    /// and let in interrupts. One may be waiting, and what follows can mask it
    /// again before devices next act.
    fn check_status(&self, value: Value<'b>) {
        let old = self.b.get(SR);
        let change = (value ^ old) & imm(PRIVILEGES);
        let unmasked = old & (value ^ imm(!0)) & imm(MASKS);
        self.here.interpret_if(!(change | unmasked).is_zero());
    }

    /// What follows depends on the mode, so it has to be known. It seldom
    /// changes where it is not.
    fn check_mode(&self, value: Value<'b>) {
        if value.known().is_none() {
            let change = (value ^ self.b.get(FPSCR)) & imm(MODES);
            self.here.interpret_if(!change.is_zero());
        }
    }
}

/// The slot of a system register, by its number in an instruction.
fn system(sel: u32, special: bool) -> Option<usize> {
    Some(match (special, sel) {
        (false, 0) => SR,
        (false, 1) => GBR,
        (false, 2) => VBR,
        (false, 3) => SSR,
        (false, 4) => SPC,
        (false, 8..=15) => BANK + sel as usize - 8,
        (true, 0) => MACH,
        (true, 1) => MACL,
        (true, 2) => PR,
        (true, 3) => SGR,
        (true, 5) => FPUL,
        (true, 6) => FPSCR,
        (true, 15) => DBR,
        _ => return None,
    })
}

/// Floating point.
impl<'b> Instruction<'_, 'b> {
    /// The slot of the first register in front, or in the other bank.
    fn bank(&self, other: bool) -> usize {
        let swapped = self.b.context() & SWAPPED != 0;
        if swapped != other { XF } else { FR }
    }

    fn mode(&self) -> FloatMode {
        FloatMode {
            toward_zero: self.b.context() & CHOPS != 0,
            flush: self.b.context() & FLUSHES != 0,
        }
    }

    fn compute(&self, op: FloatOp, args: [Value<'b>; 3]) -> Value<'b> {
        self.b.float(op, self.mode(), args)
    }

    fn is_double(&self) -> bool {
        self.b.context() & DOUBLES != 0
    }

    /// `n = n kind m`
    fn two(&self, op: u16, kind: FloatOp, n: usize, m: usize) -> Done<'b> {
        if self.is_double() {
            let (n, m) = (self.pair(n), self.pair(m));
            return self.call(op, &[n[0], n[1], m[0], m[1]], &n);
        }
        let (n, m) = (self.bank(false) + n, self.bank(false) + m);
        self.set(
            n,
            self.compute(kind, [self.b.get(n), self.b.get(m), imm(0)]),
        )
    }

    fn compare(&self, op: u16, kind: FloatOp, [a, b]: [usize; 2]) -> Done<'b> {
        if self.is_double() {
            let (a, b) = (self.pair(a), self.pair(b));
            return self.call(op, &[a[0], a[1], b[0], b[1]], &[T]);
        }
        let front = self.bank(false);
        let args = [self.b.get(front + a), self.b.get(front + b), imm(0)];
        self.set(T, self.compute(kind, args))
    }

    /// The slots that a move names.
    fn moved(&self, n: usize) -> (usize, Option<usize>) {
        if self.b.context() & PAIRS == 0 {
            return (self.bank(false) + n, None);
        }
        let first = self.bank(n & 1 != 0) + (n & !1);
        (first, Some(first + 1))
    }

    fn load_float(&self, n: usize, addr: Value<'b>) -> Done<'b> {
        let (first, second) = self.moved(n);
        let low = self.load(addr, Width::Word);
        if let Some(second) = second {
            let high = self.load(addr.wrapping_add(imm(4)), Width::Word);
            self.b.set(second, high);
        }
        self.set(first, low)
    }

    fn store_float(&self, addr: Value<'b>, m: usize) -> Done<'b> {
        let (first, second) = self.moved(m);
        self.store(addr, self.b.get(first), Width::Word);
        if let Some(second) = second {
            self.store(addr.wrapping_add(imm(4)), self.b.get(second), Width::Word);
        }
        Some(Flow::Next)
    }

    /// Have the interpreter's own code compute it, in the middle of a block.
    fn call(&self, op: u16, reads: &[usize], changes: &[usize]) -> Done<'b> {
        let reads: Vec<usize> = reads.iter().copied().chain([FPSCR]).collect();
        let swapped = self.b.context() & SWAPPED != 0;
        let id = COMPUTE | u32::from(swapped) << 16 | u32::from(op);
        self.b
            .call_with(id, imm(0), self.here.clock, &reads, changes);
        Some(Flow::Next)
    }

    /// The slots of a number in double precision.
    fn pair(&self, n: usize) -> [usize; 2] {
        let first = self.bank(false) + (n & !1);
        [first, first + 1]
    }

    fn dot(&self, n: usize, slots: usize, stride: usize) -> Value<'b> {
        let front = self.bank(false);
        let term = |i| [self.b.get(front + n + i), self.b.get(slots + i * stride)];
        self.b.dot(self.mode(), &[0, 1, 2, 3].map(term))
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one checked decoder row per encoding"
    )]
    #[decoder(16)]
    fn fpu(&mut self, op: u16) -> Done<'b> {
        let front = self.bank(false);
        let double = self.is_double();
        let width = imm(if self.b.context() & PAIRS == 0 { 4 } else { 8 });
        // The same encodings do nothing in the other precision.
        let nothing = Some(Flow::Next);
        if double && is_single(op) {
            return nothing;
        }
        match op {
            Fadd("1111 n:r4 m:r4 0000") => self.two(op, FloatOp::Add, n, m),
            Fsub("1111 n:r4 m:r4 0001") => self.two(op, FloatOp::Sub, n, m),
            Fmul("1111 n:r4 m:r4 0010") => self.two(op, FloatOp::Mul, n, m),
            Fdiv("1111 n:r4 m:r4 0011") => self.two(op, FloatOp::Div, n, m),
            FcmpEq("1111 n:r4 m:r4 0100") => self.compare(op, FloatOp::Equal, [n, m]),
            FcmpGt("1111 n:r4 m:r4 0101") => self.compare(op, FloatOp::Less, [m, n]),
            FmovIndexedLoad("1111 n:r4 m:r4 0110") => {
                self.load_float(n, self.r(m).wrapping_add(self.r(0)))
            }
            FmovIndexedStore("1111 n:r4 m:r4 0111") => {
                self.store_float(self.r(n).wrapping_add(self.r(0)), m)
            }
            FmovLoad("1111 n:r4 m:r4 1000") => self.load_float(n, self.r(m)),
            FmovPostInc("1111 n:r4 m:r4 1001") => {
                let addr = self.r(m);
                self.load_float(n, addr);
                self.set(R + m, addr.wrapping_add(width))
            }
            FmovStore("1111 n:r4 m:r4 1010") => self.store_float(self.r(n), m),
            FmovPreDec("1111 n:r4 m:r4 1011") => {
                let addr = self.r(n).wrapping_sub(width);
                self.store_float(addr, m);
                self.set(R + n, addr)
            }
            Fmov("1111 n:r4 m:r4 1100") => {
                let (to, from) = (self.moved(n), self.moved(m));
                let second = from.1.map(|from| self.b.get(from));
                self.b.set(to.0, self.b.get(from.0));
                if let (Some(to), Some(value)) = (to.1, second) {
                    self.b.set(to, value);
                }
                nothing
            }
            Fmac("1111 n:r4 m:r4 1110") => {
                let [a, b, c] = [0, m, n].map(|i| self.b.get(front + i));
                self.set(front + n, self.compute(FloatOp::MulAdd, [a, b, c]))
            }
            Fsts("1111 n:r4 0000 1101") => self.set(front + n, self.b.get(FPUL)),
            Flds("1111 n:r4 0001 1101") => self.set(FPUL, self.b.get(front + n)),
            Float("1111 n:r4 0010 1101") => {
                if double {
                    return self.call(op, &[FPUL], &self.pair(n));
                }
                let value = self.compute(FloatOp::FromInt, [self.b.get(FPUL), imm(0), imm(0)]);
                self.set(front + n, value)
            }
            Ftrc("1111 n:r4 0011 1101") => {
                if double {
                    return self.call(op, &self.pair(n), &[FPUL]);
                }
                let x = self.b.get(front + n);
                let value = self.compute(FloatOp::ToInt, [x, imm(0), imm(0)]);
                // Not a number if that is beyond infinity.
                let number = !imm(0x7f80_0000).less_unsigned(x & imm(0x7fff_ffff));
                self.set(FPUL, Sym::select(number, value, imm(1 << 31)))
            }
            Fneg("1111 n:r4 0100 1101") => {
                self.set(front + n, self.b.get(front + n) ^ imm(1 << 31))
            }
            Fabs("1111 n:r4 0101 1101") => {
                let n = front + if double { n & !1 } else { n };
                self.set(n, self.b.get(n) & imm(0x7fff_ffff))
            }
            Fsqrt("1111 n:r4 0110 1101") => self.two(op, FloatOp::Sqrt, n, n),
            Fsrra("1111 n:r4 0111 1101") => {
                let root = self.compute(FloatOp::Sqrt, [self.b.get(front + n), imm(0), imm(0)]);
                let one = imm(1f32.to_bits());
                self.set(front + n, self.compute(FloatOp::Div, [one, root, imm(0)]))
            }
            Fldi0("1111 n:r4 1000 1101") => self.set(front + n, imm(0)),
            Fldi1("1111 n:r4 1001 1101") => self.set(front + n, imm(1f32.to_bits())),
            Fcnvsd("1111 n:r4 1010 1101") => {
                if !double {
                    return nothing;
                }
                self.call(op, &[FPUL], &self.pair(n))
            }
            Fcnvds("1111 n:r4 1011 1101") => {
                if !double {
                    return nothing;
                }
                self.call(op, &self.pair(n), &[FPUL])
            }
            Fipr("1111 n:r2 m:r2 1110 1101") => {
                self.set(front + 4 * n + 3, self.dot(4 * n, front + 4 * m, 1))
            }
            Ftrv("1111 n:r2 01 1111 1101") => {
                let vector = front + 4 * n;
                self.b
                    .transform(self.mode(), self.bank(true), vector, vector);
                nothing
            }
            Fsca("1111 n:r3 0 1111 1101") => self.call(op, &[FPUL], &self.pair(2 * n)),
            Fschg("1111 0011 1111 1101") => self.toggle(PAIRS, 1 << 20),
            Frchg("1111 1011 1111 1101") => self.toggle(SWAPPED, 1 << 21),
            _ => None,
        }
    }

    fn toggle(&self, context: u32, fpscr: u32) -> Done<'b> {
        self.b.set_context(self.b.context() ^ context);
        self.set(FPSCR, self.b.get(FPSCR) ^ imm(fpscr))
    }
}

/// Whether the instruction does nothing in double precision.
fn is_single(op: u16) -> bool {
    op & 0xf00f == 0xf00e
        || matches!(op & 0xf0ff, 0xf07d | 0xf08d | 0xf09d | 0xf0ed)
        || op & 0xf3ff == 0xf1fd
        || op & 0xf1ff == 0xf0fd
}
