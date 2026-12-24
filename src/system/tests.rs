use super::{Dreamcast, ENTRY};
use crate::board::ahead::{HELD, LOCKSTEP, PASSED};

const TABLE: u32 = ENTRY + 0x800;
const VECTORS: u32 = ENTRY + 0x1000;
const LOG: u32 = 0x8c10_0000;
const HANDLED: usize = 0x0f_0000;
const RAM: u32 = 0x8c0f_8000;

/// Stands for a size in the setup: send the store queue at this address.
const BURST: usize = 0;

#[derive(Clone, Copy)]
enum Loop {
    Short,
    ReadInSlot,
    Critical,
    /// Log only when the polled value changes, with the time from TCNT0.
    Wait,
    /// Wait until the polled timer has counted for a while, then log it.
    Timeout,
}

/// Store the setup values, then log `polled` between short delay loops. The
/// interrupt handler logs how far the program had got and acknowledges.
fn program(setup: &[(u32, u32, usize)], polled: u32, shape: Loop) -> Vec<u8> {
    // MOV.L @(1,PC),R14; BRA over the literal; NOP; NOP
    let mut code = vec![0xde01u16, 0xa003, 9, 9, TABLE as u16, (TABLE >> 16) as u16];
    let mut table = Vec::new();
    for &(addr, value, size) in setup {
        // MOV.L @R14+,R1; MOV.L @R14+,R2; MOV.x R2,@R1, or PREF @R1
        let access = match size {
            BURST => 0x0183,
            _ => 0x2120 | size.trailing_zeros() as u16,
        };
        code.extend([0x61e6, 0x62e6, access]);
        table.extend([addr, value]);
    }
    // R8 to R11 and R14 are ISTNRM, the polled address, the log, the handler's
    // count and TCR0; R6 and R7 are SR with interrupts blocked and open. SR
    // selects the bank of the last two, so load it before them.
    code.extend([0x68e6, 0x69e6, 0x6ae6, 0x62e6, 0x422e, 0x62e6, 0x420e]);
    code.extend([0xeb00, 0x66e6, 0x67e6, 0x6ee6]);
    table.extend([0xa05f_6900, polled, LOG, VECTORS, 0x7000_0000]);
    table.extend([0x7000_0000, 0x6000_0000, 0xffd8_0010]);
    // MOV #125,R12; SHLL2 R12; DT R12; BF: longer than a slice. Without the
    // shift, a fraction of one.
    let long = [0xec7du16, 0x4c08, 0x4c10, 0x8bfd];
    let short = [0xec7du16, 9, 0x4c10, 0x8bfd];
    code.push(0x470e);
    match shape {
        // MOV.L @R9,R13; MOV.L R13,@R10; BRA loop; ADD #4,R10
        Loop::Short => {
            code.extend(short);
            code.extend([0x6d92, 0x2ad2, 0xaff8, 0x7a04]);
        }
        // MOV.L R13,@R10; ADD #4,R10; BRA loop; MOV.L @R9,R13
        Loop::ReadInSlot => {
            code.extend(long);
            code.extend([0x2ad2, 0x7a04, 0xaff8, 0x6d92]);
        }
        // LDC R6,SR; delay; LDC R7,SR; delay; then as `Short`
        Loop::Critical => {
            code.push(0x460e);
            code.extend(long);
            code.push(0x470e);
            code.extend(long);
            code.extend([0x6d92, 0x2ad2, 0xaff2, 0x7a04]);
        }
        // MOV #0,R12; wait: MOV.L @R9,R13; CMP/EQ R12,R13; BT wait;
        // MOV R13,R12; MOV.L R13,@R10; ADD #4,R10; MOV R14,R1; ADD #-4,R1;
        // MOV.L @R1,R1; MOV.L R1,@R10; BRA wait; ADD #4,R10
        Loop::Wait => {
            code.extend([0xec00, 0x6d92, 0x3dc0, 0x89fc]);
            code.extend([0x6cd3, 0x2ad2, 0x7a04, 0x61e3, 0x71fc]);
            code.extend([0x6112, 0x2a12, 0xaff4, 0x7a04]);
        }
        // MOV.L @R9,R1; wait: MOV.L @R9,R2; MOV R1,R3; SUB R2,R3; MOV #100,R4;
        // SHLL2 R4; CMP/HI R4,R3; BF wait; MOV.L R3,@R10; ADD #4,R10; ADD R3,R12;
        // MOV.L R12,@R10; BRA loop; ADD #4,R10
        Loop::Timeout => {
            code.extend([
                0x6192, 0x6292, 0x6313, 0x3328, 0xe464, 0x4408, 0x3346, 0x8bf8,
            ]);
            code.extend([0x2a32, 0x7a04, 0x3c3c, 0x2ac2, 0xaff2, 0x7a04]);
        }
    }
    // ADD #1,R11; MOV.L R10,@R10; ADD #4,R10; MOV #-1,R15; MOV.L R15,@R8;
    // MOV #32,R15; MOV.W R15,@R14; MOV.L @(1,PC),R1; MOV.L R11,@R1; RTE; NOP
    let handler = [
        0x7b01u16,
        0x2aa2,
        0x7a04,
        0xefff,
        0x28f2,
        0xef20,
        0x2ef1,
        0xd102,
        0x21b2,
        0x002b,
        9,
        9,
        HANDLED as u16,
        0x8c00 | (HANDLED >> 16) as u16,
    ];
    let mut bytes = vec![0; 0x1700];
    let mut put = |at: u32, words: &[u16]| {
        for (i, word) in words.iter().enumerate() {
            let at = (at - ENTRY) as usize + i * 2;
            bytes[at..at + 2].copy_from_slice(&word.to_le_bytes());
        }
    };
    assert!(code.len() * 2 <= (TABLE - ENTRY) as usize);
    put(ENTRY, &code);
    let table: Vec<_> = table
        .iter()
        .flat_map(|&v| [v as u16, (v >> 16) as u16])
        .collect();
    put(TABLE, &table);
    put(VECTORS + 0x600, &handler);
    bytes
}

