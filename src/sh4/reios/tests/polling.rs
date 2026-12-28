//! Loops that wait for the GD server are passed over like any other wait.
use crate::board::Board;
use crate::gdrom::tests::Image;
use crate::sh4::tests::check_lap;
use crate::sh4::{Bus, Cpu, Deadlines};

const CODE: u32 = 0x8c01_0000;
const VECTOR: u32 = 0x8c00_1006;
const PARAM: u32 = 0x8c03_0000;
const RESULT: u32 = PARAM + 32;
const DATA: u32 = 0x8c04_0000;

/// A guest that has asked for a sector by DMA, and runs the server and polls
/// it for as long as it is busy.
fn waiting() -> (Cpu, Board) {
    let image = Image::new();
    let mut board = Board::retail(image.gdi());
    // MOV #2,R7; MOV #0,R6; JSR @R13; NOP; MOV R8,R4; MOV R9,R5; MOV #0,R6;
    // JSR @R13; MOV #1,R7; CMP/EQ #1,R0; BT
    let words = [
        0xe702, 0xe600, 0x4d0b, 0x0009, 0x6483, 0x6593, 0xe600, 0x4d0b, 0xe701, 0x8801, 0x89f4,
    ];
    for (addr, word) in (CODE..).step_by(2).zip(words) {
        board.write16(addr, word).unwrap();
    }
    board.write16(VECTOR, 0x085b).unwrap();
    for (addr, word) in (PARAM..).step_by(4).zip([150, 1, DATA, 0]) {
        board.write32(addr, word).unwrap();
    }
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: VECTOR + 2,
        ..crate::sh4::Registers::default()
    });
    cpu.set_sr(0x4000_0000);
    cpu.r[4..8].copy_from_slice(&[0x11, PARAM, 0, 0]);
    board.bios(&mut cpu).unwrap();
    cpu.r[8] = cpu.r[0];
    cpu.r[9] = RESULT;
    cpu.r[13] = VECTOR;
    cpu.pc = CODE;
    (cpu, board)
}

fn step(cpu: &mut Cpu, board: &mut Board, count: usize) {
    for _ in 0..count {
        cpu.step_decoded(board).unwrap();
    }
}

#[test]
fn the_call_that_starts_a_command_is_not_passed_over() {
    let (cpu, board) = waiting();
    assert!(board.lap(&cpu, Deadlines::NEVER).is_none());
}

#[test]
fn a_loop_polling_a_busy_command_goes_as_stepping_does() {
    let (mut cpu, mut board) = waiting();
    step(&mut cpu, &mut board, 22);
    for _ in 0..11 {
        assert!(check_lap(&cpu, &board, Deadlines::NEVER).is_some_and(|laps| laps > 1_000_000));
        step(&mut cpu, &mut board, 1);
    }
}

#[test]
fn a_finished_command_ends_the_wait() {
    let (mut cpu, mut board) = waiting();
    step(&mut cpu, &mut board, 22);
    let lap = board.lap(&cpu, Deadlines::NEVER).unwrap();
    board.clock_bios(4095).unwrap();
    assert!(board.undisturbed(&lap, (1, 0)));
    board.clock_bios(1).unwrap();
    assert!(!board.undisturbed(&lap, (1, 0)));
    // The poll that is told so also takes the command off the server.
    assert!(board.lap(&cpu, Deadlines::NEVER).is_none());
    step(&mut cpu, &mut board, 11);
    assert_eq!((cpu.pc, cpu.r[0]), (CODE + 22, 2));
    assert_eq!(board.read32(RESULT + 8).unwrap(), 2048);
}

#[test]
fn a_timeout_may_be_left_in_registers_that_the_server_ignores() {
    // MOV.L @R10,R4; MOV #2,R7; MOV #0,R6; JSR @R13; MOV R4,R5; then either
    // MOV R8,R4; MOV R9,R5; MOV #0,R6; JSR @R13; MOV #1,R7, or that without
    // R4 or R5; MOV R0,R2; BRA; MOV #0,R0
    for (id, result, laps) in [(0x6483, 0x6593, 1_000_000), (9, 0x6593, 0), (0x6483, 9, 0)] {
        let (mut cpu, mut board) = waiting();
        let words = [
            0x64a2, 0xe702, 0xe600, 0x4d0b, 0x6543, id, result, 0xe600, 0x4d0b, 0xe701, 0x6203,
            0xaff3, 0xe000,
        ];
        for (addr, word) in (CODE..).step_by(2).zip(words) {
            board.write16(addr, word).unwrap();
        }
        // TMU channel 2, from a count that points to RAM, at P/4.
        cpu.r[10] = 0xffd8_0024;
        board.write32(cpu.r[10], 0x8c0f_fffc).unwrap();
        board.write8(0xffd8_0004, 4).unwrap();
        step(&mut cpu, &mut board, 26);
        while cpu.pc != CODE {
            step(&mut cpu, &mut board, 1);
        }
        let deadlines = Deadlines {
            next: 100,
            every: 448,
        };
        let sure = check_lap(&cpu, &board, deadlines).unwrap_or(0);
        assert!(if laps == 0 { sure < 100 } else { sure > 10_000 }, "{sure}");
    }
}
