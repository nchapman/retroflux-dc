use super::*;
use crate::board::Board;

const START: u32 = 0x8c00_0000;

#[test]
fn every_word_has_exactly_the_expected_dispatch() {
    let mut bus = Board::default();
    for op in 0..=u16::MAX {
        let mut cpu = Cpu::default();
        let control =
            Cpu::control_name(op).is_some() && cpu.control(op, &mut bus) != Err(Fault::Illegal);
        let claims = [
            Cpu::alu_name(op).is_some(),
            Cpu::transfer_name(op).is_some(),
            Cpu::fpu_name(op).is_some(),
            control,
        ];
        let selected = match timing::handler(op) {
            Handler::Alu => 0,
            Handler::Transfer => 1,
            Handler::Fpu => 2,
            Handler::Control => 3,
        };
        assert_eq!(claims[selected], timing::defined(op), "{op:04x}");
        if !timing::defined(op) {
            assert_eq!(cpu.execute(&mut bus, op), Err(Fault::Illegal), "{op:04x}");
        }
        assert_eq!(
            claims.into_iter().filter(|v| *v).count(),
            usize::from(super::timing::defined(op)),
            "{op:04x}: alu/transfer/fpu/control {claims:?}"
        );
    }
}

fn program(words: &[u16]) -> (Cpu, Board) {
    program_at(START, words)
}

fn program_at(pc: u32, words: &[u16]) -> (Cpu, Board) {
    let mut board = Board::default();
    for (i, word) in words.iter().enumerate() {
        board.write16(pc + 2 * i as u32, *word).unwrap();
    }
    let mut cpu = Cpu {
        pc,
        ..Cpu::default()
    };
    cpu.set_sr(0x4000_0000);
    (cpu, board)
}

const CODE: u32 = START + 0x10000;

#[test]
fn counted_loop_matches_ordinary_issue_at_each_slice_phase() {
    // MOV.L @R4,R0; ADD #-3,R0; MOV.L R0,@R4; CMP/GT R2,R0; BT
    for phase in 0..5 {
        let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x70fd, 0x2402, 0x3027, 0x89fa]);
        board.write32(0xff00_001c, 0x123).unwrap();
        cpu.r[4] = 0x7c00_0020;
        board.write32(cpu.r[4], 1024).unwrap();
        for _ in 0..5 + phase {
            cpu.step_decoded(&mut board).unwrap();
        }
        let mut expected = cpu.clone();
        let mut reference = board.clone();
        let folded = board.fold_poll(&mut cpu, 448);
        assert!((1..448).contains(&folded));
        let mut elapsed = 0;
        while elapsed < folded || expected.pc != cpu.pc {
            elapsed += u64::from(expected.step_decoded(&mut reference).unwrap());
            assert!(elapsed <= folded);
        }
        assert_eq!(cpu, expected);
        assert_eq!(board.read32(cpu.r[4]), reference.read32(cpu.r[4]));
    }
}

#[test]
fn counted_loop_rejects_early_exits_signed_wrap_and_aliases_without_committing() {
    for (start, limit) in [(0, 5), (i32::MAX as u32 - 4, i32::MAX as u32)] {
        let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x7001, 0x2402, 0x3023, 0x8bfa]);
        board.write32(0xff00_001c, 0x20).unwrap();
        cpu.r[4] = 0x7c00_0020;
        cpu.r[2] = limit;
        board.write32(cpu.r[4], start).unwrap();
        for _ in 0..5 {
            cpu.step_decoded(&mut board).unwrap();
        }
        let before = cpu.clone();
        assert_eq!(board.fold_poll(&mut cpu, 448), 0);
        assert_eq!(cpu, before);
        assert_eq!(board.read32(cpu.r[4]), Ok(start + 1));
    }
    let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x7001, 0x2502, 0x3023, 0x8bfa]);
    board.write32(0xff00_001c, 0x20).unwrap();
    cpu.r[4] = 0x7c00_0020;
    cpu.r[5] = cpu.r[4] + 0x1000;
    cpu.r[2] = 1000;
    for _ in 0..5 {
        cpu.step_decoded(&mut board).unwrap();
    }
    assert_eq!(board.fold_poll(&mut cpu, 448), 0);
    assert_eq!(board.read32(cpu.r[4]), Ok(1));
}

