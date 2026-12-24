use super::*;
use crate::snapshot::Field;

#[derive(Clone)]
struct Ram([u8; 512]);

impl Bus for Ram {
    fn read8(&mut self, addr: u32) -> u8 {
        self.0[addr as usize]
    }
    fn read32(&mut self, addr: u32) -> u32 {
        assert_eq!(addr & 3, 0);
        u32::from_le_bytes(self.0[addr as usize..][..4].try_into().unwrap())
    }
    fn write8(&mut self, addr: u32, value: u8) {
        self.0[addr as usize] = value;
    }
    fn write32(&mut self, addr: u32, value: u32) {
        assert_eq!(addr & 3, 0);
        self.0[addr as usize..][..4].copy_from_slice(&value.to_le_bytes());
    }
}

fn program(words: &[u32]) -> (Arm7, Ram) {
    let mut ram = Ram([0; 512]);
    for (i, &word) in words.iter().enumerate() {
        ram.write32(i as u32 * 4, word);
    }
    (Arm7::default(), ram)
}

#[test]
fn carry_overflow_and_conditional_link() {
    let (mut cpu, mut ram) = program(&[
        0xe3e0_0000, // mvn r0,#0
        0xe290_1001, // adds r1,r0,#1
        0x1281_1001, // addne (skipped)
        0xe2b0_2102, // adcs r2,r0,#0x80000000
        0x4bff_fffa, // blmi 0
    ]);
    for _ in 0..3 {
        assert_eq!(cpu.step(&mut ram, false), 6);
    }
    assert_eq!((cpu.r[1], cpu.cpsr), (0, 0x6000_0053));
    cpu.step(&mut ram, false);
    assert_eq!((cpu.r[2], cpu.cpsr), (0x8000_0000, 0xa000_0053));
    assert_eq!(cpu.step(&mut ram, false), 9);
    assert_eq!((cpu.pc, cpu.r[14]), (0, 20));
}

#[test]
fn fiq_masks_banks_and_returns_to_interrupted_instruction() {
    let (mut cpu, mut ram) = program(&[0xe321_f013, 0xe3a0_0007]); // msr cpsr_c,#svc; mov r0,#7
    ram.write32(28, 0xe3a0_8001); // mov r8,#1
    ram.write32(32, 0xe25e_f004); // subs pc,lr,#4
    cpu.r[8] = 5;
    cpu.step(&mut ram, true);
    assert_eq!((cpu.pc, cpu.cpsr), (4, 0x13));
    assert_eq!(cpu.step(&mut ram, true), 6);
    assert_eq!((cpu.pc, cpu.cpsr, cpu.r[8], cpu.r[14]), (32, 0xd1, 1, 8));
    let mut restored = cpu.clone();
    assert_eq!(restored.step(&mut ram, true), 7);
    assert_eq!(
        (restored.pc, restored.cpsr, restored.r[8], restored.r[13]),
        (4, 0x13, 5, 0x0300_7f00)
    );
    restored.step(&mut ram, false);
    assert_eq!(restored.r[0], 7);
}

#[test]
fn memory_alignment_indexing_and_swap() {
    let (mut cpu, mut ram) = program(&[0xe480_1001, 0xe590_2000, 0xe140_3092, 0xe570_4001]);
    cpu.r[0] = 128;
    cpu.r[1] = 0x1122_3344;
    for cycles in [9, 10, 6, 10] {
        assert_eq!(cpu.step(&mut ram, false), cycles);
    }
    assert_eq!(&cpu.r[..5], &[128, 0x1122_3344, 0x4411_2233, 0x33, 0x44]);
}

#[test]
fn multiple_transfer_writes_back_after_first_store_and_loads_pc() {
    let (mut cpu, mut ram) = program(&[0xe922_8005, 0xe8b2_8005]); // stmdb r2!,{r0,r2,pc}; ldmia r2!,{r0,r2,pc}
    cpu.r[2] = 256;
    assert_eq!(cpu.step(&mut ram, false), 14);
    assert_eq!(ram.read32(248), 244);
    assert_eq!(cpu.step(&mut ram, false), 15);
    assert_eq!((cpu.pc, cpu.r[2]), (12, 244));
}

