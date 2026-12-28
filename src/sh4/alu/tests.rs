use super::Cpu;

const BASE: u32 = 0x7000_03f2;
const MAX: u32 = u32::MAX;
const SIGN: u32 = 1 << 31;

#[test]
fn only_register_alu_encodings_are_claimed() {
    let mut cpu = Cpu::default();
    for op in 0..=u16::MAX {
        let expected = matches!(op, 0x0008 | 0x0018 | 0x0019 | 0x0028 | 0x0048 | 0x0058
            | 0x7000..=0x7fff | 0x8800..=0x88ff | 0xc800..=0xcbff | 0xe000..=0xefff)
            || matches!(op & 0xf0ff, 0x0029 | 0x4000..=0x4001 | 0x4004..=0x4005
                | 0x4008..=0x4009 | 0x4010..=0x4011 | 0x4015 | 0x4018..=0x4019
                | 0x4020..=0x4021 | 0x4024..=0x4025 | 0x4028..=0x4029)
            || matches!(op & 0xf00f, 0x0007 | 0x2007..=0x200f | 0x3000 | 0x3002..=0x3008
                | 0x300a..=0x300f | 0x400c..=0x400d | 0x6003 | 0x6007..=0x600f);
        let before = (cpu.r, cpu.sr, cpu.mach, cpu.macl);
        assert_eq!(Cpu::alu_name(op).is_some(), expected, "{op:04x}");
        assert_eq!(cpu.alu(op), expected, "{op:04x}");
        if !expected {
            assert_eq!((cpu.r, cpu.sr, cpu.mach, cpu.macl), before, "{op:04x}");
        }
    }
}

fn check(op: u16, n: u32, m: u32, t: u32, result: u32, out: u32) {
    let mut cpu = Cpu::default();
    cpu.r[0] = n;
    cpu.r[1] = m;
    cpu.sr = BASE | t;
    assert!(cpu.alu(op));
    assert_eq!(
        (cpu.r[0], cpu.r[1], cpu.sr),
        (result, m, BASE | out),
        "{op:04x}"
    );
}

#[test]
fn arithmetic_distinguishes_carry_borrow_and_signed_overflow() {
    for a in [0, 1, SIGN - 1, SIGN, MAX] {
        for b in [0, 1, SIGN - 1, SIGN, MAX] {
            for t in [0, 1] {
                let sum = a as i64 + b as i64 + t as i64;
                let diff = a as i64 - b as i64 - t as i64;
                check(0x301e, a, b, t, sum as u32, (sum > MAX as i64) as u32);
                check(0x301a, a, b, t, diff as u32, (diff < 0) as u32);
                check(
                    0x601a,
                    a,
                    b,
                    t,
                    0u32.wrapping_sub(b).wrapping_sub(t),
                    (b | t != 0) as u32,
                );
                let (add, v) = (a as i32).overflowing_add(b as i32);
                check(0x301f, a, b, t, add as u32, v as u32);
                check(0x301c, a, b, t, add as u32, t);
                let (sub, v) = (a as i32).overflowing_sub(b as i32);
                check(0x301b, a, b, t, sub as u32, v as u32);
                check(0x3018, a, b, t, sub as u32, t);
            }
        }
    }
    check(0x601b, 0, SIGN, 1, SIGN, 1);
    check(0x4010, 0, 0, 1, MAX, 0);
    check(0x4010, 1, 0, 0, 0, 1);
}

#[test]
fn immediates_logic_and_rearrangement() {
    check(0xe080, 0, 0, 1, 0xffff_ff80, 1);
    check(0x70ff, 0, 0, 0, MAX, 0);
    check(0x88ff, MAX, 0, 0, MAX, 1);
    check(0xc880, SIGN, 0, 0, SIGN, 1);
    check(0xc9fe, MAX, 0, 1, 254, 1);
    check(0xca80, MAX, 0, 1, 0xffff_ff7f, 1);
    check(0xcbff, SIGN, 0, 1, SIGN | 255, 1);
    let m = 0x1234_80fe;
    for (op, result) in [
        (0x6013, m),
        (0x6017, !m),
        (0x6018, 0x1234_fe80),
        (0x6019, 0x80fe_1234),
        (0x601c, 254),
        (0x601d, 0x80fe),
        (0x601e, MAX - 1),
        (0x601f, 0xffff_80fe),
        (0x201d, 0x80fe_ffff),
        (0x2019, 0x1234_0000),
        (0x201a, 0xedcb_80fe),
        (0x201b, 0xffff_80fe),
    ] {
        check(op, 0xffff_0000, m, 1, result, 1);
    }
}

