use super::*;

#[derive(Default)]
struct Memory([u32; 8]);

impl Bus for Memory {
    fn read8(&mut self, _: u32) -> Result<u8, Fault> {
        unreachable!()
    }
    fn read16(&mut self, _: u32) -> Result<u16, Fault> {
        unreachable!()
    }
    fn write8(&mut self, _: u32, _: u8) -> Result<(), Fault> {
        unreachable!()
    }
    fn write16(&mut self, _: u32, _: u16) -> Result<(), Fault> {
        unreachable!()
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        if addr & 3 != 0 {
            return Err(Fault::Read);
        }
        Ok(self.0[(addr / 4 % 8) as usize])
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        if addr & 3 != 0 {
            return Err(Fault::Write);
        }
        self.0[(addr / 4 % 8) as usize] = value;
        Ok(())
    }
}

fn run(cpu: &mut Cpu, op: u16) {
    cpu.fpu(op, &mut Memory::default()).unwrap();
}

#[test]
fn encoding_holes_are_illegal() {
    for op in 0xf000..=0xffff {
        let reserved =
            matches!(op & 0xff, 0xcd | 0xdd) || op & 15 == 15 || matches!(op, 0xf7fd | 0xfffd);
        assert_eq!(Cpu::fpu_name(op).is_none(), reserved, "{op:04x}");
    }
    let mut cpu = Cpu::default();
    let mut bus = Memory::default();
    for op in [0xf0cd, 0xf0dd, 0xffff, 0xf7fd, 0xfffd] {
        assert!(matches!(cpu.fpu(op, &mut bus), Err(Fault::Illegal)));
    }
}

fn assert_precision_noops(mode: u32, ops: &[u16]) {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        fr: [4f32.to_bits(); 16],
        xf: [2f32.to_bits(); 16],
        fpul: 3f32.to_bits(),
        ..crate::sh4::Registers::default()
    });
    cpu.set_fpscr(mode);
    let before = cpu.clone();
    let mut bus = Memory::default();
    for &op in ops {
        assert!(cpu.execute(&mut bus, op).is_ok(), "{op:04x}");
        assert_eq!(cpu, before, "{op:04x}");
    }
    cpu.sr |= 0x8000;
    for &op in ops {
        assert!(
            matches!(cpu.execute(&mut bus, op), Err(Fault::Disabled)),
            "{op:04x}"
        );
    }
}

#[test]
fn single_precision_ignores_double_conversions() {
    assert_precision_noops(0, &[0xf2ad, 0xf2bd]);
}

#[test]
fn double_precision_ignores_constant_loads() {
    assert_precision_noops(PR, &[0xf28d, 0xf29d]);
}

#[test]
fn double_precision_ignores_single_only_arithmetic() {
    // FMAC, FSRRA, FIPR, FTRV, FSCA.
    assert_precision_noops(PR, &[0xf21e, 0xf27d, 0xf9ed, 0xf5fd, 0xf2fd]);
}

#[test]
fn double_precision_still_switches_width_and_register_bank() {
    let mut cpu = Cpu::default();
    cpu.set_fpscr(PR);
    cpu.fr[2] = 1;
    cpu.xf[2] = 2;
    run(&mut cpu, 0xf3fd);
    assert_eq!(cpu.fpscr, PR | SZ);
    run(&mut cpu, 0xfbfd);
    assert_eq!(cpu.fpscr, PR | SZ | FR);
    assert_eq!((cpu.fr[2], cpu.xf[2]), (2, 1));
}

#[test]
fn single_math_comparisons_and_fused_mac() {
    let mut cpu = Cpu::default();
    cpu.set_fpscr(0);
    cpu.fr[1] = 2f32.to_bits();
    cpu.fr[2] = 6f32.to_bits();
    for (op, expected) in [(0xf210, 8f32), (0xf211, 6.), (0xf212, 12.), (0xf213, 6.)] {
        run(&mut cpu, op);
        assert_eq!(cpu.fr[2], expected.to_bits());
    }
    cpu.sr = 0x7000_0000;
    run(&mut cpu, 0xf215);
    assert_eq!(cpu.sr, 0x7000_0001);
    run(&mut cpu, 0xf214);
    assert_eq!(cpu.sr, 0x7000_0000);
    cpu.fr[0] = (1. + f32::EPSILON).to_bits();
    cpu.fr[1] = (1. - f32::EPSILON).to_bits();
    cpu.fr[2] = (-1f32).to_bits();
    run(&mut cpu, 0xf21e);
    assert_eq!(cpu.fr[2], (-f32::EPSILON * f32::EPSILON).to_bits());
    cpu.fr[1] = 16f32.to_bits();
    run(&mut cpu, 0xf17d);
    assert_eq!(cpu.fr[1], 0.25f32.to_bits());
}

