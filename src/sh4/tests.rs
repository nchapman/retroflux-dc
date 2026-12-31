use super::*;
use crate::board::Board;

const START: u32 = 0x8c00_0000;
const TMU: u32 = 0xffd8_0000;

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
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc,
        ..crate::sh4::Registers::default()
    });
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
// the scheduler does. Interrupt entry can land wherever a block starts.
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
        while expected < budget || slow.in_block() > 0 {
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
        let mut cpu = cpu.clone();
        cpu.pc = pc;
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
    assert_eq!(cpu.step_decoded(&mut board), Ok(1));
    assert_eq!(slow.step_decoded(&mut slow_board), Ok(1));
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

/// Fold the loop the CPU is in and check that stepping gets to the same
/// place. Returns the cycles passed over.
fn fold(cpu: &mut Cpu, board: &mut Board, budget: u64) -> u64 {
    let mut stepped = cpu.clone();
    let mut reference = board.clone();
    let folded = board.fold_poll(cpu, budget);
    reference.set_clock(false, 0);
    let mut elapsed = 0;
    while elapsed < folded || stepped.pc != cpu.pc {
        reference.note_step(&stepped, -(elapsed as i32));
        elapsed += u64::from(stepped.step_decoded(&mut reference).unwrap());
        assert!(elapsed <= folded);
    }
    assert_eq!(*cpu, stepped);
    assert!(board.memory() == reference.memory());
    folded
}

#[test]
fn counted_loop_matches_ordinary_issue_at_each_slice_phase() {
    // MOV.L @R4,R0; ADD #-3,R0; MOV.L R0,@R4; CMP/GT R2,R0; BT
    for (phase, slot) in (0..5).flat_map(|phase| [(phase, SCRATCH), (phase, CODE + 64)]) {
        let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x70fd, 0x2402, 0x3027, 0x89fa]);
        board.write32(0xff00_001c, 0x123).unwrap();
        cpu.r[4] = slot;
        board.write32(cpu.r[4], 1024).unwrap();
        for _ in 0..5 + phase {
            cpu.step_decoded(&mut board).unwrap();
        }
        assert!((1..448).contains(&fold(&mut cpu, &mut board, 448)));
    }
}

#[test]
fn counted_loop_stops_before_its_exit_and_signed_wrap() {
    for (start, limit) in [(0, 9), (i32::MAX as u32 - 8, i32::MAX as u32)] {
        // MOV.L @R4,R0; ADD #1,R0; MOV.L R0,@R4; CMP/GE R2,R0; BF
        let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x7001, 0x2402, 0x3023, 0x8bfa]);
        board.write32(0xff00_001c, 0x20).unwrap();
        cpu.r[4] = SCRATCH;
        cpu.r[2] = limit;
        board.write32(cpu.r[4], start).unwrap();
        for _ in 0..5 {
            cpu.step_decoded(&mut board).unwrap();
        }
        assert!(fold(&mut cpu, &mut board, 448) > 0);
        assert_eq!(cpu.pc, CODE);
        assert_eq!(
            cpu.r[0],
            limit - 1,
            "the lap that leaves is not passed over"
        );
        assert_eq!(fold(&mut cpu, &mut board, 448), 0);
    }
}

#[test]
fn counted_loop_sees_through_mirrors_of_its_counter() {
    let (mut cpu, mut board) = program_at(CODE, &[0x6042, 0x7001, 0x2502, 0x3023, 0x8bfa]);
    board.write32(0xff00_001c, 0x20).unwrap();
    cpu.r[2] = 1000;
    for (load, store) in [(SCRATCH, SCRATCH + 0x1000), (CODE + 64, CODE + 0x2000_0040)] {
        cpu.r[4] = load;
        cpu.r[5] = store;
        for _ in 0..5 {
            cpu.step_decoded(&mut board).unwrap();
        }
        let before = cpu.r[0];
        assert!(fold(&mut cpu, &mut board, 448) > 0);
        assert!(cpu.r[0] > before + 10);
    }
}

#[test]
fn counted_loop_rejects_advancing_loads() {
    // Even if the first two loads happen to agree, later ones need not.
    let words = [0x6042, 0x7001, 0x2402, 0x6652, 0x7504, 0x3207, 0x89f8];
    let (mut cpu, mut board) = program_at(CODE, &words);
    board.write32(0xff00_001c, 0x20).unwrap();
    cpu.r[2] = 1000;
    cpu.r[4] = SCRATCH;
    cpu.r[5] = CODE + 64;
    for _ in 0..words.len() {
        cpu.step_decoded(&mut board).unwrap();
    }
    assert_eq!(cpu.pc, CODE);
    assert_eq!(fold(&mut cpu, &mut board, 448), 0);
}

/// Where a lap gets to some cycles from its start: when, what it leaves, and
/// the place.
fn reach(lap: &Lap, board: &Board, cycles: u64) -> Option<(u64, lap::Settled, Place)> {
    let place = lap.after(cycles)?;
    Some((lap.elapsed(place), lap.settle(board, place), place))
}

/// Compare a lap from here with stepping, wherever a block starts for a while
/// and as far as it says that it goes. Returns how many whole laps it vouched
/// for. The timers were updated `since` cycles ago, and the reference only
/// knows the time.
pub(super) fn check_lap(cpu: &Cpu, board: &Board, since: u64) -> Option<u64> {
    let lap = board.lap(cpu, since)?;
    let mut stepped = cpu.clone();
    let mut reference = board.clone();
    reference.set_clock(false, since as u32);
    let mut elapsed = 0;
    let mut reached = false;
    for cycles in 0..1_500 {
        while elapsed <= cycles || stepped.in_block() > 0 {
            reference.note_step(&stepped, -(elapsed as i32));
            elapsed += u64::from(stepped.step_decoded(&mut reference).unwrap());
        }
        let Some((end, (after, stored), _)) = reach(&lap, board, cycles) else {
            // A loop that waits for a timer only starts where it reads that.
            if reached {
                break;
            }
            continue;
        };
        reached = true;
        assert_eq!((end, &after), (elapsed, &stepped), "{cycles}");
        assert!(reference.untouched(&lap, &stored), "{cycles}");
    }
    Some(lap.whole(1 << 40))
}

/// Have a device write to memory some cycles into a lap. Unless that is
/// noticed, the loop has to go on as if nothing had happened.
fn check_write(cpu: &Cpu, board: &Board, cycles: u64, addr: u32) {
    let lap = board.lap(cpu, 0).unwrap();
    let Some((mut elapsed, (_, stored), _)) = reach(&lap, board, cycles) else {
        return;
    };
    let (mut stepped, start, mut board) = (cpu.clone(), board, board.clone());
    let mut passed = 0;
    while passed < elapsed || stepped.in_block() > 0 {
        passed += u64::from(stepped.step_decoded(&mut board).unwrap());
    }
    let now = board.read32(addr).unwrap();
    board.write32(addr, now ^ 0x0101_0101).unwrap();
    if !(board.undisturbed(&lap, 0) && board.untouched(&lap, &stored)) {
        return;
    }
    for _ in 0..40 {
        elapsed += u64::from(stepped.step_decoded(&mut board).unwrap());
        if stepped.in_block() == 0
            && let Some((end, (after, _), _)) = reach(&lap, start, elapsed - 1)
        {
            assert_eq!((end, &after), (elapsed, &stepped));
        }
    }
}

