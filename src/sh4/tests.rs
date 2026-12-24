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
fn rewritten_code_executes_at_once_with_the_instruction_cache_on() {
    // ADD #1,R1; BRA back; NOP. Rewrite the ADD through either segment.
    for segment in [CODE, CODE | 0x2000_0000] {
        let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xaffd, 0x0009]);
        board.write32(0xff00_001c, 0x105).unwrap();
        let mut blocks = BlockCache::default();
        assert_eq!(
            r1_after(Some(&mut blocks), (&mut cpu, &mut board), CODE, 1),
            1
        );
        board.write16(segment, 0x7110).unwrap();
        assert_eq!(
            r1_after(Some(&mut blocks), (&mut cpu, &mut board), CODE, 1),
            0x10
        );
    }
}

// Run both engines to the same sequence of deadlines, carrying overshoot as
// the scheduler does. Interrupt entry can land on any of these boundaries.
fn assert_lockstep(
    blocks: &mut BlockCache,
    cpu: &Cpu,
    board: &Board,
    budgets: &[u32],
    interrupt_every: usize,
) {
    let (mut fast, mut fast_board) = (cpu.clone(), board.clone());
    let (mut slow, mut slow_board) = (cpu.clone(), board.clone());
    fast_board.refresh_direct_ram();
    // Board clones restart their code epochs, so drop earlier blocks.
    blocks.clear();
    let mut debt = 0;
    for (turn, &budget) in budgets.iter().cycle().take(150).enumerate() {
        let budget = budget.saturating_sub(debt);
        if budget == 0 {
            debt = 0;
            continue;
        }
        let mut expected = 0;
        while expected < budget {
            expected += slow.step_decoded(&mut slow_board).unwrap();
        }
        let actual = blocks.run(&mut fast, &mut fast_board, budget).unwrap();
        (fast.scratch_t, fast.scratch_target) = (slow.scratch_t, slow.scratch_target);
        (fast.scratch_link, fast.scratch_chain) = (slow.scratch_link, slow.scratch_chain);
        fast.scratch_epoch = slow.scratch_epoch;
        assert_eq!(
            (actual, &fast),
            (expected, &slow),
            "turn {turn} of {budgets:?}"
        );
        debt = actual - budget;
        if interrupt_every != 0 && turn % interrupt_every == interrupt_every - 1 {
            fast.enter(&mut fast_board, fast.pc, 0x600);
            slow.enter(&mut slow_board, slow.pc, 0x600);
        }
    }
    for addr in (0..256).step_by(4) {
        let addr = START + 0x2_0000 + addr;
        assert_eq!(fast_board.read32(addr), slow_board.read32(addr));
    }
}

