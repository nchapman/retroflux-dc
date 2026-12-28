//! Generated code against the interpreter. Time is the number of instructions
//! here, because how long they take may differ.
use super::*;
use retroflux_recompiler::Builder;
use retroflux_recompiler::testing::{Lockstep, Random, Subject, shrink};

const CODE: u32 = 0x8c01_0000;
const VECTORS: u32 = 0x8c02_0000;
const DATA: u32 = 0x8c03_0000;
const VRAM: u32 = 0xa500_1000;
const QUEUE: u32 = 0xe000_0020;
const WINDOW: usize = 512;

/// A CPU whose registers stay as generated code has them.
struct Subjected {
    cpu: Cpu,
    board: Board,
    fault: Option<Fault>,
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
        let bases = [
            DATA,
            DATA + 128,
            DATA & 0x1fff_ffff | 64,
            DATA | 0x2000_0000,
            VRAM,
            QUEUE,
        ];
        for r in &mut cpu.r[8..] {
            *r = bases[random.below(6) as usize] + random.below(16) * 8;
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
            board.write32(VRAM + at, random.next()).unwrap();
        }
        Self {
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
        };
        let mut session = Session {
            cpu: &mut self.cpu,
            board: &mut self.board,
            horizon: &mut horizon,
            stopped: false,
            fault: None,
        };
        let result = run(&mut session, clock);
        self.fault = self.fault.or(session.fault);
        result
    }
}

impl Machine for Subjected {
    fn parts(&mut self) -> Parts<'_> {
        let (ram, queues, code_map) = self.board.parts();
        Parts {
            registers: self.cpu.regs.words(),
            regions: [ram, queues],
            code_map,
        }
    }

    fn load(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, note: u8) -> Option<u32> {
        self.session(Some(clock), |s, c| s.load(c.unwrap(), addr, width, note))
    }

    fn store(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, value: u32) -> Option<()> {
        self.session(Some(clock), |s, c| s.store(c.unwrap(), addr, width, value))
    }

    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        self.session(Some(clock), |s, c| s.call(c.unwrap(), id, arg))
    }
}

impl Subject for Subjected {
    type State = (Cpu, Vec<u8>, Vec<u8>, Vec<u8>, Option<Fault>);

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
        (self.cpu.clone(), code, data, vram, self.fault)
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
        _ if op >= 0xf000 => op,
        _ => op & !0x0800,
    }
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
    let seeds = std::env::var("SH4_SEEDS").map_or(300, |n| n.parse().unwrap());
    for seed in 0..seeds {
        let words = program(&mut Random::new(seed + 1), &encodings);
        if check(&mut lockstep, seed, &words).is_ok() {
            continue;
        }
        let fails = |words: &[u16]| check(&mut lockstep, seed, words).is_err();
        let words = shrink(words, &9, fails);
        let mismatch = check(&mut lockstep, seed, &words).unwrap_err();
        panic!("seed {seed}:\n{}{mismatch}", listing(&words));
    }
    assert!(lockstep.compiler().stats().blocks > seeds);
}
