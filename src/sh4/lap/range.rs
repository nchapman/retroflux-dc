//! Follow a whole range of timer counts through a lap at once.
//!
//! A value that depends on the count is known only to lie in a range. An
//! instruction turns ranges into ranges that hold every possible result, and
//! perhaps more. As long as no address or branch depends on which value it
//! is, all counts in the range take the same path (SH-4 Software Manual,
//! section 10, for what the instructions do).
use super::{Cpu, TIMER};

/// `low` and the `width` values after it, modulo 2^32.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Range {
    low: u32,
    width: u32,
    /// Depends on what the lap before left behind.
    stale: bool,
}

impl Range {
    const fn one(value: u32) -> Self {
        Self::new(value, 0, false)
    }

    const fn any(stale: bool) -> Self {
        Self::new(0, u32::MAX, stale)
    }

    const fn new(low: u32, width: u32, stale: bool) -> Self {
        Self { low, width, stale }
    }

    /// Everything, if it is too wide to tell.
    fn wide(low: u32, width: Option<u32>, stale: bool) -> Self {
        width.map_or(Self::any(stale), |width| Self::new(low, width, stale))
    }

    fn between(low: u32, high: u32, stale: bool) -> Self {
        Self::new(low, high - low, stale)
    }

    fn contains(self, value: u32) -> bool {
        value.wrapping_sub(self.low) <= self.width
    }

    /// Whether it depends on the count at all.
    fn varies(self) -> bool {
        self.width != 0
    }

    /// The least and the greatest value, unsigned.
    fn bounds(self) -> (u32, u32) {
        self.low
            .checked_add(self.width)
            .map_or((0, u32::MAX), |high| (self.low, high))
    }

    /// The least and the greatest value, signed.
    fn signed(self) -> (i32, i32) {
        (self.low as i32)
            .checked_add_unsigned(self.width)
            .map_or((i32::MIN, i32::MAX), |high| (self.low as i32, high))
    }

    fn add(self, other: Self) -> Self {
        let width = self.width.checked_add(other.width);
        let low = self.low.wrapping_add(other.low);
        Self::wide(low, width, self.stale | other.stale)
    }

    fn invert(self) -> Self {
        Self::new(!self.low.wrapping_add(self.width), self.width, self.stale)
    }

    fn negate(self) -> Self {
        self.invert().add(Self::one(1))
    }

    fn sub(self, other: Self) -> Self {
        self.add(other.negate())
    }

    fn left(self, by: u32) -> Self {
        let width = self.width.checked_mul(1 << by);
        Self::wide(self.low << by, width, self.stale)
    }

    fn right(self, by: u32) -> Self {
        let (low, high) = self.bounds();
        Self::between(low >> by, high >> by, self.stale)
    }

    fn right_signed(self, by: u32) -> Self {
        let (low, high) = self.signed();
        let (low, high) = ((low >> by) as u32, (high >> by) as u32);
        Self::new(low, high.wrapping_sub(low), self.stale)
    }

    fn and(self, other: Self) -> Self {
        if !self.varies() && !other.varies() {
            return Self::one(self.low & other.low);
        }
        let stale = self.stale | other.stale;
        let (value, mask) = if self.varies() {
            (self, other)
        } else {
            (other, self)
        };
        let ((low, high), (_, most)) = (value.bounds(), mask.bounds());
        let bits = most.trailing_ones();
        if mask.varies() || most.checked_shr(bits).unwrap_or(0) != 0 {
            return Self::between(0, high.min(most), stale);
        }
        // A mask of the lowest bits keeps the order between two multiples.
        if low.checked_shr(bits) == high.checked_shr(bits) {
            Self::between(low & most, high & most, stale)
        } else {
            Self::between(0, most, stale)
        }
    }

    /// Whatever has no order to keep, but is exact for single values.
    fn mix(self, other: Self, f: impl Fn(u32, u32) -> u32) -> Self {
        if self.varies() || other.varies() {
            Self::any(self.stale | other.stale)
        } else {
            Self::one(f(self.low, other.low))
        }
    }

    /// The lowest 32 bits of the product.
    fn times(self, other: Self) -> Self {
        let (value, by) = if self.varies() {
            (self, other)
        } else {
            (other, self)
        };
        if !by.varies() {
            let width = value.width.checked_mul(by.low);
            return Self::wide(value.low.wrapping_mul(by.low), width, value.stale);
        }
        let ((a, b), (c, d)) = (self.bounds(), other.bounds());
        let stale = self.stale | other.stale;
        match b.checked_mul(d) {
            Some(high) => Self::between(a * c, high, stale),
            None => Self::any(stale),
        }
    }

