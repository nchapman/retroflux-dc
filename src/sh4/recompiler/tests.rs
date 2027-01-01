//! Generated code against the interpreter. Time is the number of instructions
//! here, because how long they take may differ.
use super::*;
use retroflux_recompiler::Builder;
use retroflux_recompiler::testing::{Lockstep, Random, Subject, shrink};
use std::collections::BTreeSet;

const CODE: u32 = 0x8c01_0000;
const VECTORS: u32 = 0x8c02_0000;
const DATA: u32 = 0x8c03_0000;
const VRAM: u32 = 0xa500_1000;
const ON_CHIP: u32 = 0x7c00_0100;
const SOUND: u32 = 0xa080_1000;
const QUEUE: u32 = 0xe000_0020;
const WINDOW: usize = 512;

std::thread_local! {
    /// How many timer handlers have returned on this machine.
    static RETURNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// How many accesses to other memory than RAM were done the short way.
    static SIMPLE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A CPU whose registers stay as generated code has them.
struct Subjected {
    cpu: Cpu,
    board: Board,
    fault: Option<Fault>,
    /// When to underflow timer zero, in instructions.
    timer: Option<u64>,
    /// How many bursts generated code kept.
    received: usize,
    /// How many divisions it did in one go.
    divided: usize,
}

impl Subjected {
    /// Returns with where it starts.
    fn new(program: &[u16], random: &mut Random, fpscr: u32) -> Self {
        let mut board = Board::default();
        let mut cpu = Cpu::default();
        cpu.set_sr(0x4000_0000 | random.next() & 0x302);
        board.status(cpu.sr);
        for i in 0..16 {
            cpu.r[i] = random.value();
            (cpu.fr[i], cpu.xf[i]) = (float(random), float(random));
        }
        for i in 0..8 {
            cpu.bank[i] = random.next();
        }
        board.write32(0xff00_001c, 0x20).unwrap(); // On-chip RAM.
        let bases = [
            DATA,
            DATA + 128,
            DATA & 0x1fff_ffff | 64,
            DATA | 0x2000_0000,
            VRAM,
            ON_CHIP,
            SOUND,
            // These bits choose between lists, the YUV converter and VRAM.
            QUEUE | (random.below(8) << 23),
        ];
        for r in &mut cpu.r[8..] {
            *r = bases[random.below(8) as usize] + random.below(16) * 8;
        }
        (cpu.mach, cpu.macl) = (random.value(), random.value());
        cpu.fpul = random.value();
        cpu.gbr = DATA + 256;
        cpu.vbr = VECTORS;
        cpu.pr = CODE + 2 * program.len() as u32;
        cpu.set_fpscr(fpscr);
        let end = [0xaffe, 9];
        for (i, &word) in program.iter().chain(&end).enumerate() {
            board.write16(CODE + 2 * i as u32, word).unwrap();
        }
        for (i, &word) in end.iter().enumerate() {
            board.write16(VECTORS + 0x100 + 2 * i as u32, word).unwrap();
        }
        for at in (0..WINDOW as u32).step_by(4) {
            board.write32(DATA + at, float(random)).unwrap();
            for base in [VRAM, ON_CHIP, SOUND] {
                board.write32(base + at, random.next()).unwrap();
            }
        }
        // Often both to a list of the TA or both to RAM.
        let both = [0x10, 0x10, 0x0c][random.below(3) as usize];
        for qacr in [0xff00_0038, 0xff00_003c] {
            let area = [both, both, both, both, both, 0x0c, 0x13, 0][random.below(8) as usize];
            board.write32(qacr, area).unwrap();
        }
        board.write32(0xa05f_8144, 1 << 31).unwrap();
        Self {
            timer: None,
            received: 0,
            divided: 0,
            cpu,
            board,
            fault: None,
        }
    }

    fn session<T>(
        &mut self,
        clock: Option<&mut Clock<'_>>,
        run: impl FnOnce(&mut Session<'_>, Option<&mut Clock<'_>>) -> T,
    ) -> T {
        let mut horizon = Horizon {
            next: u64::MAX,
            quiet: 0,
            slice: 448,
            timed: 0,
        };
        let mut session = Session {
            cpu: &mut self.cpu,
            board: &mut self.board,
            horizon: &mut horizon,
            stopped: false,
            fault: None,
            follower: None,
        };
        let result = run(&mut session, clock);
        self.fault = self.fault.or(session.fault);
        result
    }
}

impl Machine for Subjected {
    const SIMPLE: bool = true;

    fn parts(&mut self) -> Parts<'_> {
        let (ram, queues, code_map) = self.board.parts();
        Parts {
            registers: self.cpu.regs.words(),
            regions: [ram, queues, &mut []],
            code_map,
        }
    }

    fn load(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, note: u8) -> Option<u32> {
        self.session(Some(clock), |s, c| s.load(c.unwrap(), addr, width, note))
    }

    fn store(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, value: u32) -> Option<()> {
        self.session(Some(clock), |s, c| s.store(c.unwrap(), addr, width, value))
    }

    fn simple_load(&mut self, now: u64, addr: u32, width: u32, note: u8) -> Option<u32> {
        let value = self.session(None, |s, _| s.simple_load(now, addr, width, note));
        SIMPLE.set(SIMPLE.get() + u64::from(value.is_some()));
        value
    }

    fn simple_store(&mut self, now: u64, addr: u32, width: u32, value: u32) -> bool {
        let done = self.session(None, |s, _| s.simple_store(now, addr, width, value));
        SIMPLE.set(SIMPLE.get() + u64::from(done));
        done
    }

    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        self.divided += usize::from(id == DIVIDE);
        self.session(Some(clock), |s, c| s.call(c.unwrap(), id, arg))
    }

    fn receives(&mut self) -> Receives {
        self.session(None, |s, _| s.receives())
    }

    fn receive(&mut self, bursts: &[[u8; 32]]) {
        self.received += bursts.len();
        self.session(None, |s, _| s.receive(bursts));
    }
}