/// Run the same uneven requests with and without running ahead.
fn compare(name: &str, setup: &[(u32, u32, usize)], polled: u32, handles: bool) {
    PASSED.set(0);
    HELD.set(0);
    let shapes = [Loop::Short, Loop::ReadInSlot, Loop::Critical, Loop::Wait];
    compare_shapes(name, setup, polled, handles, &shapes);
    let waits_on_ram = polled >> 24 == 0x8c;
    assert!(
        cfg!(feature = "profile") || !waits_on_ram || HELD.get() > 100,
        "{name}: never held"
    );
}

fn compare_shapes(
    name: &str,
    setup: &[(u32, u32, usize)],
    polled: u32,
    handles: bool,
    shapes: &[Loop],
) {
    for &shape in shapes {
        let bytes = program(setup, polled, shape);
        let mut ahead = Dreamcast::from_program(&bytes).unwrap();
        let mut lockstep = ahead.clone();
        for (i, cycles) in [1_009u32, 40_507, 448, 1_300_003, 700_001]
            .into_iter()
            .enumerate()
        {
            ahead.run_cycles(cycles).unwrap();
            LOCKSTEP.set(true);
            let result = lockstep.run_cycles(cycles);
            LOCKSTEP.set(false);
            result.unwrap();
            assert_eq!(ahead.ticks(), lockstep.ticks(), "{name} {i}");
            assert!(ahead.ram() == lockstep.ram(), "{name} {i}: RAM");
            assert!(ahead.vram() == lockstep.vram(), "{name} {i}: VRAM");
        }
        assert!(
            ahead.save_state().unwrap() == lockstep.save_state().unwrap(),
            "{name}: state"
        );
        assert!(
            ahead.ram()[0x10_0000..0x18_0000].iter().any(|&b| b != 0),
            "{name}: nothing logged"
        );
        let handled = ahead.ram()[HANDLED..HANDLED + 4] != [0; 4];
        assert_eq!(handled, handles, "{name}: interrupts");
    }
    assert!(
        cfg!(feature = "profile") || PASSED.get() > 100,
        "{name}: never ahead"
    );
}