#[test]
fn multiply_sign_extension_and_early_out() {
    let (mut cpu, mut ram) = program(&[0xe0d3_2190, 0xe0a3_2190, 0xe024_2190]);
    cpu.r[0] = 3;
    cpu.r[1] = u32::MAX;
    assert_eq!(cpu.step(&mut ram, false), 8);
    assert_eq!(
        (cpu.r[3], cpu.r[2], cpu.cpsr),
        (u32::MAX, u32::MAX - 2, 0x8000_0053)
    );
    assert_eq!(cpu.step(&mut ram, false), 12);
    assert_eq!((cpu.r[3], cpu.r[2]), (2, u32::MAX - 5));
    assert_eq!(cpu.step(&mut ram, false), 9);
    assert_eq!(cpu.r[4], u32::MAX - 8);
}

#[test]
fn register_rotate_zero_takes_carry_from_sign_in_flycast() {
    let (mut cpu, mut ram) = program(&[0xe3a0_0102, 0xe1b0_2170]); // mov r0,#1<<31; movs r2,r0,ror r1
    cpu.step(&mut ram, false);
    assert_eq!(cpu.step(&mut ram, false), 7);
    assert_eq!((cpu.r[2], cpu.cpsr), (0x8000_0000, 0xa000_0053));
}

#[test]
fn conditions_cover_all_flag_combinations() {
    let masks = [
        0x56aa, 0x6a6a, 0x55a6, 0x6966, 0x66a9, 0x6a69, 0x66a5, 0x6a65, 0x6a9a, 0x565a, 0x6996,
        0x5556, 0x6a99, 0x6659, 0x6a95, 0x6655,
    ];
    for (flags, mask) in masks.into_iter().enumerate() {
        let (mut cpu, mut ram) = program(&[]);
        cpu.cpsr |= (flags as u32) << 28;
        for condition in 0..16 {
            ram.write32(cpu.pc, condition << 28 | 0x03a0_0001); // mov r0,#1
            cpu.r[0] = 0;
            assert_eq!(cpu.step(&mut ram, false), 6);
            assert_eq!(cpu.r[0], mask >> condition & 1);
        }
    }
}

#[test]
fn shifts_at_word_boundary_and_pc_pipeline() {
    for (shift, count, result, carry) in [
        (0, 0, 0x8000_0001, false),
        (0, 32, 0, true),
        (0, 33, 0, false),
        (1, 32, 0, true),
        (1, 255, 0, false),
        (2, 32, u32::MAX, true),
        (3, 32, 0x8000_0001, true),
        (3, 257, 0xc000_0000, true),
    ] {
        let (mut cpu, mut ram) = program(&[0xe1b0_2110 | shift << 5, 0xe1a0_331f, 0xe1a0_406f]);
        cpu.r[0] = 0x8000_0001;
        cpu.r[1] = count;
        assert_eq!(cpu.step(&mut ram, false), 7);
        assert_eq!((cpu.r[2], cpu.cpsr & C != 0), (result, carry));
        cpu.step(&mut ram, false);
        assert_eq!(cpu.r[3], 16);
        cpu.step(&mut ram, false);
        assert_eq!(cpu.r[4], 8 | if carry { N } else { 0 }); // RRX PC
    }
}

#[test]
fn status_masks_and_user_restrictions() {
    let (mut cpu, mut ram) = program(&[
        0xe16f_f000, // msr spsr_fsxc,r0
        0xe362_f0a5, // msr spsr_x,#0xa5 (clears extension byte)
        0xe14f_1000, // mrs r1,spsr
        0xe321_f010, // msr cpsr_c,#user
        0xe129_f000, // msr cpsr_fc,r0
        0xe10f_2000, // mrs r2,cpsr
    ]);
    cpu.r[0] = 0xb123_4512;
    for _ in 0..6 {
        assert_eq!(cpu.step(&mut ram, false), 6);
    }
    assert_eq!((cpu.r[1], cpu.r[2]), (0xb123_0012, 0xb000_0010));
}

#[test]
fn traps_use_advanced_next_pc_and_save_status() {
    for (word, vector, mode, cycles) in [
        (0xef00_0000, 8, SVC, 9),
        (0xee00_0000, 4, UNDEFINED, 6),
        (0xe12f_ff10, 4, UNDEFINED, 6),
        (0xe1d0_10b0, 4, UNDEFINED, 6),
        (0xe790_1012, 4, UNDEFINED, 6),
    ] {
        let (mut cpu, mut ram) = program(&[word]);
        cpu.set_status(USER | C);
        assert_eq!(cpu.step(&mut ram, false), cycles);
        assert_eq!((cpu.pc, cpu.r[14], cpu.cpsr), (vector, 8, mode | I | C));
        ram.write32(vector, 0xe1b0_f00e); // movs pc,lr
        assert_eq!(cpu.step(&mut ram, false), 7);
        assert_eq!((cpu.pc, cpu.cpsr), (8, USER | C));
    }
}