impl Subject for Subjected {
    /// The CPU, code, data, VRAM, what bursts reach, on-chip RAM, sound
    /// memory, the TA's list, interrupts and any fault.
    type State = (Cpu, [Vec<u8>; 7], Vec<[u8; 32]>, u32, Option<Fault>);

    fn events(&mut self, at: At, now: u64, deadline: u64) -> (At, u64) {
        let Some(due) = self.timer else {
            return (at, deadline);
        };
        if now < due {
            return (at, deadline.min(due));
        }

        // A block can pass the deadline, but never stop between BRA and its
        // slot. Each pair counts once in R0, each three-word handler once in
        // the other bank's R0.
        self.cpu.pc = at.pc;
        self.cpu.regs.pack(at.context);
        assert_eq!((at.pc, self.cpu.sr), (CODE, 0x4000_0001));
        assert_eq!(now, u64::from(2 * self.cpu.r[0] + 3 * self.cpu.bank[0]));
        assert_eq!(self.board.interrupt(), None);
        RETURNS.set(self.cpu.bank[0]);

        // One tick of TMU0, independent of the instruction-count clock.
        self.board.write32(0xffd8_000c, 0).unwrap();
        self.board.advance(16);
        self.cpu.poll_interrupt(&mut self.board);
        assert_eq!(self.board.read32(0xff00_0028).unwrap(), 0x400);
        assert_eq!((self.cpu.spc, self.cpu.ssr), (CODE, 0x4000_0001));
        assert_eq!(self.cpu.pc, VECTORS + 0x600);
        let pc = std::mem::replace(&mut self.cpu.pc, 0);
        let context = self.cpu.regs.unpack();
        let next = now + 128;
        self.timer = Some(next);
        (At { pc, context }, deadline.min(next))
    }

    fn interpret(&mut self, at: At, now: u64) -> (At, u64) {
        self.cpu.pc = at.pc;
        self.cpu.regs.pack(at.context);
        // Step without the tricks that make the block interpreter pass several
        // branches at a time.
        let word = self.board.code_word(at.pc);
        let taken = match word & 0xff00 {
            0x8d00 => self.cpu.sr & 1 != 0,
            0x8f00 => self.cpu.sr & 1 == 0,
            _ => {
                matches!(word >> 12, 10 | 11)
                    || matches!(word & 0xf0ff, 0x0003 | 0x0023 | 0x400b | 0x402b)
                    || matches!(word, 0x000b | 0x002b)
            }
        };
        let result = self.cpu.step(&mut self.board);
        let failed = result.is_err() || self.cpu.pc == VECTORS + 0x100;
        if let Err(fault) = result {
            self.fault = Some(fault);
            self.cpu.pc = VECTORS + 0x100;
        }
        self.cpu.timing = Timing::default();
        // Generated code is never entered in user mode. Only steps like this
        // one can get there.
        if self.cpu.sr & 1 << 30 == 0 {
            self.cpu.set_sr(self.cpu.sr | 1 << 30);
            self.board.status(self.cpu.sr);
        }
        let pc = std::mem::replace(&mut self.cpu.pc, 0);
        let context = self.cpu.regs.unpack();
        let steps = if taken && !failed { 2 } else { 1 };
        (At { pc, context }, now + steps)
    }

    fn record(&mut self, at: At, builder: &Builder) {
        self.session(None, |session, _| {
            let mut recorder = recorder(session, Counting::AsTime);
            record(&mut recorder, builder, at, MOST_INSTRUCTIONS);
        });
    }