#[test]
fn a_loop_that_calls_out_while_it_counts_down_is_passed_over() {
    // MOV R15,R3; ADD #8,R3; MOV.L @R3,R2; ADD #-1,R2; MOV.L R2,@R3;
    // JSR @R13; MOV #7,R4; MOV.L @(8,R15),R2; TST R2,R2; BF
    let words = [
        0x63f3, 0x7308, 0x6232, 0x72ff, 0x2322, 0x4d0b, 0xe407, 0x52f2, 0x2228, 0x8bf5,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    // STS.L PR,@-R15; ADD #-8,R15; MOV.L R4,@R15; SHLL2 R4; ADD #8,R15;
    // LDS.L @R15+,PR; RTS; NOP
    let callee = [
        0x4f22u16, 0x7ff8, 0x2f42, 0x4408, 0x7f08, 0x4f26, 0x000b, 0x0009,
    ];
    for (i, word) in callee.into_iter().enumerate() {
        board.write16(CODE + 0x100 + 2 * i as u32, word).unwrap();
    }
    cpu.r[13] = CODE + 0x100;
    cpu.r[15] = CODE + 0x1000;
    board.write32(cpu.r[15] + 8, 500).unwrap();
    for _ in 0..80 {
        cpu.step_decoded(&mut board).unwrap();
        if let Some(laps) = check_lap(&cpu, &board, 0) {
            assert!((485..500).contains(&laps), "{laps}");
        }
    }
    assert!(check_lap(&cpu, &board, 0).is_some());
}

#[test]
fn a_wait_keeps_what_it_stores_before_it_reads_the_timer() {
    // MOV.L R3,@R5; MOV.L @R7,R3; SUB R1,R3; MOV.L @R6,R0; MOV #-1,R3;
    // MOV.L @R5+,R0; MOV.L R2,@-R5; CMP/HI R3,R2; BF
    let words = [
        0x2532, 0x6372, 0x3318, 0x6062, 0xe3ff, 0x6056, 0x2526, 0x3236, 0x8bf6,
    ];
    let mut board = board_with_timer(Some(0));
    for (at, word) in (CODE..).step_by(2).zip(words) {
        board.write16(at, word).unwrap();
    }
    board.write32(TMU + 12, 0x7000_000a).unwrap();
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: CODE,
        ..crate::sh4::Registers::default()
    });
    cpu.set_sr(0x4000_0000);
    cpu.r[1..8].copy_from_slice(&[7, 0x28, u32::MAX, 0, SCRATCH + 4, SCRATCH, TMU + 12]);
    board.note_block(CODE);
    assert!(check_lap(&cpu, &board, 313).is_some_and(|laps| laps > 100));
}

#[test]
fn random_loops_get_to_where_stepping_does() {
    let [found, counted, limited, _] = random_loops(None);
    assert!(
        found > 1_000 && counted > 300 && limited > 200,
        "{found} {counted} {limited}"
    );
}

#[test]
fn random_loops_that_read_a_timer_get_to_where_stepping_does() {
    for timer in 0..3 {
        let [found, _, limited, varied] = random_loops(Some(timer));
        assert!(
            found > 1_000 && limited > 100 && varied > 300,
            "{found} {limited} {varied}"
        );
    }
}

/// A machine with a scratchpad, and perhaps one of its timers running.
fn board_with_timer(timer: Option<u32>) -> Board {
    let (_, mut board) = program_at(CODE, &[]);
    board.write32(0xff00_001c, 0x20).unwrap();
    let Some(i) = timer else {
        return board;
    };
    // Running off different bits of the divider, the last one soonest to
    // start again.
    board.write16(TMU + 16 + 12 * i, i as u16).unwrap();
    board.write8(TMU + 4, 1 << i).unwrap();
    board
}

/// Read the timer at R7 somewhere in a loop, and do something with it.
fn use_timer(words: &mut Vec<u16>, random: &mut impl FnMut(usize) -> usize) {
    // NOT, XOR, EXTU.W, EXTS.B; SHLR2, SHLR8, SHAR, ROTCL; SHAD, SHLD; MUL.L,
    // MULU.W, MULS.W, DMULU.L; STS MACH and MACL
    const BEND: [u16; 16] = [
        0x6007, 0x200a, 0x600d, 0x600e, 0x4009, 0x4019, 0x4021, 0x4024, 0x400c, 0x400d, 0x0007,
        0x200e, 0x200f, 0x3005, 0x000a, 0x001a,
    ];
    // MOV.L @R7,Rn, often to see how long ago something was.
    let n = random(4) as u16;
    let at = random(words.len());
    let float = random(8) == 0;
    words.insert(at, if float { 0xf078 } else { 0x6072 } | n << 8);
    if random(8) == 0 {
        // Read another timer from the next lap on.
        words.push(0x6783);
    }
    if random(2) == 0 {
        words.insert(at + 1, 0x3008 | n << 8 | (random(4) as u16) << 4);
    }
    for _ in 0..random(4) {
        let op = BEND[random(BEND.len())];
        let binary = !matches!(op & 0xf0ff, 0x4009..=0x4024 | 0x000a | 0x001a);
        let m = if binary { (random(4) as u16) << 4 } else { 0 };
        let at = at + 1 + random(words.len() - at);
        words.insert(at, op | (random(4) as u16) << 8 | m);
    }
}

/// Compare random loops with stepping. Returns how many were sure to go on,
/// changed registers from lap to lap, were sure for some laps only, and had
/// registers that depend on the timer that they read, if they do.
fn random_loops(timer: Option<u32>) -> [u32; 4] {
    let mut seed = 7u64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 32) as usize % n
    };
    // Registers 0 to 3 count, 4 to 6 point to memory.
    const COUNT: [u16; 17] = [
        0x7001, 0x70ff, 0x7003, 0xe005, 0x6003, 0x300c, 0x3008, 0x600b, 0x4008, 0x4018, 0x600c,
        0x600f, 0x4001, 0x2009, 0x200b, 0x0029, 0x4000,
    ];
    const TEST: [u16; 9] = [
        0x3000, 0x3002, 0x3003, 0x3006, 0x3007, 0x2008, 0x4010, 0x4011, 0x4015,
    ];
    const LOAD: [u16; 6] = [0x6002, 0x6001, 0x6000, 0x5001, 0x5002, 0x000e];
    const STORE: [u16; 6] = [0x2002, 0x2001, 0x2000, 0x1001, 0x1002, 0x0006];
    // LDS and STS by FPUL; FSTS, FLDS, FLOAT and FTRC; FMOV, FCMP/GT, FADD
    const FLOAT: [u16; 6] = [0x405a, 0x005a, 0xf00d, 0xf00c, 0xf005, 0xf000];
    let (mut found, mut counted, mut limited, mut varied) = (0, 0, 0, 0);
    let mut board = board_with_timer(timer);
    for _ in 0..30_000 {
        let mut words = Vec::new();
        for _ in 0..1 + random(7) {
            let (n, m) = (random(4) as u16, random(4) as u16);
            let at = 4 + random(3) as u16;
            words.push(match random(9) {
                0..4 => {
                    COUNT[random(COUNT.len())] | n << 8 | if random(2) == 0 { m << 4 } else { 0 }
                }
                4 => TEST[random(TEST.len())] | n << 8,
                5 => LOAD[random(LOAD.len())] | n << 8 | at << 4,
                6 => match random(8) {
                    // Point elsewhere from the next lap on.
                    0 => 0x6003 | at << 8 | (4 + random(3) as u16) << 4,
                    1 => 0xf008 | n << 8 | at << 4,
                    i => FLOAT[i - 2] | n << 8 | if i < 4 { 0 } else { m << 4 },
                },
                _ => STORE[random(STORE.len())] | at << 8 | m << 4,
            });
        }
        if timer.is_some() {
            use_timer(&mut words, &mut random);
        }
        let test = TEST[random(TEST.len())] | (random(4) as u16) << 8;
        let binary = test >> 12 != 4;
        words.push(test | if binary { (random(4) as u16) << 4 } else { 0 });
        let back = -(words.len() as i16) - 2;
        let delayed = random(2) == 0;
        let branch = [0x8900, 0x8b00, 0x8d00, 0x8f00][random(2) + 2 * usize::from(delayed)];
        words.push(branch | back as u16 & 255);
        words.push(if random(2) == 0 { 0x7101 } else { 9 });
        words.extend([0xaffe, 9]);
        let mut cpu = Cpu::from(crate::sh4::Registers {
            pc: CODE,
            ..crate::sh4::Registers::default()
        });
        cpu.set_sr(0x4000_0000);
        // A stray store may have turned address translation on.
        if board.write32(CODE, 0).is_err() {
            board = board_with_timer(timer);
        }
        for (i, word) in words.iter().enumerate() {
            board.write16(CODE + 2 * i as u32, *word).unwrap();
        }
        for r in &mut cpu.r[..4] {
            *r = [0, 1, 40, 0x7fff_fff0, 0x8000_0010, 0xffff_ffe0][random(6)] + random(16) as u32;
        }
        for r in 4..7 {
            cpu.r[r] = [SCRATCH, SCRATCH + 4, CODE + 128, CODE + 0x2000_0080][random(4)];
        }
        cpu.r[0] &= if random(2) == 0 { 4 } else { u32::MAX };
        if let Some(i) = timer {
            let count = TMU + 12 + 12 * i;
            let left = [20, 300, 0x7000_0000, 0x8000_0010][random(4)] + random(16) as u32;
            board.write32(count, left).unwrap();
            cpu.r[7] = count;
            cpu.r[8] = TMU + 12 + 12 * ((i + 1) % 3);
        }
        let mut faults = false;
        for _ in 0..words.len() * 2 + random(6) {
            faults |= cpu.step_decoded(&mut board).is_err();
        }
        // The endless loop after it is the same every time.
        if faults || cpu.pc >= CODE + 2 * words.len() as u32 - 4 {
            continue;
        }
        let since = random(500) as u64;
        if let Some(laps) = check_lap(&cpu, &board, since) {
            found += 1;
            if timer.is_none() {
                let at = cpu.r[4 + random(3)];
                check_write(&cpu, &board, 1 + random(20) as u64, at);
            }
            let lap = board.lap(&cpu, since).unwrap();
            let ends = |laps| lap.settle(&board, (laps, 0)).0;
            varied += u32::from(laps > 100 && ends(1) != ends(100));
            if found % 64 == 0 {
                fold(&mut cpu.clone(), &mut board.clone(), 448);
            }
            limited += u32::from((1..1 << 32).contains(&laps));
            let mut later = cpu.clone();
            let mut board = board.clone();
            while later.step_decoded(&mut board).is_ok() && later.pc != cpu.pc {}
            counted += u32::from(later != cpu);
        }
    }
    [found, counted, limited, varied]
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
    let lap = board.lap(&cpu, 0).unwrap();
    let stored = lap.settle(&board, (0, 0)).1;
    assert!(board.untouched(&lap, &stored));
    for at in [0, 2, 4, 8, 10].map(|offset| CODE + offset) {
        let old = board.read16(at).unwrap();
        board.write16(at, old ^ 1).unwrap();
        assert!(!board.untouched(&lap, &stored), "{at:x}");
        board.write16(at, old).unwrap();
        assert!(board.untouched(&lap, &stored));
    }
    board.write32(SCRATCH, 1).unwrap();
    assert!(!board.untouched(&lap, &stored));
}