#[test]
fn threaded_blocks_stop_and_resume_on_the_same_instruction_as_single_steps() {
    // Zero-cost pairs, NOPs without a handler, three charged loads, FSCHG,
    // a doubleword, a delayed call and a conditional delayed loop.
    let words = [
        0x6123, 0x312c, 0x0009, 0x6843, 0x6982, 0x7101, 0x5a81, 0x0009, 0x0009, 0x5b82, 0x2812,
        0x3a1c, 0xf3fd, 0xf088, 0xf3fd, 0x4c10, 0x6d13, 0x7d02, 0x18d3, 0x5e83, 0x3ec8, 0xb007,
        0x7601, 0x4710, 0x8fe6, 0x7501, 0xe710, 0xafe3, 0x0009, 0x0009, 0x000b, 0x6563,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.r[4] = START + 0x2_0000;
    cpu.r[7] = 5;
    cpu.vbr = CODE + 0x1000;
    // Interrupt handler: ADD #1,R9; MOV.L R9,@(0,R8); RTE; NOP
    for (i, word) in [0x7901, 0x6843, 0x1894, 0x002b, 0x0009]
        .into_iter()
        .enumerate()
    {
        board.write16(cpu.vbr + 0x600 + 2 * i as u32, word).unwrap();
    }
    let mut blocks = BlockCache::default();
    for ccr in [0, 5, 0x105] {
        board.write32(0xff00_001c, ccr).unwrap();
        for interrupt_every in [0, 1, 3, 7] {
            for budget in 1..70 {
                assert_lockstep(&mut blocks, &cpu, &board, &[budget], interrupt_every);
            }
            assert_lockstep(
                &mut blocks,
                &cpu,
                &board,
                &[1, 2, 3, 5, 8, 13, 21, 34, 55, 448],
                interrupt_every,
            );
        }
    }
}

#[test]
fn blocks_continue_from_the_middle_of_an_issue_group() {
    // A run of 150 instructions with no branch, LDS FPSCR, which always
    // steps alone, further straight code, then calls through two registers.
    let mut words: Vec<u16> = (0..150)
        .map(|i| [0x7101, 0x6213, 0x332c, 0x6442, 0x2832][i % 5])
        .collect();
    words.extend([0x4f6a, 0x7501, 0x6453, 0x4000, 0x7401, 0x6893]);
    // MOV R10,R0; MOV R11,R10; MOV R0,R11; JSR @R10; ADD #1,R6; BRA start; NOP
    words.extend([0x60a3, 0x6ab3, 0x6b03, 0x4a0b, 0x7601]);
    let back = -((words.len() as i32) + 2);
    words.extend([0xa000 | (back as u16 & 0xfff), 0x0009]);
    let first = words.len() as u32;
    // ADD #1,R7; RTS; ADD #1,R7 and FSCHG; ADD #1,R7; RTS; FSCHG
    words.extend([0x7701, 0x000b, 0x7701, 0xf3fd, 0x7701, 0x000b, 0xf3fd]);
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.r[4] = START + 0x2_0000;
    cpu.r[8] = START + 0x2_0040;
    cpu.r[9] = START + 0x2_0080;
    cpu.r[10] = CODE + 2 * first;
    cpu.r[11] = CODE + 2 * (first + 3);
    cpu.r[15] = cpu.fpscr;
    for ccr in [5, 0x105] {
        board.write32(0xff00_001c, ccr).unwrap();
        let mut blocks = BlockCache::default();
        for budget in [1, 3, 7, 50, 223, 224, 225, 448] {
            assert_lockstep(&mut blocks, &cpu, &board, &[budget], 0);
        }
    }
}

#[test]
fn overwritten_code_that_only_steps_is_decoded_again() {
    // SLEEP cannot start a block. Replace it with ADD #1,R1; BRA -2; NOP.
    let (mut cpu, mut board) = program_at(CODE, &[0x001b, 0x0009, 0x0009]);
    let mut blocks = BlockCache::default();
    blocks.run(&mut cpu.clone(), &mut board, 1).unwrap();
    for (i, word) in [0x7101, 0xaffd, 0x0009].into_iter().enumerate() {
        board.write16(CODE + 2 * i as u32, word).unwrap();
    }
    blocks.run(&mut cpu, &mut board, 60).unwrap();
    assert!(!cpu.sleeping);
    assert!(cpu.r[1] > 5 && blocks.boundary_rows() > 0);
}

#[test]
fn failed_decodes_leave_no_boundaries_behind() {
    // SLEEP cannot start a block, so every visit tries to decode it again.
    let (cpu, board) = program_at(CODE, &[0x001b]);
    let mut blocks = BlockCache::default();
    for _ in 0..100 {
        blocks.run(&mut cpu.clone(), &mut board.clone(), 1).unwrap();
    }
    assert_eq!(blocks.boundary_rows(), 0);
}

#[test]
fn fault_in_a_chained_block_charges_the_blocks_before_it() {
    // MOV #0,R1; loop: ADD #1,R1; MOV R1,R0; TST #7,R0; BF loop;
    // MOV.L @R1,R2 (R1 = 8); ADD #1,R1; MOV.L @R1,R2 (misaligned)
    let words = [
        0xe100, 0x7101, 0x6013, 0xc807, 0x8bfb, 0x6212, 0x7101, 0x6212,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.vbr = CODE + 0x1000;
    // Handler: LDC R5,SPC; RTE; NOP
    for (i, word) in [0x454e, 0x002b, 0x0009].into_iter().enumerate() {
        board.write16(cpu.vbr + 0x100 + 2 * i as u32, word).unwrap();
    }
    cpu.r[5] = CODE;
    let mut blocks = BlockCache::default();
    for budget in [1, 7, 60, 448] {
        assert_lockstep(&mut blocks, &cpu, &board, &[budget], 0);
    }
}

#[test]
fn fault_after_a_chain_is_charged_to_the_block_that_raised_it() {
    // A: ADD #1,R3; BRA B; NOP. B: MOV.L @R1,R2; BRA END; NOP. END: SLEEP.
    // C takes B's slot, but A still chains straight into B.
    let (mut cpu, mut board) = program_at(CODE, &[0x7301, 0xa07d, 0x0009]);
    let (b, c) = (CODE + 0x100, (CODE + 0x100) ^ 0x2_0004);
    for (at, words) in [
        (b, [0x6212, 0xa07d, 0x0009]),
        (c, [0x7401, 0xa07d, 0x0009]),
        (b + 0x100, [0x001b, 0x0009, 0x0009]),
        (c + 0x100, [0x001b, 0x0009, 0x0009]),
    ] {
        for (i, word) in words.into_iter().enumerate() {
            board.write16(at + 2 * i as u32, word).unwrap();
        }
    }
    cpu.vbr = CODE + 0x1000;
    board.write16(cpu.vbr + 0x100, 0x001b).unwrap();
    cpu.r[1] = START + 0x2_0000;
    let mut blocks = BlockCache::default();
    for pc in [CODE, CODE, c] {
        let mut cpu = Cpu { pc, ..cpu.clone() };
        blocks.run(&mut cpu, &mut board, 448).unwrap();
        assert!(cpu.sleeping);
    }
    cpu.r[1] += 1;
    blocks.run(&mut cpu, &mut board, 448).unwrap();
    assert_eq!(cpu.spc, b);
}

#[test]
fn fatal_fault_inside_a_carried_issue_group_reports_the_slice_cycles() {
    // ADD #1,R1; ADD #1,R3; MOV.L @R1,R2 with exceptions blocked.
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0x7301, 0x6212]);
    cpu.set_sr(0x5000_0000);
    cpu.r[1] = START + 0x2_0000;
    let (mut slow, mut slow_board) = (cpu.clone(), board.clone());
    let mut blocks = BlockCache::default();
    assert_eq!(blocks.run(&mut cpu, &mut board, 1), Ok(1));
    let mut spent = 0;
    while slow.pc != cpu.pc {
        spent += slow.step_decoded(&mut slow_board).unwrap();
    }
    assert_eq!(spent, 1);
    let mut spent = 0;
    let fault = loop {
        match slow.step_decoded(&mut slow_board) {
            Ok(cost) => spent += cost,
            Err(fault) => break fault,
        }
    };
    let result = blocks.run(&mut cpu, &mut board, 448);
    assert_eq!(result, Err((fault, spent)));
}