#[test]
fn counted_loop_rejects_delayed_branches_and_advancing_loads() {
    // BT/S with a NOP slot; ordinary BT with a changing load address.
    // Even if the first two loads happen to agree, later ones need not.
    for words in [
        &[0x6042, 0x7001, 0x2402, 0x3207, 0x8dfa, 0x0009][..],
        &[0x6042, 0x7001, 0x2402, 0x6652, 0x7504, 0x3207, 0x89f8],
    ] {
        let (mut cpu, mut board) = program_at(CODE, words);
        board.write32(0xff00_001c, 0x20).unwrap();
        cpu.r[2] = 1000;
        cpu.r[4] = 0x7c00_0020;
        cpu.r[5] = CODE + 64;
        for _ in 0..words.len() - usize::from(words.ends_with(&[9])) {
            cpu.step_decoded(&mut board).unwrap();
        }
        assert_eq!(cpu.pc, CODE);
        let before = cpu.clone();
        assert_eq!(board.fold_poll(&mut cpu, 448), 0);
        assert_eq!(cpu, before);
        assert_eq!(board.read32(cpu.r[4]), Ok(1));
    }
}

#[test]
fn polling_requires_a_fixed_point_and_rechecks_ram_at_every_deadline() {
    // MOV.L @R1,R0; TST R0,R0; BT -4
    let (mut cpu, mut bus) = program_at(CODE, &[0x6012, 0x2008, 0x89fc]);
    cpu.r[1] = CODE + 64;
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0); // First turn changes T.
    let turn = (0..3)
        .map(|_| cpu.step_decoded(&mut bus).unwrap() as u64)
        .sum::<u64>();
    assert_eq!(cpu.pc, CODE);
    assert_eq!(bus.fold_poll(&mut cpu, turn * 3), turn * 2);
    assert_eq!(bus.fold_poll(&mut cpu, turn * 3 + 1), turn * 3);
    bus.write32(cpu.r[1], 1).unwrap();
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
}

#[test]
fn polling_must_not_fill_caches_touch_devices_or_skip_stores() {
    // Each branch and its slot returns to exactly the same PC.
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x6012]);
    cpu.r[1] = CODE + 64;
    bus.write32(0xff00_001c, 0x101).unwrap();
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0); // Still cold.
    cpu.step_decoded(&mut bus).unwrap();
    assert!(bus.fold_poll(&mut cpu, 448) > 0);
    cpu.r[1] = 0xa05f_810c;
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x2102]);
    cpu.r[1] = CODE + 64;
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
}

#[test]
fn dispatch_and_timing_follow_the_cached_word_until_invalidation() {
    let (mut cpu, mut board) = program_at(CODE, &[0xe201]); // MOV #1,R2
    cpu.r[0] = CODE + 32;
    board.write32(cpu.r[0], 42).unwrap();
    board.write32(0xff00_001c, 0x100).unwrap();
    assert_eq!(cpu.step_decoded(&mut board), Ok(1));
    assert_eq!(cpu.r[2], 1);

    board.write16(CODE | 0x2000_0000, 0x6202).unwrap(); // MOV.L @R0,R2 via P2
    cpu.pc = CODE;
    cpu.r[2] = 0;
    assert_eq!(cpu.step_decoded(&mut board), Ok(1));
    assert_eq!(cpu.r[2], 1);

    board.write32(0xff00_001c, 0x900).unwrap();
    cpu.pc = CODE;
    assert_eq!(cpu.step_decoded(&mut board), Ok(2));
    assert_eq!(cpu.r[2], 42);
}

#[test]
fn decoded_conditionals_charge_the_folded_exit_on_both_paths() {
    // CMP/EQ #4,R0; BT +1; BRA +2; NOP
    for (r0, destination) in [(4, 8), (0, 12)] {
        let (mut cpu, mut board) = program_at(CODE, &[0x8804, 0x8901, 0xa002, 9]);
        cpu.r[0] = r0;
        let cycles = cpu.step_decoded(&mut board).unwrap() + cpu.step_decoded(&mut board).unwrap();
        assert_eq!(cycles, 2);
        assert_eq!(cpu.pc, CODE + destination);
    }
}

#[test]
fn decoded_branch_folding_respects_slots_and_page_boundaries() {
    let (mut cpu, mut board) = program_at(CODE, &[0xa000, 9, 0xa001, 0x7101]);
    cpu.step_decoded(&mut board).unwrap();
    assert_eq!(cpu.pc, CODE + 4);
    cpu.pc = CODE + 0xffa;
    board.write16(cpu.pc, 0xa000).unwrap();
    board.write16(cpu.pc + 2, 9).unwrap();
    board.write16(cpu.pc + 4, 0xa001).unwrap();
    board.write16(cpu.pc + 6, 9).unwrap();
    cpu.step_decoded(&mut board).unwrap();
    assert_eq!(cpu.pc, CODE + 0xffe);
}

