use super::{Dreamcast, ENTRY, SLICE};
use crate::board::ahead::{ANSWERED, ASKED, CARRIED, HELD, LOCKSTEP, PASSED, STOOD};
use crate::gdrom::tests::{Image, packet};
use crate::sh4::Bus;

const ROUTINES: u32 = ENTRY + 0x400;
const TABLE: u32 = ENTRY + 0x800;
const VECTORS: u32 = ENTRY + 0x1000;
const LOG: u32 = 0x8c10_0000;
const STACK: u32 = 0x8c0e_0000;
const HANDLED: usize = 0x0f_0000;
const RAM: u32 = 0x8c0f_8000;

/// Stands for a size in the setup: send the store queue at this address.
const BURST: usize = 0;

#[derive(Clone, Copy, Debug)]
enum Loop {
    Short,
    ReadInSlot,
    /// Read long after the start of a block.
    ReadLate,
    Critical,
    /// Log only when the polled value changes, with the time from TCNT0.
    Wait,
    /// The same, with interrupts blocked for a part of each lap.
    Guarded,
    /// Wait until the polled timer has counted for a while, then log it.
    Timeout,
    /// The same with calls, to get the time by a shift and a product.
    Scaled,
    /// The same with calls, to get it by divisions.
    Divided,
    /// Add to the polled word for ever.
    Count,
}

/// BSR from one address to another.
fn call(from: u32, to: u32) -> u16 {
    0xb000 | (to.wrapping_sub(from + 4) / 2) as u16 & 0xfff
}