#[test]
fn code_changed_within_a_slice_runs_the_new_instructions() {
    // Each turn toggles two ADD #n,R1: one later in the storing block, one
    // behind a chain, stored from the delay slot of the branch that leads
    // there. XOR R6,R5; MOV.W R5,@R8; ADD #1,R2; ADD #1,R1; BRA; MOV.W R5,@R9;
    // ADD #1,R3; ADD #1,R1; BRA start; NOP
    let threaded = [
        0x256a, 0x2851, 0x7201, 0x7101, 0xa000, 0x2951, 0x7301, 0x7101, 0xaff6, 0x0009,
    ];
    // The same store, single-stepped because LDC sets SR.FD around it:
    // XOR; LDC R10,SR; MOV.W R5,@R8; LDC R11,SR; NOP; ADD #1,R1; BRA; NOP
    let stepped = [
        0x256a, 0x4a0e, 0x2851, 0x4b0e, 0x0009, 0x7101, 0xaff8, 0x0009,
    ];
    for (words, first, second) in [(&threaded[..], 3, 7), (&stepped[..], 5, 5)] {
        let (mut cpu, board) = program_at(CODE, words);
        cpu.r[5] = 0x7101;
        cpu.r[6] = 3;
        cpu.r[8] = CODE + 2 * first;
        cpu.r[9] = CODE + 2 * second;
        cpu.r[10] = 0x4000_8000;
        cpu.r[11] = 0x4000_0000;
        let mut blocks = BlockCache::default();
        for budget in [1, 5, 17, 100, 448] {
            assert_lockstep(&mut blocks, &cpu, &board, &[budget], 0);
        }
    }
}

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