#[test]
fn privileged_block_transfer_selects_user_registers_and_ldm_returns() {
    let (mut cpu, mut ram) = program(&[
        0xe321_f01f,
        0xe321_f011,
        0xe8e0_2100,
        0xe8f0_2100,
        0xe8f0_8000,
    ]);
    cpu.r[0] = 128;
    cpu.step(&mut ram, false);
    cpu.r[8] = 0x88;
    cpu.r[13] = 0xdd;
    cpu.step(&mut ram, false);
    cpu.saved[cpu.bank] = SYSTEM | V;
    assert_eq!((cpu.r[8], cpu.r[13]), (0, 0));
    cpu.step(&mut ram, false);
    assert_eq!((ram.read32(128), ram.read32(132)), (0x88, 0xdd));
    ram.write32(136, 8);
    ram.write32(140, 13);
    ram.write32(144, 0x43);
    cpu.step(&mut ram, false);
    assert_eq!((cpu.r[8], cpu.r[13]), (0, 0));
    assert_eq!(cpu.step(&mut ram, false), 11);
    assert_eq!(
        (cpu.r[0], cpu.r[8], cpu.r[13], cpu.pc, cpu.cpsr),
        (148, 8, 13, 64, SYSTEM | V)
    );
}

#[test]
fn signed_loads_and_scaled_offset_store() {
    let (mut cpu, mut ram) = program(&[0xe780_1102, 0xe1f0_30d9, 0xe050_40f2, 0xe590_f001]);
    cpu.r[0] = 128;
    cpu.r[1] = 0x77ff_80fe;
    cpu.r[2] = 2;
    assert_eq!(cpu.step(&mut ram, false), 9);
    assert_eq!(ram.read32(136), 0x77ff_80fe);
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[3], 0xffff_ff80);
    cpu.step(&mut ram, false);
    assert_eq!((cpu.r[0], cpu.r[4]), (135, 0xffff_80fe));
    assert_eq!(cpu.step(&mut ram, false), 12);
    assert_eq!(cpu.pc, 0x77ff_80fc);
}

#[test]
fn plain_ldm_preserves_unaligned_pc_and_fetches_contiguous_bytes() {
    let (mut cpu, mut ram) = program(&[0xe892_8001]);
    cpu.r[2] = 256;
    ram.write32(260, 65);
    ram.0[65..69].copy_from_slice(&0xe3a0_0007u32.to_le_bytes());
    assert_eq!(cpu.step(&mut ram, false), 13);
    assert_eq!(cpu.pc, 65);
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[0], 7);
}

#[test]
fn privileged_swi_saves_old_cpsr_but_enters_with_previous_spsr_flags() {
    let (mut cpu, mut ram) = program(&[0xe350_0000, 0xef00_0000, 0xe14f_1000]);
    for _ in 0..3 {
        cpu.step(&mut ram, false);
    }
    assert_eq!((cpu.cpsr, cpu.r[1]), (0x93, 0x6000_0053));
}

#[test]
fn irq_abort_and_supervisor_stacks_survive_mode_changes_until_reset() {
    let (mut cpu, mut ram) = program(&[
        0xe321_f012,
        0xe321_f017,
        0xe321_f012,
        0xe321_f013,
        0xe321_f014,
        0xe3a0_0001,
    ]);
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[13], 0x0300_7fa0);
    cpu.r[13] = 128;
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[13], 0);
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[13], 128);
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[13], 0x0300_7f00);
    cpu.step(&mut ram, false);
    cpu.step(&mut ram, true);
    assert_eq!((cpu.pc, cpu.r[0]), (20, 0)); // invalid mode halted before MOV
    cpu = Arm7::default();
    cpu.step(&mut ram, false);
    assert_eq!(cpu.r[13], 0x0300_7fa0);
}

#[test]
fn word_and_byte_swaps_read_before_overwriting_the_source() {
    let (mut cpu, mut ram) = program(&[0xe100_1091, 0xe140_2092]);
    cpu.r[0] = 129;
    cpu.r[1] = 0xaabb_ccdd;
    cpu.r[2] = 0x5566;
    ram.write32(128, 0x1122_3344);
    cpu.step(&mut ram, false);
    assert_eq!((cpu.r[1], ram.read32(128)), (0x4411_2233, 0xaabb_ccdd));
    cpu.step(&mut ram, false);
    assert_eq!((cpu.r[2], ram.read32(128)), (0xcc, 0xaabb_66dd));
}

