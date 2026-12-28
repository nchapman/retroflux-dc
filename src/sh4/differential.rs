//! Compare each production step with tools/sh4-probe's Flycast trace.
use super::{Bus, Cpu, Fault};
use crate::board::Board;

const BASE: u32 = 0x8c00_0000;

#[derive(Default)]
struct Probe {
    bytes: Vec<u8>,
    effects: Vec<String>,
    ccn: Ccn,
    board: Option<Box<Board>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Ccn {
    expevt: u32,
    tra: u32,
    intevt: u32,
    tea: u32,
    pteh: u32,
}

const CCN: u32 = 0xff00_0000;

impl Probe {
    fn enable_mmu(&mut self, pteh: u32, sr: u32) {
        let mut board = Box::<Board>::default();
        board.write32(CCN, pteh).unwrap();
        board.write32(CCN + 0x10, 1).unwrap();
        board.status(sr);
        self.board = Some(board);
    }

    fn inject(&mut self, lines: u32, ipra: u16) {
        const SB: u32 = 0xa05f_0000;
        const TMU: u32 = 0xffd8_0000;
        let board = self.board.get_or_insert_with(Box::default);
        // Route a sticky vertical interrupt through the selected Holly masks.
        board.write32(SB + 0x80d8, 0x0003_0000).unwrap();
        board.write32(SB + 0x80cc, 0x0002_0001).unwrap();
        board.write16(0xffd0_0004, ipra).unwrap();
        for i in 0..3 {
            let mask = if lines & (1 << i) != 0 { 8 } else { 0 };
            board.write32(SB + 0x6930 - i * 16, mask).unwrap();
            board.write32(TMU + 12 + i * 12, 0).unwrap();
            board.write16(TMU + 16 + i * 12, 32).unwrap();
        }
        // Underflow the selected channels. This is setup, not CPU time.
        board.write8(TMU + 4, (lines >> 3) as u8).unwrap();
        board.advance(16);
        board.write8(TMU + 4, 0).unwrap();
    }

    fn snapshot(&mut self) -> &Ccn {
        if let Some(board) = &mut self.board {
            self.ccn.tea = board.read32(CCN + 12).unwrap();
            self.ccn.pteh = board.read32(CCN).unwrap();
        }
        &self.ccn
    }
}

macro_rules! accesses {
    ($read:ident,$write:ident,$ty:ty) => {
        fn $read(&mut self, addr: u32) -> Result<$ty, Fault> {
            let size = size_of::<$ty>();
            let value = if let Some(board) = &mut self.board {
                board.$read(addr)?
            } else {
                let i = (addr - BASE) as usize;
                <$ty>::from_le_bytes(self.bytes[i..i + size].try_into().unwrap())
            };
            self.effects.push(format!("r{size}:{addr:x}:{value:x}"));
            Ok(value)
        }
        fn $write(&mut self, addr: u32, value: $ty) -> Result<(), Fault> {
            let size = size_of::<$ty>();
            if let Some(board) = &mut self.board {
                board.$write(addr, value)?;
            } else {
                let i = (addr - BASE) as usize;
                self.bytes[i..i + size].copy_from_slice(&value.to_le_bytes());
            }
            self.effects.push(format!("w{size}:{addr:x}:{value:x}"));
            Ok(())
        }
    };
}
impl Bus for Probe {
    accesses!(read8, write8, u8);
    accesses!(read16, write16, u16);
    accesses!(read32, write32, u32);
    accesses!(read64, write64, u64);
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        let i = (addr - BASE) as usize;
        Ok(u16::from_le_bytes(self.bytes[i..i + 2].try_into().unwrap()))
    }
    fn interrupt(&self) -> Option<(u8, u32)> {
        self.board.as_deref().and_then(Bus::interrupt)
    }
    fn event(&mut self, offset: u32, value: u32) {
        match offset {
            0x20 => self.ccn.tra = value,
            0x24 => self.ccn.expevt = value,
            0x28 => self.ccn.intevt = value,
            _ => panic!("unexpected CCN event"),
        }
    }
}

fn hex(s: &str) -> u32 {
    u32::from_str_radix(s, 16).unwrap()
}

