use super::*;
use crate::{board::Board, sh4::Bus};

const CODE: u32 = 0x8c01_0000;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    /// Near where something overflows or changes sign, or anywhere.
    fn value(&mut self) -> u32 {
        let near = [
            0u32,
            1,
            0x7f,
            0x100,
            0x8000,
            0xffff,
            0x7fff_ffff,
            0x8000_0000,
        ];
        match self.below(3) {
            0 => near[self.below(8) as usize]
                .wrapping_add(self.below(9))
                .wrapping_sub(4),
            1 => self.next() >> self.below(32),
            _ => self.next(),
        }
    }

    fn range(&mut self) -> Range {
        let width = match self.below(4) {
            0 => 0,
            1 => self.below(5),
            2 => self.next() >> self.below(32),
            _ => self.below(300),
        };
        Range::new(self.value(), width, false)
    }

    fn within(&mut self, range: Range) -> u32 {
        let by = match self.below(4) {
            0 => 0,
            1 => range.width,
            _ => self.next(),
        };
        let by = range.width.checked_add(1).map_or(by, |n| by % n);
        range.low.wrapping_add(by)
    }
}

/// Run code with a CPU that holds these values.
fn run(board: &mut Board, code: &[u16], values: &Values) -> Values {
    for (at, &op) in (CODE..).step_by(2).zip(code) {
        board.write16(at, op).unwrap();
    }
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: CODE,
        ..crate::sh4::Registers::default()
    });
    cpu.r.copy_from_slice(values.registers());
    cpu.sr |= values.0[T] | values.0[QM];
    (cpu.mach, cpu.macl) = (values.0[MACH], values.0[MACL]);
    for _ in code {
        cpu.step(board).unwrap();
    }
    Values::of(&cpu)
}

/// One lap of plain code with these ranges, and how it goes from `values`.
fn check(
    board: &mut Board,
    code: &[u16],
    ranges: &[Range; PLACES],
    values: &[Values],
) -> Option<Varied> {
    let mut before = values[0];
    let mut steps = Vec::new();
    for op in code.chunks(1) {
        steps.push(Step {
            code: op,
            loads: &[],
            stores: &[],
            before,
        });
        before = run(board, op, &before);
    }
    let start = Varied {
        at: ranges.map(|range| range.varies().then_some(range)),
        memory: Vec::new(),
    };
    let end = start.lap(&steps, &divisions(&steps), Range::one(0))?;
    for values in values {
        let after = run(board, code, values);
        for i in 0..PLACES {
            let range = end.at[i].unwrap_or(Range::one(before.0[i]));
            assert!(
                range.contains(after.0[i]),
                "{code:04x?}: {i} is {:x}, not {range:x?}, from {:x?} in {ranges:x?}",
                after.0[i],
                values.0
            );
        }
    }
    Some(end)
}

#[test]
fn ranges_hold_whatever_an_instruction_makes_of_any_value_in_them() {
    // Everything that works on registers alone, with R0 to R3.
    let one = [
        0x0008, 0x0018, 0x0019, 0x0028, 0x0009, 0x0029, 0x000a, 0x001a, 0x4000, 0x4020, 0x4001,
        0x4021, 0x4004, 0x4005, 0x4024, 0x4025, 0x4008, 0x4009, 0x4018, 0x4019, 0x4028, 0x4029,
        0x4010, 0x4011, 0x4015, 0x400a, 0x401a,
    ];
    let two = [
        0x6003, 0x6007, 0x6008, 0x6009, 0x600a, 0x600b, 0x600c, 0x600d, 0x600e, 0x600f, 0x2007,
        0x2008, 0x2009, 0x200a, 0x200b, 0x200c, 0x200d, 0x200e, 0x200f, 0x3000, 0x3002, 0x3003,
        0x3004, 0x3005, 0x3006, 0x3007, 0x3008, 0x300a, 0x300b, 0x300c, 0x300d, 0x300e, 0x300f,
        0x400c, 0x400d, 0x0007,
    ];
    let immediate = [0x7000, 0xe000, 0x8800, 0xc800, 0xc900, 0xca00, 0xcb00];
    let mut board = Board::default();
    let mut random = Random(9);
    let mut known = 0;
    for _ in 0..60_000 {
        let (n, m) = (random.below(4) as u16, random.below(4) as u16);
        let op = match random.below(5) {
            0 | 1 => {
                let op = one[random.below(one.len() as u32) as usize];
                let any = op >> 12 == 4 || matches!(op, 0x0029 | 0x000a | 0x001a);
                op | if any { n << 8 } else { 0 }
            }
            4 => {
                let op = immediate[random.below(7) as usize];
                let any = matches!(op, 0x7000 | 0xe000);
                op | if any { n << 8 } else { 0 } | random.below(256) as u16
            }
            _ => two[random.below(two.len() as u32) as usize] | n << 8 | m << 4,
        };
        let mut ranges = [Range::one(0); PLACES];
        for i in [0, 1, 2, 3, MACH, MACL] {
            ranges[i] = random.range();
        }
        ranges[T] = Range::new(0, random.below(2), false);
        let values: Vec<_> = (0..4)
            .map(|_| Values(ranges.map(|range| random.within(range))))
            .collect();
        known += u32::from(check(&mut board, &[op], &ranges, &values).is_some());
    }
    assert!(known > 40_000, "{known}");
}