    fn state(&mut self) -> Self::State {
        let window = |from: u32| (from as usize & 0xff_ffff)..(from as usize & 0xff_ffff) + WINDOW;
        let code = self.board.ram()[window(CODE)].to_vec();
        let data = self.board.ram()[window(DATA)].to_vec();
        let vram = self.board.vram()[..0x4000].to_vec();
        let list = self.board.kept();
        let raised = self.board.read32(0xa05f_6900).unwrap();
        let [low, high] =
            [QUEUE, QUEUE | 0x80_0000].map(|at| self.board.ram()[window(at)].to_vec());
        let [on_chip, sound] = [ON_CHIP, SOUND].map(|base| {
            let at = (base..).step_by(4).take(WINDOW / 4);
            at.flat_map(|at| self.board.read32(at).unwrap().to_le_bytes())
                .collect()
        });
        let memory = [code, data, vram, low, high, on_chip, sound];
        (self.cpu.clone(), memory, list, raised, self.fault)
    }
}

fn float(random: &mut Random) -> u32 {
    let exponent = match random.below(24) {
        0 => 0,
        1 => 255,
        2 => 1,
        3 => 254,
        _ => 115 + random.below(24),
    };
    let fraction = if random.below(4) == 0 {
        0
    } else {
        random.next() & 0x7f_ffff
    };
    random.next() & 1 << 31 | exponent << 23 | fraction
}

fn name(op: u16) -> Option<&'static str> {
    if op >= 0xf000 {
        return Cpu::fpu_name(op);
    }
    Cpu::alu_name(op)
        .or_else(|| Cpu::transfer_name(op))
        .or_else(|| Cpu::control_name(op))
}

/// Instructions by name, without those that would end a program early.
fn encodings() -> Vec<Vec<u16>> {
    let mut all = std::collections::BTreeMap::<_, Vec<u16>>::new();
    for op in 0..=u16::MAX {
        let Some(name) = name(op) else { continue };
        let control = |sel: u16, special: bool| {
            let kinds: &[u16] = if special { &[6, 10] } else { &[7, 14] };
            op >> 12 == 4 && kinds.contains(&(op & 15)) && op >> 4 & 15 == sel
        };
        let unwanted = matches!(name, "Sleep" | "Reios" | "LoadTlb" | "Restore" | "Trap")
            || matches!(name, "Branch" | "Conditional" | "Relative" | "Absolute")
            // SR, GBR and VBR.
            || (0..3).any(|sel| control(sel, false));
        if !unwanted {
            all.entry(name).or_default().push(op);
        }
    }
    all.into_values().collect()
}

/// Keep R8 to R15 as they are, other than to move them a little, and use them
/// alone as addresses.
fn tame(op: u16, name: &str) -> u16 {
    let first = op | 0x0800;
    let second = op | 0x0080;
    match name {
        _ if name.starts_with("Load") && !name.contains("Pc") && !name.contains("Gbr") => {
            if name.contains("Disp") && name != "LoadDispL" {
                second
            } else {
                second & !0x0800
            }
        }
        _ if name.starts_with("Store") && !name.contains("Gbr") => {
            if op >> 12 == 8 {
                second
            } else {
                first
            }
        }
        "FmovIndexedLoad" | "FmovLoad" | "FmovPostInc" => second,
        "FmovIndexedStore" | "FmovStore" | "FmovPreDec" => first,
        "MacL" | "MacW" => first | second,
        "TasB" | "PushControl" | "PushSpecial" | "PopControl" | "PopSpecial" | "Cache"
        | "Allocate" => first,
        // Those that only have R0, and otherwise a constant.
        _ if op >= 0xf000 || matches!(op >> 12, 8 | 12) => op,
        _ => op & !0x0800,
    }
}

/// Go somewhere ahead through R0. What comes next is in the slot.
fn jump(random: &mut Random) -> [u16; 2] {
    let by = random.below(4) as u16;
    match random.below(4) {
        0 => [0xc700 | by, 0x402b],
        1 => [0xc700 | by, 0x400b],
        2 => [0xe000 | (by * 2), 0x0023],
        _ => [0xe000 | (by * 2), 0x0003],
    }
}

/// Copy two instructions from ahead over others, also ones that ran.
fn overwrite(random: &mut Random, at: u32) -> [u16; 5] {
    let back = random.below(at.min(32) / 2 + 1) as u16 * 4;
    [
        0xc700 | random.below(6) as u16,
        0x6102,
        0xc700 | random.below(6) as u16,
        0x7000 | back.wrapping_neg() & 0xff,
        0x2012,
    ]
}

/// Some steps of a division, usually with three different registers.
fn division(random: &mut Random) -> Vec<u16> {
    let [low, high, divisor] = [(); 3].map(|()| random.below(8) as u16);
    let start = [0x0019, 0x0019, 0x2007 | high << 8 | divisor << 4, 9][random.below(4) as usize];
    let steps = [32, 16, 1 + random.below(40)][random.below(3) as usize];
    let step = [0x4024 | low << 8, 0x3004 | high << 8 | divisor << 4];
    // MOV #0,Rhigh
    [vec![0xe000 | high << 8, start], step.repeat(steps as usize)].concat()
}