#[test]
fn arithmetic_overflow_borrow_and_non_writing_tests() {
    let (mut cpu, mut ram) = program(&[
        0xe290_1001, // adds r1,r0,#1
        0xe2d1_2000, // sbcs r2,r1,#0
        0xe2f2_3000, // rscs r3,r2,#0
        0xe352_0000, // cmp r2,#0
        0xe332_0001, // teq r2,#1
        0xe312_0000, // tst r2,#0
        0xe372_0001, // cmn r2,#1
    ]);
    cpu.r[0] = 0x7fff_ffff;
    for flags in [N | V, C | V, N, C, C, Z | C, N | V] {
        cpu.step(&mut ram, false);
        assert_eq!(cpu.cpsr, flags | 0x53);
    }
    assert_eq!(
        &cpu.r[..4],
        &[0x7fff_ffff, 0x8000_0000, 0x7fff_ffff, 0x8000_0001]
    );
}

#[test]
fn snapshot_preserves_banked_registers_and_checks_mode() {
    let (mut cpu, mut ram) = program(&[0xe321_f013]);
    ram.write32(28, 0xe3a0_8001);
    ram.write32(32, 0xe25e_f004);
    cpu.r[8] = 5;
    cpu.step(&mut ram, false);
    cpu.step(&mut ram, true);
    let mut bytes = vec![0; cpu.size()];
    let mut writer = retroflux_state::Writer::new(&mut bytes);
    cpu.save(&mut writer).unwrap();
    writer.finish().unwrap();
    let mut restored = Arm7::default();
    let mut reader = retroflux_state::Reader::new(&bytes);
    restored.load(&mut reader).unwrap();
    reader.finish().unwrap();
    assert_eq!(restored.step(&mut ram, false), 7);
    assert_eq!((restored.pc, restored.r[8], restored.bank), (4, 5, 3));
    cpu.bank = 3;
    cpu.save(&mut retroflux_state::Writer::new(&mut bytes))
        .unwrap();
    assert!(
        restored
            .load(&mut retroflux_state::Reader::new(&bytes))
            .is_err()
    );
}

#[test]
fn a_decoded_instruction_does_what_decoding_it_again_does() {
    let mut seed = 7_u32;
    let mut random = move || {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        seed.rotate_left(16)
    };
    let mut kept = Arm7::default();
    let mut completed = 0;
    for _ in 0..400_000 {
        let mut ram = Ram([0; 512]);
        ram.0[256..].fill_with(|| random() as u8);
        let mut cpu = Arm7::default();
        cpu.set_status(random() & 0xf000_00c0 | [USER, FIQ, IRQ, SVC][random() as usize % 4]);
        // Close enough together that offsets often stay in memory.
        cpu.r = std::array::from_fn(|_| 320 + random() % 64);
        cpu.pc = 4 * (random() % 32);
        let op = random() & 0x0fff_ffff
            | if random() & 3 == 0 {
                random()
            } else {
                14 << 28
            };
        ram.write32(cpu.pc, op);
        let mut other = (cpu.clone(), ram.clone());
        // Accesses outside this memory panic. Both must agree on that too.
        cpu.decoded = std::mem::take(&mut kept.decoded);
        let run = |f: &mut dyn FnMut() -> (u32, bool)| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
        };
        let fast = run(&mut || cpu.issue(&mut ram, false));
        let slow = run(&mut || {
            let cost = other.0.step(&mut other.1, false);
            timing::issue(op, cost)
        });
        assert_eq!(fast, slow, "{op:08x}");
        std::mem::swap(&mut cpu.decoded, &mut kept.decoded);
        if fast.is_some() {
            completed += 1;
            let state = |cpu: &Arm7| {
                let mut bytes = vec![0; cpu.size()];
                let mut writer = retroflux_state::Writer::new(&mut bytes[..]);
                cpu.save(&mut writer).unwrap();
                writer.finish().unwrap();
                bytes
            };
            assert!(state(&cpu) == state(&other.0), "{op:08x}");
            assert!(ram.0 == other.1.0, "{op:08x}");
        }
    }
    assert!(completed > 300_000, "{completed}");
}