    /// Both halves of the unsigned product, the high one first.
    fn product(self, other: Self) -> [Self; 2] {
        let stale = self.stale | other.stale;
        let ((a, b), (c, d)) = (self.bounds(), other.bounds());
        let low = u64::from(a) * u64::from(c);
        let high = u64::from(b) * u64::from(d);
        let top = Self::between((low >> 32) as u32, (high >> 32) as u32, stale);
        let bottom = if top.varies() {
            Self::any(stale)
        } else {
            Self::between(low as u32, high as u32, stale)
        };
        [top, bottom]
    }

    fn extend(self, bits: u32) -> Self {
        self.and(Self::one((1 << bits) - 1))
    }

    fn extend_signed(self, bits: u32) -> Self {
        let half = Self::one(1 << (bits - 1));
        self.add(half).extend(bits).sub(half)
    }

    /// Shift left by a signed amount, as SHAD and SHLD do.
    fn shift(self, by: Self, signed: bool) -> Self {
        if by.varies() {
            return Self::any(self.stale | by.stale);
        }
        let bits = by.low & 31;
        match (by.low as i32 >= 0, bits, signed) {
            (true, ..) => self.left(bits),
            (_, 0, true) => self.right_signed(31),
            (_, 0, false) => Self::one(0),
            (_, _, true) => self.right_signed(32 - bits),
            (_, _, false) => self.right(32 - bits),
        }
    }

    /// T, if it is known.
    fn truth(known: Option<bool>, stale: bool) -> Self {
        known.map_or(Self::new(0, 1, stale), |t| Self::one(t.into()))
    }

    fn is_zero(self) -> Self {
        let known = match self.contains(0) {
            true if self.varies() => None,
            zero => Some(zero),
        };
        Self::truth(known, self.stale)
    }

    fn top(self) -> Self {
        self.right(31)
    }

    /// Whether this is greater than another, or equal if that will do.
    fn exceeds(self, other: Self, signed: bool, or_equal: bool) -> Self {
        let wide = |range: Self| {
            if signed {
                let (low, high) = range.signed();
                (i64::from(low), i64::from(high))
            } else {
                let (low, high) = range.bounds();
                (i64::from(low), i64::from(high))
            }
        };
        let ((a, b), (c, d)) = (wide(self), wide(other));
        let margin = i64::from(!or_equal);
        let known = if a >= d + margin {
            Some(true)
        } else if b < c + margin {
            Some(false)
        } else {
            None
        };
        Self::truth(known, self.stale | other.stale)
    }
}

/// What can depend on the count, after the general registers: T, then Q and
/// M together, MACH and MACL.
const T: usize = 16;
const QM: usize = 17;
const MACH: usize = 18;
const MACL: usize = 19;
const PLACES: usize = 20;
const QM_BITS: u32 = 0x300;

/// Those parts of a CPU.
#[derive(Clone, Copy)]
pub(super) struct Values([u32; PLACES]);

impl Values {
    pub fn of(cpu: &Cpu) -> Self {
        let mut values = [0; PLACES];
        values[..16].copy_from_slice(&cpu.r);
        values[T] = cpu.sr & 1;
        values[QM] = cpu.sr & QM_BITS;
        values[MACH] = cpu.mach;
        values[MACL] = cpu.macl;
        Self(values)
    }

    pub fn registers(&self) -> &[u32; 16] {
        self.0.first_chunk().expect("sixteen of them")
    }

    /// Whether two CPUs differ in these parts at most.
    pub fn alone_differ(cpu: &Cpu, other: &Cpu) -> bool {
        let mut cpu = cpu.clone();
        cpu.r = other.r;
        cpu.sr ^= (cpu.sr ^ other.sr) & (QM_BITS | 1);
        cpu.mach = other.mach;
        cpu.macl = other.macl;
        cpu == *other
    }
}

/// An instruction with its slot, as a lap at one count did it.
pub(super) struct Step<'a> {
    pub code: &'a [u16],
    /// Where it loads from, and `TIMER` for the timer.
    pub loads: &'a [u32],
    pub stores: &'a [u32],
    /// What the CPU held before.
    pub before: Values,
}