#[test]
fn predicates_preserve_operands() {
    for (op, a, b, t) in [
        (0x3010, 1, 1, 1),
        (0x3012, SIGN, 1, 1),
        (0x3013, SIGN, 1, 0),
        (0x3016, SIGN, 1, 1),
        (0x3017, SIGN, 1, 0),
        (0x4011, 0, 0, 1),
        (0x4015, 0, 0, 0),
        (0x2018, 4, 5, 0),
        (0x201c, 0x1234_5678, 0xaa34_bbcc, 1),
        (0x201c, 0x1234_5678, 0x3456_7812, 0),
    ] {
        check(op, a, b, 1 - t, a, t);
    }
}

#[test]
fn shifts_and_rotates() {
    for (op, result) in [
        (0x4000, 2),
        (0x4020, 2),
        (0x4001, SIGN / 2),
        (0x4021, 0xc000_0000),
        (0x4004, 3),
        (0x4005, 0xc000_0000),
        (0x4024, 2),
        (0x4025, SIGN / 2),
    ] {
        check(op, SIGN + 1, 0, 0, result, 1);
    }
    check(0x4024, 0, 0, 1, 1, 0);
    check(0x4025, 0, 0, 1, SIGN, 0);
    for (op, count) in [(0x4008, 2), (0x4018, 8), (0x4028, 16)] {
        check(op, MAX, 0, 1, MAX << count, 1);
        check(op + 1, MAX, 0, 1, MAX >> count, 1);
    }
    for (count, arith, logical) in [
        (32, MAX, MAX),
        (33, MAX - 1, MAX - 1),
        (MAX, MAX, MAX >> 1),
        (SIGN, MAX, 0),
        ((-32i32) as u32, MAX, 0),
    ] {
        check(0x401c, MAX, count, 1, arith, 1);
        check(0x401d, MAX, count, 1, logical, 1);
    }
}

#[test]
fn multiply_width_and_mac_writeback() {
    for (op, input, hi, lo) in [
        (0x201e, 0x1234_ffff, 42, 131070),
        (0x201f, 0x1234_ffff, 42, MAX - 1),
        (0x0017, 0x1234_ffff, 42, 0x2469_fffe),
        (0x3015, MAX, 1, MAX - 1),
        (0x301d, MAX, MAX, MAX - 1),
        (0x0028, MAX, 0, 0),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            mach: 42,
            macl: 1,
            sr: BASE,
            ..crate::sh4::Registers::default()
        });
        cpu.r[0] = input;
        cpu.r[1] = 2;
        assert!(cpu.alu(op));
        assert_eq!((cpu.mach, cpu.macl, cpu.sr), (hi, lo, BASE), "{op:04x}");
    }
}

#[test]
fn status_bits_and_division_setup() {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        sr: BASE,
        ..crate::sh4::Registers::default()
    });
    cpu.r[1] = SIGN;
    for (op, flags) in [
        (0x0048, 0x300),
        (0x0018, 0x301),
        (0x0f29, 0x301),
        (0x0008, 0x300),
        (0x0058, 0x302),
        (0x0019, 2),
        (0x2017, 0x203),
        (0x2107, 0x103),
        (0x2117, 0x302),
    ] {
        assert!(cpu.alu(op));
        assert_eq!(cpu.sr, 0x7000_00f0 | flags);
    }
    assert_eq!(cpu.r[15], 1);
}

#[test]
fn div1_uses_original_divisor_and_updates_q_and_t() {
    let mut cpu = Cpu::default();
    for (flags, n, m, result, out) in [
        (0, 1, 3, MAX, 0x100),
        (1, 1, 3, 0, 1),
        (0x200, MAX, 2, 0, 0x301),
        (0x100, MAX, 1, MAX, 0x100),
        (0x300, 0, 1, MAX, 0x200),
    ] {
        cpu.sr = flags | 2;
        cpu.r[0] = n;
        cpu.r[1] = m;
        assert!(cpu.alu(0x3014));
        assert_eq!((cpu.r[0], cpu.sr), (result, out | 2));
    }
    cpu.r[0] = 5;
    cpu.sr = 1;
    assert!(cpu.alu(0x3004));
    assert_eq!((cpu.r[0], cpu.sr), (6, 1));
}