#[test]
fn ranges_follow_a_whole_division() {
    // DIV0U; ROTCL R1; DIV1 R0,R2 for each bit; ROTCL R1
    let mut code = vec![0x0019];
    code.extend([0x4124, 0x3204].repeat(32));
    code.push(0x4124);
    let mut board = Board::default();
    let mut random = Random(5);
    let mut exact = 0;
    for _ in 0..3_000 {
        let mut ranges = [Range::one(0); PLACES];
        ranges[0] = Range::one(random.value());
        ranges[1] = random.range();
        let values: Vec<_> = (0..4)
            .map(|_| Values(ranges.map(|range| random.within(range))))
            .collect();
        let Some(end) = check(&mut board, &code, &ranges, &values) else {
            assert_eq!(ranges[0].low, 0);
            continue;
        };
        let by = ranges[0].low;
        let (low, high) = ranges[1].bounds();
        if let (Some(low), Some(high)) = (low.checked_div(by), high.checked_div(by)) {
            let quotient = end.at[1].map_or((0, 0), Range::bounds);
            // The last bit counts as if it did not depend on the others.
            let slack = quotient.1.saturating_sub(quotient.0) - (high - low);
            let too_wide = high - low >= u32::MAX / 2 && quotient == (0, u32::MAX);
            assert!(slack <= 2 || too_wide, "{slack}");
            exact += u32::from(low == high && ranges[1].varies());
        }
    }
    assert!(exact > 200, "{exact}");
}

#[test]
fn short_moves_need_only_the_registers_they_use() {
    // MOV.B and MOV.W: @Rm,Rn and @Rm+,Rn; @(R0,Rm),Rn; Rm,@Rn and Rm,@-Rn;
    // Rm,@(R0,Rn), with R2 for Rn and R1 for Rm; @(1,R1),R0; R0,@(1,R1).
    let cases: [(&[u16], &[usize]); 6] = [
        (&[0x6210, 0x6211, 0x6214, 0x6215], &[1]),
        (&[0x021c, 0x021d], &[0, 1]),
        (&[0x2210, 0x2211, 0x2214, 0x2215], &[1, 2]),
        (&[0x0214, 0x0215], &[0, 1, 2]),
        (&[0x8411, 0x8511], &[1]),
        (&[0x8011, 0x8111], &[0, 1]),
    ];
    for (ops, used) in cases {
        for (&op, varies) in ops.iter().flat_map(|op| (0..PLACES).map(move |i| (op, i))) {
            let mut varied = Varied {
                at: [None; PLACES],
                memory: Vec::new(),
            };
            varied.at[varies] = Some(Range::new(0, 1, false));
            let step = Step {
                code: &[op],
                loads: &[],
                stores: &[],
                before: Values([0; PLACES]),
            };
            let goes = varied.step(op, &step, Range::one(0)).is_some();
            assert_eq!(goes, !used.contains(&varies), "{op:04x} {varies}");
            // Only what it loads is replaced.
            let loaded = match op >> 12 {
                6 | 0 if op & 15 != 4 && op & 15 != 5 || op >> 12 == 6 => Some(2),
                8 if op & 0x400 != 0 => Some(0),
                _ => None,
            };
            if goes {
                assert_eq!(
                    varied.at[varies].is_none(),
                    loaded == Some(varies),
                    "{op:04x}"
                );
            }
        }
    }
}

#[test]
fn leftovers_only_matter_until_they_are_replaced() {
    let mut board = Board::default();
    let mut ranges = [Range::one(0); PLACES];
    ranges[1] = Range::any(true);
    let values = [Values([0; PLACES])];
    // ADD R1,R2, then MOV #5,R1
    let end = check(&mut board, &[0x321c, 0xe105], &ranges, &values).unwrap();
    assert!(end.at[1].is_none() && end.is_stale());
    // MOV #5,R1 first
    let end = check(&mut board, &[0xe105, 0x321c], &ranges, &values).unwrap();
    assert!(!end.is_stale());
    // CMP/EQ R1,R2; BT 4
    assert!(
        check(&mut board, &[0x3210], &ranges, &values)
            .unwrap()
            .is_stale()
    );
}