/// The registers and longwords that depend on the count, by range. All else
/// is as it was in the lap that was traced.
#[derive(Clone)]
pub(super) struct Varied {
    at: [Option<Range>; PLACES],
    memory: Vec<(u32, Range)>,
}

impl Varied {
    /// Where two CPUs at the start of a lap differ, only what the laps leave
    /// behind can be to blame.
    pub fn between(cpu: &Cpu, other: &Cpu) -> Self {
        let (a, b) = (Values::of(cpu), Values::of(other));
        let differs = |i: usize| (a.0[i] != b.0[i]).then_some(Range::any(true));
        Self {
            at: std::array::from_fn(differs),
            memory: Vec::new(),
        }
    }

    /// Take what the end of a lap depends on for leftovers in the next.
    /// Returns whether that adds any.
    fn grow(&mut self, end: &Self) -> bool {
        let mut grown = false;
        for (at, end) in self.at.iter_mut().zip(&end.at) {
            if end.is_some() && at.is_none() {
                *at = Some(Range::any(true));
                grown = true;
            }
        }
        for &(place, _) in &end.memory {
            if self.held(place).is_none() {
                self.memory.push((place, Range::any(true)));
                grown = true;
            }
        }
        grown
    }

    /// Whether any register is left over from the lap before.
    fn is_stale(&self) -> bool {
        self.at.iter().flatten().any(|range| range.stale)
    }

    /// The same for memory.
    pub fn is_memory_stale(&self) -> bool {
        self.memory.iter().any(|(_, range)| range.stale)
    }

    fn held(&self, place: u32) -> Option<Range> {
        let mut held = self.memory.iter();
        held.find(|(at, _)| *at == place).map(|&(_, range)| range)
    }

    pub fn holds(&self, place: u32) -> bool {
        self.held(place).is_some()
    }