/// What `Scaled` or `Divided` calls: where to read the timer that R9 points
/// to, subtract R4 from R5, and make R4 a time. Each leaves its result in R0.
fn routines(shape: Loop) -> (Vec<u16>, [u32; 3]) {
    // MOV #-1,R0; MOV.L @R9,R3; RTS; SUB R3,R0
    let mut code = vec![0xe0ff, 0x6392, 0x000b, 0x3038];
    let here = |code: &Vec<u16>| ROUTINES + 2 * code.len() as u32;
    let subtract = here(&code);
    // MOV R5,R0; RTS; SUB R4,R0
    code.extend([0x6053, 0x000b, 0x3048]);
    if !matches!(shape, Loop::Divided) {
        let scale = here(&code);
        // MOV #127,R0; MOV R4,R2; AND R4,R0; MOV #100,R5; MUL.L R5,R0;
        // MOV #-7,R3; SHLD R3,R2; STS MACL,R0; MUL.L R5,R2; SHLD R3,R0;
        // STS MACL,R2; RTS; ADD R2,R0
        code.extend([0xe07f, 0x6243, 0x2049, 0xe564, 0x0057, 0xe3f9, 0x423d]);
        code.extend([0x001a, 0x0257, 0x403d, 0x021a, 0x000b, 0x302c]);
        return (code, [ROUTINES, subtract, scale]);
    }
    // R1 / R0: TST R0,R0; MOV.L R2,@-R15; BT 0; MOV #0,R2; DIV0U; then
    // ROTCL R1; DIV1 R0,R2 for each bit; ROTCL R1; MOV R1,R0; RTS;
    // MOV.L @R15+,R2
    let divide = here(&code);
    code.extend([0x2008, 0x2f26, 0x8945, 0xe200, 0x0019]);
    code.extend([0x4124, 0x3204].repeat(32));
    code.extend([0x4124, 0x6013, 0x000b, 0x62f6]);
    // What is left of that: TST R0,R0; BT 0; MOV.L R3,@-R15; MOV #0,R3;
    // MOV.L R4,@-R15; MOV R0,R4; DIV0U; then ROTCL R1; DIV1 R4,R3 for each
    // bit; BF 1; MOV R3,R0; MOV.L @R15+,R4; RTS; MOV.L @R15+,R3;
    // 1: ADD R3,R0; MOV.L @R15+,R4; RTS; MOV.L @R15+,R3
    let remain = here(&code);
    code.extend([0x2008, 0x894d, 0x2f36, 0xe300, 0x2f46, 0x6403, 0x0019]);
    code.extend([0x4124, 0x3344].repeat(32));
    code.extend([0x8b03, 0x6033, 0x64f6, 0x000b, 0x63f6]);
    code.extend([0x303c, 0x64f6, 0x000b, 0x63f6]);
    // STS.L PR,@-R15; MOV R4,R1; MOV #100,R5; BSR divide; MOV R5,R0;
    // MOV R0,R1; SHLL2 R1, three times; SHLL R1; MOV R1,R3; BSR divide;
    // MOV R5,R0; MOV R4,R1; BSR remain; MOV R5,R0; LDS.L @R15+,PR; RTS;
    // ADD R3,R0
    let scale = here(&code);
    code.extend([0x4f22, 0x6143, 0xe564]);
    code.extend([call(here(&code), divide), 0x6053]);
    code.extend([0x6103, 0x4108, 0x4108, 0x4108, 0x4100, 0x6313]);
    code.extend([call(here(&code), divide), 0x6053, 0x6143]);
    code.extend([call(here(&code), remain), 0x6053, 0x4f26, 0x000b, 0x303c]);
    (code, [ROUTINES, subtract, scale])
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
    // R15 is the stack. R8 to R11 and R14 are ISTNRM, the polled address, the log, the handler's
    // count and TCR0; R6 and R7 are SR with interrupts blocked and open. SR
    // selects the bank of the last two, so load it before them.
    code.extend([
        0x6fe6, 0x68e6, 0x69e6, 0x6ae6, 0x62e6, 0x422e, 0x62e6, 0x420e,
    ]);
    code.extend([0xeb00, 0x66e6, 0x67e6, 0x6ee6]);
    table.extend([STACK, 0xa05f_6900, polled, LOG, VECTORS, 0x5000_0000]);
    table.extend([0x5000_0000, 0x4000_0000, 0xffd8_0010]);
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
        // ADD #1,R12, 120 times; MOV.L @R9,R13; MOV.L R13,@R10; BRA loop;
        // ADD #4,R10
        Loop::ReadLate => {
            code.extend([0x7c01; 120]);
            code.extend([0x6d92, 0x2ad2, 0xaf84, 0x7a04]);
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
        // MOV #0,R12; wait: LDC R6,SR; NOP, 40 times; MOV.L @R9,R13;
        // LDC R7,SR; CMP/EQ R12,R13; BT wait; then as `Wait`
        Loop::Guarded => {
            code.extend([0xec00, 0x460e]);
            code.extend([9; 40]);
            code.extend([0x6d92, 0x470e, 0x3dc0, 0x8900 | (-46i8 as u8 as u16)]);
            code.extend([0x6cd3, 0x2ad2, 0x7a04, 0x61e3, 0x71fc, 0x6112, 0x2a12]);
            code.extend([0xa000 | (-54i16 as u16 & 0xfff), 0x7a04]);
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
        // MOV.L @R9,R1; ADD #4,R1; MOV.L R1,@R9; BRA loop; NOP
        Loop::Count => code.extend([0x6192, 0x7104, 0x2912, 0xaffb, 9]),
        // BSR read; NOP; MOV R0,R12; wait: BSR read; NOP; MOV R0,R5;
        // BSR subtract; MOV R12,R4; BSR scale; MOV R0,R4; MOV #120,R2;
        // SHLL2 R2; CMP/HI R2,R0; BF wait; MOV.L R0,@R10; BRA loop; ADD #4,R10
        Loop::Scaled | Loop::Divided => {
            let (routines, [read, subtract, scale]) = routines(shape);
            let here = |code: &Vec<u16>| ENTRY + 2 * code.len() as u32;
            code.extend([call(here(&code), read), 9, 0x6c03]);
            code.extend([call(here(&code), read), 9, 0x6503]);
            code.extend([call(here(&code), subtract), 0x64c3]);
            code.extend([call(here(&code), scale), 0x6403, 0xe278, 0x4208]);
            code.extend([0x3026, 0x8bf4, 0x2a02, 0xafee, 0x7a04]);
            assert!(here(&code) <= ROUTINES);
            code.resize((ROUTINES - ENTRY) as usize / 2, 9);
            code.extend(routines);
        }
    }
    // ADD #1,R11; MOV.L R10,@R10; ADD #4,R10; MOV #-1,R2; MOV.L R2,@R8;
    // MOV #32,R2; MOV.W R2,@R14; MOV.L @(1,PC),R1; MOV.L R11,@R1; RTE; NOP
    let handler = [
        0x7b01u16,
        0x2aa2,
        0x7a04,
        0xe2ff,
        0x2822,
        0xe220,
        0x2e21,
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
    let shapes = [
        Loop::Short,
        Loop::ReadInSlot,
        Loop::ReadLate,
        Loop::Critical,
        Loop::Wait,
    ];
    compare_shapes(name, setup, polled, handles, &shapes);
    let waits_on_ram = polled >> 24 == 0x8c;
    assert!(
        cfg!(feature = "profile") || !waits_on_ram || HELD.get() > 100,
        "{name}: never held"
    );
}

/// Run a machine with and without running ahead.
fn compare_machine(name: &str, mut ahead: Dreamcast, handles: bool) {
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

fn compare_shapes(
    name: &str,
    setup: &[(u32, u32, usize)],
    polled: u32,
    handles: bool,
    shapes: &[Loop],
) {
    for &shape in shapes {
        let bytes = program(setup, polled, shape);
        compare_machine(name, Dreamcast::from_program(&bytes).unwrap(), handles);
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
fn a_wait_that_blocks_interrupts_for_a_while_takes_them_where_it_did() {
    PASSED.set(0);
    HELD.set(0);
    let polled = 0x8c00_0000 | HANDLED as u32;
    compare_shapes("guarded", &TIMER, polled, true, &[Loop::Guarded]);
    assert!(cfg!(feature = "profile") || HELD.get() > 100);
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
fn a_request_is_sent_as_a_loop_has_left_it_by_vertical_blank() {
    // The loop moves the address for the reply until then.
    let maple = [
        (RAM, 0x8000_0000, 4),
        (RAM + 4, LOG & 0x1fff_ffff, 4),
        (RAM + 8, 0x2001, 4),
        (0xa05f_6c04, RAM & 0x1fff_ffff, 4),
        (0xa05f_6c14, 1, 4),
        (0xa05f_6c10, 1, 4),
    ];
    HELD.set(0);
    compare_shapes("maple request", &maple, RAM + 4, false, &[Loop::Count]);
    assert!(cfg!(feature = "profile") || HELD.get() > 10);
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
    compare("AICA interrupts", &[], 0xa070_28b8, false);
}

/// Have a sound program count in a word every few samples.
fn counting_sound() -> Vec<(u32, u32, usize)> {
    let counts = [
        0xe3a0_0c01, // MOV R0,#256
        0xe3a0_2b02, // wait: MOV R2,#2048
        0xe252_2001, // SUBS R2,R2,#1
        0x1aff_fffd, // BNE the last
        0xe281_1001, // ADD R1,R1,#1
        0xe580_1000, // STR R1,[R0]
        0xeaff_fff9, // B wait
    ];
    let at = (0xa080_0000..).step_by(4);
    let mut sound: Vec<_> = at.zip(counts).map(|(at, op)| (at, op, 4)).collect();
    sound.push((0xa070_2c00, 0, 4));
    sound
}

#[test]
fn waiting_for_a_device_ends_on_the_same_instruction() {
    // The scanline, vertical blank, and a word that the sound program counts
    // in after every few samples.
    let sound = counting_sound();
    for (name, setup, polled) in [
        ("scanline", &[][..], 0xa05f_810c),
        ("events", &[], 0xa05f_6900),
        ("sound memory", &sound, 0xa080_0100),
    ] {
        compare(name, setup, polled, false);
        HELD.set(0);
        compare_shapes(name, setup, polled, false, &[Loop::Wait]);
        let held = HELD.get();
        assert!(cfg!(feature = "profile") || held > 100, "{name}: {held}");
    }
}

#[test]
fn waiting_for_sound_on_another_thread_ends_on_the_same_instruction() {
    // Only within a field does the sound hardware run on another thread.
    for polled in [0xa080_0100, 0xa05f_6900] {
        HELD.set(0);
        let bytes = program(&counting_sound(), polled, Loop::Wait);
        let mut ahead = Dreamcast::from_program(&bytes).unwrap();
        let mut lockstep = ahead.clone();
        for field in 0..6 {
            ahead.run_field().unwrap();
            LOCKSTEP.set(true);
            let result = lockstep.run_field();
            LOCKSTEP.set(false);
            result.unwrap();
            assert!(
                ahead.save_state().unwrap() == lockstep.save_state().unwrap(),
                "{polled:x}: field {field}"
            );
        }
        let held = HELD.get();
        assert!(
            cfg!(feature = "profile") || held > 100,
            "{polled:x}: {held}"
        );
    }
}

#[test]
fn loading_a_timer_stops_the_cpu_in_a_slot_but_not_elsewhere() {
    PASSED.set(0);
    ASKED.set(0);
    let shapes = [Loop::Short, Loop::ReadLate, Loop::Critical, Loop::Timeout];
    compare_shapes("timer count", &TIMER, 0xffd8_000c, true, &shapes);
    assert_eq!(ASKED.get(), 0);
    PASSED.set(0);
    compare_shapes("in a slot", &TIMER, 0xffd8_000c, true, &[Loop::ReadInSlot]);
    assert!(cfg!(feature = "profile") || ASKED.get() > 100);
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
        for shape in [Loop::Timeout, Loop::Scaled, Loop::Divided] {
            CARRIED.set(0);
            compare_shapes("timeout", &setup, at + 4, true, &[shape]);
            let carried = CARRIED.get();
            // Of 2,041,968 cycles. A lap reads the timer as it is at the end
            // of the block, so the count changes from lap to lap, not only at
            // deadlines. The faster it runs, the sooner a quotient changes
            // the way through the remainder. Looking for such a loop does not
            // pay, so it is only tried now and then.
            let least = match (shape, mode) {
                (Loop::Divided, 0) => 10_000,
                (Loop::Divided, 1) => 50_000,
                (Loop::Divided, _) => 400_000,
                (Loop::Scaled, 0) => 400_000,
                _ => 800_000,
            };
            assert!(
                cfg!(feature = "profile") || carried > least,
                "{i} {mode} {shape:?}: {carried}"
            );
        }
    }
}

#[test]
fn waiting_goes_on_while_the_drive_fills_memory() {
    const TARGET: u32 = 0x0c08_0000;
    // A burst at the speed of the drive, and the rest at that of the bus.
    const LENGTH: u32 = 6 * 2048;
    let image = Image::new();
    let last = 0x8000_0000 | (TARGET + LENGTH - 4);
    // On the last word that arrives, without interrupts that would end the
    // wait before, and on a timer meanwhile.
    let quiet = [(0xffd8_0010, 0, 2), (0xffd8_0004, 1, 1)];
    for (shape, polled, setup) in [
        (Loop::Wait, last, &quiet[..]),
        (Loop::Timeout, 0xffd8_000c, &TIMER),
        (Loop::Divided, 0xffd8_000c, &TIMER),
    ] {
        let mut machine = Dreamcast::from_program(&program(setup, polled, shape)).unwrap();
        machine.board.drive = image.gdi();
        let drive = &mut machine.board.drive;
        drive.write(0x7084, 1, 1);
        packet(drive, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 6]);
        let start = [
            (0x7404, TARGET),
            (0x7408, LENGTH),
            (0x740c, 1),
            (0x7414, 1),
            (0x7418, 1),
        ];
        for (register, value) in start {
            drive.write(register, 4, value);
        }
        assert!(drive.dma_active());
        HELD.set(0);
        let waits_on_ram = matches!(shape, Loop::Wait);
        compare_machine("drive", machine, !waits_on_ram);
        assert!(
            cfg!(feature = "profile") || !waits_on_ram || HELD.get() > 100,
            "{}",
            HELD.get()
        );
    }
}

/// Generated code logs the same, if not at the same time. `ahead` is whether
/// it gets answers from the disc server without the devices.
fn compare_recompiled(machine: &Dreamcast, ahead: bool) {
    let [mut interpreted, mut generated] = [machine.clone(), machine.clone()];
    if !generated.recompile(true) {
        return;
    }
    ANSWERED.set(0);
    generated.run_cycles(200_000).unwrap();
    assert_eq!(ANSWERED.get() > 1_000, ahead);
    interpreted.run_cycles(200_000).unwrap();
    let logs = [&interpreted, &generated].map(|m| m.ram()[0x10_0000..].as_chunks::<4>().0);
    let both = |&i: &usize| logs.iter().all(|log| log[i] != [0; 4]);
    let logged = (0..logs[0].len()).take_while(both).count();
    assert!(logged > 1_000, "{logged}");
    assert!(logs[0][..logged] == logs[1][..logged]);
}

#[test]
fn asking_the_disc_server_about_nothing_does_not_wait_for_the_devices() {
    const VECTOR: u32 = 0x8c00_1006;
    // MOV #0,R4; MOV R9,R5; MOV #0,R6; JSR @R13; MOV #1,R7; ADD R0,R8;
    // ADD #1,R8; MOV.L R8,@R10; BRA back; ADD #4,R10
    let code = [
        0xe400u16, 0x6593, 0xe600, 0x4d0b, 0xe701, 0x380c, 0x7801, 0x2a82, 0xaff6, 0x7a04,
    ];
    let image = Image::new();
    // The answer goes to RAM, to no longword, to VRAM and to a register.
    for (to, ahead) in [
        (RAM, true),
        (RAM + 2, false),
        (0xa500_0000, false),
        (0xa05f_6920, false),
    ] {
        let mut machine = Dreamcast::power_on(image.gdi(), [0; 32]);
        for (addr, word) in (ENTRY..).step_by(2).zip(code) {
            machine.board.write16(addr, word).unwrap();
        }
        machine.board.write16(VECTOR, 0x085b).unwrap();
        let cpu = &mut machine.cpu;
        cpu.pc = ENTRY;
        cpu.set_general([(8, 0), (9, to), (10, LOG), (13, VECTOR), (15, STACK)]);
        compare_recompiled(&machine, ahead);
        ANSWERED.set(0);
        compare_machine("server", machine, false);
        let answered = ANSWERED.get();
        assert!(
            cfg!(feature = "profile") || (answered > 1_000) == ahead,
            "{to:x}: {answered}"
        );
    }
}

#[test]
fn waiting_for_the_disc_with_a_timeout_ends_on_the_same_instruction() {
    const VECTOR: u32 = 0x8c00_1006;
    const COUNT: u32 = 0xffd8_000c;
    // MOV.L @(1,PC),R14; BRA over the literal; NOP; NOP
    let mut code = vec![0xde01u16, 0xa003, 9, 9, TABLE as u16, (TABLE >> 16) as u16];
    // R8 to R13 from the table; MOV #1,R0; MOV.B R0,@R9 starts the timer.
    code.extend([
        0x68e6, 0x69e6, 0x6ae6, 0x6be6, 0x6ce6, 0x6de6, 0xe001, 0x2900,
    ]);
    // again: MOV #17,R4; MOV R12,R5; MOV #0,R6; JSR @R13; MOV #0,R7;
    // MOV R0,R14; MOV.L @R8,R3
    code.extend([0xe411, 0x65c3, 0xe600, 0x4d0b, 0xe700, 0x6e03, 0x6382]);
    // wait: MOV.L @R8,R2; MOV R3,R1; SUB R2,R1; MOV R1,R4; MOV #0,R6;
    // JSR @R13; MOV #2,R7; MOV R14,R4; MOV R11,R5; JSR @R13; MOV #1,R7;
    // CMP/EQ #1,R0; BT wait
    code.extend([0x6282, 0x6133, 0x3128, 0x6413, 0xe600, 0x4d0b, 0xe702]);
    code.extend([0x64e3, 0x65b3, 0x4d0b, 0xe701, 0x8801, 0x89f2]);
    // MOV.L R1,@R10; ADD #4,R10; MOV.L R0,@R10; BRA again; ADD #4,R10
    code.extend([0x2a12, 0x7a04, 0x2a02, 0xafe7, 0x7a04]);
    let table = [COUNT, 0xffd8_0004, LOG, 0x8c0f_8020, 0x8c0f_8000, VECTOR];
    let image = Image::new();
    let mut machine = Dreamcast::power_on(image.gdi(), [0; 32]);
    let board = &mut machine.board;
    for (addr, word) in (ENTRY..).step_by(2).zip(code) {
        board.write16(addr, word).unwrap();
    }
    for (addr, word) in (TABLE..).step_by(4).zip(table) {
        board.write32(addr, word).unwrap();
    }
    board.write16(VECTOR, 0x085b).unwrap();
    machine.cpu.pc = ENTRY;
    // Many short reads, then a slow one in two parts, to where nothing else is.
    for sectors in [5, 8] {
        let mut machine = machine.clone();
        for (addr, word) in (0x8c0f_8000..)
            .step_by(4)
            .zip([45150, sectors, 0x8c08_0000, 0])
        {
            machine.board.write32(addr, word).unwrap();
        }
        CARRIED.set(0);
        compare_machine("disc", machine, false);
        // 736,779 of 2,041,968 cycles in the shorter case. Every other wait
        // here is about to end, so looking fails and pauses often.
        let carried = CARRIED.get();
        assert!(cfg!(feature = "profile") || carried > 700_000, "{carried}");
    }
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

/// Counts at `ENTRY + 20` forever, by the immediate of the second word.
#[cfg(test)]
pub(super) fn counter() -> Dreamcast {
    // MOVA +20,R0; ADD #1,R1; MOV.L R1,@R0; BRA to the ADD; NOP.
    let words = [0xc704u16, 0x7101, 0x2012, 0xaffc, 9];
    let program: Vec<u8> = words.iter().flat_map(|op| op.to_le_bytes()).collect();
    Dreamcast::from_program(&program).unwrap()
}

#[cfg(test)]
fn count_after(dc: &mut Dreamcast, cycles: u32) -> u32 {
    let before = dc.board.read32(ENTRY + 20).unwrap();
    dc.run_cycles(cycles).unwrap();
    dc.board.read32(ENTRY + 20).unwrap() - before
}

#[test]
fn generated_code_is_charged_about_as_much_as_interpreted_code() {
    let (mut interpreted, mut compiled) = (counter(), counter());
    if !compiled.recompile(true) {
        return;
    }
    let expected = count_after(&mut interpreted, 1_000_000);
    let count = count_after(&mut compiled, 1_000_000);
    assert!(expected > 100_000);
    assert!(
        count.abs_diff(expected) < expected / 4,
        "{count} {expected}"
    );
}

#[derive(Clone, Copy)]
enum Mode {
    Direct,
    Translates,
    User,
}

/// Code that translates addresses or has no privilege runs in decoded blocks,
/// all other in generated ones. Each has to see what the other has overwritten.
#[test]
fn code_that_the_other_engine_overwrites_runs_as_it_is_now() {
    const ROUTINE: u32 = ENTRY + 0x4000;
    const PATCH: u32 = ENTRY + 0x100;
    // JSR @R3; NOP; MOV.L R1,@R0; BRA back; NOP
    let calls = [0x430bu16, 9, 0x2012, 0xaffb, 9];
    // MOV.W R2,@R4; BRA back; NOP
    let patches = [0x2421u16, 0xaffd, 9];
    // RTS; ADD #1,R1
    let routine = [0x000bu16, 0x7101];
    let mut dc = counter();
    if !dc.recompile(true) {
        return;
    }
    for (at, words) in [
        (ENTRY, &calls[..]),
        (PATCH, &patches[..]),
        (ROUTINE, &routine[..]),
    ] {
        for (at, &word) in (at..).step_by(2).zip(words) {
            dc.board.write16(at, word).unwrap();
        }
    }
    let run = |dc: &mut Dreamcast, pc: u32, mode: Mode, add: u32| {
        let translates = matches!(mode, Mode::Translates);
        dc.board.write32(0xff00_0010, translates.into()).unwrap();
        let user = matches!(mode, Mode::User);
        let sr = if user { 0 } else { 0x4000_0000 };
        dc.cpu.set_sr(sr);
        dc.board.status(sr);
        // Without privilege there is only the lower half.
        let place = |at: u32| if user { at & 0x1fff_ffff } else { at };
        dc.cpu.pc = place(pc);
        dc.cpu.set_general([
            (0, place(LOG)),
            (1, 0),
            (2, 0x7100 | add),
            (3, place(ROUTINE)),
            (4, place(ROUTINE + 2)),
            (15, place(STACK)),
        ]);
        dc.run_cycles(20_000).unwrap();
        // Registers and the log are out of reach without privilege.
        dc.board.status(0x4000_0000);
        dc.board.read32(LOG).unwrap()
    };
    let mut amounts = [1, 7, 11, 13, 17, 19, 23, 29, 31].into_iter();
    let mut add = amounts.next().unwrap();
    for (mode, other) in [
        (Mode::Direct, Mode::Translates),
        (Mode::Translates, Mode::Direct),
        (Mode::Direct, Mode::User),
        (Mode::User, Mode::Direct),
    ] {
        let count = run(&mut dc, ENTRY, mode, add);
        assert!(count > 0 && count.is_multiple_of(add), "{count} by {add}");
        add = amounts.next().unwrap();
        run(&mut dc, PATCH, other, add);
        let count = run(&mut dc, ENTRY, mode, add);
        assert!(count > 0 && count.is_multiple_of(add), "{count} by {add}");
    }
    // Both had their turn.
    assert!(cfg!(feature = "profile") || dc.blocks.boundary_rows() > 0);
}

#[test]
fn generated_code_goes_when_a_state_replaces_it() {
    let mut dc = counter();
    if !dc.recompile(true) {
        return;
    }
    let state = dc.save_state().unwrap();
    let expected = count_after(&mut dc, 100_000);
    dc.board.write16(ENTRY + 2, 0x7102).unwrap();
    let doubled = count_after(&mut dc, 100_000);
    assert!(doubled.abs_diff(2 * expected) < 40, "{doubled} {expected}");
    dc.restore_state(&state).unwrap();
    assert_eq!(count_after(&mut dc, 100_000), expected);
}

#[test]
fn a_loaded_state_goes_on_as_the_machine_that_saved_it() {
    let mut dc = counter();
    if !dc.recompile(true) {
        return;
    }
    dc.run_cycles(12_345).unwrap();
    let state = dc.save_state().unwrap();
    dc.run_cycles(1_000_000).unwrap();
    let mut other = counter();
    other.recompile(true);
    other.restore_state(&state).unwrap();
    other.run_cycles(1_000_000).unwrap();
    assert!(other.save_state().unwrap() == dc.save_state().unwrap());
}

#[test]
fn a_loaded_state_treats_changed_constants_as_the_saving_machine_does() {
    // MOV.L @(12,PC),R1; ADD #1,R1; MOVA the same,R0; MOV.L R1,@R0; BRA.
    let one = [0xd103u16, 0x7101, 0xc702, 0x2012, 0xaffa, 9, 9, 9, 0, 0];
    // The same with the store in a block of its own.
    let two = [
        0xd104, 0x7101, 0xa001, 9, 9, 0xc702, 0x2012, 0xaff7, 9, 9, 0, 0,
    ];
    for words in [&one[..], &two] {
        let constant = ENTRY + 2 * words.len() as u32 - 4;
        let program: Vec<u8> = words.iter().flat_map(|op| op.to_le_bytes()).collect();
        let mut dc = Dreamcast::from_program(&program).unwrap();
        if !dc.recompile(true) {
            return;
        }
        dc.run_cycles(12_345).unwrap();
        assert!(dc.board.read32(constant).unwrap() > 500);
        let mut other = Dreamcast::from_program(&program).unwrap();
        other.recompile(true);
        other.restore_state(&dc.save_state().unwrap()).unwrap();
        for cycles in [1, 10, 100, 1_000, 100_000] {
            dc.run_cycles(cycles).unwrap();
            other.run_cycles(cycles).unwrap();
            assert!(
                other.save_state().unwrap() == dc.save_state().unwrap(),
                "{constant:#x} {cycles}"
            );
        }
    }
}

#[test]
fn the_cpu_can_change_while_a_program_runs() {
    let mut dc = counter();
    for on in [true, false, true, false] {
        // Code changes while the other one does not look.
        dc.board.write16(ENTRY + 2, 0x7101).unwrap();
        let once = count_after(&mut dc, 50_000);
        dc.recompile(on);
        dc.board.write16(ENTRY + 2, 0x7103).unwrap();
        let thrice = count_after(&mut dc, 50_000);
        assert!(thrice > 2 * once, "{on}: {once} {thrice}");
    }
}

/// Generated code does not mark its pages as the interpreter does.
#[test]
fn generated_code_that_waits_for_ram_is_passed_over() {
    // MOVA +20,R0; MOV R0,R8; wait: MOV.L @R8,R0; TST R0,R0; BT wait
    let mut dc = counter();
    for (addr, op) in (ENTRY..)
        .step_by(2)
        .zip([0xc704, 0x6803, 0x6082, 0x2008, 0x89fc])
    {
        dc.board.write16(addr, op).unwrap();
    }
    dc.board.write32(ENTRY + 20, 0).unwrap();
    if !dc.recompile(true) {
        return;
    }
    CARRIED.set(0);
    dc.run_cycles(2_000_000).unwrap();
    let carried = CARRIED.get();
    assert!(carried > 1_000_000, "{carried}");
}

const COUNTER: u32 = 0xffd8_000c;
/// Where a transfer of so many bytes ends.
const LAST: u32 = 0x8c08_0000 + SIX_SECTORS - 4;
const SIX_SECTORS: u32 = 6 * 2048;

/// Goes around the instructions with R9 at a timer that runs, R10 at the log,
/// R11 at another word of RAM and interrupts open. `None` if this host cannot
/// generate code.
fn around(lap: &[u16]) -> Option<Dreamcast> {
    // MOV.L @R14+ to R0, R1, R2, R9, R10, R11 and R12; MOV.B R1,@R2
    // starts the timer; LDC R0,SR changes banks
    let mut code = vec![0x60e6u16, 0x61e6, 0x62e6, 0x69e6, 0x6ae6, 0x6be6, 0x6ce6];
    code.extend([0x2210, 0x400e]);
    code.extend(lap);
    // BRA to the first; NOP. Then BRA to itself; NOP.
    code.extend([0xa000 | (0xffe - lap.len() as u16) & 0xfff, 9, 0xaffe, 9]);
    let bytes: Vec<u8> = code.iter().flat_map(|op| op.to_le_bytes()).collect();
    let mut dc = Dreamcast::from_program(&bytes).unwrap();
    let table = [
        0x4000_0000,
        1,
        0xffd8_0004,
        COUNTER,
        LOG,
        LAST,
        u32::MAX - 300_000,
    ];
    for (addr, word) in (TABLE..).step_by(4).zip(table) {
        dc.board.write32(addr, word).unwrap();
    }
    dc.cpu.set_general([(14, TABLE), (15, STACK)]);
    STOOD.set(0);
    dc.recompile(true).then_some(dc)
}

/// MOV.L @R9,R1; MOV.L @R9,R2; SUB R2,R1; MOV.L R1,@R10
const TIMED_LAP: [u16; 4] = [0x6192, 0x6292, 0x3128, 0x2a12];

/// The instructions and then so many that do nothing.
fn padded(lap: &[u16], by: usize) -> Vec<u16> {
    [lap, &vec![9; by]].concat()
}

#[test]
fn time_passes_at_once_where_code_only_measures_it() {
    let Some(mut dc) = around(&padded(&TIMED_LAP, 300)) else {
        return;
    };
    dc.run_cycles(2_000_000).unwrap();
    assert!(STOOD.get() > 50, "{}", STOOD.get());
    // One count in 16 cycles, as if it had run all along.
    let counted = u32::MAX - dc.board.read32(COUNTER).unwrap();
    assert!((124_000..=125_100).contains(&counted), "{counted}");
}

#[test]
fn fields_end_on_time_where_time_passes_at_once() {
    let Some(mut dc) = around(&padded(&TIMED_LAP, 300)) else {
        return;
    };
    let mut interpreted = around(&padded(&TIMED_LAP, 300)).unwrap();
    interpreted.recompile(false);
    for _ in 0..3 {
        let [left, expected] = [&mut dc, &mut interpreted].map(|dc| {
            dc.run_field().unwrap();
            dc.board.read32(COUNTER).unwrap()
        });
        assert!(left.abs_diff(expected) < 200, "{left} {expected}");
    }
    assert!(STOOD.get() > 50, "{}", STOOD.get());
}

#[test]
fn time_does_not_pass_at_once_where_code_gets_on() {
    // ADD #1,R3 or, in memory, MOV.L @R11,R3; ADD #1,R3; MOV.L R3,@R11
    // and MOV #0,R3
    for on in [&[0x7301u16][..], &[0x63b2, 0x7301, 0x2b32, 0xe300]] {
        let Some(mut dc) = around(&padded(&[&TIMED_LAP, on].concat(), 300)) else {
            return;
        };
        dc.run_cycles(2_000_000).unwrap();
        assert_eq!(STOOD.get(), 0);
    }
}

#[test]
fn code_that_gets_on_once_it_is_time_is_not_held_up() {
    // MOV.L @R9,R2; CMP/HI R2,R12; BF over ADD #1,R3; MOV R3,R0;
    // CMP/EQ #100,R0; MOV.L R2,@R10; BT over the branch back.
    let mut lap = vec![9; 300];
    lap.extend([
        0x6292, 0x3c26, 0x8b00, 0x7301, 0x6033, 0x8864, 0x2a22, 0x8901,
    ]);
    let Some(mut dc) = around(&lap) else {
        return;
    };
    dc.run_cycles(8_000_000).unwrap();
    assert!(STOOD.get() > 50, "{}", STOOD.get());
    let counted = u32::MAX - dc.board.read32(LOG).unwrap();
    // 100 times around take up to 2,000 counts.
    assert!((300_000..305_000).contains(&counted), "{counted}");
}

#[test]
fn a_handler_that_reads_the_clock_does_not_hold_up_other_code() {
    // LDC R8,VBR; MOV.L @R9,R2; MOV.L R2,@R10; CMP/HI R2,R12; BT over what
    // follows: MOV #3,R3; SHLL8 R3; DT R3; MOV.L R3,@R11; BF to that.
    let lap = [
        0x482e, 0x6292, 0x2a22, 0x3c26, 0x8906, 0xe303, 0x4318, 0x4310, 0x2b32, 0x8bfc,
    ];
    let Some(mut dc) = around(&lap) else {
        return;
    };
    // MOV.L @R9,R6; MOV #32,R0; MOV.W R0,@R13; RTE; NOP
    for (at, op) in (VECTORS + 0x600..)
        .step_by(2)
        .zip([0x6692, 0xe020, 0x2d01, 0x002b, 9])
    {
        dc.board.write16(at, op).unwrap();
    }
    dc.cpu.set_general([(8, VECTORS), (13, 0xffd8_001c)]);
    // Two timers, and an interrupt from the other every 48,000 cycles.
    dc.board.write32(TABLE + 4, 3).unwrap();
    dc.board.write32(0xffd8_0014, 3_000).unwrap();
    dc.board.write32(0xffd8_0018, 3_000).unwrap();
    dc.board.write16(0xffd8_001c, 0x20).unwrap();
    dc.board.write16(0xffd0_0004, 0x0f00).unwrap();
    dc.run_cycles(8_000_000).unwrap();
    assert!(STOOD.get() > 50, "{}", STOOD.get());
    let counted = u32::MAX - dc.board.read32(LOG).unwrap();
    assert!((300_000..303_000).contains(&counted), "{counted}");
}

#[test]
fn code_that_waits_for_a_time_of_its_own_is_not_very_late() {
    // Once the timer is below R12, CMP/HI R2,R12; BT over the branch back. Or
    // once a bit of it is clear: SHLL8 and SHLL of R2; CMP/PZ R2; BT.
    let below: &[u16] = &[0x3c26, 0x8901];
    let clear: &[u16] = &[0x4218, 0x4200, 0x4200, 0x4211, 0x8901];
    for (test, due) in [(below, 300_000), (clear, 1 << 21)] {
        // The CPU can be anywhere between looking at the clock and the test.
        for between in [0, 1, 3, 100, 300] {
            // MOV.L @R9,R1; MOV.L @R9,R2; MOV.L R2,@R10
            let looks = padded(&[0x6192, 0x6292, 0x2a22], between);
            let mut lap = vec![9; 300 - between];
            lap.extend(looks);
            lap.extend(test);
            let Some(mut dc) = around(&lap) else {
                return;
            };
            dc.run_cycles(16 * due + 4_000_000).unwrap();
            assert!(STOOD.get() > 50, "{}", STOOD.get());
            let counted = u32::MAX - dc.board.read32(LOG).unwrap();
            // Twice 65,536 cycles and a few times around.
            assert!(
                (due..due + 8_500).contains(&counted),
                "{due} {between} {counted}"
            );
        }
    }
}

#[test]
fn code_that_gets_work_from_the_disc_is_not_held_up() {
    // MOV.L @R9,R1; MOV.L @R9,R2; MOV.L @R11,R3; TST R3,R3; BT over
    // ADD #1,R4; MOV.L R4,@R10
    let mut lap = vec![9; 300];
    lap.extend([0x6192, 0x6292, 0x63b2, 0x2338, 0x8900, 0x7401, 0x2a42]);
    let Some(mut dc) = around(&lap) else {
        return;
    };
    let image = Image::new();
    dc.board.drive = image.gdi();
    let drive = &mut dc.board.drive;
    drive.write(0x7084, 1, 1);
    packet(drive, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 6]);
    let target = (LAST & 0x1fff_ffff) + 4 - SIX_SECTORS;
    for (register, value) in [
        (0x7404, target),
        (0x7408, SIX_SECTORS),
        (0x740c, 1),
        (0x7414, 1),
        (0x7418, 1),
    ] {
        drive.write(register, 4, value);
    }
    // The last word arrives in the first third.
    dc.run_cycles(3_600_000).unwrap();
    assert!(STOOD.get() > 50, "{}", STOOD.get());
    let worked = dc.board.read32(LOG).unwrap();
    // That leaves time for 14,000, or half of it where each step is followed.
    assert!(worked > 5_000, "{worked}");
}

#[test]
fn a_loaded_state_lets_time_pass_as_the_saving_machine_does() {
    let Some(mut dc) = around(&padded(&TIMED_LAP, 300)) else {
        return;
    };
    dc.run_cycles(1_234_567).unwrap();
    let mut other = around(&padded(&TIMED_LAP, 300)).unwrap();
    other.restore_state(&dc.save_state().unwrap()).unwrap();
    for dc in [&mut dc, &mut other] {
        STOOD.set(0);
        dc.run_cycles(1_000_000).unwrap();
        assert!(STOOD.get() > 20, "{}", STOOD.get());
    }
    assert!(other.save_state().unwrap() == dc.save_state().unwrap());
}

/// A machine that goes around in `lap`, a block that is much longer than a
/// slice would have left.
fn circling(lap: &[u16]) -> Dreamcast {
    let mut code = [&[0x7101; 60][..], lap].concat();
    code.extend([0xa000 | (0xffe - code.len() as u16), 9]);
    let bytes: Vec<u8> = code.iter().flat_map(|op| op.to_le_bytes()).collect();
    Dreamcast::from_program(&bytes).unwrap()
}

#[test]
fn a_deadline_waits_for_the_block_that_passes_it() {
    let mut dc = circling(&[]);
    dc.run_cycles(1).unwrap();
    let block = dc.ticks();
    assert_eq!((dc.pc(), dc.cpu.in_block()), (ENTRY, 0));
    assert!(block > 60);
    // With no cycles left at all, one more starts.
    dc.run_cycles(2 * block as u32 - 1).unwrap();
    assert_eq!(dc.ticks(), 3 * block);
    dc.run_cycles(block as u32).unwrap();
    assert_eq!(dc.ticks(), 4 * block);
}

#[test]
fn a_field_ends_without_what_the_cpu_was_late() {
    let mut dc = circling(&[]);
    for _ in 0..4 {
        dc.run_field().unwrap();
        assert_eq!(dc.ticks(), dc.next_slice - SLICE);
    }
    // LDC R8,SR ends the block. Flycast looks for the next one anew.
    let mut dc = circling(&[0x480e]);
    dc.cpu.set_general([(8, 0x4000_00f0)]);
    for _ in 0..4 {
        dc.run_field().unwrap();
        let block = dc.board.drops_slice_at(dc.pc());
        assert_eq!(dc.ticks(), dc.next_slice - if block { 0 } else { SLICE });
    }
    dc.cpu.pc = ENTRY;
    assert!(dc.board.drops_slice_at(ENTRY));
}

#[test]
fn a_state_with_an_impossible_clock_does_no_harm() {
    // In the middle of a block that started before time did.
    let mut dc = circling(&[]);
    dc.cpu.step_decoded(&mut dc.board).unwrap();
    assert!(dc.cpu.in_block() > dc.ticks as u32);
    let state = dc.save_state().unwrap();
    let mut restored = circling(&[]);
    if restored.restore_state(&state).is_ok() {
        restored.run_cycles(1_000).unwrap();
        assert!(restored.ticks() < 2_000);
    }
    // No deadline to come, and one at the end of time.
    let last = u64::MAX / SLICE * SLICE;
    for (ticks, next_slice) in [(0, 0), (last - 1, last)] {
        let mut dc = circling(&[]);
        (dc.requested, dc.ticks, dc.next_slice) = (ticks, ticks, next_slice);
        let state = dc.save_state().unwrap();
        assert!(circling(&[]).restore_state(&state).is_err(), "{ticks}");
    }
}

#[test]
fn a_loaded_state_knows_which_pages_of_code_were_written_to() {
    // BRA to +4, which holds BRA back to the start.
    let bytes: Vec<u8> = [0xa000u16, 9, 0xaffc, 9]
        .iter()
        .flat_map(|op| op.to_le_bytes())
        .collect();
    let run = |write: bool| {
        let mut dc = Dreamcast::from_program(&bytes).unwrap();
        dc.run_cycles(100).unwrap();
        if write {
            dc.board.write32(ENTRY + 0x100, 0).unwrap();
        }
        let state = dc.save_state().unwrap();
        let mut restored = Dreamcast::from_program(&bytes).unwrap();
        restored.restore_state(&state).unwrap();
        for cycles in [1, 7, 100, 1_000] {
            dc.run_cycles(cycles).unwrap();
            restored.run_cycles(cycles).unwrap();
            assert!(dc.save_state().unwrap() == restored.save_state().unwrap());
        }
        // What the next block costs, which is only two instructions if jumps
        // are not followed.
        let mut cost = restored.cpu.step_decoded(&mut restored.board).unwrap();
        while restored.cpu.in_block() > 0 {
            cost += restored.cpu.step_decoded(&mut restored.board).unwrap();
        }
        cost
    };
    assert!(run(true) < run(false));
}
