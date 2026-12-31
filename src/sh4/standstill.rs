//! Find out that code only waits for time to pass, however it goes about it.
//!
//! The code is interpreted on the side while the clock stands still. If it
//! comes back to exactly where it was, then only time, an interrupt or a device
//! gets it any further, and time may as well pass at once.
//!
//! That does not tell for how long. The code may wait for a time of its own, or
//! do something every so often. So only a short while passes before it runs
//! again and sees for itself, and it is late by one or two of those at most. `lap` proves more
//! and is never late, but only about simple loops.
//!
//! This only lets time pass between two instructions. A mistake here costs
//! time and never changes a result.
use super::{Bus, Cpu, Fault, Registers, Still, reios::Answer};
use crate::board::Access;
use std::mem::offset_of;

/// How many instructions the code may take to come around. Shorter loops are
/// for `lap`, or take little to run.
const LONGEST: usize = 8192;
const SHORTEST: usize = 256;
/// How many places it may store to. That is a few calls' worth of stack, where
/// code that fills memory soon has more.
const MOST_STORED: usize = 64;
/// How many times it could have come around, and how many cycles, before it runs
/// again.
const LAPS: u64 = 32;
const SPAN: u64 = 100_000;

const SLOTS: usize = size_of::<Registers>() / 4;

/// Whether a register is the code's own. Handlers of interrupts use the others,
/// and only generated code keeps T apart from SR.
fn is_own(index: usize) -> bool {
    let at = 4 * index;
    let bank = offset_of!(Registers, bank);
    let others = [
        offset_of!(Registers, ssr),
        offset_of!(Registers, spc),
        offset_of!(Registers, sgr),
        offset_of!(Registers, t),
    ];
    !(bank..bank + 32).contains(&at) && !others.contains(&at)
}

/// How often to see which registers change. Missing one costs another look.
const SAMPLED: usize = 7;

/// Any other time will do.
const PASSED: u32 = 12_345;

/// Privileged mode, in SR.
const MODE: u32 = 1 << 30;

/// Runs code beside the machine. What it stores stays here.
struct Aside<'a, M> {
    memory: &'a M,
    /// Where it stored, and what is there now.
    stored: Vec<(u32, usize, u32)>,
    calls: Vec<(Cpu, Answer)>,
    /// What it loaded from where it has not stored.
    reads: Vec<(u32, usize, u32)>,
    /// How far timers have counted since.
    passed: u32,
    /// How often it read a timer.
    timed: u32,
    /// It did something that cannot be done aside.
    changed: bool,
}

impl<'a, M: Still> Aside<'a, M> {
    fn new(memory: &'a M) -> Self {
        Self {
            memory,
            stored: Vec::new(),
            calls: Vec::new(),
            reads: Vec::new(),
            passed: 0,
            timed: 0,
            changed: false,
        }
    }

    fn load(&mut self, addr: u32, size: usize) -> Result<u32, Fault> {
        if size == 4
            && let Some(timer) = self.memory.timer(addr)
        {
            self.timed += 1;
            return Ok(timer.count.wrapping_sub(self.passed));
        }
        let (place, value) = self.memory.look(addr, size, Access::Read)?;
        let end = place + size as u32;
        let overlaps = |s: &&(u32, usize, u32)| place < s.0 + s.1 as u32 && s.0 < end;
        match self.stored.iter().find(overlaps) {
            None => {
                self.reads.push((addr, size, value));
                Ok(value)
            }
            Some(&(at, had, value)) if (at, had) == (place, size) => Ok(value),
            Some(_) => Err(Fault::Unsupported),
        }
    }

    fn store(&mut self, addr: u32, size: usize, value: u32) -> Result<(), Fault> {
        // Also finds out whether it is plain memory, and stored to otherwise.
        self.load(addr, size)?;
        let (place, _) = self.memory.look(addr, size, Access::Write)?;
        let full = self.stored.len() == MOST_STORED;
        match self.stored.iter_mut().find(|s| s.0 == place) {
            Some(s) => s.2 = value,
            None if full => return Err(Fault::Unsupported),
            None => self.stored.push((place, size, value)),
        }
        Ok(())
    }

    /// Do one instruction and return what it costs. `None` if that takes the
    /// real machine.
    fn step(&mut self, cpu: &mut Cpu) -> Option<u32> {
        let cost = cpu.step_decoded(self).ok()?;
        (!self.changed && !cpu.sleeping).then_some(cost)
    }
}