    /// The ranges after a whole lap that reads any of `counts`. `None` if
    /// they may lead elsewhere.
    fn lap(&self, steps: &[Step<'_>], divisions: &[usize], counts: Range) -> Option<Self> {
        let mut varied = self.clone();
        let mut divisions = divisions.iter().copied().peekable();
        let mut i = 0;
        while let Some(step) = steps.get(i) {
            #[cfg(test)]
            varied.check(step);
            if divisions.next_if_eq(&i).is_some() && varied.divide(steps, i) {
                i += DIVISION;
                continue;
            }
            for &op in step.code {
                varied.step(op, step, counts)?;
            }
            i += 1;
        }
        Some(varied)
    }

    /// The lap that was traced is one of those that this is about.
    #[cfg(test)]
    fn check(&self, step: &Step<'_>) {
        for (range, value) in self.at.iter().zip(step.before.0) {
            assert!(range.is_none_or(|range| range.contains(value)));
        }
    }

    fn put(&mut self, at: usize, range: Range) {
        self.at[at] = range.varies().then_some(range);
    }

    fn fixed(&self, places: &[usize]) -> Option<()> {
        let varies = places.iter().any(|&i| self.at[i].is_some());
        (!varies).then_some(())
    }

    /// Load a longword into a register.
    fn load(&mut self, to: usize, step: &Step<'_>, counts: Range) -> Option<()> {
        let &[place] = step.loads else {
            return None;
        };
        self.at[to] = if place == TIMER {
            Some(counts).filter(|counts| counts.varies())
        } else {
            self.held(place)
        };
        Some(())
    }

    /// Store a longword.
    fn store(&mut self, range: Range, step: &Step<'_>) -> Option<()> {
        let &[place] = step.stores else {
            return None;
        };
        self.memory.retain(|&(at, _)| at != place);
        if range.varies() {
            self.memory.push((place, range));
        }
        Some(())
    }

    /// Loads and stores of what does not depend on the count.
    fn plain_memory(&mut self, step: &Step<'_>) -> Option<()> {
        // Also a part of a longword.
        let varies = |&p: &u32| {
            let mut held = self.memory.iter();
            p == TIMER || held.any(|&(at, _)| p.wrapping_sub(at) < 4)
        };
        if step.loads.iter().any(varies) {
            return None;
        }
        self.memory.retain(|(at, _)| !step.stores.contains(at));
        Some(())
    }

    /// Do one instruction to all values at once.
    fn step(&mut self, op: u16, step: &Step<'_>, counts: Range) -> Option<()> {
        let (n, m) = (usize::from(op >> 8 & 15), usize::from(op >> 4 & 15));
        let get = |i: usize| self.at[i].unwrap_or(Range::one(step.before.0[i]));
        let (a, b) = (get(n), get(m));
        let byte = Range::one(op as i8 as u32);
        match op {
            // NOP, RTS, BRA, BSR
            0x0009 | 0x000b | 0xa000..=0xbfff => {}
            // CLRT, SETT, DIV0U
            0x0008 | 0x0018 => self.at[T] = None,
            0x0019 => [self.at[T], self.at[QM]] = [None; 2],
            // Conditional branches
            0x8900..=0x89ff | 0x8b00..=0x8bff | 0x8d00..=0x8dff | 0x8f00..=0x8fff => {
                self.fixed(&[T])?;
            }
            // ADD and MOV of an immediate, MOVA, and loads of literals
            0x7000..=0x7fff => self.put(n, a.add(byte)),
            0xe000..=0xefff => self.at[n] = None,
            0xc700..=0xc7ff => self.at[0] = None,
            0x9000..=0x9fff => {
                self.plain_memory(step)?;
                self.at[n] = None;
            }
            0xd000..=0xdfff => self.load(n, step, counts)?,
            // CMP/EQ, TST and AND with an immediate
            0x8800..=0x88ff => self.put(T, get(0).sub(byte).is_zero()),
            0xc800..=0xc8ff => self.put(T, get(0).and(Range::one((op & 255).into())).is_zero()),
            0xc900..=0xc9ff => self.put(0, get(0).and(Range::one((op & 255).into()))),
            // MOV.L Rm,@(disp,Rn) and MOV.L @(disp,Rm),Rn
            0x1000..=0x1fff => {
                self.fixed(&[n])?;
                self.store(b, step)?;
            }
            0x5000..=0x5fff => {
                self.fixed(&[m])?;
                self.load(n, step, counts)?;
            }
            // The BIOS calls that `Server::answer` knows. R6 and R7 say which:
            // one uses no others and answers nothing.
            0x085b => {
                self.fixed(&[6, 7])?;
                if step.before.0[7] != 2 {
                    self.fixed(&[4, 5])?;
                    self.at[0] = None;
                }
                self.plain_memory(step)?;
            }
            _ => match op & 0xf00f {
                // MOV.L Rm,@Rn, with predecrement, and at R0
                0x2002 | 0x2006 => {
                    self.fixed(&[n])?;
                    self.store(b, step)?;
                }
                0x0006 => {
                    self.fixed(&[n, 0])?;
                    self.store(b, step)?;
                }
                // MOV.L @Rm,Rn, with postincrement, and at R0
                0x6002 | 0x6006 => {
                    self.fixed(&[m])?;
                    self.load(n, step, counts)?;
                }
                0x000e => {
                    self.fixed(&[m, 0])?;
                    self.load(n, step, counts)?;
                }
                // MOV, NOT, NEG, EXTU and EXTS
                0x6003 => self.put(n, b),
                0x6007 => self.put(n, b.invert()),
                0x600b => self.put(n, b.negate()),
                0x600c => self.put(n, b.extend(8)),
                0x600d => self.put(n, b.extend(16)),
                0x600e => self.put(n, b.extend_signed(8)),
                0x600f => self.put(n, b.extend_signed(16)),
                // SUB and XOR of a register with itself
                0x3008 | 0x200a if n == m => self.at[n] = None,
                // ADD, SUB, AND, XOR, OR
                0x300c => self.put(n, a.add(b)),
                0x3008 => self.put(n, a.sub(b)),
                0x2009 if n != m => self.put(n, a.and(b)),
                0x200a => self.put(n, a.mix(b, |a, b| a ^ b)),
                0x200b if n != m => self.put(n, a.mix(b, |a, b| a | b)),
                0x2009 | 0x200b => {}
                // SHAD and SHLD
                0x400c | 0x400d if n != m => self.put(n, a.shift(b, op & 15 == 12)),
                // TST; CMP/EQ, HS, GE, HI and GT
                0x2008 if n == m => self.put(T, a.is_zero()),
                0x2008 => self.put(T, a.and(b).is_zero()),
                0x3000 | 0x3002 | 0x3003 if n == m => self.at[T] = None,
                0x3006 | 0x3007 if n == m => self.at[T] = None,
                0x3000 => self.put(T, a.sub(b).is_zero()),
                0x3002 | 0x3003 => self.put(T, a.exceeds(b, op & 1 != 0, true)),
                0x3006 | 0x3007 => self.put(T, a.exceeds(b, op & 1 != 0, false)),
                // MUL.L, MULU.W, MULS.W, DMULU.L
                0x0007 => self.put(MACL, a.times(b)),
                0x200e => self.put(MACL, a.extend(16).times(b.extend(16))),
                0x200f if a.varies() | b.varies() => {
                    let (a, b) = (a.extend_signed(16), b.extend_signed(16));
                    // The same as unsigned, if neither can be negative.
                    let known = a.signed().0 >= 0 && b.signed().0 >= 0;
                    self.put(MACL, known.then(|| a.times(b))?);
                }
                0x200f => self.at[MACL] = None,
                0x3005 => {
                    let [high, low] = a.product(b);
                    self.put(MACH, high);
                    self.put(MACL, low);
                }
                0x2000 | 0x2001 | 0x2004 | 0x2005 | 0x6000 | 0x6001 | 0x6004 | 0x6005 => {
                    return self.step_short(op, step);
                }
                0x0004 | 0x0005 | 0x000c | 0x000d => return self.step_short(op, step),
                _ if matches!(op >> 8, 0x80 | 0x81 | 0x84 | 0x85) => {
                    return self.step_short(op, step);
                }
                _ => return self.step_one(op, a, step),
            },
        }
        Some(())
    }

    /// MOV.B and MOV.W, which must not move anything that depends on the count.
    fn step_short(&mut self, op: u16, step: &Step<'_>) -> Option<()> {
        let (n, m) = (usize::from(op >> 8 & 15), usize::from(op >> 4 & 15));
        let (used, loaded): (&[usize], _) = match (op >> 12, op & 15) {
            // R0,@(disp,Rm) and @(disp,Rm),R0
            (8, _) if n < 4 => (&[m, 0], None),
            (8, _) => (&[m], Some(0)),
            // Rm,@Rn, with predecrement, and at R0
            (2, _) => (&[n, m], None),
            (0, 4 | 5) => (&[n, m, 0], None),
            // @Rm,Rn, with postincrement, and at R0
            (6, _) => (&[m], Some(n)),
            _ => (&[m, 0], Some(n)),
        };
        self.fixed(used)?;
        self.plain_memory(step)?;
        if let Some(loaded) = loaded {
            self.at[loaded] = None;
        }
        Some(())
    }

    /// Instructions with one register, and all that are not known here.
    fn step_one(&mut self, op: u16, a: Range, step: &Step<'_>) -> Option<()> {
        let (n, m) = (usize::from(op >> 8 & 15), usize::from(op >> 4 & 15));
        match op & 0xf0ff {
            // SHLL and SHAL, SHLR, SHAR, ROTCL
            0x4000 | 0x4020 => {
                self.put(T, a.top());
                self.put(n, a.left(1));
            }
            0x4001 => {
                self.put(T, a.extend(1));
                self.put(n, a.right(1));
            }
            0x4021 => {
                self.put(T, a.extend(1));
                self.put(n, a.right_signed(1));
            }
            0x4024 => {
                let t = self.at[T].unwrap_or(Range::one(step.before.0[T]));
                self.put(T, a.top());
                self.put(n, a.left(1).add(t));
            }
            // SHLL2, 8 and 16; SHLR2, 8 and 16
            0x4008 => self.put(n, a.left(2)),
            0x4018 => self.put(n, a.left(8)),
            0x4028 => self.put(n, a.left(16)),
            0x4009 => self.put(n, a.right(2)),
            0x4019 => self.put(n, a.right(8)),
            0x4029 => self.put(n, a.right(16)),
            // MOVT; STS PR, MACH and MACL
            0x0029 => self.at[n] = self.at[T],
            0x002a => self.at[n] = None,
            0x000a => self.at[n] = self.at[MACH],
            0x001a => self.at[n] = self.at[MACL],
            // DT, CMP/PZ, CMP/PL
            0x4010 => {
                let left = a.sub(Range::one(1));
                self.put(n, left);
                self.put(T, left.is_zero());
            }
            0x4011 => self.put(T, a.exceeds(Range::one(0), true, true)),
            0x4015 => self.put(T, a.exceeds(Range::one(0), true, false)),
            // JSR, JMP, BSRF, BRAF; STS.L PR,@-Rn; LDS.L @Rn+,PR
            0x400b | 0x402b | 0x0003 | 0x0023 => self.fixed(&[n])?,
            0x4022 | 0x4026 => {
                self.fixed(&[n])?;
                self.plain_memory(step)?;
            }
            // LDC Rm,SR, which replaces T, Q and M
            0x400e => {
                self.fixed(&[n])?;
                [self.at[T], self.at[QM]] = [None; 2];
            }
            // Any other uses none but these.
            _ => {
                self.fixed(&[n, m, 0, T, QM, MACH, MACL])?;
                self.plain_memory(step)?;
            }
        }
        Some(())
    }

    /// Do all of a division from `step` on, if it starts in the usual way.
    fn divide(&mut self, steps: &[Step<'_>], at: usize) -> bool {
        let [rotate, divide] = [at, at + 1].map(|i| steps[i].code[0]);
        let part = usize::from(rotate >> 8 & 15);
        let (rest, by) = (usize::from(divide >> 8 & 15), usize::from(divide >> 4 & 15));
        let before = &steps[at].before.0;
        let clear = [rest, T, QM].map(|i| before[i]) == [0; 3];
        let (Some(whole), Some(())) = (self.at[part], self.fixed(&[by, rest, T, QM])) else {
            return false;
        };
        let by = before[by];
        if !clear || by == 0 {
            return false;
        }
        // The quotient's last bit is left in T for one more ROTCL. Without
        // it, the rest is too small by the divisor.
        let (low, high) = whole.bounds();
        let (first, last) = (low / by, high / by);
        let quotient = Range::between(first >> 1, last >> 1, whole.stale);
        self.put(part, quotient);
        if first == last {
            let less = (first * by).wrapping_add(if first & 1 == 0 { by } else { 0 });
            let dividend = Range::between(low, high, whole.stale);
            self.put(rest, dividend.sub(Range::one(less)));
            // Q and M are as after any division with that last bit.
            return true;
        }
        self.at[T] = Some(Range::new(0, 1, whole.stale));
        self.at[QM] = Some(Range::new(0, QM_BITS, whole.stale));
        let width = (2 * u64::from(by) - 1).min(u32::MAX.into()) as u32;
        self.at[rest] = Some(Range::new(by.wrapping_neg(), width, whole.stale));
        true
    }
}

/// For how many counts below `count`, up to `most`, a lap surely goes the same
/// way, and what depends on the count after it. `start` is what differed when
/// it was traced.
pub(super) fn fit(
    steps: &[Step<'_>],
    start: Varied,
    count: u32,
    most: u32,
) -> Option<(u32, Varied)> {
    let divisions = divisions(steps);
    let mut start = start;
    let mut follow = |later: u32| {
        let counts = Range::new(count - later, later, false);
        loop {
            let end = start.lap(steps, &divisions, counts)?;
            // What a lap leaves in registers must not matter to the next.
            if !start.grow(&end) {
                return (!end.is_stale()).then_some(end);
            }
        }
    };
    if let Some(end) = follow(most) {
        return Some((most, end));
    }
    // Find the scale, and then a few more digits.
    let (mut some, mut too_many) = (most, most);
    let mut end = loop {
        if some == 0 {
            return None;
        }
        too_many = too_many.min(some);
        some /= 2;
        if let Some(end) = follow(some) {
            break end;
        }
    };
    for _ in 0..4 {
        let later = some + (too_many - some) / 2;
        match follow(later) {
            Some(more) => (some, end) = (later, more),
            None => too_many = later,
        }
    }
    Some((some, end))
}

/// How many instructions divide 32 bits: ROTCL Rl; DIV1 Rm,Rn for each.
const DIVISION: usize = 64;

/// Where in a lap an unsigned division starts.
fn divisions(steps: &[Step<'_>]) -> Vec<usize> {
    let is = |i: usize, op: u16| steps.get(i).is_some_and(|step| *step.code == [op]);
    let starts = |i: usize| {
        let [rotate, divide] = [i, i + 1].map(|i| steps.get(i).map_or(0, |step| step.code[0]));
        let [part, rest, by] = [rotate >> 8 & 15, divide >> 8 & 15, divide >> 4 & 15];
        rotate & 0xf0ff == 0x4024
            && divide & 0xf00f == 0x3004
            && part != rest
            && part != by
            && rest != by
            && !(i > 0 && is(i - 1, divide))
            && (i..i + DIVISION)
                .step_by(2)
                .all(|i| is(i, rotate) && is(i + 1, divide))
    };
    (0..steps.len()).filter(|&i| starts(i)).collect()
}

#[cfg(test)]
mod tests;