const SCRATCH: u32 = 0x7c00_0020;

/// Reads the scratchpad, tests it and goes back to the start through a jump
/// that is looked at but never executed.
fn waiting() -> (Cpu, Board) {
    // MOV.L @R1,R0; TST R0,R0; BT 8; NOP; 8: BRA 0; NOP
    let (mut cpu, mut board) = program_at(CODE, &[0x6012, 0x2008, 0x8900, 9, 0xaffa, 9]);
    board.write32(0xff00_001c, 0x20).unwrap();
    board.write32(SCRATCH, 0).unwrap();
    cpu.r[1] = SCRATCH;
    for _ in 0..16 {
        cpu.step_decoded(&mut board).unwrap();
    }
    while cpu.pc != CODE {
        cpu.step_decoded(&mut board).unwrap();
    }
    (cpu, board)
}

#[test]
fn a_lap_repeats_until_its_data_or_its_code_changes() {
    let (cpu, mut board) = waiting();
    let lap = board.trace_lap(&cpu).unwrap();
    assert!(board.repeats(&lap));
    for at in [0, 2, 4, 8, 10].map(|offset| CODE + offset) {
        let old = board.read16(at).unwrap();
        board.write16(at, old ^ 1).unwrap();
        assert!(!board.repeats(&lap), "{at:x}");
        board.write16(at, old).unwrap();
        assert!(board.repeats(&lap));
    }
    board.write32(SCRATCH, 1).unwrap();
    assert!(!board.repeats(&lap));
}

#[test]
fn a_lap_ends_on_the_boundary_that_stepping_reaches() {
    let (cpu, mut board) = waiting();
    let lap = board.trace_lap(&cpu).unwrap();
    for cycles in 1..100 {
        let mut stepped = cpu.clone();
        let mut elapsed = 0;
        while elapsed < cycles {
            elapsed += u64::from(stepped.step_decoded(&mut board).unwrap());
        }
        assert_eq!(lap.after(cycles), (elapsed, &stepped), "{cycles}");
    }
}

#[test]
fn polling_must_not_touch_devices_or_skip_stores() {
    // Each branch and its slot returns to exactly the same PC.
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x6012]);
    cpu.r[1] = CODE + 64;
    bus.write32(0xff00_001c, 0x101).unwrap();
    assert!(bus.fold_poll(&mut cpu, 448) > 0);
    cpu.r[1] = 0xa05f_810c;
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x2102]);
    cpu.r[1] = CODE + 64;
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0);
}