#[test]
fn a_lap_ends_on_the_boundary_that_stepping_reaches() {
    let (cpu, board) = waiting();
    assert!(check_lap(&cpu, &board, 0).unwrap() > 1 << 30);
}

#[test]
fn polling_must_not_change_devices() {
    // Each branch and its slot returns to exactly the same PC.
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x6012]);
    cpu.r[1] = CODE + 64;
    bus.write32(0xff00_001c, 0x101).unwrap();
    assert_eq!(bus.fold_poll(&mut cpu, 448), 0, "its page has yet to run");
    cpu.step_decoded(&mut bus).unwrap();
    assert!(bus.fold_poll(&mut cpu, 448) > 0);
    cpu.r[1] = 0xa05f_810c;
    assert!(bus.fold_poll(&mut cpu, 448) > 0);
    // Whether sound DMA is on, the state of the drive, and a sound register.
    for device in [0xa05f_7818, 0xa05f_709c, 0xa070_28b8] {
        cpu.r[1] = device;
        assert_eq!(bus.fold_poll(&mut cpu, 448), 0, "{device:x}");
    }
    // MOV.L R0,@R1 stores the same each time, but that can matter to a device.
    let (mut cpu, mut bus) = program_at(CODE, &[0xaffe, 0x2102]);
    cpu.r[1] = CODE + 64;
    assert_eq!(
        bus.fold_poll(&mut cpu, 448),
        0,
        "it has yet to write to its page"
    );
    cpu.step_decoded(&mut bus).unwrap();
    assert!(fold(&mut cpu, &mut bus, 448) > 0);
    for device in [0xa05f_810c, 0xa500_0000, 0xe000_0000] {
        cpu.r[1] = device;
        assert_eq!(bus.fold_poll(&mut cpu, 448), 0, "{device:x}");
    }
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

/// What it costs to get from `CODE` to the end of the first block.
fn first_block(threaded: bool, cpu: &mut Cpu, board: &mut Board) -> u32 {
    block_at(CODE, threaded, cpu, board)
}

fn block_at(pc: u32, threaded: bool, cpu: &mut Cpu, board: &mut Board) -> u32 {
    cpu.pc = pc;
    cpu.timing = Timing::default();
    board.refresh_direct_ram();
    if threaded {
        return BlockCache::default().run(cpu, board, 1).unwrap();
    }
    let mut cost = 0;
    loop {
        cost += cpu.step_decoded(board).unwrap();
        if cpu.in_block() == 0 {
            return cost;
        }
    }
}

#[test]
fn a_block_also_pays_for_a_jump_behind_a_call_a_return_or_a_mode_change() {
    // Each is followed by BRA; NOP, or by NOPs. Only a mode change goes there.
    for (ends, goes_on) in [
        (&[0x410b, 9][..], false), // JSR @R1
        (&[0x412b, 9][..], false), // JMP @R1
        (&[0x0103, 9][..], false), // BSRF R1
        (&[0x000b, 9][..], false), // RTS
        (&[0x002b, 9][..], false), // RTE
        (&[0x420e][..], true),     // LDC R2,SR
        (&[0x436a][..], true),     // LDS R3,FPSCR
    ] {
        for threaded in [false, true] {
            let cost = |jump: u16| {
                let words = [ends, &[jump, 9, 9, 9]].concat();
                let (mut cpu, mut board) = program_at(CODE, &words);
                cpu.r[1] = if ends[0] == 0x0103 {
                    0x100
                } else {
                    CODE + 0x104
                };
                (cpu.r[2], cpu.r[3]) = (cpu.sr, cpu.fpscr);
                (cpu.pr, cpu.spc, cpu.ssr) = (cpu.r[1], cpu.r[1], cpu.sr);
                let cost = first_block(threaded, &mut cpu, &mut board);
                (cost, cpu.pc)
            };
            let ((plain, _), (folded, pc)) = (cost(9), cost(0xa001));
            assert!(folded > plain, "{ends:x?}, threaded: {threaded}");
            let target = CODE + 2 * ends.len() as u32 + 6;
            assert_eq!(pc == target, goes_on, "{ends:x?}, threaded: {threaded}");
        }
    }
}

#[test]
fn blocks_no_longer_include_jumps_once_their_page_is_written() {
    // BRA to +4, which holds BRA to +10.
    let words = [0xa000, 9, 0xa001, 9, 9, 9];
    for threaded in [false, true] {
        let (mut cpu, mut board) = program_at(CODE, &words);
        let mut run = |board: &mut Board| {
            let cost = first_block(threaded, &mut cpu, board);
            (cost, cpu.pc - CODE)
        };
        let (folded, end) = run(&mut board);
        assert_eq!(end, 10);
        // Another page, then the same one with what is there already.
        board.write32(CODE + 0x4000, 1).unwrap();
        assert_eq!(run(&mut board), (folded, 10));
        board.write16(CODE + 0x3ffe, 0).unwrap();
        let (plain, end) = run(&mut board);
        assert!(plain < folded && end == 4, "threaded: {threaded}");
    }
}

#[test]
fn blocks_include_jumps_with_translation_on() {
    // At a mapped address, and at one that never is.
    for at in [0x0040_0000, CODE] {
        let (mut cpu, mut board) = program_at(CODE, &[0xa000, 9, 0xa001, 9]);
        map_page_to(&mut board, 0x0040_0000, CODE & 0x1fff_ffff);
        let mut run = |board: &mut Board| {
            let cost = block_at(at, false, &mut cpu, board);
            (cost, cpu.pc - at)
        };
        let (folded, end) = run(&mut board);
        assert_eq!(end, 10, "{at:x}");
        // Writing to the page ends that, whatever address it goes by.
        board.write16(CODE + 0x100, 0).unwrap();
        let (plain, end) = run(&mut board);
        assert!(plain < folded && end == 4, "{at:x}");
    }
}