#[test]
fn flycast_fneg_toggles_the_encoded_word_even_in_double_mode() {
    let mut cpu = Cpu::default();
    cpu.set_fpscr(1 << 19);
    cpu.fr[2..4].copy_from_slice(&[0x3ff0_0000, 1]);
    run(&mut cpu, 0xf34d);
    assert_eq!(cpu.fr[2..4], [0x3ff0_0000, 0x8000_0001]);
}

#[test]
fn double_arithmetic_uses_even_high_word_and_preserves_precision() {
    let mut cpu = Cpu::default();
    cpu.set_fpscr(1 << 19);
    cpu.fr[2..6].copy_from_slice(&[0x3ff0_0000, 1, 0x3ff0_0000, 0]);
    run(&mut cpu, 0xf245);
    assert_eq!(cpu.sr & 1, 1);
    run(&mut cpu, 0xf241);
    assert_eq!(cpu.fr[2..4], [0x3cb0_0000, 0]);
    run(&mut cpu, 0xf24d);
    assert_eq!(cpu.fr[2], 0xbcb0_0000);
    run(&mut cpu, 0xf25d);
    run(&mut cpu, 0xf26d);
    assert_eq!(cpu.fr[2..4], [0x3e50_0000, 0]);
    cpu.fpul = (-9.5f32).to_bits();
    run(&mut cpu, 0xf2ad);
    assert_eq!(cpu.fr[2..4], [0xc023_0000, 0]);
    run(&mut cpu, 0xf23d);
    assert_eq!(cpu.fpul as i32, -9);
    run(&mut cpu, 0xf2bd);
    assert_eq!(cpu.fpul, (-9.5f32).to_bits());
}

#[test]
fn truncate_saturates_and_raw_transfers_keep_nan_payload() {
    let mut cpu = Cpu::default();
    for (value, expected) in [
        (f32::NAN, i32::MIN),
        (f32::INFINITY, i32::MAX),
        (f32::NEG_INFINITY, i32::MIN),
        (-3.99, -3),
        (2147483520., 2147483520),
    ] {
        cpu.fr[7] = value.to_bits();
        run(&mut cpu, 0xf73d);
        assert_eq!(cpu.fpul as i32, expected);
    }
    cpu.fpul = 0xffc1_2345;
    run(&mut cpu, 0xf70d);
    run(&mut cpu, 0xf27c);
    run(&mut cpu, 0xf75d);
    assert_eq!(cpu.fr[7], 0x7fc1_2345);
    cpu.fpul = 0;
    run(&mut cpu, 0xf21d);
    assert_eq!(cpu.fpul, 0xffc1_2345);
}

#[test]
fn round_toward_zero_and_flush_signed_denormals() {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        fpul: 16_777_219,
        ..crate::sh4::Registers::default()
    });
    cpu.set_fpscr(0);
    run(&mut cpu, 0xf12d);
    assert_eq!(cpu.fr[1], 16_777_220f32.to_bits());
    cpu.set_fpscr(1 | (1 << 18));
    run(&mut cpu, 0xf12d);
    assert_eq!(cpu.fr[1], 16_777_218f32.to_bits());
    cpu.fr[1] = (-f32::MIN_POSITIVE).to_bits();
    cpu.fr[2] = 2f32.to_bits();
    run(&mut cpu, 0xf123);
    assert_eq!(cpu.fr[1], (-0f32).to_bits());
    cpu.set_fpscr(1 | (1 << 19));
    cpu.fr[2..6].copy_from_slice(&[0x3ff0_0000, 0, 0x4024_0000, 0]);
    run(&mut cpu, 0xf243);
    assert_eq!(cpu.fr[2..4], [0x3fb9_9999, 0x9999_9999]);
}

#[test]
fn dot_and_column_major_transform_read_original_vector() {
    let mut cpu = Cpu::default();
    cpu.fr[4..8].copy_from_slice(&[1f32, 2., 3., 4.].map(f32::to_bits));
    cpu.fr[8..12].copy_from_slice(&[2f32, 3., 4., 5.].map(f32::to_bits));
    run(&mut cpu, 0xf9ed);
    assert_eq!(cpu.fr[11], 40f32.to_bits());
    cpu.xf = std::array::from_fn(|i| (i as f32).to_bits());
    run(&mut cpu, 0xf5fd);
    assert_eq!(cpu.fr[4..8], [80f32, 90., 100., 110.].map(f32::to_bits));
}