#[test]
fn dispatch_and_timing_follow_a_rewritten_word() {
    let (mut cpu, mut board) = program_at(CODE, &[0xe201]); // MOV #1,R2
    cpu.r[0] = CODE + 32;
    board.write32(cpu.r[0], 42).unwrap();
    board.write32(0xff00_001c, 0x100).unwrap();
    assert_eq!(cpu.step_decoded(&mut board), Ok(1));
    assert_eq!(cpu.r[2], 1);

    board.write16(CODE | 0x2000_0000, 0x6202).unwrap(); // MOV.L @R0,R2 via P2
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

/// Run `cycles` from `pc` with R1 clear, in blocks or one step at a time.
fn r1_after(
    blocks: Option<&mut BlockCache>,
    (cpu, board): (&mut Cpu, &mut Board),
    pc: u32,
    cycles: u32,
) -> u32 {
    (cpu.pc, cpu.r[1], cpu.timing) = (pc, 0, Timing::default());
    if let Some(blocks) = blocks {
        blocks.run(cpu, board, cycles).unwrap();
    } else {
        let mut spent = 0;
        while spent < cycles {
            spent += cpu.step_decoded(board).unwrap();
        }
    }
    cpu.r[1]
}

#[test]
fn a_folded_branch_follows_the_code_it_skipped() {
    // Each reaches +0x100: taken, then by falling through.
    for (at, branch, t) in [
        (0, 0xa07e, 0),    // BRA
        (0, 0x897e, 1),    // BT
        (0, 0x8f7e, 0),    // BF/S
        (0xfe, 0x8b7e, 1), // BF
        (0xfc, 0x8d7e, 0), // BT/S
    ] {
        let mut words = vec![9; 0x200];
        words[at / 2] = branch;
        words[0x80] = 0xa00e; // BRA to +0x120
        words[0x90..0x92].copy_from_slice(&[0xe101, 0xaffe]);
        words[0xa0..0xa2].copy_from_slice(&[0xe102, 0xaffe]);
        for threaded in [false, true] {
            let (mut cpu, mut board) = program_at(CODE, &words);
            cpu.sr |= t;
            board.write32(0xff00_001c, 0x105).unwrap();
            board.refresh_direct_ram();
            let trampoline = CODE + 0x100;
            let mut blocks = BlockCache::default();
            let mut run = |board: &mut _| {
                let blocks = threaded.then_some(&mut blocks);
                r1_after(blocks, (&mut cpu, board), CODE + at as u32, 40)
            };
            assert_eq!(run(&mut board), 1, "{branch:x}, threaded: {threaded}");
            board.write16(trampoline | 0x2000_0000, 0xa01e).unwrap(); // to +0x140
            assert_eq!(run(&mut board), 2, "{branch:x}, threaded: {threaded}");
        }
    }
}

#[test]
fn user_mode_cannot_run_blocks_from_privileged_segments() {
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xaffe, 9]);
    let mut blocks = BlockCache::default();
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_eq!(cpu.r[1], 1);
    cpu.set_sr(0);
    board.status(0);
    // Without the reset, a different issue state would hide the old block.
    (cpu.pc, cpu.r[1], cpu.vbr) = (CODE, 0, CODE + 0x4000);
    cpu.timing = Timing::default();
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_eq!((cpu.r[1], cpu.spc), (0, CODE));
}

#[test]
fn turning_translation_on_drops_blocks_decoded_without_it() {
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xaffe, 9]);
    let mut blocks = BlockCache::default();
    let alias = CODE & 0x1fff_ffff;
    let mut run = |board: &mut _| {
        cpu.vbr = CODE + 0x4000;
        r1_after(Some(&mut blocks), (&mut cpu, board), alias, 1)
    };
    assert_eq!(run(&mut board), 1);
    // Nothing maps the alias now, so it can only miss.
    board.write32(0xff00_0010, 1).unwrap();
    assert_eq!(run(&mut board), 0);
}

/// Every slice length, and a few that differ from one to the next.
fn assert_lockstep_at_all_deadlines(cpu: &Cpu, board: &Board, interrupt_every: usize) {
    let mut blocks = BlockCache::default();
    for budget in 1..60 {
        assert_lockstep(&mut blocks, cpu, board, &[budget], interrupt_every);
    }
    assert_lockstep(
        &mut blocks,
        cpu,
        board,
        &[448, 3, 91, 1, 17],
        interrupt_every,
    );
}

/// Return from the interrupts `assert_lockstep` raises.
fn return_from_interrupts(board: &mut Board, vbr: u32) {
    for (i, word) in [0x7a01, 0x002b, 0x7b01].into_iter().enumerate() {
        board.write16(vbr + 0x600 + 2 * i as u32, word).unwrap();
    }
}