fn change(cpu: &mut Cpu, field: &str, value: u32) {
    let reg = match field {
        "pc" => &mut cpu.pc,
        "sr" => &mut cpu.sr,
        "fpscr" => &mut cpu.fpscr,
        "fpul" => &mut cpu.fpul,
        "pr" => &mut cpu.pr,
        "mach" => &mut cpu.mach,
        "macl" => &mut cpu.macl,
        "gbr" => &mut cpu.gbr,
        "vbr" => &mut cpu.vbr,
        "ssr" => &mut cpu.ssr,
        "spc" => &mut cpu.spc,
        "sgr" => &mut cpu.sgr,
        "dbr" => &mut cpu.dbr,
        _ => {
            let i = field[1..].parse::<usize>().unwrap();
            match &field[..1] {
                "r" => &mut cpu.r[i],
                "b" => &mut cpu.bank[i],
                "f" => &mut cpu.fr[i],
                "x" => &mut cpu.xf[i],
                _ => panic!("bad field {field}"),
            }
        }
    };
    *reg = value;
}

#[test]
fn flycast_step_registers_effects_and_issue_cycles() {
    let mut bus = Probe::default();
    let mut cpu = Cpu::default();
    let mut expected = cpu.clone();
    let mut case = "";
    let mut ccn = Ccn::default();
    let mut cases = 0;
    let mut polls = 0;
    let mut elapsed = 0;
    let mut steps = 0;
    for (line, row) in include_str!("../../tools/sh4-probe/trace.txt")
        .lines()
        .enumerate()
    {
        let line = line + 1;
        let mut parts = row.split_ascii_whitespace();
        let first = parts.next().unwrap();
        if let Some(name) = first.strip_prefix('@') {
            cases += 1;
            case = name;
            bus = Probe::default();
            bus.bytes
                .extend(parts.flat_map(|word| (hex(word) as u16).to_le_bytes()));
            bus.bytes.resize(4096, 0);
            ccn = Ccn::default();
            elapsed = 0;
            expected = Cpu::from(crate::sh4::Registers {
                sr: 0,
                fpscr: 0,
                ..crate::sh4::Registers::default()
            });
            continue;
        }
        let mut effects = Vec::new();
        let mut ticks = None;
        let mut mmu = false;
        let pc = cpu.pc;
        if first == "!" {
            let lines = hex(parts.next().unwrap());
            let ipra = hex(parts.next().unwrap());
            bus.inject(lines, ipra.try_into().unwrap());
        } else if first != "=" {
            assert_eq!(pc, hex(first), "{case} line {line} elapsed={elapsed}");
            assert_eq!(
                u32::from(bus.fetch(cpu.pc).unwrap()),
                hex(parts.next().unwrap()),
                "{case} line {line} pc={pc:x} elapsed={elapsed}"
            );
        }
        for token in parts {
            if let Some((key, bits)) = token.split_once('=') {
                match key {
                    "at" if first == "=" && bits == "1" => mmu = true,
                    "expevt" => ccn.expevt = hex(bits),
                    "tra" => ccn.tra = hex(bits),
                    "intevt" => ccn.intevt = hex(bits),
                    "tea" => ccn.tea = hex(bits),
                    "pteh" => ccn.pteh = hex(bits),
                    "ticks" => ticks = Some(hex(bits)),
                    _ => change(&mut expected, key, hex(bits)),
                }
            } else {
                effects.push(token);
            }
        }
        if first == "=" {
            if mmu {
                bus.enable_mmu(ccn.pteh, expected.sr);
            }
            cpu = expected.clone();
            continue;
        }
        bus.effects.clear();
        let actual = if first == "!" {
            polls += 1;
            cpu.poll_interrupt(&mut bus);
            0
        } else {
            steps += 1;
            cpu.step(&mut bus).unwrap()
        };
        assert_eq!(
            Some(actual),
            ticks,
            "{case} line {line} pc={pc:x} elapsed={elapsed}: {row}"
        );
        assert_eq!(
            bus.effects, effects,
            "{case} line {line} pc={pc:x} elapsed={elapsed}: {row}"
        );
        assert_eq!(
            bus.snapshot(),
            &ccn,
            "{case} line {line} pc={pc:x} elapsed={elapsed}: {row}"
        );
        // Pipeline pairing is private; its observable effect is charged ticks.
        expected.timing = cpu.timing.clone();
        assert_eq!(
            cpu, expected,
            "{case} line {line} pc={pc:x} elapsed={elapsed}: {row}"
        );
        elapsed += actual;
    }
    assert_eq!((cases, steps, polls), (236, 4266, 105));
}