const TIMER: [(u32, u32, usize); 5] = [
    (0xffd0_0004, 0x1000, 2),
    (0xffd8_0008, 1_777, 4),
    (0xffd8_000c, 1_777, 4),
    (0xffd8_0010, 0x20, 2),
    (0xffd8_0004, 1, 1),
];
// RAM is outside the devices' clock, so what it holds is of no matter here.
const PROGRAM: u32 = ENTRY;

#[test]
fn running_ahead_keeps_timer_interrupts_on_their_instruction() {
    compare("timer", &TIMER, PROGRAM, true);
}

#[test]
fn waiting_for_ram_ends_when_an_interrupt_handler_or_a_device_writes_it() {
    compare("handler count", &TIMER, 0x8c00_0000 | HANDLED as u32, true);
    // A controller's reply, with its interrupt masked. Vertical blank
    // requests it, well into the wait.
    let maple = [
        (0xffd0_0004, 0, 2),
        (0xffd8_0010, 0, 2),
        (0xffd8_0004, 1, 1),
        (RAM, 0x8000_0000, 4),
        (RAM + 4, 0x0c0f_9000, 4),
        (RAM + 8, 0x2001, 4),
        (0xa05f_6c04, RAM & 0x1fff_ffff, 4),
        (0xa05f_6c14, 1, 4),
        (0xa05f_6c10, 1, 4),
    ];
    compare("maple reply", &maple, 0x8c0f_9000, false);
}

#[test]
fn running_ahead_stops_for_every_read_of_a_running_clock() {
    compare("timer count", &TIMER, 0xffd8_000c, true);
    // The other two, at the fastest and the slowest rate, and one at rest.
    for (i, mode) in [(1, 0), (2, 4), (2, 0), (1, 4)] {
        let at = 0xffd8_0008 + 12 * i;
        let setup = [
            (at, u32::MAX, 4),
            (at + 4, 0x7654_3210, 4),
            (at + 8, mode, 2),
            (0xffd8_0004, 1 << i, 1),
        ];
        compare("timer count", &setup, at + 4, false);
        compare("stopped timer", &setup[..3], at + 4, false);
    }
    compare("scanline", &[], 0xa05f_810c, false);
    compare("AICA interrupts", &[], 0xa070_28b8, false);
}

#[test]
fn waiting_for_a_timer_ends_on_the_same_instruction() {
    // While the first one interrupts, and starts again every 1,777 counts.
    for (i, mode) in [(0, 0), (1, 0), (1, 2), (2, 1)] {
        let at = 0xffd8_0008 + 12 * i;
        let count = [
            (0xffd8_0004, 0, 1),
            (at, u32::MAX, 4),
            (at + 4, 0x7654_3210, 4),
            (at + 8, mode, 2),
            (0xffd8_0004, 1 | 1 << i, 1),
        ];
        let setup = [&TIMER[..], if i == 0 { &[] } else { &count }].concat();
        compare_shapes("timeout", &setup, at + 4, true, &[Loop::Timeout]);
    }
    let held = HELD.get();
    assert!(cfg!(feature = "profile") || held > 100, "{held}");
}

#[test]
fn running_ahead_keeps_device_interrupts_on_their_instruction() {
    // Vertical blank and scanline, then a timed render.
    let video = [(0xa05f_6930, 0x3f, 4), (0xa05f_8014, 1, 4)];
    compare("video", &video, PROGRAM, true);
    // The same through the cached segment, which reaches the device at once.
    let cached = [
        (0xff00_001c, 5, 4),
        (0x805f_6930, 0x3f, 4),
        (0xa05f_8014, 1, 4),
    ];
    compare("cached segment", &cached, PROGRAM, true);
    // A polygon header, then the end of its list.
    let list_end = [
        (0xa05f_6930, 1 << 7, 4),
        (0xa05f_8144, 0x8000_0000, 4),
        (0xff00_0038, 0x10, 4),
        (0xe000_0000, 0x8000_0000, 4),
        (0xe000_0000, 0, BURST),
        (0xe000_0000, 0, 4),
        (0xe000_0000, 0, BURST),
    ];
    compare("TA list end", &list_end, PROGRAM, true);
    // One controller request, with its reply address and frame.
    let maple = [
        (0xa05f_6930, 1 << 12, 4),
        (RAM, 0x8000_0000, 4),
        (RAM + 4, 0x0c0f_9000, 4),
        (RAM + 8, 0x2001, 4),
        (0xa05f_6c04, RAM & 0x1fff_ffff, 4),
        (0xa05f_6c14, 1, 4),
        (0xa05f_6c18, 1, 4),
    ];
    compare("maple", &maple, PROGRAM, true);
    let sound_dma = [
        (0xa05f_6930, 1 << 15, 4),
        (0xa05f_7800, 0x0080_0000, 4),
        (0xa05f_7804, 0x0c01_0000, 4),
        (0xa05f_7808, 0x8000_4000, 4),
        (0xa05f_7814, 1, 4),
        (0xa05f_7818, 1, 4),
    ];
    compare("sound DMA", &sound_dma, PROGRAM, true);
}