#[test]
fn blocks_link_across_a_change_of_transfer_size() {
    // FSCHG; FMOV.D @R8,DR0; FMOV.D DR0,@-R9; BRA +0; FSCHG in the slot,
    // then FMOV.S @R8,FR1; FSCHG; BF back to code decoded in the other size.
    let words = [
        0xf3fd, 0xf088, 0xf90b, 0xa000, 0xf3fd, 0xf188, 0xf91a, 0x7908, 0xf3fd, 0x8bf5, 0xaff4, 9,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.r[8] = START + 0x2_0000;
    cpu.r[9] = START + 0x2_0040;
    board.write32(cpu.r[8], 0x3f80_0000).unwrap();
    board.write32(cpu.r[8] + 4, 0x4000_0000).unwrap();
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);
    // The store faults halfway through the paired block.
    cpu.r[9] += 4;
    cpu.vbr = CODE + 0x1000;
    board.write16(cpu.vbr + 0x100, 0xaffe).unwrap();
    board.write16(cpu.vbr + 0x102, 0x7a01).unwrap();
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);
}

#[test]
fn slots_that_change_what_their_branch_reads_do_so_after_it() {
    // JSR @R1 with MOV R2,R1, RTS with LDS R3,PR, BT/S with TST and
    // BRAF R4 with ADD #1,R4.
    let words = [
        0x410b, 0x6123, 0x7701, 0x2008, 0x8d01, 0x2558, 0x7801, 0x0423, 0x7402, 0x7901, 0x61e3,
        0x64d3, 0xaff2, 0x7101,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    let callee = CODE + 0x100;
    for (i, word) in [0x4f22, 0x4f26, 0x000b, 0x432a].into_iter().enumerate() {
        board.write16(callee + 2 * i as u32, word).unwrap();
    }
    (cpu.r[1], cpu.r[14], cpu.r[2]) = (callee, callee - 1, 5);
    (cpu.r[3], cpu.r[15], cpu.r[5]) = (0xdead_0000, START + 0x2_0080, 1);
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);
}

#[test]
fn blocks_continue_past_writes_to_the_status_register() {
    // STC SR,R0; MOV R0,R1; OR #F0,R0; LDC R0,SR; ADD #1,R2; LDC R1,SR;
    // LDC.L @R8+,SR; ADD #-4,R8; ADD #1,R3; BRA back; NOP
    let words = [
        0x0002, 0x6103, 0xcbf0, 0x400e, 0x7201, 0x410e, 0x4807, 0x78fc, 0x7301, 0xaff5, 9,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.vbr = CODE + 0x1000;
    cpu.r[8] = START + 0x2_0000;
    return_from_interrupts(&mut board, cpu.vbr);
    // Loaded alternately: register banks swapped, then not.
    for sr in [0x4000_0000, 0x6000_0001] {
        board.write32(cpu.r[8], sr).unwrap();
        assert_lockstep_at_all_deadlines(&cpu, &board, 0);
        assert_lockstep_at_all_deadlines(&cpu, &board, 3);
    }
    // Then the FPU is off, and then so is privilege.
    for sr in [0x4000_8000, 0] {
        board.write32(cpu.r[8], sr).unwrap();
        board.write16(cpu.vbr + 0x100, 0x7c01).unwrap();
        board.write16(cpu.vbr + 0x102, 0x002b).unwrap();
        board.write16(cpu.vbr + 0x104, 9).unwrap();
        assert_lockstep(&mut BlockCache::default(), &cpu, &board, &[40, 7], 0);
    }
}

#[test]
fn unmasking_a_pending_interrupt_enters_it_at_once() {
    // LDC R1,SR between additions, with a timer interrupt waiting.
    let (mut cpu, mut board) = program_at(CODE, &[0x7901, 0x410e, 0x7901, 0xaffc, 9]);
    cpu.vbr = CODE + 0x1000;
    cpu.set_sr(0x4000_00f0);
    cpu.r[1] = 0x4000_0000;
    return_from_interrupts(&mut board, cpu.vbr);
    const TMU: u32 = 0xffd8_0000;
    board.write16(0xffd0_0004, 0x8000).unwrap();
    board.write32(TMU + 12, 0).unwrap();
    board.write16(TMU + 16, 32).unwrap();
    board.write8(TMU + 4, 1).unwrap();
    board.advance(16);
    assert!(board.interrupt().is_some());
    let mut blocks = BlockCache::default();
    let (mut entered, mut other) = (cpu.clone(), board.clone());
    other.refresh_direct_ram();
    blocks.run(&mut entered, &mut other, 12).unwrap();
    assert_eq!((entered.r[9], entered.spc), (1, CODE + 4));
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);
}

