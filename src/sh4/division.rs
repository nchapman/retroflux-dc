//! Many steps of a division at once. The SH-4 divides one bit at a time, with
//! a ROTCL and a DIV1 for each (SH-4 Software Manual, section 10).

/// The registers and flags that a division works on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Division {
    /// Dividend bits still to come, above the quotient bits so far.
    pub low: u32,
    /// The partial remainder, whose sign is Q.
    pub high: u32,
    pub q: bool,
    pub t: bool,
}

impl Division {
    /// ROTCL, then DIV1.
    #[inline(always)]
    pub fn step(&mut self, divisor: u32, m: bool) {
        let shifted = self.high << 1 | self.low >> 31;
        self.low = self.low << 1 | u32::from(self.t);
        let (result, crossed) = if self.q == m {
            shifted.overflowing_sub(divisor)
        } else {
            shifted.overflowing_add(divisor)
        };
        self.q = (self.high >> 31 != 0) ^ crossed ^ m;
        self.high = result;
        self.t = self.q == m;
    }

    /// 2 to 32 steps at once, unless the remainder is out of the range that
    /// a division keeps it in. `m` is the divisor's sign.
    ///
    /// Each step doubles the remainder, brings in a bit, and subtracts the
    /// divisor if the signs agree or else adds it. So it takes the divisor
    /// away an odd number of times in all, and leaves the one remainder in
    /// range for which that is so.
    #[inline(always)]
    pub fn steps(self, divisor: u32, m: bool, count: u32) -> Option<Self> {
        let size = if m {
            (1 << 32) - i64::from(divisor)
        } else {
            i64::from(divisor)
        };
        let remainder = i64::from(self.high) - (i64::from(self.q) << 32);
        // The dividend has to fit 64 bits too.
        if size == 0
            || !(-size..size).contains(&remainder)
            || i64::from(remainder as i32) != remainder
        {
            return None;
        }
        let dividend = remainder << count | i64::from(self.low) >> (32 - count);
        let floor = dividend.div_euclid(size);
        let odd = floor & 1 != 0;
        let remainder = dividend.rem_euclid(size) - if odd { 0 } else { size };
        let q = remainder < 0;
        let t = q == m;
        // How often the divisor was subtracted, less how often it was added.
        let net = if m { -(floor | 1) } else { floor | 1 };
        // Each step's choice is the quotient bit of the one before.
        let choices = (net + (1 << count) - 1) >> 1;
        let bits = (choices as u64 & ((1 << (count - 1)) - 1)) | u64::from(self.t) << (count - 1);
        Some(Self {
            low: ((u64::from(self.low) << count) | bits) as u32,
            high: remainder as u32,
            q,
            t,
        })
    }
    /// `count` steps, of 1 to 32.
    #[inline(always)]
    pub fn run(mut self, divisor: u32, m: bool, count: u32) -> Self {
        if count > 1
            && let Some(end) = self.steps(divisor, m, count)
        {
            return end;
        }
        for _ in 0..count {
            self.step(divisor, m);
        }
        self
    }
}

/// Whether it is a ROTCL, which each step starts with.
pub(super) fn is_rotate(op: u16) -> bool {
    op & 0xf0ff == 0x4024
}

/// The registers that ROTCL Rlow; DIV1 Rdivisor,Rhigh work on, if they are
/// three different ones.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Pair {
    pub low: usize,
    pub high: usize,
    pub divisor: usize,
}

impl Pair {
    pub fn decode([rotate, divide]: [u16; 2]) -> Option<Self> {
        let register = |op: u16, at: u32| usize::from(op >> at & 15);
        let [low, high, divisor] = [
            register(rotate, 8),
            register(divide, 8),
            register(divide, 4),
        ];
        let matches = is_rotate(rotate)
            && divide & 0xf00f == 0x3004
            && low != high
            && low != divisor
            && high != divisor;
        matches.then_some(Self { low, high, divisor })
    }
}
