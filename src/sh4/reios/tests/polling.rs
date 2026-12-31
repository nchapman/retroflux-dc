//! Loops that wait for the GD server are passed over like any other wait.
use crate::board::Board;
use crate::gdrom::tests::Image;
use crate::sh4::tests::check_lap;
use crate::sh4::{Bus, Cpu, Fault, reios::GdBus};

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
    assert!(board.lap(&cpu, 0).is_none());
}

#[test]
fn a_loop_polling_a_busy_command_goes_as_stepping_does() {
    let (mut cpu, mut board) = waiting();
    step(&mut cpu, &mut board, 22);
    for _ in 0..11 {
        assert!(check_lap(&cpu, &board, 0).is_some_and(|laps| laps > 1_000_000));
        step(&mut cpu, &mut board, 1);
    }
}

#[test]
fn a_finished_command_ends_the_wait() {
    let (mut cpu, mut board) = waiting();
    step(&mut cpu, &mut board, 22);
    let lap = board.lap(&cpu, 0).unwrap();
    board.clock_bios(4095, true).unwrap();
    assert!(board.undisturbed(&lap, 0));
    board.clock_bios(1, true).unwrap();
    assert!(!board.undisturbed(&lap, 0));
    // The poll that is told so also takes the command off the server.
    assert!(board.lap(&cpu, 0).is_none());
    step(&mut cpu, &mut board, 11);
    assert_eq!((cpu.pc, cpu.r[0]), (CODE + 22, 2));
    assert_eq!(board.read32(RESULT + 8).unwrap(), 2048);
}

#[test]
fn sectors_due_at_the_end_of_a_slice_wait_unless_another_device_is_due() {
    // One sector takes 4096 cycles.
    let left = 448;
    for other in [false, true] {
        let (mut cpu, mut board) = waiting();
        step(&mut cpu, &mut board, 22);
        board.clock_bios(4096 - left, true).unwrap();
        if other {
            // Just short of the first sample.
            board.advance(4500);
        }
        let mut slice = || {
            let dispatch = board.dispatches(left);
            board.clock_bios(left, dispatch).unwrap();
            board.advance_slice(left);
            board.read32(DATA).unwrap() != 0
        };
        assert_eq!(slice(), other);
        assert!(slice());
    }
}

#[test]
fn dma_reaches_memory_while_the_guest_is_in_user_mode() {
    let (mut cpu, mut board) = waiting();
    step(&mut cpu, &mut board, 22);
    board.status(0);
    assert_eq!(board.read32(DATA | 0xa000_0000), Err(Fault::Read));
    board.clock_bios(4096, true).unwrap();
    assert_eq!(board.read32(DATA | 0xa000_0000), Err(Fault::Read));
    board.status(0x4000_0000);
    let mut sector = [0; 2048];
    board.read_sector(150, &mut sector).unwrap();
    let written = (DATA..).step_by(4).take(512);
    let written: Vec<u8> = written
        .flat_map(|addr| board.read32(addr).unwrap().to_le_bytes())
        .collect();
    assert_eq!(written, sector);
}

#[test]
fn dma_does_not_wrap_at_the_end_of_ram() {
    let (_, mut board) = waiting();
    let start = board.read32(0x8c00_0000).unwrap();
    board.dma_write(0x0fff_fffc, &[0x5a; 8]).unwrap();
    assert_eq!(board.read32(0x8fff_fffc), Ok(0x5a5a_5a5a));
    assert_eq!(board.read32(0x8c00_0000), Ok(start));
}

/// Map the 4 KiB page at a P0 address to `phys`, as a miss handler would.
fn map(board: &mut Board, slot: u32, addr: u32, phys: u32) {
    for (register, value) in [
        (0xff00_0000, addr),
        (0xff00_0004, phys | 0x17e),
        (0xff00_0010, 1 | slot << 10),
    ] {
        board.write32(register, value).unwrap();
    }
    board.cache(0x0038, 0).unwrap();
}

/// Two reads into pages that are only mapped once they are missed.
#[test]
fn a_read_goes_on_where_a_missing_page_stopped_it() {
    const PAGES: u32 = 4;
    const FRAMES: u32 = 0x0c10_0000;
    for command in [0x10, 0x27] {
        let (mut cpu, mut board) = waiting();
        step(&mut cpu, &mut board, 22);
        board.clock_bios(4096, true).unwrap();
        step(&mut cpu, &mut board, 11);
        let call = |cpu: &mut Cpu, board: &mut Board, args: [u32; 4]| {
            cpu.pc = VECTOR + 2;
            cpu.r[4..8].copy_from_slice(&args);
            board.bios(cpu)
        };
        // Off by a word, so that sectors straddle pages.
        let dest = 0x0040_0004;
        let size = PAGES * 4096 - 2048;
        for (addr, word) in (PARAM..).step_by(4).zip([45150, size / 2048, dest, 0]) {
            board.write32(addr, word).unwrap();
        }
        call(&mut cpu, &mut board, [command, PARAM, 0, 0]).unwrap();
        let id = cpu.r[0];
        if command == 0x27 {
            call(&mut cpu, &mut board, [0, 0, 0, 2]).unwrap();
            board.write32(PARAM, dest).unwrap();
            board.write32(PARAM + 4, size).unwrap();
            call(&mut cpu, &mut board, [id, PARAM, 0, 12]).unwrap();
        }
        board.write32(0xff00_0010, 1).unwrap();
        for page in 0..PAGES {
            let missed = call(&mut cpu, &mut board, [0, 0, 0, 2]);
            assert_eq!(missed, Err(Fault::TlbWrite), "{command:x} page {page}");
            // Frames run backwards. A page replaces the one before it.
            let addr = board.read32(0xff00_000c).unwrap() & !0xfff;
            assert_eq!(addr, (dest & !0xfff) + page * 4096);
            map(&mut board, page & 1, addr, FRAMES - page * 4096);
        }
        call(&mut cpu, &mut board, [0, 0, 0, 2]).unwrap();
        call(&mut cpu, &mut board, [id, RESULT, 0, 1]).unwrap();
        assert_eq!(board.read32(RESULT + 8).unwrap(), size);
        let mut sector = [0; 2048];
        for at in (0..size).step_by(4) {
            if at % 2048 == 0 {
                board.read_sector(45150 + at / 2048, &mut sector).unwrap();
            }
            let from = dest + at - 0x0040_0000;
            let frame = 0x8000_0000 + FRAMES - (from & !0xfff) + (from & 0xfff);
            let word = &sector[at as usize % 2048..][..4];
            let got = board.read32(frame).unwrap().to_le_bytes();
            assert_eq!(got, word, "{command:x} byte {at}");
        }
    }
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
        let sure = check_lap(&cpu, &board, 348).unwrap_or(0);
        assert!(if laps == 0 { sure < 100 } else { sure > 10_000 }, "{sure}");
    }
}