#[test]
fn a_machine_whose_execution_panicked_is_unusable_until_reset() {
    // BRA to itself, with a NOP in the slot.
    let mut dc = Dreamcast::from_program(&[0xfe, 0xaf, 9, 0]).unwrap();
    let state = dc.save_state().unwrap();
    let mut break_worker: [fn(&mut Dreamcast); 2] = [
        |dc| dc.board.pvr.break_render(),
        |dc| dc.board.sound.break_worker(),
    ];
    // Work counters keep sound off its worker.
    let count = if cfg!(feature = "profile") { 1 } else { 2 };
    for break_worker in &mut break_worker[..count] {
        break_worker(&mut dc);
        let run = std::panic::AssertUnwindSafe(|| dc.run_field());
        assert!(std::panic::catch_unwind(run).is_err());
        assert!(dc.run_field().is_err());
        assert!(dc.run_cycles(1).is_err());
        assert!(dc.save_state().is_err());
        assert!(dc.restore_state(&state).is_err());
        // Asking for anything else must not panic, whatever the answer.
        dc.clone().drain_audio().for_each(drop);
        dc.reset();
        dc.run_field().unwrap();
        dc.restore_state(&state).unwrap();
        assert_eq!(dc.save_state().unwrap(), state);
    }
}

#[test]
fn waiting_for_a_timer_read_as_a_float_ends() {
    // TCNT0 = 100.0f, stops counting down the loop 20 counts later.
    let code: [u16; 16] = [
        0xd108, 0xd209, 0x2122, // MOV.L lit,R1; MOV.L lit,R2; MOV.L R2,@R1
        0xd309, 0x435a, 0xf10d, // MOV.L lit,R3; LDS R3,FPUL; FSTS FPUL,FR1
        0xd409, 0xe501, 0x2450, // MOV.L lit,R4; MOV #1,R5; MOV.B R5,@R4
        0xf018, 0xf015, 0xf08d, 0x89fb, // wait: FMOV.S @R1,FR0; FCMP/GT; FLDI0; BT
        0xaffe, 0x0009, 0x0009, // done: BRA done
    ];
    let start = 100f32.to_bits();
    let mut bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    // MOV.L @(d,PC) at offset 0 reads (0+4 & !3) + 4d, and so on.
    bytes.resize(48, 0);
    let mut put = |at: usize, v: u32| bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(36, 0xffd8_000c);
    put(40, start);
    put(44, start - 200);
    bytes.extend(0xffd8_0004u32.to_le_bytes());
    let word = |at: usize, reg: u16, target: usize| {
        0xd000 | reg << 8 | ((target - ((at + 4) & !3)) / 4) as u16
    };
    for (at, reg, target) in [(0, 1, 36), (2, 2, 40), (6, 3, 44), (12, 4, 48)] {
        bytes[at..at + 2].copy_from_slice(&word(at, reg, target).to_le_bytes());
    }
    let mut dc = Dreamcast::from_program(&bytes).unwrap();
    dc.run_cycles(3_800).unwrap();
    assert!(dc.pc() >= ENTRY + 26, "still waiting at {:x}", dc.pc());
}