fn program(random: &mut Random, encodings: &[Vec<u16>]) -> Vec<u16> {
    let mut words = Vec::new();
    let length = 4 + random.below(60) as usize;
    while words.len() < length {
        if random.below(8) == 0 {
            let back = random.below(4) == 0;
            let most = if back { words.len() as u32 } else { 8 };
            let by = random.below(most.max(1)) as i32;
            let by = if back { -by - 2 } else { by };
            words.push(match random.below(3) {
                0 => 0xa000 | by as u16 & 0xfff,
                1 => 0xb000 | by as u16 & 0xfff,
                _ => [0x8900, 0x8b00, 0x8d00, 0x8f00][random.below(4) as usize] | by as u16 & 0xff,
            });
            continue;
        }
        if random.below(16) == 0 {
            words.extend(jump(random));
            continue;
        }
        if random.below(24) == 0 {
            words.extend(division(random));
            continue;
        }
        if random.below(24) == 0 {
            words.extend(overwrite(random, words.len() as u32));
            continue;
        }
        let kind = &encodings[random.below(encodings.len() as u32) as usize];
        let op = kind[random.below(kind.len() as u32) as usize];
        let name = name(op).unwrap();
        if name.contains("Indexed") || matches!(name, "TstB" | "AndB" | "XorB" | "OrB") {
            words.push(0xe000 | (random.below(8) * 4) as u16);
        }
        if name == "ReadControl" && random.below(2) == 0 {
            // Change a few bits of SR.
            let bits = 0xca00 | (random.next() & 0xf3) as u16;
            words.extend([0x0002, bits, [0x400e, 0x4f03][random.below(2) as usize]]);
            if words.last() == Some(&0x4f03) {
                words.push(0x4f07);
            }
            continue;
        }
        words.push(tame(op, name));
    }
    words
}

const FPSCR: [u32; 8] = [
    0x4_0001, 0x4_0000, 0x14_0001, 0x24_0001, 0xc_0001, 0, 1, 0x10_0000,
];

fn check(lockstep: &mut Lockstep, seed: u64, words: &[u16]) -> Result<(), String> {
    let fpscr = FPSCR[seed as usize % FPSCR.len()];
    let start = At {
        pc: CODE,
        context: Subjected::new(words, &mut Random::new(seed), fpscr)
            .cpu
            .regs
            .unpack(),
    };
    let make = || {
        let mut subject = Subjected::new(words, &mut Random::new(seed), fpscr);
        subject.cpu.regs.unpack();
        subject.cpu.pc = 0;
        subject
    };
    lockstep
        .run(make, start, 400, seed)
        .map_err(|mismatch| mismatch.to_string())
}

fn listing(words: &[u16]) -> String {
    let line = |word: &u16| format!("{word:04x} {}\n", name(*word).unwrap_or("?"));
    words.iter().map(line).collect()
}