#[test]
fn fsca_wraps_phase_and_uses_rom_quantization() {
    let mut cpu = Cpu::default();
    for (angle, sine, cosine) in [
        (0xabcd_0001, 0x38c9_1000, 0x3f80_0000),
        (0x4000, 0x3f80_0000, 0x8000_0000),
        (0x8000, 0x8000_0000, 0xbf80_0000),
        (0xc000, 0xbf80_0000, 0),
    ] {
        cpu.fpul = angle;
        run(&mut cpu, 0xfefd);
        assert_eq!(cpu.fr[14..], [sine, cosine]);
    }
}

#[test]
fn fmov_switches_transfer_width_not_precision_and_commits_after_access() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::default();
    let addr = 0x8c00_0010;
    cpu.r[0] = 16;
    cpu.r[2] = addr - 16;
    cpu.fr[1] = 0xdead_beef;
    cpu.fpu(0xf217, &mut bus).unwrap();
    cpu.fpu(0xf326, &mut bus).unwrap();
    assert_eq!(cpu.fr[3], 0xdead_beef);
    cpu.fpu(0xf3fd, &mut bus).unwrap();
    bus.write64(addr, 0x1122_3344_aabb_ccdd).unwrap();
    cpu.r[2] = addr;
    cpu.fpu(0xf529, &mut bus).unwrap();
    assert_eq!(cpu.r[2], addr + 8);
    assert_eq!(cpu.xf[4..6], [0xaabb_ccdd, 0x1122_3344]);
    cpu.fpu(0xf85c, &mut bus).unwrap();
    cpu.r[6] = addr + 16;
    cpu.fpu(0xf68b, &mut bus).unwrap();
    assert_eq!(cpu.r[6], addr + 8);
    assert_eq!(bus.read64(addr + 8).unwrap(), 0x1122_3344_aabb_ccdd);
    cpu.fpu(0xfbfd, &mut bus).unwrap();
    assert_eq!(cpu.fr[4..6], cpu.xf[8..10]);
    cpu.r[2] = addr + 1;
    assert!(cpu.fpu(0xf529, &mut bus).is_err());
    assert!(cpu.fpu(0xf28b, &mut bus).is_err());
    assert_eq!(cpu.r[2], addr + 1);
}

#[test]
fn fsca_half_wave_matches_pinned_rom() {
    // FNV-1a over the little-endian coefficients, not the residual encoding.
    let mut cpu = Cpu::default();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for phase in 0..0x8000 {
        cpu.fpul = phase;
        run(&mut cpu, 0xf0fd);
        for byte in cpu.fr[0].to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    assert_eq!(hash, 0x46d4_67d5_27a9_6e78);
}

#[test]
fn directed_rounding_preserves_small_residuals_and_saturates_finite_overflow() {
    let mut cpu = Cpu::default();
    cpu.set_fpscr(1);
    cpu.fr[1] = 1f32.to_bits();
    cpu.fr[2] = f32::MIN_POSITIVE.to_bits();
    run(&mut cpu, 0xf121);
    assert_eq!(cpu.fr[1], 1f32.next_down().to_bits());
    cpu.set_fpscr(1 | (1 << 19));
    cpu.fr[2..6].copy_from_slice(&[0x7fef_ffff, u32::MAX, 0x4000_0000, 0]);
    run(&mut cpu, 0xf242);
    assert_eq!(cpu.fr[2..4], [0x7fef_ffff, u32::MAX]);
    cpu.fr[2..4].copy_from_slice(&[0, 3]);
    run(&mut cpu, 0xf243);
    assert_eq!(cpu.fr[2..4], [0, 1]);
    cpu.fr[2..4].copy_from_slice(&[0x4000_0000, 0]);
    run(&mut cpu, 0xf26d);
    assert_eq!(cpu.fr[2..4], [0x3ff6_a09e, 0x667f_3bcc]);
}

#[test]
fn denormal_inputs_and_unordered_comparisons_respect_mode() {
    let mut cpu = Cpu::default();
    cpu.fr[2] = 1;
    run(&mut cpu, 0xf204);
    assert_eq!(cpu.sr & 1, 1);
    cpu.set_fpscr(0);
    run(&mut cpu, 0xf204);
    assert_eq!(cpu.sr & 1, 0);
    run(&mut cpu, 0xf205);
    assert_eq!(cpu.sr & 1, 1);
    cpu.fr[2] = 0x7fc0_1001;
    run(&mut cpu, 0xf224);
    assert_eq!(cpu.sr & 1, 0);
    run(&mut cpu, 0xf220);
    assert_eq!(cpu.fr[2], 0x7fc0_0000);
}