#[test]
fn decoded_branch_chain_is_bounded_and_excludes_boot_ram() {
    let words = [0xa000, 9].repeat(8);
    for (pc, distance) in [(START, 4), (CODE, 24)] {
        let (mut cpu, mut board) = program_at(pc, &words);
        cpu.step_decoded(&mut board).unwrap();
        assert_eq!(cpu.pc, pc + distance);
    }
}

#[test]
fn decoder_block_cycles_match_the_pinned_counter() {
    let mut cpu = Cpu::default();
    let mut board = Board::default();
    for row in include_str!("../../tools/sh4-probe/blocks.txt").lines() {
        let (words, cycles) = row.split_once(" cycles=").unwrap();
        let mut end = START;
        for word in words.split_whitespace() {
            board
                .write16(end, u16::from_str_radix(word, 16).unwrap())
                .unwrap();
            end += 2;
        }
        cpu.pc = START;
        cpu.r[1] = START;
        cpu.sr &= !1;
        let mut cost = 0;
        loop {
            cost += cpu.step_decoded(&mut board).unwrap();
            if !(START..end).contains(&cpu.pc) || cpu.pc == START {
                break;
            }
        }
        assert_eq!(cost, cycles.parse::<u32>().unwrap(), "{row}");
    }
}

#[test]
fn call_latches_target_and_publishes_link_after_slot() {
    let (mut cpu, mut board) = program(&[0x410b, 0x012a, 0x0009, 0x000b, 0x7201]);
    cpu.r[1] = START + 6;
    cpu.pr = 42;
    cpu.step(&mut board).unwrap();
    assert_eq!((cpu.pc, cpu.r[1], cpu.pr), (START + 6, 42, START + 4));
    cpu.step(&mut board).unwrap();
    assert_eq!((cpu.pc, cpu.r[2]), (START + 4, 1));
}

#[test]
fn slot_fault_saves_branch_pc_and_switches_banks() {
    let (mut cpu, mut board) = program(&[0xa001, 0xffff]);
    cpu.r[0] = 42;
    cpu.r[15] = 123;
    cpu.vbr = START + 0x400;
    cpu.step(&mut board).unwrap();
    assert_eq!((cpu.spc, cpu.sgr, cpu.pc), (START, 123, START + 0x500));
    assert_eq!((cpu.r[0], cpu.bank[0]), (0, 42));
    assert_eq!(board.read32(0xff00_0024).unwrap(), 0x1a0);
}

#[test]
fn return_slot_reads_restored_status_before_bank_swap() {
    let (mut cpu, mut board) = program(&[0x002b, 0x0002]);
    cpu.set_sr(0x7000_0000);
    cpu.ssr = 1;
    cpu.spc = START + 12;
    cpu.step(&mut board).unwrap();
    assert_eq!((cpu.pc, cpu.sr, cpu.bank[0]), (START + 12, 1, 1));
}

#[test]
fn return_slot_fault_stops_instead_of_entering_a_second_exception() {
    let (mut cpu, mut board) = program(&[0x002b, 0x6012]); // mov.l @r1,r0
    cpu.set_sr(0x7000_0000);
    cpu.r[1] = 1;
    cpu.ssr = 0;
    assert!(cpu.step(&mut board).is_err());
    assert_eq!((cpu.sr, cpu.r[1]), (0x7000_0000, 1));
}

#[test]
fn load_status_increments_old_bank_and_masks_reserved_bits() {
    let (mut cpu, mut board) = program(&[0x4207]);
    cpu.r[2] = START + 8;
    board.write32(START + 8, u32::MAX).unwrap();
    cpu.step(&mut board).unwrap();
    assert_eq!(
        (cpu.bank[2], cpu.r[2], cpu.sr),
        (START + 12, 0, 0x7000_83f3)
    );
}

#[test]
fn trap_saves_next_pc_and_records_scaled_vector() {
    let (mut cpu, mut board) = program(&[0xc3ff]);
    cpu.step(&mut board).unwrap();
    assert_eq!((cpu.pc, cpu.spc), (0x100, START + 2));
    assert_eq!(board.read32(0xff00_0020).unwrap(), 1020);
    assert_eq!(board.read32(0xff00_0024).unwrap(), 0x160);
}