#[test]
fn blocks_continue_in_the_mode_a_status_load_selects() {
    // LDS R1,FPSCR; FMUL FR2,FR3; LDS.L @R8+,FPSCR; ADD #-4,R8; FADD FR3,FR4;
    // FMOV @R8,FR6; BRA back; NOP
    let words = [0x416a, 0xf322, 0x4866, 0x78fc, 0xf430, 0xf688, 0xaff8, 9];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.r[8] = START + 0x2_0000;
    (cpu.fr[2], cpu.fr[3], cpu.fr[4]) = (0x3f80_0001, 0x3f80_0001, 0x3f80_0000);
    for (first, second) in [(0, 1), (1 << 19, 1 << 20), (1 << 21, 0x4_0001)] {
        cpu.r[1] = first;
        board.write32(cpu.r[8], second).unwrap();
        assert_lockstep_at_all_deadlines(&cpu, &board, 0);
    }
}

#[test]
fn a_constant_that_keeps_changing_is_read_again_but_drops_no_more_code() {
    // MOV.L of the longwords at +12 and +16; ADD R2,R1; BRA self; NOP
    let words = [0xd102, 0xd203, 0x312c, 0xaffe, 9, 9, 1, 0, 2, 0];
    let (mut cpu, mut board) = program_at(CODE, &words);
    board.refresh_direct_ram();
    let mut blocks = BlockCache::default();
    let mut run = |board: &mut _| r1_after(Some(&mut blocks), (&mut cpu, board), CODE, 8);
    assert_eq!(run(&mut board), 3);
    let before = board.global_code_epoch();
    board.write32(CODE + 12, 5).unwrap();
    let after = board.global_code_epoch();
    assert_ne!(after, before);
    assert_eq!(run(&mut board), 7);
    board.write32(CODE + 12, 6).unwrap();
    assert_eq!(board.global_code_epoch(), after);
    assert_eq!(run(&mut board), 8);
    // The other constant has not changed before.
    board.write32((CODE + 16) | 0x2000_0000, 3).unwrap();
    assert_eq!(run(&mut board), 9);
}

#[test]
fn a_slot_that_replaces_the_branch_its_own_branch_leads_to_is_seen() {
    // The first word goes to +8, which holds BRA to +16 until the slot
    // stores ADD #1,R4 there. The fallthrough at +4 is a trampoline too.
    // TAS.B in the slot also changes T, after the branch has read it.
    for branch in [0xa002, 0xb002, 0x8d02, 0x8f02] {
        for (slot, replacement) in [(0x2121, 0x7401), (0x411b, 0)] {
            for t in [0, 1] {
                let mut words = [9; 24];
                (words[0], words[1]) = (branch, slot);
                (words[2], words[4]) = (0xa004, 0xa002);
                (words[8], words[9]) = (0x7301, 0xaffe);
                for replaced in [4, 8] {
                    let (mut cpu, board) = program_at(CODE, &words);
                    cpu.r[1] = CODE + replaced;
                    cpu.r[2] = replacement;
                    cpu.sr = cpu.sr & !1 | t;
                    let mut blocks = BlockCache::default();
                    for budget in 1..12 {
                        assert_lockstep(&mut blocks, &cpu, &board, &[budget], 0);
                    }
                }
            }
        }
    }
}