#[test]
fn random_programs_leave_what_the_interpreter_does() {
    let Some(mut lockstep) = Lockstep::new(layout()) else {
        return;
    };
    let encodings = encodings();
    let mut names = BTreeSet::new();
    SIMPLE.set(0);
    let seeds = std::env::var("SH4_SEEDS").map_or(300, |n| n.parse().unwrap());
    for seed in 0..seeds {
        let words = program(&mut Random::new(seed + 1), &encodings);
        names.extend(words.iter().filter_map(|&op| name(op)));
        if check(&mut lockstep, seed, &words).is_ok() {
            continue;
        }
        let fails = |words: &[u16]| check(&mut lockstep, seed, words).is_err();
        let words = shrink(words, &9, fails);
        let mismatch = check(&mut lockstep, seed, &words).unwrap_err();
        panic!("seed {seed}:\n{}{mismatch}", listing(&words));
    }
    let stats = lockstep.compiler().stats();
    assert!(stats.blocks > seeds);
    assert!(stats.discarded > 0);
    assert!(SIMPLE.get() > seeds, "{}", SIMPLE.get());
    let missing: Vec<_> = encodings
        .iter()
        .filter_map(|ops| name(ops[0]))
        .filter(|name| !names.contains(name))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

#[test]
fn timer_interrupts_return_to_the_loop_after_its_delay_slot() {
    let Some(mut lockstep) = Lockstep::new(layout()) else {
        return;
    };
    const MODE: u32 = 0x24_0001;
    let make = || {
        // BRA to itself; ADD #1,R0. The first interrupt falls inside the pair.
        let mut s = Subjected::new(&[0xaffe, 0x7001], &mut Random::new(0), MODE);
        s.cpu.set_sr(0x4000_0001);
        s.board.status(s.cpu.sr);
        s.cpu.pc = 0;
        s.cpu.regs.unpack();
        s.cpu.r[0] = 0;
        s.cpu.bank[0] = 0;
        s.cpu.r[8] = 0xffd8_0010;
        s.cpu.r[9] = 32;
        s.board.write16(0xffd0_0004, 0x8000).unwrap(); // Priority 8.
        s.board.write16(0xffd8_0010, 32).unwrap(); // Enable underflow interrupts.
        s.board.write8(0xffd8_0004, 1).unwrap();
        // Clear underflow with MOV.W R9,@R8; RTE; ADD #1,R0 in the old bank.
        for (i, op) in [0x2891, 0x002b, 0x7001].into_iter().enumerate() {
            s.board.write16(VECTORS + 0x600 + 2 * i as u32, op).unwrap();
        }
        s.timer = Some(1);
        RETURNS.set(0);
        s
    };
    let start = At {
        pc: CODE,
        context: of_fpscr(MODE),
    };
    lockstep.run(make, start, 1024, 0).unwrap();
    assert!(RETURNS.get() > 1);
    assert!(lockstep.compiler().stats().runs > 0);
}

#[test]
fn a_division_is_done_at_once() {
    let Some(mut compiler) = retroflux_recompiler::Compiler::new(layout()) else {
        return;
    };
    compiler.set_patience(retroflux_recompiler::Patience::NONE);
    // DIV0U; 32 times ROTCL R1 and DIV1 R0,R2; ROTCL R1; BRA to itself; NOP.
    let words = [&[0x0019][..], &[0x4124, 0x3204].repeat(32), &[0x4124]].concat();
    let mut subject = Subjected::new(&words, &mut Random::new(0), 0x4_0001);
    (subject.cpu.r[0], subject.cpu.r[1], subject.cpu.r[2]) = (7, 1_000_003, 0);
    let mut at = At {
        pc: CODE,
        context: subject.cpu.regs.unpack(),
    };
    let mut now = 0;
    while now < 80 {
        let left = compiler.run(&mut subject, at, now, 80, |subject, builder| {
            subject.record(at, builder);
        });
        (at.pc, at.context, now) = (left.pc, left.context, left.now);
    }
    assert_eq!(subject.cpu.r[1], 1_000_003 / 7);
    assert_eq!(subject.divided, 1);
}

// Unlike lockstep, use the production cycle counter. Keep the block short
// and start with cold pairing so only the fused division is under test.
#[cfg(not(feature = "follow"))]
#[test]
fn fused_divisions_charge_every_step() {
    let Some(mut compiler) = Recompiler::new() else {
        return;
    };
    compiler
        .compiler
        .set_patience(retroflux_recompiler::Patience::NONE);
    let mut random = Random::new(59);
    let mut board = Board::default();
    board.refresh_direct_ram();
    for steps in 8..=32 {
        let mut words = vec![0x0019]; // DIV0U
        words.extend([0x4124, 0x3204].repeat(steps)); // ROTCL R1; DIV1 R0,R2
        words.extend([0x4124, 0xaffe, 9]); // ROTCL R1; BRA to itself; NOP
        for (i, word) in words.into_iter().enumerate() {
            board.write16(CODE + 2 * i as u32, word).unwrap();
        }
        let mut exact = Cpu::default();
        exact.set_sr(0x4000_0000);
        exact.pc = CODE;
        board.status(exact.sr);
        exact.r[0] = random.next() | 1;
        exact.r[1] = random.next();
        exact.r[2] = random.next();
        let mut fast = exact.clone();
        let mut horizon = Horizon {
            next: u64::MAX,
            quiet: 0,
            slice: 448,
            timed: 0,
        };
        let (elapsed, result) = compiler.run(&mut fast, &mut board, &mut horizon, 0, 1);
        result.unwrap();
        let cost: u64 = (0..2 * steps + 3)
            .map(|_| u64::from(exact.step_decoded(&mut board).unwrap()))
            .sum();
        assert_eq!((fast.pc, elapsed), (exact.pc, cost), "{steps} steps");
    }
    assert!(compiler.stats().blocks > 0);
}

#[test]
fn a_plain_division_gives_what_its_steps_do() {
    let Some(mut lockstep) = Lockstep::new(layout()) else {
        return;
    };
    let values = [0, 1, 2, 3, 7, 10, 0x7fff_ffff, 1 << 31, u32::MAX];
    // MOV.L the last two of these,R0 and R1; MOV #0,R2; DIV0U; 32 times
    // ROTCL R1 and DIV1 R0,R2; MOVT R3; ROTCL R1; BRA over them; NOP.
    let steps = [0x4124, 0x3204].repeat(32);
    let start = [0xd023, 0xd124, 0xe200, 0x0019];
    let code = [&start[..], &steps, &[0x0329, 0x4124, 0xa004, 9]].concat();
    for divisor in values {
        for dividend in values {
            let half = |n: u32| [n as u16, (n >> 16) as u16];
            let words = [&code[..], &half(divisor), &half(dividend)].concat();
            check(&mut lockstep, 0, &words).unwrap();
        }
    }
}

/// Where the CPU gets to with code from before a division goes on for longer,
/// and with code from after.
fn before_and_after(adds: usize, pairs: usize) -> Option<[(u64, Vec<u32>); 2]> {
    const PAIR: [u16; 2] = [0x4124, 0x3204];
    let back = |len: usize| 0xa000 | (0xffe - len as u16) & 0xfff;
    // ADD #1,R3 often; a division, whose next step is cut off by NOPs; BRA
    // to the start; NOP.
    let mut words = vec![0x7301; adds];
    words.extend(PAIR.repeat(pairs));
    words.extend([PAIR[0], 9]);
    words.extend([back(words.len()), 9]);
    let mut cpu = Cpu::default();
    cpu.set_sr(0x4000_0000);
    (cpu.pc, cpu.r[0]) = (CODE, 7);
    let mut board = Board::default();
    board.status(cpu.sr);
    for (i, &word) in words.iter().enumerate() {
        board.write16(CODE + 2 * i as u32, word).unwrap();
    }
    board.refresh_direct_ram();
    let run = |recompiler: &mut Recompiler, cpu: &mut Cpu, board: &mut Board| {
        let mut horizon = Horizon {
            next: u64::MAX,
            quiet: 0,
            slice: 448,
            timed: 0,
        };
        let mut now = 0;
        while now < 50_000 {
            let result;
            (now, result) = recompiler.run(cpu, board, &mut horizon, now, 50_000);
            result.unwrap();
        }
        assert!(recompiler.stats().blocks > 0);
        (now, cpu.r.to_vec())
    };
    let mut old = Recompiler::new()?;
    run(&mut old, &mut cpu, &mut board);
    board
        .write16(CODE + 2 * (adds + 2 * pairs + 1) as u32, PAIR[1])
        .unwrap();
    let (mut again, mut copy) = (cpu.clone(), board.clone());
    copy.forget_code();
    copy.refresh_direct_ram();
    let new = run(&mut Recompiler::new()?, &mut again, &mut copy);
    Some([run(&mut old, &mut cpu, &mut board), new])
}

#[test]
fn a_division_that_goes_on_for_longer_replaces_its_block() {
    for adds in [0, 48, 57, 60, 63] {
        for pairs in [0, 1, 7, 8, 20, 31] {
            let Some([old, new]) = before_and_after(adds, pairs) else {
                return;
            };
            assert_eq!(old, new, "{adds} other instructions, {pairs} steps");
        }
    }
}

#[test]
fn store_queues_fill_a_list_in_order() {
    let Some(mut lockstep) = Lockstep::new(layout()) else {
        return;
    };
    // MOV #0xe0,R1; SHLL16 R1; SHLL8 R1; MOV R1,R2; ADD #32,R2; MOV R1,R3;
    // then, forever: ADD #1,R3; MOV.L R3,@R1; PREF @R1; ADD #1,R3;
    // MOV.L R3,@R2; PREF @R2; BRA back; NOP.
    let words = [
        0xe1e0, 0x4128, 0x4118, 0x6213, 0x7220, 0x6313, 0x7301, 0x2132, 0x0183, 0x7301, 0x2232,
        0x0283, 0xaff8, 9,
    ];
    for seed in 0..16 {
        check(&mut lockstep, seed, &words).unwrap();
    }
    // The same elsewhere in that area. Some of it is the YUV converter or VRAM.
    // MOV #(0xc0 | place),R1; SHLL16 R1; three times SHLL2 R1; SHLL R1.
    for place in 0..8 {
        let base = [0xe1c0 | place, 0x4128, 0x4108, 0x4108, 0x4108, 0x4100];
        let words = [&base[..], &words[3..]].concat();
        for seed in 0..16 {
            check(&mut lockstep, seed, &words).unwrap();
        }
    }
    // Generated code keeps nearly all of them for a while.
    let mut compiler = retroflux_recompiler::Compiler::new(layout()).unwrap();
    compiler.set_patience(retroflux_recompiler::Patience::NONE);
    let mut subject = (0..)
        .map(|seed| Subjected::new(&words, &mut Random::new(seed), 0x4_0001))
        .find(|subject| subject.board.queues_lead_to() == Receives::Later)
        .unwrap();
    let mut at = At {
        pc: CODE,
        context: subject.cpu.regs.unpack(),
    };
    let mut now = 0;
    while now < 800 {
        let left = compiler.run(&mut subject, at, now, 800, |subject, builder| {
            subject.record(at, builder);
        });
        (at.pc, at.context, now) = (left.pc, left.context, left.now);
    }
    let list = subject.board.kept();
    assert!(list.len() > 10, "{}", list.len());
    if cfg!(target_arch = "aarch64") {
        // All but those of blocks that ran for the first time.
        assert!(subject.received + 8 > list.len());
    }
    for (i, burst) in list.iter().enumerate() {
        assert_eq!(burst[..4], (0xe000_0001 + i as u32).to_le_bytes());
    }
}

#[test]
fn what_ends_a_list_does_not_wait() {
    // MOV #0xe0,R1; SHLL16 R1; SHLL8 R1; MOV #1,R3; then, forever:
    // MOV.L R3,@R1; PREF @R1; BRA back; NOP.
    let words = [0xe1e0, 0x4128, 0x4118, 0xe301, 0x2132, 0x0183, 0xaffc, 9];
    let Some(mut compiler) = retroflux_recompiler::Compiler::new(layout()) else {
        return;
    };
    compiler.set_patience(retroflux_recompiler::Patience::NONE);
    let mut subject = (0..)
        .map(|seed| Subjected::new(&words, &mut Random::new(seed), 0x4_0001))
        .find(|subject| subject.board.queues_lead_to() == Receives::Later)
        .unwrap();
    let mut at = At {
        pc: CODE,
        context: subject.cpu.regs.unpack(),
    };
    let mut now = 0;
    while now < 400 {
        let left = compiler.run(&mut subject, at, now, 400, |subject, builder| {
            subject.record(at, builder);
        });
        (at.pc, at.context, now) = (left.pc, left.context, left.now);
    }
    assert_eq!(subject.board.parts().1[..4], [1, 0, 0, 0]);
    assert_eq!(subject.received, 0);
}

#[test]
fn a_store_through_any_mirror_can_overwrite_itself() {
    let Some(mut lockstep) = Lockstep::new(layout()) else {
        return;
    };
    // MOVA the last of these,R0; ADD #-4,R0; MOV R0,R1; SHLL2 and SHLR2 lose
    // the segment; NOP; MOV #0x60,R2; SHLL16 R2; SHLL8 R2; OR R2,R1; NOP;
    // MOV.L R3,@R1, which is where R1 leads.
    let words = [
        0xc705, 0x7000, 0x6103, 0x4108, 0x4109, 9, 0xe260, 0x4228, 0x4218, 0x212b, 9, 9, 0x2132, 9,
    ];
    for seed in 0..8 {
        check(&mut lockstep, seed, &words).unwrap();
    }
    assert!(lockstep.compiler().stats().blocks > 0);
}

#[test]
fn a_store_that_turns_on_translation_reaches_the_next_load() {
    let Some(mut recompiler) = Recompiler::new() else {
        return;
    };
    // MOV.L R0,@R1; NOPs; MOV.L @R2,R3; OR R3,R4; BRA to the start; NOP.
    let mut words = vec![0x2102];
    words.extend([9; 10]);
    words.extend([0x6322, 0x243b, 0xaff1, 9]);
    let mut cpu = Cpu::default();
    cpu.set_sr(0x4000_0000);
    let mut board = Board::default();
    board.status(cpu.sr);
    for (i, &word) in words.iter().enumerate() {
        board.write16(CODE + 2 * i as u32, word).unwrap();
    }
    board.write32(0x8c02_0000, 0x1111_1111).unwrap();
    board.write32(0x8c03_0000, 0x2222_2222).unwrap();
    // A page of 4K from the first to the second.
    board.write32(0xff00_0000, 0x0c02_0000).unwrap();
    board.write32(0xff00_0004, 0x0c03_0000 | 0x17e).unwrap();
    cpu.pc = CODE;
    board.cache(0x38, 0).unwrap();
    board.refresh_direct_ram();
    (cpu.r[0], cpu.r[1], cpu.r[2]) = (0, 0xff00_0010, 0x0c02_0000);
    let mut horizon = Horizon {
        next: u64::MAX,
        quiet: 0,
        slice: 448,
        timed: 0,
    };
    let mut run = |cpu: &mut Cpu| {
        let mut now = 0;
        while now < 2000 {
            let result;
            (now, result) = recompiler.run(cpu, &mut board, &mut horizon, now, 2000);
            result.unwrap();
        }
        recompiler.stats().blocks
    };
    assert!(run(&mut cpu) > 0);
    assert_eq!(cpu.r[4], 0x1111_1111);
    (cpu.r[0], cpu.r[4], cpu.pc) = (1, 0, CODE);
    run(&mut cpu);
    assert_eq!(cpu.r[4], 0x2222_2222);
}

#[test]
fn status_pops_read_a_device_only_once() {
    const ADST: u32 = 0xa05f_7818;
    // LDC.L @R8+,SR and LDS.L @R8+,FPSCR. The first poll returns 1,
    // changing privilege or rounding mode and forcing a retry.
    for (op, sr, fpscr) in [(0x4807, 1, 0), (0x4866, 0x4000_0000, 1)] {
        let Some(mut compiler) = Recompiler::new() else {
            return;
        };
        compiler
            .compiler
            .set_patience(retroflux_recompiler::Patience::NONE);
        let run = |compiler: Option<&mut Recompiler>| {
            let mut board = Board::default();
            let mut cpu = Cpu::default();
            cpu.set_sr(0x4000_0000);
            cpu.pc = CODE;
            cpu.set_fpscr(0);
            cpu.r[8] = ADST;
            board.status(cpu.sr);
            board.refresh_direct_ram();
            for (i, word) in [op, 0xaffe, 9].into_iter().enumerate() {
                board.write16(CODE + 2 * i as u32, word).unwrap();
            }
            // Complete a short sound DMA without acknowledging the interrupt.
            for (offset, value) in [
                (0, 0x0080_0000),
                (4, 0x0c01_0000),
                (8, 32),
                (20, 1),
                (24, 1),
            ] {
                board.write32(0xa05f_7800 + offset, value).unwrap();
            }
            if let Some(compiler) = compiler {
                let mut horizon = Horizon {
                    next: u64::MAX,
                    quiet: 0,
                    slice: 448,
                    timed: 0,
                };
                compiler
                    .run(&mut cpu, &mut board, &mut horizon, 0, 1)
                    .1
                    .unwrap();
                assert!(compiler.stats().runs > 0);
            } else {
                cpu.step_decoded(&mut board).unwrap();
            }
            // Use the physical alias: loading SR drops privilege.
            (
                cpu.sr,
                cpu.fpscr,
                cpu.r[8],
                board.read32(0x005f_7818).unwrap(),
            )
        };
        let exact = run(None);
        assert_eq!(exact, (sr, fpscr, ADST + 4, 0));
        assert_eq!(run(Some(&mut compiler)), exact, "{op:04x}");
    }
}

#[test]
fn a_moment_with_interrupts_let_in_takes_one_that_waits() {
    const MASKED: u32 = 0x4000_00f0;
    const OPEN: u32 = 0x4000_0000;
    // LDC R8,SR and LDC.L @R8+,SR. What follows masks them again.
    for (op, r8) in [(0x480e, OPEN), (0x4807, DATA)] {
        let Some(mut compiler) = Recompiler::new() else {
            return;
        };
        compiler
            .compiler
            .set_patience(retroflux_recompiler::Patience::NONE);
        let mut board = Board::default();
        let mut cpu = Cpu::default();
        cpu.set_sr(MASKED);
        board.status(cpu.sr);
        (cpu.pc, cpu.vbr) = (CODE, VECTORS);
        (cpu.r[8], cpu.r[9]) = (r8, MASKED);
        board.write32(DATA, OPEN).unwrap();
        for (i, word) in [op, 0x490e, 0xaffe, 9].into_iter().enumerate() {
            board.write16(CODE + 2 * i as u32, word).unwrap();
        }
        for (i, word) in [0xaffe, 9].into_iter().enumerate() {
            let at = VECTORS + 0x600 + 2 * i as u32;
            board.write16(at, word).unwrap();
        }
        // An underflow of TMU0 that has already happened.
        board.write16(0xffd0_0004, 0x8000).unwrap();
        board.write16(0xffd8_0010, 0x120).unwrap();
        board.refresh_direct_ram();
        assert!(board.interrupt().is_some());

        let mut horizon = Horizon {
            next: u64::MAX,
            quiet: 0,
            slice: 448,
            timed: 0,
        };
        let mut now = 0;
        while now < 100 {
            let (then, result) = compiler.run(&mut cpu, &mut board, &mut horizon, now, 100);
            result.unwrap();
            now = then;
        }

        assert!(compiler.stats().runs > 0);
        assert_eq!((cpu.spc, cpu.ssr), (CODE + 2, OPEN), "{op:04x}");
        assert_eq!(cpu.pc, VECTORS + 0x600, "{op:04x}");
    }
}

#[test]
fn short_loads_wait_until_devices_have_caught_up() {
    let (mut cpu, mut board) = (Cpu::default(), Board::default());
    board.write32(SOUND, 0x1234_5678).unwrap();
    for (now, quiet, settled) in [(447, 3, true), (448, 3, false), (448, 0, true)] {
        let mut horizon = Horizon {
            next: 448,
            quiet,
            slice: 448,
            timed: 0,
        };
        let mut session = Session {
            cpu: &mut cpu,
            board: &mut board,
            horizon: &mut horizon,
            stopped: false,
            fault: None,
            follower: None,
        };
        for addr in [SOUND, 0xa05f_810c, 0xa05f_6908] {
            let shown = session.simple_load(now, addr, 4, 0).is_some();
            assert_eq!(shown, settled, "{addr:x} at {now}");
        }
        assert_eq!(session.simple_store(now, SOUND, 4, 0x1234_5678), settled);
        // Devices have no part in this one.
        assert!(session.simple_store(now, VRAM, 4, 0));
        assert!(session.simple_load(now, VRAM, 4, 0).is_some());
    }
}
