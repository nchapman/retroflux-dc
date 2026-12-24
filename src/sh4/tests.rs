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
fn decoding_past_a_slice_deadline_does_not_fetch_future_instruction_lines() {
    let (mut cpu, mut board) = program_at(CODE, &[0x7001; 192]);
    board.write32(0xff00_001c, 0x105).unwrap();
    let mut blocks = BlockCache::default();
    assert_eq!(blocks.run(&mut cpu, &mut board, 1), Ok(1));
    assert_eq!(cpu.pc, CODE + 2);
    let future = CODE + 32;
    board.write16(future | 0x2000_0000, 0xe022).unwrap();
    assert_eq!(board.fetch(future).unwrap(), 0xe022);
}

#[test]
fn refilling_an_incoherent_instruction_line_executes_the_new_bytes() {
    // ADD #1,R1; BRA back; NOP. Rewrite the ADD behind the valid line.
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xaffd, 0x0009]);
    board.write32(0xff00_001c, 0x105).unwrap();
    let mut blocks = BlockCache::default();
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    cpu.pc = CODE;
    cpu.timing = Timing::default();
    board.write16(CODE | 0x2000_0000, 0x7110).unwrap();
    let old = cpu.r[1];
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_eq!(cpu.r[1] - old, 1, "the cached line still holds ADD #1");
    board.fetch(CODE + 0x2000).unwrap(); // evict it
    (cpu.pc, cpu.r[1], cpu.timing) = (CODE, 0, Timing::default());
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_eq!(cpu.r[1], 0x10);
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
    fast_board.refresh_fast_ocache();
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
fn a_folded_branch_follows_its_instruction_cache_line() {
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
            board.refresh_fast_ocache();
            let trampoline = CODE + 0x100;
            board.fetch(trampoline).unwrap();
            // The cached line hides this until something else takes its place.
            board.write16(trampoline | 0x2000_0000, 0xa01e).unwrap();
            let mut blocks = BlockCache::default();
            let mut run = |board: &mut _| {
                let blocks = threaded.then_some(&mut blocks);
                r1_after(blocks, (&mut cpu, board), CODE + at as u32, 40)
            };
            assert_eq!(run(&mut board), 1, "{branch:x}, threaded: {threaded}");
            board.fetch(trampoline + 0x2000).unwrap();
            assert_eq!(run(&mut board), 2, "{branch:x}, threaded: {threaded}");
        }
    }
}

#[test]
fn blocks_find_instruction_lines_in_index_mode() {
    let pc = CODE + 0x1000;
    for threaded in [false, true] {
        let (mut cpu, mut board) = program_at(pc, &[0xe101, 0xaffe, 9]);
        board.write32(0xff00_001c, 0x8105).unwrap();
        let mut blocks = BlockCache::default();
        let mut run =
            |board: &mut _| r1_after(threaded.then_some(&mut blocks), (&mut cpu, board), pc, 20);
        assert_eq!(run(&mut board), 1);
        board.write16(pc | 0x2000_0000, 0xe102).unwrap();
        assert_eq!(run(&mut board), 1, "threaded: {threaded}");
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
    (cpu.pc, cpu.r[1], cpu.vbr) = (CODE, 0, CODE + 0x4000);
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_eq!((cpu.r[1], cpu.spc), (0, CODE));
}