impl<M: Still> Bus for Aside<'_, M> {
    // Code that changes itself is seen as it was. That costs time at most.
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        Ok(self.memory.look(addr, 2, Access::Fetch)?.1 as u16)
    }
    fn mapped(&self) -> bool {
        self.memory.mapped()
    }
    fn peek_code(&self, addr: u32) -> Option<u16> {
        self.memory.look_ahead(addr)
    }
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        Ok(self.load(addr, 1)? as u8)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        Ok(self.load(addr, 2)? as u16)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        self.load(addr, 4)
    }
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault> {
        self.store(addr, 1, value.into())
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault> {
        self.store(addr, 2, value.into())
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        self.store(addr, 4, value)
    }
    fn bios(&mut self, cpu: &mut Cpu) -> Result<(), Fault> {
        let answer = self.memory.answer(cpu).ok_or(Fault::Unsupported)?;
        self.calls.push((cpu.clone(), answer.clone()));
        if let Some((addr, words)) = answer.result {
            for (i, word) in (0..).zip(words) {
                self.store(addr.wrapping_add(4 * i), 4, word)?;
            }
        }
        cpu.r[0] = answer.r0.unwrap_or(cpu.r[0]);
        cpu.pc = cpu.pr;
        Ok(())
    }
    // Which interrupts to take is for the CPU alone. Its mode is not.
    fn status(&mut self, value: u32) {
        self.changed |= value & MODE == 0;
    }
    fn event(&mut self, _: u32, _: u32) {
        self.changed = true;
    }
}

/// Where the CPU is: the instruction, and the call and thread it belongs to.
type Place = (u32, u32, u32);

fn place(cpu: &Cpu) -> Place {
    (cpu.pc, cpu.pr, cpu.r[15])
}

fn words(cpu: &Cpu) -> &[u32; SLOTS] {
    bytemuck::cast_ref(&cpu.regs)
}

/// Code that gets nowhere by itself.
#[derive(Clone)]
pub(crate) struct Standstill {
    /// Everywhere it comes through.
    path: Vec<Place>,
    /// What it asks the BIOS each time around.
    calls: Vec<(Cpu, Answer)>,
    /// The memory that it reads and does not store to.
    reads: Vec<(u32, usize, u32)>,
    /// Registers that it leaves alone, by index. One that changes means that
    /// it gets on after all.
    registers: Vec<(usize, u32)>,
    /// How often it reads a timer each time around.
    pub timed: u32,
    /// How many cycles that takes.
    pub lap: u64,
    /// How many may pass at once.
    pub span: u64,
}

impl Standstill {
    /// The code that the CPU is in, if it is like that.
    pub(crate) fn find(cpu: &Cpu, memory: &impl Still) -> Option<Self> {
        if cpu.sr & MODE == 0 {
            return None;
        }
        let mut aside = Aside::new(memory);
        let mut cpu = cpu.clone();
        let (mut limit, mut elapsed) = (512, 0);
        let mut changes = [0; SLOTS];
        // It may first have to forget what it knows of earlier times. So keep
        // looking from later on, and for longer.
        let mut path = Vec::with_capacity(LONGEST);
        let (mut start, mut before) = (cpu.clone(), Vec::new());
        loop {
            path.push(place(&cpu));
            elapsed += u64::from(aside.step(&mut cpu)?);
            if path.len().is_multiple_of(SAMPLED) {
                let words = words(&cpu).iter().zip(words(&start));
                for (changes, (now, before)) in changes.iter_mut().zip(words) {
                    *changes |= now ^ before;
                }
            }
            if place(&cpu) == place(&start) && cpu == start && aside.stored == before {
                break;
            }
            if path.len() == LONGEST {
                return None;
            }
            if path.len() == limit {
                limit *= 4;
                (start, before) = (cpu.clone(), aside.stored.clone());
                path.clear();
                elapsed = 0;
                changes = [0; SLOTS];
                aside.calls.clear();
                aside.reads.clear();
                aside.timed = 0;
            }
        }
        if path.len() < SHORTEST {
            return None;
        }
        let (timed, calls) = (aside.timed, std::mem::take(&mut aside.calls));
        let mut reads = std::mem::take(&mut aside.reads);
        // Those that hold a time look unchanged too. So go around once more at
        // another one.
        aside.passed = PASSED;
        for _ in 0..path.len() {
            aside.step(&mut cpu)?;
        }
        let words = words(&cpu).iter().zip(words(&start));
        let registers = (0..).zip(words).zip(changes);
        let registers = registers
            .filter(|&((i, (now, before)), changes)| now == before && changes == 0 && is_own(i))
            .map(|((i, (&now, _)), _)| (i, now))
            .collect();
        reads.sort_unstable();
        reads.dedup();
        Some(Self {
            path,
            calls,
            reads,
            registers,
            timed,
            lap: elapsed,
            span: SPAN.min(LAPS * elapsed),
        })
    }

    /// Whether the CPU is in this code again, has got nowhere since, and neither
    /// the BIOS nor memory has anything new for it.
    pub(crate) fn is_back(&self, cpu: &Cpu, memory: &impl Still) -> bool {
        let answers = |(cpu, answer): &(Cpu, Answer)| memory.answer(cpu).as_ref() == Some(answer);
        let holds = |&(addr, size, value): &(u32, usize, u32)| {
            let now = memory.look(addr, size, Access::Read);
            now.is_ok_and(|(_, now)| now == value)
        };
        // It does not count a branch by itself, but generated code can be there.
        let next = || {
            let mut cpu = cpu.clone();
            Aside::new(memory).step(&mut cpu)?;
            Some(place(&cpu))
        };
        let known = |place| self.path.contains(&place);
        (known(place(cpu)) || next().is_some_and(known))
            && self
                .registers
                .iter()
                .all(|&(i, value)| words(cpu)[i] == value)
            && self.calls.iter().all(answers)
            && self.reads.iter().all(holds)
    }
}