#[test]
fn a_page_written_before_it_runs_can_still_include_jumps() {
    let (mut cpu, mut board) = program_at(CODE, &[0xa000, 9, 0xa001, 9]);
    board.write32(CODE + 0x100, 1).unwrap();
    first_block(false, &mut cpu, &mut board);
    assert_eq!(cpu.pc, CODE + 10);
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

/// Turn translation on and load a TLB entry for the page at `addr`.
fn map_page(board: &mut Board, addr: u32) {
    map_page_to(board, addr, 0x0c10_0000);
}

fn map_page_to(board: &mut Board, addr: u32, phys: u32) {
    for (register, value) in [
        (0xff00_0010, 1),
        (0xff00_0000, addr),
        (0xff00_0004, phys | 0x17e),
    ] {
        board.write32(register, value).unwrap();
    }
    board.cache(0x0038, 0).unwrap();
}

#[test]
fn memory_operations_take_longer_once_an_ordinary_page_is_mapped() {
    // Four loads, of which three pay extra.
    let cost = |prepare: fn(&mut Board)| {
        let (mut cpu, mut board) = program(&[0x6212; 4]);
        cpu.r[1] = START;
        prepare(&mut board);
        [0; 4].map(|_| cpu.step_decoded(&mut board).unwrap())
    };
    let usual = cost(|_| ());
    assert_eq!(cost(|b| b.write32(0xff00_0010, 1).unwrap()), usual);
    assert_eq!(cost(|b| map_page(b, 0xe000_0000)), usual);
    let [a, b, c, d] = usual;
    assert_eq!(cost(|b| map_page(b, 0x0040_0000)), [a + 3, b + 3, c + 3, d]);
    // The guest sees no trace of it, and turning translation off ends it.
    let off = |b: &mut Board| {
        map_page(b, 0x0040_0000);
        assert_eq!(b.read32(0xff00_0010), Ok(1));
        b.write32(0xff00_0010, 0).unwrap();
        b.write32(0xff00_0010, 1).unwrap();
    };
    assert_eq!(cost(off), usual);
}

#[test]
fn memory_operations_take_longer_at_once_under_windows_ce() {
    for at in [0x8c01_10a8, 0x8c01_1118] {
        let (mut cpu, mut board) = program(&[0x6212]);
        cpu.r[1] = START;
        for (i, c) in (0..).zip("SH-4 Kernel".encode_utf16()) {
            board.write16(at + 2 * i, c).unwrap();
        }
        let mut cost = |translate| {
            board.write32(0xff00_0010, translate).unwrap();
            cpu.pc = START;
            cpu.timing = Default::default();
            cpu.step_decoded(&mut board).unwrap()
        };
        let usual = cost(0);
        assert_eq!(cost(1), usual + 3);
        assert_eq!(cost(0), usual);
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
fn a_fault_costs_the_whole_block_and_nothing_without_one() {
    // MOV.L @R1,R2; ADD #1,R3; ADD #1,R3; RTS; NOP
    let words = [0x6212, 0x7301, 0x7301, 0x000b, 9];
    let cost = |threaded, at, address| {
        let (mut cpu, mut board) = program_at(CODE, &words);
        cpu.vbr = CODE + 0x1000;
        (cpu.r[1], cpu.pr) = (address, CODE);
        let cost = block_at(at, threaded, &mut cpu, &mut board);
        (cost, cpu.pc == cpu.vbr + 0x100)
    };
    for threaded in [false, true] {
        let (whole, faults) = cost(threaded, CODE, CODE);
        assert!(!faults);
        assert_eq!(cost(threaded, CODE, CODE + 1), (whole, true));
    }
    // As Windows CE makes its system calls.
    assert_eq!(cost(false, 0xffff_fd1f, CODE), (0, true));
}

#[test]
fn a_miss_that_the_tables_of_windows_ce_resolve_does_not_fault() {
    const TABLES: u32 = START + 0x2_0000;
    const PAGE: u32 = 0x0041_3000;
    // MOV.L @R1+,R2, then the same in the slot of BRA.
    for (words, loads) in [(&[0x6216, 9][..], CODE + 2), (&[0xa000, 0x6216], CODE + 4)] {
        let run = |entry: u32| {
            let (mut cpu, mut board) = program_at(CODE, words);
            map_page(&mut board, 0x0100_0000);
            cpu.vbr = CODE + 0x1000;
            cpu.r[1] = PAGE + 4;
            cpu.bank[4] = TABLES + 0x300;
            for (at, value) in [
                (TABLES, TABLES + 0x100),
                (TABLES + 0x100 + 0x41 * 4, TABLES + 0x200),
                (TABLES + 0x200, 1),
                (TABLES + 0x20c + 3 * 4, entry),
                (CODE + 0x4004, 1234),
            ] {
                board.write32(at, value).unwrap();
            }
            board.write32(0xff00_0008, TABLES).unwrap();
            board.write32(0xff00_000c, 42).unwrap();
            let cost = cpu.step_decoded(&mut board).unwrap();
            (cost, cpu, board)
        };
        let phys = (CODE + 0x4000) & 0x1fff_ffff;
        let (cost, mut cpu, mut board) = run((phys | 0x17e) + 1);
        assert_eq!((cpu.pc, cpu.r[1], cpu.r[2]), (loads, PAGE + 8, 1234));
        // As if there was no miss, but for the page.
        assert_eq!(board.read32(0xff00_000c), Ok(42));
        assert_eq!(board.read32(0xff00_0000), Ok(PAGE));
        assert_eq!(board.read32(0xff00_0004), Ok(phys | 0x17e));
        (cpu.pc, cpu.r[1]) = (CODE, PAGE + 4);
        cpu.timing = Timing::default();
        assert_eq!(cpu.step_decoded(&mut board).unwrap() + 164, cost);

        let (_, cpu, mut board) = run(0);
        assert_eq!((cpu.pc, cpu.spc), (cpu.vbr + 0x400, CODE));
        assert_eq!(board.read32(0xff00_000c), Ok(PAGE + 4));
    }
}

/// Have the tables of Windows CE map the page at 0x413000 with an entry.
fn windows_ce_tables(cpu: &mut Cpu, board: &mut Board, entry: u32) {
    const TABLES: u32 = START + 0x2_0000;
    cpu.bank[4] = TABLES + 0x300;
    for (at, value) in [
        (TABLES, TABLES + 0x100),
        (TABLES + 0x100 + 0x41 * 4, TABLES + 0x200),
        (TABLES + 0x200, 1),
        (TABLES + 0x20c + 3 * 4, entry),
        (0xff00_0008, TABLES),
    ] {
        board.write32(at, value).unwrap();
    }
}

#[test]
fn a_slot_in_the_next_page_is_looked_for_until_its_block_is_compiled() {
    const PAGE: u32 = 0x0041_3000;
    const SLOT: u32 = CODE + 0x4000;
    let phys = SLOT & 0x1fff_ffff;
    // RTS at the end of a page, ADD #1,R2 in the next. JMP @R3; NOP gets there.
    let (mut cpu, mut board) = program_at(SLOT - 2, &[0x000b, 0x7201]);
    board.write32(CODE, 0x0009_432b).unwrap();
    board.write32(CODE + 0x100, 0x0009_0009).unwrap();
    (cpu.r[3], cpu.pr) = (PAGE - 2, CODE + 0x100);
    let run = |cpu: &mut Cpu, board: &mut Board| {
        // Turning translation on flushes nothing, but bit 2 does.
        board.write32(0xff00_0010, 5).unwrap();
        map_page_to(board, PAGE - 0x1000, phys - 0x1000);
        windows_ce_tables(cpu, board, (phys | 0x17e) + 1);
        cpu.pc = CODE;
        cpu.timing = Timing::default();
        let found = cpu.step_decoded(board).unwrap();
        assert_eq!(cpu.pc, PAGE - 2);
        cpu.r[2] = 0;
        let ran = cpu.step_decoded(board).unwrap();
        assert_eq!((cpu.pc, cpu.r[2]), (CODE + 0x100, 1));
        (found, ran)
    };
    let (first, ran) = run(&mut cpu, &mut board);
    assert!(first >= 164 && ran < 164);
    assert_eq!(run(&mut cpu, &mut board), (first - 164, ran));
    // Other code there has to be compiled.
    board.write16(SLOT, 0x7301).unwrap();
    board.write16(SLOT, 0x7201).unwrap();
    assert_eq!(run(&mut cpu, &mut board).0, first);
    assert_eq!(run(&mut cpu, &mut board).0, first - 164);
}

#[test]
fn the_bios_finds_pages_in_the_tables_of_windows_ce() {
    const PAGE: u32 = 0x0041_3000;
    let phys = (CODE + 0x4000) & 0x1fff_ffff;
    let poll = |entry: u32| {
        let mut board = Board::retail(crate::gdrom::Drive::default());
        let mut cpu = Cpu::default();
        cpu.set_sr(0x4000_0000);
        board.write16(0x8c00_10f0, 0x085b).unwrap();
        for at in 0..4 {
            board.write32(CODE + 0x4000 + 4 * at, 42).unwrap();
        }
        map_page(&mut board, 0x0100_0000);
        windows_ce_tables(&mut cpu, &mut board, entry);
        (cpu.pc, cpu.pr) = (0x8c00_10f0, CODE);
        cpu.r[4..8].copy_from_slice(&[1, PAGE, 0, 1]);
        let cost = cpu.step_decoded(&mut board).unwrap();
        assert_eq!((cpu.pc, cpu.r[0]), (CODE, 0));
        (cost, board.read32(CODE + 0x4000).unwrap())
    };
    let (cost, stored) = poll((phys | 0x17e) + 1);
    assert_eq!(stored, 0);
    // A page that is not there does not matter, nor take any time.
    assert_eq!(poll(0), (cost - 164, 42));
}

#[test]
fn the_bios_finds_as_many_pages_as_it_needs() {
    const TABLES: u32 = START + 0x2_0000;
    const TO: u32 = 0x0041_0000;
    let phys = (START + 0x4_0000) & 0x1fff_ffff;
    let mut board = Board::retail(crate::gdrom::Drive::default());
    let mut cpu = Cpu::default();
    cpu.set_sr(0x4000_0000);
    board.write16(0x8c00_1004, 0x085b).unwrap();
    map_page(&mut board, 0x0100_0000);
    windows_ce_tables(&mut cpu, &mut board, 0);
    for page in 0..6 {
        let entry = ((phys + page * 4096) | 0x17e) + 1;
        board.write32(TABLES + 0x20c + 4 * page, entry).unwrap();
    }
    // Read flash memory across six pages.
    (cpu.pc, cpu.pr) = (0x8c00_1004, CODE);
    cpu.r[4..8].copy_from_slice(&[0, TO, 6 * 4096, 1]);
    let cost = cpu.step_decoded(&mut board).unwrap();
    assert_eq!((cpu.pc, cpu.r[0]), (CODE, 0));
    assert_eq!(cost / 164, 6);
    for at in [0, 5 * 4096] {
        let flash = board.read8(0xa020_0000 + at).unwrap();
        assert_eq!(board.read8(START + 0x4_0000 + at), Ok(flash));
    }
}

#[test]
fn an_undefined_instruction_ends_its_block_which_costs_at_least_a_cycle() {
    // Not the loads after it.
    let (mut cpu, mut board) = program(&[0xffff, 0x6212, 0x6212]);
    assert_eq!(cpu.step_decoded(&mut board), Ok(1));
    let (mut cpu, mut board) = program(&[0x7101, 0xffff, 0x6212, 0x6212]);
    let first = cpu.step_decoded(&mut board).unwrap();
    assert_eq!((first, cpu.step_decoded(&mut board)), (1, Ok(0)));
}

/// A guest that calls Windows CE at an address, from code that returns to CODE.
fn calling_windows_ce(call: u32) -> (Cpu, Board) {
    let (mut cpu, mut board) = program_at(CODE, &[9]);
    map_page(&mut board, 0x0040_0000);
    for _ in 0..1000 {
        board.advance_slice(448);
    }
    (cpu.pc, cpu.pr, cpu.vbr) = (call, CODE, CODE + 0x1000);
    (cpu, board)
}

#[test]
fn windows_ce_tells_the_time_without_a_system_call() {
    let (mut cpu, mut board) = calling_windows_ce(0xffff_fde7);
    assert_eq!(cpu.step_decoded(&mut board), Ok(100));
    assert_eq!((cpu.pc, cpu.r[0]), (CODE, 2)); // milliseconds

    let (mut cpu, mut board) = calling_windows_ce(0xffff_fd05);
    cpu.r[4] = 0x0040_0010;
    assert_eq!(cpu.step_decoded(&mut board), Ok(100));
    assert_eq!((cpu.pc, cpu.r[0]), (CODE, 1));
    assert_eq!(board.read64(0x8c10_0010), Ok(448_000 >> 4));

    // It has to do that itself where there is no page, nor for other calls,
    // nor before the guest maps any.
    let (mut cpu, mut board) = calling_windows_ce(0xffff_fd05);
    cpu.r[4] = 0x0050_0010;
    assert_eq!(cpu.step_decoded(&mut board), Ok(0));
    assert_eq!((cpu.pc, cpu.spc), (cpu.vbr + 0x100, 0xffff_fd05));
    let (mut cpu, mut board) = calling_windows_ce(0xffff_fde9);
    assert_eq!(cpu.step_decoded(&mut board), Ok(0));
    assert_eq!(cpu.pc, cpu.vbr + 0x100);
    let (mut cpu, mut board) = program(&[9]);
    cpu.pc = 0xffff_fde7;
    cpu.step_decoded(&mut board).unwrap();
    assert_eq!(cpu.spc, 0xffff_fde7);
}

#[test]
fn windows_ce_finds_a_stand_in_for_one_function_by_name() {
    for (name, found) in [("UA_QueryD", true), ("UA_QueryDx", false), ("UA", false)] {
        let (mut cpu, mut board) = calling_windows_ce(0xffff_fded);
        for (at, unit) in (0..).step_by(2).zip(name.encode_utf16()) {
            board.write16(0x8c10_0020 + at, unit).unwrap();
        }
        cpu.r[5] = 0x0040_0020;
        assert_eq!(cpu.step_decoded(&mut board), Ok(0));
        if found {
            assert_eq!((cpu.pc, cpu.r[0]), (CODE, 0xffff_0001));
            cpu.pc = cpu.r[0];
            assert_eq!(cpu.step_decoded(&mut board), Ok(0));
            assert_eq!((cpu.pc, cpu.r[0]), (CODE, 0));
        } else {
            assert_eq!((cpu.pc, cpu.spc), (cpu.vbr + 0x100, 0xffff_fded), "{name}");
        }
    }
}

#[test]
fn looking_at_a_name_can_take_a_walk_through_the_tables() {
    const TABLES: u32 = START + 0x2_0000;
    let (mut cpu, mut board) = calling_windows_ce(0xffff_fded);
    cpu.r[5] = 0x0041_3000;
    cpu.bank[4] = TABLES + 0x300;
    for (at, value) in [
        (TABLES, TABLES + 0x100),
        (TABLES + 0x100 + 0x41 * 4, TABLES + 0x200),
        (TABLES + 0x200, 1),
        (TABLES + 0x20c + 3 * 4, 0x0c10_417f),
        (0xff00_0008, TABLES),
        (0xff00_000c, 42),
    ] {
        board.write32(at, value).unwrap();
    }
    assert_eq!(cpu.step_decoded(&mut board), Ok(164));
    assert_eq!((cpu.pc, cpu.spc), (cpu.vbr + 0x100, 0xffff_fded));
    assert_eq!(board.read32(0xff00_000c), Ok(42));
    // The page is there from then on.
    assert_eq!(board.read32(0x0041_3000), Ok(0));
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
        while spent < cycles || cpu.in_block() > 0 {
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

/// Translate, but only through a page of the kind that some games map without
/// needing it: 1 MiB of RAM, where it is anyway.
fn map_ram_to_itself(board: &mut Board) {
    for (register, value) in [
        (0xff00_0010, 1),
        (0xff00_0000, 0x0c00_0000),
        (0xff00_0004, 0x0c00_01fe),
    ] {
        board.write32(register, value).unwrap();
    }
    board.cache(0x0038, 0).unwrap();
}

#[test]
fn code_outside_translated_segments_runs_in_blocks_with_translation_on() {
    // MOV.L @R8+,R1; MOV.L @R9,R2; ADD R1,R2; MOV.L R2,@R9; MOV.L @R8,R3;
    // MOV.L R3,@R10; LDTLB; BRA back; ADD #-4,R8.
    let words = [
        0x6186, 0x6292, 0x321c, 0x2922, 0x6382, 0x2a32, 0x0038, 0xaff7, 0x78fc,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.vbr = CODE + 0x1000;
    return_from_interrupts(&mut board, cpu.vbr);
    board.write32(START + 0x2_0000, 3).unwrap();
    // Translated, and by way of either segment that is not. One page is there.
    cpu.r[8] = START + 0x2_0000;
    cpu.r[9] = 0x0c02_0010;
    cpu.r[10] = (START + 0x2_0020) | 0x2000_0000;
    map_ram_to_itself(&mut board);
    // What LDTLB maps from here on is out of the way.
    board.write32(0xff00_0000, 0xe000_0000).unwrap();
    assert_lockstep_at_all_deadlines(&cpu, &board, 5);

    let mut blocks = BlockCache::default();
    board.refresh_direct_ram();
    blocks.run(&mut cpu, &mut board, 100).unwrap();
    assert_ne!(blocks.boundary_rows(), 0);
    assert_ne!(board.read32(START + 0x2_0010), Ok(0));
}

#[test]
fn mapping_an_ordinary_page_drops_blocks_that_cost_less() {
    // MOV.L @R1,R2; BRA back; NOP
    let (mut cpu, mut board) = program_at(CODE, &[0x6212, 0xaffd, 9]);
    cpu.r[1] = START;
    map_ram_to_itself(&mut board);
    let mut blocks = BlockCache::default();
    let usual = blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_ne!(blocks.boundary_rows(), 0);
    map_page(&mut board, 0x0040_0000);
    assert_eq!(blocks.run(&mut cpu, &mut board, 1), Ok(usual + 3));
}

/// A guest as Windows CE makes one: code and data in pages that its tables
/// list, some of which only the first access finds there.
fn windows_ce_guest(pc: u32, words: &[u16]) -> (Cpu, Board) {
    let (mut cpu, mut board) = program_at(CODE, words);
    cpu.vbr = CODE + 0x1000;
    return_from_interrupts(&mut board, cpu.vbr);
    // The handler for misses and faults skips the instruction:
    // STC SPC,R0; ADD #2,R0; LDC R0,SPC; RTE; NOP.
    for vector in [0x100, 0x400] {
        for (i, word) in [0x0042, 0x7002, 0x404e, 0x002b, 9].into_iter().enumerate() {
            board
                .write16(cpu.vbr + vector + 2 * i as u32, word)
                .unwrap();
        }
    }
    map_page_to(&mut board, 0x0040_0000, CODE & 0x1fff_ffff);
    windows_ce_tables(&mut cpu, &mut board, 0x0c02_1000 | 0x17f);
    cpu.pc = pc;
    (cpu, board)
}

#[test]
fn code_of_a_guest_that_maps_pages_runs_in_blocks() {
    // Loads and stores through a page that is not there at first, a literal,
    // a call, a load that misses for good, and one in the slot of the last
    // branch.
    let words = [
        0x6186, // MOV.L @R8+,R1
        0x6292, // MOV.L @R9,R2
        0x321c, // ADD R1,R2
        0x2922, // MOV.L R2,@R9
        0xd303, // MOV.L literal,R3
        0xb007, // BSR
        0x2a32, // MOV.L R3,@R10
        0x64b2, // MOV.L @R11,R4
        0x78fc, // ADD #-4,R8
        0xaff5, // BRA back
        0x6c92, // MOV.L @R9,R12
        9, 0x1234, 0x5678, // literal
        9, 0x000b, // RTS
        0x7d01, // ADD #1,R13
    ];
    // By way of a mapped page, and where nothing is translated.
    for pc in [0x0040_0000, CODE] {
        let (mut cpu, mut board) = windows_ce_guest(pc, &words);
        cpu.r[8] = START + 0x2_1000;
        cpu.r[9] = 0x0041_3010;
        cpu.r[10] = 0x0041_3020;
        cpu.r[11] = 0x0050_0000;
        board.write32(START + 0x2_1000, 3).unwrap();
        assert_lockstep_at_all_deadlines(&cpu, &board, 5);

        let mut blocks = BlockCache::default();
        board.refresh_direct_ram();
        blocks.run(&mut cpu, &mut board, 5000).unwrap();
        assert_ne!(blocks.boundary_rows(), 0, "{pc:x}");
        assert!(board.read32(START + 0x2_1010).unwrap() > 3);
        assert_eq!(board.read32(START + 0x2_1020), Ok(0x5678_1234));
    }
}

#[test]
fn a_wait_through_a_mapped_page_with_interrupts_blocked_is_passed_over() {
    // LDC R8,SR; MOV.L @R7,R3; MUL.L R3,R3; LDC R9,SR; MOV.L literal,R0;
    // JSR @R0; NOP; SUB R3,R2; CMP/HI R10,R2; BF back
    let words = [
        0x480e, 0x6372, 0x0337, 0x490e, 0xd002, 0x400b, 9, 0x3238, 0x32a6, 0x8bf5, 0x0100, 0x0040,
    ];
    let start = |words: &[u16]| {
        let (mut cpu, mut board) = windows_ce_guest(CODE, words);
        // MOV #-1,R2; RTS; NOP
        for (at, word) in (CODE + 0x100..).step_by(2).zip([0xe2ffu16, 0x000b, 9]) {
            board.write16(at, word).unwrap();
        }
        board.write8(TMU + 4, 1).unwrap();
        board.write32(TMU + 12, 0x7000_0000).unwrap();
        cpu.r[7..11].copy_from_slice(&[TMU + 12, 0x5000_0000, 0x4000_0000, 0xf000_0000]);
        for at in [CODE, CODE + 0x100] {
            board.note_block(at);
        }
        for _ in 0..40 {
            cpu.step_decoded(&mut board).unwrap();
        }
        (cpu, board)
    };
    let (mut cpu, mut board) = start(&words);
    for _ in 0..20 {
        cpu.step_decoded(&mut board).unwrap();
        assert!(check_lap(&cpu, &board, 313).is_some_and(|laps| laps > 100));
    }
    // Finding the page would leave a trace if it were not the last one.
    map_page_to(&mut board, 0x0050_0000, CODE & 0x1fff_ffff);
    assert!(board.lap(&cpu, 0).is_none());
}

#[test]
fn store_queues_whose_page_was_found_are_reached_directly() {
    let queue = 0xe010_0000;
    let mut board = Board::default();
    map_page_to(&mut board, queue, 0x0c10_0000);
    assert!(!Bus::mapped(&board));
    assert!(!board.try_queue32(queue, 1), "its page was not found yet");
    board.write32(queue, 1).unwrap();
    let mut other = board.clone();
    other.refresh_direct_ram();
    // The TLB counts every access, a doubleword as one.
    for i in 0..100 {
        assert!(board.try_queue32(queue + 4, i));
        other.write32(queue + 4, i).unwrap();
        assert!(board.try_queue64(queue + 8, i.into()));
        other.write64(queue + 8, i.into()).unwrap();
        let [ours, usual] = [&mut board, &mut other].map(|b| b.read32(0xff00_0010));
        assert_eq!(ours, usual);
    }
    assert_eq!(board.read32(queue + 4), other.read32(queue + 4));
    assert!(!board.try_queue32(queue + 0x400, 0), "another page");
    assert!(!board.try_queue32(queue + 2, 0));
    // A page that is not writable, or has not been written to.
    for flag in [0x20, 4] {
        map_page_to(&mut board, 0xe020_0000, 0x0c10_0000);
        let entry = board.read32(0xff00_0004).unwrap() & !flag;
        board.write32(0xff00_0004, entry).unwrap();
        board.cache(0x0038, 0).unwrap();
        assert!(board.write32(0xe020_0000, 1).is_err());
        assert!(!board.try_queue32(0xe020_0000, 1));
    }
}

#[test]
fn memory_in_a_page_where_data_was_found_is_reached_directly() {
    let (_, mut board) = windows_ce_guest(CODE, &[9]);
    let (page, phys) = (0x0050_0000, 0x0c30_0000);
    map_page_to(&mut board, page, phys);
    // Finding the page leaves a trace, so the first access has to do that.
    assert_eq!(board.try_read32(page + 8), None);
    assert!(!board.try_write32(page + 8, 1));
    board.write32(page + 8, 0x8765_4321).unwrap();
    assert_eq!(board.try_read32(page + 8), Some(0x8765_4321));
    assert_eq!(board.try_read16(page + 10), Some(0x8765));
    assert_eq!(board.try_read8(page + 9), Some(0x43));
    assert_eq!(board.try_read64(page + 8), Some(0x8765_4321));
    assert!(board.try_write8(page + 12, 0x11));
    assert!(board.try_write16(page + 14, 0x2233));
    assert_eq!(board.read32(page + 12).unwrap(), 0x2233_0011);
    assert!(board.try_write64(page + 16, 0x0123_4567_89ab_cdef));
    assert_eq!(board.read32(page + 20).unwrap(), 0x0123_4567);
    // Not where that raises, nor where decoded code would change.
    assert_eq!(board.try_read32(page + 2), None);
    assert_eq!(board.try_read16(page + 1), None);
    board.mark_code_word(phys + 8);
    assert!(!board.try_write32(page + 8, 0));
    // Nor in devices, or once translation is off.
    map_page_to(&mut board, page + 0x1000, 0x005f_8000);
    board.read32(page + 0x1000).unwrap();
    assert_eq!(board.try_read32(page + 0x1000), None);
    board.write32(0xff00_0010, 0).unwrap();
    assert_eq!(board.try_read32(page + 8), None);
}

#[test]
fn a_wait_can_read_a_part_of_what_it_stores() {
    // What a lap that reads the timer at R7 into R3 does besides, and whether
    // that is the same for all counts.
    let cases: [(&[u16], bool); 5] = [
        // MOV.B @R5,R0; MOV.W R6,@R5
        (&[0x6050, 0x2561], true),
        // MOV.B @(1,R5),R0; MOV.W R6,@R5
        (&[0x8451, 0x2561], true),
        // MOV.W R6,@R5; MOV.B @(1,R5),R0
        (&[0x2561, 0x8451], true),
        // MOV.L R3,@R5; MOV.B @(1,R5),R0
        (&[0x2532, 0x8451], false),
        // MOV.B @(1,R5),R0; MOV.L R3,@R5
        (&[0x8451, 0x2532], false),
    ];
    for (body, same) in cases {
        // MOV.L @R7,R3; the body; CMP/HI R3,R2; BF
        let mut words = vec![0x6372];
        words.extend(body);
        words.extend([0x3236, 0x8bfa]);
        let mut board = board_with_timer(Some(0));
        for (at, word) in (CODE..).step_by(2).zip(words) {
            board.write16(at, word).unwrap();
        }
        board.write32(TMU + 12, 0x7000_0000).unwrap();
        let mut cpu = Cpu::from(crate::sh4::Registers {
            pc: CODE,
            ..crate::sh4::Registers::default()
        });
        cpu.set_sr(0x4000_0000);
        (cpu.r[2], cpu.r[5], cpu.r[7]) = (0x28, SCRATCH, TMU + 12);
        board.note_block(CODE);
        for _ in 0..12 {
            cpu.step_decoded(&mut board).unwrap();
            let laps = check_lap(&cpu, &board, 313).unwrap_or(0);
            assert_eq!(laps > 100, same, "{body:04x?}: {laps}");
        }
        // Another value there is not what the lap leaves.
        board.write8(SCRATCH + 1, 0x55).unwrap();
        check_lap(&cpu, &board, 313);
    }
}

#[test]
fn blocks_of_a_guest_that_maps_pages_end_with_the_page() {
    // Two loads on either side of the end of a page, with a branch before it,
    // or whose slot is behind it.
    let page = CODE + 0x1000;
    for (at, words) in [
        (page - 4, &[0x6186, 0x6286, 0x6386, 0x78f4, 0x000b, 9][..]),
        (page - 4, &[0x6186, 0x000b, 0x6286, 9]),
        (page - 2, &[0x000b, 0x6286, 9]),
        (page - 4, &[0x000b, 0x6286, 9]),
    ] {
        for segment in [0x0040_0000, CODE] {
            let (mut cpu, mut board) = program_at(at, words);
            board.write32(CODE, 0x0009_432b).unwrap(); // JMP @R3; NOP
            map_page_to(&mut board, 0x0040_0000, CODE & 0x1fff_ffff);
            map_page_to(&mut board, 0x0040_1000, page & 0x1fff_ffff);
            cpu.vbr = CODE + 0x5000;
            return_from_interrupts(&mut board, cpu.vbr);
            cpu.r[8] = START + 0x2_0000;
            (cpu.r[3], cpu.pr, cpu.pc) = (segment + (at - CODE), segment, segment);
            // R8 goes up without end in some, but not far.
            assert_lockstep_at_all_deadlines(&cpu, &board, 7);
        }
    }
}

#[test]
fn a_block_goes_with_the_page_that_an_address_leads_to() {
    // ADD #1,R1 or ADD #2,R1; BRA back; NOP
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xaffd, 9]);
    for (at, word) in [(0, 0x7102), (2, 0xaffd), (4, 9)] {
        board.write16(CODE + 0x4000 + at, word).unwrap();
    }
    let mut blocks = BlockCache::default();
    let mut run = |board: &mut Board, phys: u32| {
        map_page_to(board, 0x0040_0000, phys & 0x1fff_ffff);
        r1_after(Some(&mut blocks), (&mut cpu, board), 0x0040_0000, 1)
    };
    for _ in 0..2 {
        assert_eq!(run(&mut board, CODE), 1);
        assert_eq!(run(&mut board, CODE + 0x4000), 2);
    }
    // Writing to it replaces the code there.
    board.write16(CODE + 0x4000, 0x7103).unwrap();
    assert_eq!(run(&mut board, CODE + 0x4000), 3);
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
fn code_runs_in_blocks_while_the_fpu_is_off() {
    // ADD #1,R1; FADD FR1,FR2; ADD #1,R3; LDC.L @R8+,SR; ADD #1,R4; BRA back; NOP.
    // The FPU goes on and off, with the same exits taken either way.
    let words = [0x7101, 0xf210, 0x7301, 0x4807, 0x7401, 0xaff9, 9];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.vbr = CODE + 0x1000;
    return_from_interrupts(&mut board, cpu.vbr);
    // FADD raises: STC SPC,R0; ADD #2,R0; LDC R0,SPC; RTE; NOP.
    for (i, word) in [0x0042, 0x7002, 0x404e, 0x002b, 9].into_iter().enumerate() {
        board.write16(cpu.vbr + 0x100 + 2 * i as u32, word).unwrap();
    }
    cpu.r[8] = START + 0x2_0000;
    cpu.fr[1] = 0x3f80_0000;
    for (i, off) in (0..4096).zip([0, 0x8000, 0x8000, 0].into_iter().cycle()) {
        board.write32(cpu.r[8] + 4 * i, 0x4000_0000 | off).unwrap();
    }
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);
    assert_lockstep_at_all_deadlines(&cpu, &board, 5);

    cpu.set_sr(0x4000_8000);
    let mut blocks = BlockCache::default();
    board.refresh_direct_ram();
    blocks.run(&mut cpu, &mut board, 1).unwrap();
    assert_ne!(blocks.boundary_rows(), 0);
}

#[test]
fn everything_that_needs_the_fpu_raises_an_exception_while_it_is_off() {
    // FADD, then STS, STS.L, LDS.L and LDS of FPUL and FPSCR.
    for op in [
        0xf210, 0x025a, 0x026a, 0x4852, 0x4862, 0x4856, 0x4866, 0x425a, 0x426a,
    ] {
        // On its own, and in the slot of BRA, which leads to the same place.
        for words in [[0x7101, op, 0x7301, 9], [0x7101, 0xa000, op, 0x7301]] {
            let (mut cpu, mut board) = program_at(CODE, &words);
            cpu.vbr = CODE + 0x1000;
            cpu.r[8] = START + 0x2_0010;
            cpu.set_sr(0x4000_8000);
            board.refresh_direct_ram();
            let mut blocks = BlockCache::default();
            while cpu.pc < cpu.vbr && cpu.pc < CODE + 8 {
                blocks.run(&mut cpu, &mut board, 1).unwrap();
            }
            let at = (cpu.pc, cpu.spc, cpu.r[3]);
            assert_eq!(at, (CODE + 0x1100, CODE + 2, 0), "{op:04x} {words:04x?}");
        }
    }
}

#[test]
fn blocks_outlast_a_change_of_privilege() {
    // User code at an address both modes can reach: ADD #1,R1; TRAPA #0;
    // BRA back; NOP. The handler: ADD #1,R3; RTE; NOP.
    let alias = CODE & 0x1fff_ffff;
    let (mut cpu, mut board) = program_at(CODE, &[0x7101, 0xc300, 0xaffc, 9]);
    cpu.vbr = CODE + 0x1000;
    for (i, word) in [0x7301, 0x002b, 9].into_iter().enumerate() {
        board.write16(cpu.vbr + 0x100 + 2 * i as u32, word).unwrap();
    }
    cpu.set_sr(0);
    board.status(0);
    cpu.pc = alias;
    assert_lockstep_at_all_deadlines(&cpu, &board, 0);

    let mut blocks = BlockCache::default();
    board.refresh_direct_ram();
    blocks.run(&mut cpu, &mut board, 1000).unwrap();
    let decoded = blocks.boundary_rows();
    let laps = cpu.r[1];
    blocks.run(&mut cpu, &mut board, 1000).unwrap();
    assert!(decoded != 0 && cpu.r[1] > laps);
    assert_eq!(blocks.boundary_rows(), decoded);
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
fn a_branch_continues_in_the_mode_its_slot_selects() {
    // ADD #1,R2; ADD #1,R2; a branch there with LDS R1,FPSCR in the slot; NOP;
    // NOP; there: perhaps after another BRA and NOP: FMUL FR2,FR3;
    // LDS R4,FPSCR; FADD FR3,FR4; STS PR,R5; BRA back; NOP
    let body = [0xf322, 0x446a, 0xf430, 0x052a];
    // BSR, BRA, JSR @R6, JMP @R6, RTS, BSRF R6, BRAF R6; and JSR and JMP with
    // LDS R6,FPSCR.
    let there = CODE + 12;
    let branches = [
        (0xb002, 0x416a, 0),
        (0xa002, 0x416a, 0),
        (0x460b, 0x416a, there),
        (0x462b, 0x416a, there),
        (0x000b, 0x416a, 0),
        (0x0603, 0x416a, 4),
        (0x0623, 0x416a, 4),
        (0x460b, 0x466a, there),
        (0x462b, 0x466a, there),
    ];
    for ((branch, slot, register), trampoline) in branches
        .into_iter()
        .flat_map(|branch| [(branch, false), (branch, true)])
    {
        let mut words = vec![0x7201, 0x7201, branch, slot, 9, 9];
        if trampoline {
            words.extend([0xa002, 9, 9, 9]);
        }
        words.extend(body);
        words.extend([0xa000 | (0xffe - words.len() as u16), 9]);
        let (mut cpu, board) = program_at(CODE, &words);
        (cpu.r[6], cpu.pr) = (register, there);
        (cpu.fr[2], cpu.fr[3], cpu.fr[4]) = (0x3f80_0001, 0x3f80_0001, 0x3f80_0000);
        for (first, second) in [(0, 1), (1 << 19, 0), (1 << 21, 0x4_0001)] {
            (cpu.r[1], cpu.r[4]) = (first, second);
            assert_lockstep_at_all_deadlines(&cpu, &board, 0);
        }
        // All of that is decoded, so none of it stops the CPU while ahead.
        #[cfg(not(feature = "profile"))]
        {
            let mut board = board.clone();
            board.refresh_direct_ram();
            board.set_clock(true, 0);
            let cycles = BlockCache::default().run(&mut cpu, &mut board, 400);
            assert!(cycles.unwrap() >= 400);
        }
    }
}

#[test]
#[cfg(not(feature = "profile"))]
fn a_routine_called_in_two_rounding_modes_is_decoded_once_for_each() {
    // LDS R1,FPSCR; BSR routine; NOP; LDS R4,FPSCR; BSR routine; NOP; BRA
    // back; NOP; routine: FMUL FR2,FR3; RTS; NOP
    let words = [
        0x416a, 0xb005, 9, 0x446a, 0xb002, 9, 0xaff8, 9, 0xf322, 0x000b, 9,
    ];
    let (mut cpu, mut board) = program_at(CODE, &words);
    (cpu.r[1], cpu.r[4]) = (0, 1);
    let mut blocks = BlockCache::default();
    // A block that is interrupted by a deadline is resumed, not decoded.
    blocks.run(&mut cpu, &mut board, 2_000).unwrap();
    let decoded = blocks.boundary_rows();
    blocks.run(&mut cpu, &mut board, 2_000).unwrap();
    assert_eq!(blocks.boundary_rows(), decoded);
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

/// Run a loop at `CODE` for a few laps, and look for it where it starts.
fn lap_of(cpu: &mut Cpu, board: &mut Board, steps: u32) -> Option<crate::sh4::Lap> {
    for _ in 0..steps {
        cpu.step_decoded(board).unwrap();
    }
    while cpu.pc != CODE {
        cpu.step_decoded(board).unwrap();
    }
    board.lap(cpu, 348)
}

#[test]
fn a_timer_compared_as_a_float_is_left_to_stepping() {
    // FMOV.S @R1,FR0; FCMP/GT FR1,FR0; FLDI0 FR0; BT 0
    let (mut cpu, mut board) = program_at(CODE, &[0xf018, 0xf015, 0xf08d, 0x89fb]);
    let count = 100f32.to_bits();
    board.write32(TMU + 12, count).unwrap();
    board.write8(TMU + 4, 1).unwrap();
    cpu.r[1] = TMU + 12;
    cpu.fr[1] = count - 20;
    assert!(lap_of(&mut cpu, &mut board, 8).is_none());
}

#[test]
fn code_finds_a_timer_as_it_is_at_the_end_of_its_block() {
    // MOV.L @R7,R3; ADD #1,R1 a number of times; BRA self; NOP. The timer
    // counts every 16 cycles, and was updated 100 ago.
    for more in [0, 7, 40, 150] {
        let words = [&[0x6372][..], &vec![0x7101; more], &[0xaffe, 9]].concat();
        let mut board = board_with_timer(Some(0));
        for (at, word) in (CODE..).step_by(2).zip(words) {
            board.write16(at, word).unwrap();
        }
        board.write32(TMU + 12, 1000).unwrap();
        for threaded in [false, true] {
            let (mut cpu, mut board) = (program_at(CODE, &[]).0, board.clone());
            cpu.r[7] = TMU + 12;
            board.refresh_direct_ram();
            board.set_clock(false, 100);
            let cost = if threaded {
                BlockCache::default().run(&mut cpu, &mut board, 1).unwrap()
            } else {
                let mut cost = 0;
                while cost == 0 || cpu.in_block() > 0 {
                    board.note_step(&cpu, -(cost as i32));
                    cost += cpu.step_decoded(&mut board).unwrap();
                }
                cost
            };
            assert!(cost as usize > more, "a whole block");
            assert_eq!(cpu.r[3], 1000 - (100 + cost) / 16, "{more} {threaded}");
        }
    }
}

#[test]
fn a_loop_that_turns_to_another_timer_is_left_to_stepping() {
    // MOV.L @R1,R3; MOV R2,R1; CMP/HI R4,R3; MOV #0,R3; BT 0
    let (mut cpu, mut board) = program_at(CODE, &[0x6312, 0x6123, 0x3346, 0xe300, 0x89fa]);
    board.write32(TMU + 12, 1_000_000).unwrap();
    board.write16(TMU + 16, 4).unwrap();
    board.write32(TMU + 24, 1_000_000).unwrap();
    board.write8(TMU + 4, 3).unwrap();
    (cpu.r[1], cpu.r[2], cpu.r[4]) = (TMU + 12, TMU + 24, 999_980);
    cpu.set_sr(0x4000_0001);
    // The first lap reads the slow timer, and all others the fast one.
    assert!(lap_of(&mut cpu, &mut board, 0).is_none());
    assert!(lap_of(&mut cpu, &mut board, 5).is_some());
}

#[test]
fn a_loop_that_writes_to_its_page_no_longer_looks_ahead() {
    // CLRT; MOV.W R3,@R1; BT 12; MOV.W R4,@R1; BRA 0; NOP; 12: BRA 0; NOP
    let words = [8, 0x2131, 0x8902, 0x2141, 0xaffa, 9, 0xaff8, 9];
    let (mut cpu, mut board) = program_at(CODE, &words);
    // The branch is never taken, but what it leads to would decide its cost.
    (cpu.r[1], cpu.r[3], cpu.r[4]) = (CODE + 12, 9, 0xaff8);
    assert!(lap_of(&mut cpu, &mut board, 10).is_some());
    assert!(check_lap(&cpu, &board, 0).is_some());
}

#[test]
fn a_write_before_the_first_lap_loads_is_noticed() {
    // BF 4; NOP; 4: MOV.L @R1,R2; ADD #1,R2; MOV.L R2,@R1; BRA 0; NOP
    let words = [0x8b00, 9, 0x6212, 0x7201, 0x2122, 0xaff9, 9];
    let (mut cpu, mut board) = program_at(CODE, &words);
    cpu.r[1] = CODE + 64;
    let lap = lap_of(&mut cpu, &mut board, 10).unwrap();
    let place = lap.after(0).unwrap();
    assert_eq!(place, (0, 1));
    let stored = board.arrive(&mut cpu, &lap, place);
    assert!(board.untouched(&lap, &stored));
    board.write32(CODE + 64, 1000).unwrap();
    assert!(!board.untouched(&lap, &stored));
}
