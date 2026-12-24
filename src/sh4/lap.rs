//! Prove that a loop does nothing but wait or count, and say where it gets.
//!
//! Two laps are interpreted on the side, or four if it reads a timer. A value may differ between them by a
//! step, as long as only operations that carry a step through unchanged use
//! it: moves, sums, and stores of whole words. If the step from the first lap
//! to the second is the one that the first started with, each later lap adds
//! it again (modulo 2^32), and everything else in the loop stays as it is.
//! Comparisons of such values limit how many laps that is true for.
//!
//! A loop may also wait for a timer. Then nothing else may change from lap to
//! lap, and the step is what one count more or less makes of a value.
//!
//! The ordinary interpreter supplies the results and costs, so this checks
//! only the algebra (Flycast 6c97987, core/hw/sh4/interpr/sh4_opcodes.cpp,
//! flyinghead and contributors, GPL v2).
use super::{Bus, Cpu, Fault, reios::Answer};
use crate::board::Access;
use std::cell::RefCell;

/// How many instructions a lap can have.
const LONGEST: usize = 160;

/// Memory that only the CPU changes until the next deadline.
pub(crate) trait Still {
    /// The value at an address, and the same place for all its mirrors.
    /// Fails for anything that is not plain memory.
    fn look(&self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault>;
    fn look_ahead(&self, addr: u32) -> Option<u16>;
    /// The answer to a BIOS call that changes nothing, if this is one.
    fn answer(&self, cpu: &Cpu) -> Option<Answer>;
    /// The timer whose counter is at an address.
    fn timer(&self, addr: u32) -> Option<Counter>;
}

/// A timer that counts down.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Counter {
    pub count: u32,
    /// The cycles its divider has seen, and how many bits of them it drops.
    pub phase: u32,
    pub shift: u32,
}

impl Counter {
    /// How far it counts in some more cycles.
    fn counts(&self, cycles: u64) -> u64 {
        ((u64::from(self.phase) + cycles) >> self.shift) - u64::from(self.phase >> self.shift)
    }
}

/// When the devices, and so the timers, next catch up with the CPU, and how
/// many cycles apart they do.
#[derive(Clone, Copy)]
pub(crate) struct Deadlines {
    pub next: i64,
    pub every: u32,
}

impl Deadlines {
    #[cfg(test)]
    pub(crate) const NEVER: Self = Self {
        next: i64::MAX,
        every: 448,
    };

    /// The cycles the devices have seen when an instruction starts.
    fn passed(&self, start: u64) -> u64 {
        let every = u64::from(self.every);
        let past = i64::try_from(start).map_or(i64::MAX, |start| start - self.next);
        u64::try_from(past).map_or(0, |past| (past / every + 1) * every)
    }
}

#[derive(Clone, Copy, Debug)]
struct Store {
    addr: u32,
    place: u32,
    size: usize,
    value: u32,
    /// What this store adds in each lap.
    step: u32,
    /// The instruction it belongs to.
    at: usize,
}

struct Trial<'a, M> {
    memory: &'a M,
    /// Every store so far, over both laps.
    stores: Vec<Store>,
    /// Everything read from memory as it was at the start.
    reads: RefCell<Vec<(u32, usize, u32)>>,
    /// Where instructions are, also those only looked at to pair or cost
    /// others.
    words: RefCell<Vec<u32>>,
    /// Words fetched and loaded by the current instruction.
    code: Vec<u16>,
    loads: Vec<u32>,
    /// BIOS calls, with the CPU that made them.
    calls: Vec<(Cpu, Answer)>,
    /// Timers read, by which instruction, and how many counts from now.
    timers: Vec<(u32, usize, Counter)>,
    later: u32,
    at: usize,
    changed: bool,
}

impl<M: Still> Trial<'_, M> {
    fn read(&self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let (place, value) = self.memory.look(addr, size, access)?;
        let overlaps =
            |s: &&Store| place < s.place + s.size as u32 && s.place < place + size as u32;
        if let Some(store) = self.stores.iter().rev().find(overlaps) {
            if store.place != place || store.size != size {
                return Err(Fault::Unsupported);
            }
            return Ok(store.value);
        }
        self.reads.borrow_mut().push((addr, size, value));
        Ok(value)
    }

    fn load(&mut self, addr: u32, size: usize) -> Result<u32, Fault> {
        if size == 4
            && let Some(timer) = self.memory.timer(addr)
        {
            // Only general registers are followed from here.
            if !self.code.last().is_some_and(|&op| is_long_load(op)) {
                return Err(Fault::Unsupported);
            }
            self.timers.push((addr, self.at, timer));
            // Not a load that is the same each time.
            self.loads.push(0);
            return Ok(timer.count.wrapping_sub(self.later));
        }
        let value = self.read(addr, size, Access::Read)?;
        self.loads.push(value);
        Ok(value)
    }

    fn store(&mut self, addr: u32, size: usize, value: u32) -> Result<(), Fault> {
        // Also finds out whether it is plain memory, and notes what was there.
        self.read(addr, size, Access::Read)?;
        let (place, _) = self.memory.look(addr, size, Access::Write)?;
        self.stores.push(Store {
            addr,
            place,
            size,
            value,
            step: 0,
            at: self.at,
        });
        Ok(())
    }
}

impl<M: Still> Bus for Trial<'_, M> {
    #[cfg(feature = "profile")]
    fn count_dispatch(&self, _: u16, _: u32) {
        crate::profile::add(crate::profile::Counter::ProbeInstructions, 1);
    }
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        let word = self.read(addr, 2, Access::Fetch)? as u16;
        self.words.get_mut().push(addr);
        self.code.push(word);
        Ok(word)
    }
    fn peek_code(&self, addr: u32) -> Option<u16> {
        // Whether an address is in RAM does not depend on any device.
        let word = self.memory.look_ahead(addr)?;
        // It is not executed, so it need not make sense. But it has to stay.
        self.reads.borrow_mut().push((addr, 2, word.into()));
        self.words.borrow_mut().push(addr);
        Some(word)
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
    fn status(&mut self, _: u32) {
        self.changed = true;
    }
    fn event(&mut self, _: u32, _: u32) {
        self.changed = true;
    }
}

/// MOV.L from memory at a general register into another.
fn is_long_load(op: u16) -> bool {
    op >> 12 == 5 || matches!(op & 0xf00f, 0x6002 | 0x6006 | 0x000e)
}

/// How many laps on a value stays within bounds.
fn within(value: i64, step: i64, low: i64, high: i64) -> u64 {
    match step {
        0 => u64::MAX,
        1.. => ((high - value) / step) as u64,
        _ => ((low - value) / step) as u64,
    }
}

/// How many laps on `a` compares to `b` as it does now, and neither wraps.
fn ordered([a, b]: [u32; 2], steps: [u32; 2], signed: bool, or_equal: bool) -> u64 {
    let (low, high) = if signed {
        (i32::MIN.into(), i32::MAX.into())
    } else {
        (0, u32::MAX.into())
    };
    let wide = |v: u32| {
        if signed {
            i64::from(v as i32)
        } else {
            v.into()
        }
    };
    let (a, b) = (wide(a), wide(b));
    let [da, db] = steps.map(|step| i64::from(step as i32));
    let least = i64::from(!or_equal);
    let (from, to) = if a - b >= least {
        (least, i64::MAX / 2)
    } else {
        (i64::MIN / 2, least - 1)
    };
    within(a, da, low, high)
        .min(within(b, db, low, high))
        .min(within(a - b, da - db, from, to))
}

/// How many laps on a value is still zero, or still is not.
fn zero(value: u32, step: u32) -> Option<u64> {
    let (value, step) = (i64::from(value as i32), i64::from(step as i32));
    match value {
        0 => (step == 0).then_some(u64::MAX),
        1.. => Some(within(value, step, 1, i32::MAX.into())),
        _ => Some(within(value, step, i32::MIN.into(), -1)),
    }
}

/// How many laps on an instruction does the same with registers that change
/// by `step` each. `None` if that cannot be told.
/// `loads` tells whether it loaded the same from memory in both laps.
fn repeats(op: u16, r: &[u32; 16], step: &[u32; 16], loads: bool) -> Option<u64> {
    let (n, m) = (usize::from(op >> 8 & 15), usize::from(op >> 4 & 15));
    let fixed = |registers: &[usize]| registers.iter().all(|&i| step[i] == 0);
    let always = |holds: bool| holds.then_some(u64::MAX);
    let pair = [r[n], r[m]];
    let steps = [step[n], step[m]];
    match op {
        // NOP, CLRT, SETT, RTS, BRA, BSR, conditional branches, MOVA, and
        // moves of immediates, literals, T and PR use no register, and
        // adding an immediate keeps the step.
        0x0009 | 0x0008 | 0x0018 | 0x000b => always(true),
        0x7000..=0x7fff | 0x9000..=0xbfff | 0xc700..=0xc7ff | 0xd000..=0xefff => always(true),
        0x8900..=0x89ff | 0x8b00..=0x8bff | 0x8d00..=0x8dff | 0x8f00..=0x8fff => always(true),
        // A BIOS call. It answers the same to the same arguments, and running
        // the server takes none but these.
        0x085b if r[7] == 2 => always(fixed(&[6, 7])),
        0x085b => always(fixed(&[4, 5, 6, 7])),
        // CMP/EQ #imm,R0
        0x8800..=0x88ff => zero(r[0].wrapping_sub(op as i8 as u32), step[0]),
        // MOV.L Rm,@(disp,Rn) and MOV.L @(disp,Rm),Rn
        0x1000..=0x1fff => always(fixed(&[n])),
        0x5000..=0x5fff => always(fixed(&[m])),
        _ => match op & 0xf00f {
            // MOV.L Rm,@Rn, with predecrement, and at R0
            0x2002 | 0x2006 => always(fixed(&[n])),
            0x0006 => always(fixed(&[n, 0])),
            // MOV.L @Rm,Rn, with postincrement, and at R0
            0x6002 | 0x6006 => always(fixed(&[m])),
            0x000e => always(fixed(&[m, 0])),
            // Shorter loads, and extensions
            0x6000 | 0x6001 | 0x6004 | 0x6005 => always(fixed(&[m]) && loads),
            0x600c..=0x600f => always(fixed(&[m])),
            // MOV, ADD, SUB, NEG
            0x6003 | 0x300c | 0x3008 | 0x600b => always(true),
            0x3000 => zero(r[n].wrapping_sub(r[m]), step[n].wrapping_sub(step[m])),
            0x3002 => Some(ordered(pair, steps, false, true)),
            0x3003 => Some(ordered(pair, steps, true, true)),
            0x3006 => Some(ordered(pair, steps, false, false)),
            0x3007 => Some(ordered(pair, steps, true, false)),
            0x2008 if n == m => zero(r[n], step[n]),
            _ => match op & 0xf0ff {
                // STS PR,Rn; MOVT; shifts left by 2, 8 and 16
                0x002a | 0x0029 | 0x4008 | 0x4018 | 0x4028 => always(true),
                // DT; CMP/PZ; CMP/PL
                0x4010 => zero(r[n].wrapping_sub(1), step[n]),
                0x4011 => Some(ordered([r[n], 0], [step[n], 0], true, true)),
                0x4015 => Some(ordered([r[n], 0], [step[n], 0], true, false)),
                // The rest of that group uses only Rn, save for these.
                _ if op >> 12 == 4 && !matches!(op & 15, 12 | 13 | 15) => {
                    always(fixed(&[n]) && loads)
                }
                // Any other uses no register but these.
                _ => always(fixed(&[n, m, 0]) && loads),
            },
        },
    }
}

/// The registers after an instruction, and what they gain each lap. If the
/// loop reads a timer, what they gain by each count since the first lap, as
/// read in the same lap and in the one before.
struct Step {
    elapsed: u64,
    cpu: Cpu,
    gain: [u32; 16],
    before: [u32; 16],
}

/// The timer that a loop reads.
struct Wait {
    addr: u32,
    timer: Counter,
    deadlines: Deadlines,
    /// When in a lap it is read.
    start: u64,
    /// How many counts later the loop still does the same.
    last: u64,
}

impl Wait {
    /// How far the timer has counted when an instruction starts.
    fn counts(&self, start: u64) -> u64 {
        self.timer.counts(self.deadlines.passed(start))
    }
}

/// A loop that comes back to where it started with the same steps every time.
pub(crate) struct Lap {
    steps: Vec<Step>,
    /// The state at the start, and what it gains each lap.
    start: Cpu,
    gain: [u32; 16],
    stores: Vec<Store>,
    reads: Vec<(u32, usize, u32)>,
    calls: Vec<(Cpu, Answer)>,
    /// The last lap, counted from zero, sure to go as the first did.
    last: u64,
    wait: Option<Wait>,
}

struct Traced {
    /// When each instruction ends, and the general registers then.
    steps: Vec<(u64, [u32; 16])>,
    /// The rest of the CPU after each, if asked for.
    cpus: Vec<Cpu>,
    end: Cpu,
    /// Which words and loads each instruction ends with.
    ends: Vec<(usize, usize)>,
    code: Vec<u16>,
    loads: Vec<u32>,
}

/// One lap from `cpu`, back to the same instruction of the same call.
/// Most of the time there is none, so `whole` CPUs are for later laps.
fn trace<M: Still>(cpu: &Cpu, bus: &mut Trial<M>, whole: bool) -> Option<Traced> {
    let mut trial = cpu.clone();
    let mut cpus = Vec::new();
    let mut steps = Vec::with_capacity(LONGEST);
    let mut ends = Vec::with_capacity(LONGEST);
    let mut elapsed = 0;
    bus.code.clear();
    bus.loads.clear();
    while steps.len() < LONGEST {
        bus.at = steps.len();
        elapsed += u64::from(trial.step_decoded(bus).ok()?);
        if bus.changed || trial.sleeping {
            return None;
        }
        steps.push((elapsed, trial.r));
        if whole {
            cpus.push(trial.clone());
        }
        ends.push((bus.code.len(), bus.loads.len()));
        // A function called twice each lap returns to different places.
        if trial.pc == cpu.pc && trial.r[15] == cpu.r[15] && trial.pr == cpu.pr {
            return (elapsed > 0).then(|| Traced {
                steps,
                cpus,
                end: trial,
                ends,
                code: std::mem::take(&mut bus.code),
                loads: std::mem::take(&mut bus.loads),
            });
        }
    }
    None
}

fn gains(from: &[u32; 16], to: &[u32; 16]) -> [u32; 16] {
    std::array::from_fn(|i| to[i].wrapping_sub(from[i]))
}

/// What the loop reads and leaves as it was. `None` if it also stores to its
/// own code, even what is there, or something else than it did before.
fn unchanged(
    memory: &impl Still,
    stores: &[Store],
    mut reads: Vec<(u32, usize, u32)>,
    words: &[u32],
) -> Option<Vec<(u32, usize, u32)>> {
    let overlap = |s: &Store, place: u32, size: usize| {
        place < s.place + s.size as u32 && s.place < place + size as u32
    };
    if !stores.is_empty() {
        for &addr in words {
            let (place, _) = memory.look(addr, 2, Access::Fetch).ok()?;
            if stores.iter().any(|s| overlap(s, place, 2)) {
                return None;
            }
        }
    }
    for (i, store) in stores.iter().enumerate() {
        let places = |s: &Store| s.place;
        if stores[i + 1..].iter().map(places).any(|p| p == store.place) {
            continue;
        }
        let (_, before) = memory.look(store.addr, store.size, Access::Read).ok()?;
        if store.value.wrapping_sub(before) != store.step {
            return None;
        }
    }
    // What the loop stores is no longer as it was read.
    reads.sort_unstable();
    reads.dedup();
    let mut stored = false;
    reads.retain(|&(addr, size, _)| {
        let place = memory
            .look(addr, size, Access::Read)
            .map(|(place, _)| place);
        let Some(store) = stores
            .iter()
            .find(|s| place.is_ok_and(|p| overlap(s, p, size)))
        else {
            return true;
        };
        // Read in part, or with something else.
        stored |= place != Ok(store.place) || size != store.size;
        false
    });
    if stored {
        return None;
    }
    Some(reads)
}

impl Lap {
    /// Follow the CPU around the loop it is in, if it is in one like that.
    pub(crate) fn find(cpu: &Cpu, memory: &impl Still, deadlines: Deadlines) -> Option<Self> {
        let mut bus = Trial {
            memory,
            stores: Vec::new(),
            reads: RefCell::default(),
            words: RefCell::default(),
            code: Vec::new(),
            loads: Vec::new(),
            calls: Vec::new(),
            timers: Vec::new(),
            later: 0,
            at: 0,
            changed: false,
        };
        let first = trace(cpu, &mut bus, false)?;
        let half = bus.stores.len();
        let next = &first.end;
        let gain = gains(&cpu.r, &next.r);
        // Only general registers and memory can differ from lap to lap.
        let mut same = next.clone();
        same.r = cpu.r;
        if same != *cpu {
            return None;
        }
        if !bus.timers.is_empty() {
            return Self::find_wait(cpu, bus, &first, deadlines);
        }
        let second = trace(next, &mut bus, true)?;
        if second.code != first.code || second.ends != first.ends || bus.stores.len() != 2 * half {
            return None;
        }
        let mut same = second.end.clone();
        if gains(&next.r, &same.r) != gain {
            return None;
        }
        same.r = cpu.r;
        if same != *cpu {
            return None;
        }

        // The last store to each place says what a lap leaves there.
        let (stores, again) = bus.stores.split_at_mut(half);
        for (store, again) in stores.iter_mut().zip(again) {
            if (store.place, store.size, store.at) != (again.place, again.size, again.at) {
                return None;
            }
            store.step = again.value.wrapping_sub(store.value);
            if store.size != 4 && store.step != 0 {
                return None;
            }
        }
        let mut stores = bus.stores;
        stores.truncate(half);
        let words = bus.words.into_inner();
        let reads = unchanged(memory, &stores, bus.reads.into_inner(), &words)?;

        let mut last = u64::MAX;
        let mut before = (&cpu.r, &next.r);
        let mut from = (0, 0);
        for (i, &to) in first.ends.iter().enumerate() {
            let loads = first.loads[from.1..to.1] == second.loads[from.1..to.1];
            let step = gains(before.0, before.1);
            for &op in &first.code[from.0..to.0] {
                // A delayed branch changes no register that its slot uses.
                last = last.min(repeats(op, before.0, &step, loads)?);
            }
            before = (&first.steps[i].1, &second.steps[i].1);
            from = to;
        }
        if last == 0 {
            return None;
        }
        // Only general registers differ from those of the second lap.
        let steps = first.steps.into_iter().zip(second.cpus);
        let steps = steps
            .map(|((elapsed, r), again)| Step {
                elapsed,
                gain: gains(&r, &again.r),
                before: [0; 16],
                cpu: Cpu { r, ..again },
            })
            .collect();
        Some(Self {
            steps,
            start: cpu.clone(),
            gain,
            stores,
            reads,
            calls: bus.calls,
            last,
            wait: None,
        })
    }

    /// `find` for a loop that reads a timer once a lap, from its first lap.
    /// Only what it makes of that count may differ from lap to lap.
    fn find_wait<M: Still>(
        cpu: &Cpu,
        mut bus: Trial<M>,
        first: &Traced,
        deadlines: Deadlines,
    ) -> Option<Self> {
        let &[(addr, at, timer)] = &bus.timers[..] else {
            return None;
        };
        let half = bus.stores.len();
        let start = &first.end;
        // A lap that reads the same count, one that reads the next, and one
        // that reads the same after that.
        let same = trace(start, &mut bus, true)?;
        // Only the first lap can differ in what it reads and asks for, as the
        // rest start with the same registers but for the count.
        let reads = bus.reads.borrow().len();
        let calls = bus.calls.clone();
        bus.later = 1;
        let late = trace(start, &mut bus, false)?;
        bus.later = 0;
        let start_late = &late.end;
        let after = trace(start_late, &mut bus, false)?;
        for lap in [&same, &late, &after] {
            if (&lap.code, &lap.ends, &lap.loads) != (&first.code, &first.ends, &first.loads) {
                return None;
            }
        }
        // Nothing of a count is left a lap later.
        let mut general = start_late.clone();
        general.r = start.r;
        if [&same.end, &after.end, &general] != [start; 3] {
            return None;
        }
        if bus.stores.len() != 4 * half {
            return None;
        }
        let read = |&(a, i, _): &(u32, usize, Counter)| (a, i) == (addr, at);
        if bus.timers.len() != 4 || !bus.timers.iter().all(read) {
            return None;
        }
        let (stores, again) = bus.stores.split_at(half);
        let what = |s: &Store| (s.place, s.size, s.at, s.value);
        if !again
            .iter()
            .map(what)
            .eq(stores.iter().cycle().take(3 * half).map(what))
        {
            return None;
        }
        let mut stores = bus.stores;
        stores.truncate(half);
        let mut seen = bus.reads.into_inner();
        seen.truncate(reads);
        let reads = unchanged(bus.memory, &stores, seen, &bus.words.into_inner())?;

        // The counter must not start again either.
        let mut last = u64::from(timer.count);
        let mut before = [&cpu.r, &start.r, &start.r, &start_late.r];
        let mut from = 0;
        let mut steps = Vec::with_capacity(same.steps.len());
        for (i, &(to, _)) in first.ends.iter().enumerate() {
            let [r_first, r, r_late, r_after] = before;
            let (this, previous) = (gains(r, r_late), gains(r, r_after));
            for &op in &first.code[from..to] {
                let on_this = repeats(op, r, &this, true)?.min(repeats(op, r_first, &this, true)?);
                let on_previous = repeats(op, r, &previous, true)?;
                // Compares one count with the other.
                if on_this.max(on_previous) < u64::MAX {
                    return None;
                }
                last = last.min(on_this).min(on_previous);
            }
            before = [first, &same, &late, &after].map(|lap| &lap.steps[i].1);
            from = to;
            let [_, r, r_late, r_after] = before;
            steps.push(Step {
                elapsed: same.steps[i].0,
                gain: gains(r, r_late),
                before: gains(r, r_after),
                cpu: same.cpus[i].clone(),
            });
        }
        Some(Self {
            start: cpu.clone(),
            gain: [0; 16],
            stores,
            reads,
            calls,
            last: u64::MAX,
            wait: Some(Wait {
                addr,
                timer,
                deadlines,
                start: at.checked_sub(1).map_or(0, |i| steps[i].elapsed),
                last,
            }),
            steps,
        })
    }

    fn period(&self) -> u64 {
        self.steps[self.steps.len() - 1].elapsed
    }

    /// How many whole laps end before `cycles` have passed.
    pub(crate) fn whole(&self, cycles: u64) -> u64 {
        // The last instruction may be paired and cost nothing. A slice that
        // ended with the lap would stop before it, so stay clear of that.
        let laps = (cycles.saturating_sub(1) / self.period()).min(self.last.saturating_add(1));
        let Some(wait) = &self.wait else {
            return laps;
        };
        // As many as read a count that makes no difference.
        let (mut some, mut most) = (0, laps);
        while some < most {
            let laps = most - (most - some) / 2;
            if self.counts(wait, laps - 1) <= wait.last {
                some = laps;
            } else {
                most = laps - 1;
            }
        }
        some
    }

    /// How far the timer has counted when a lap reads it.
    fn counts(&self, wait: &Wait, lap: u64) -> u64 {
        wait.counts(lap * self.period() + wait.start)
    }

    /// What the timer reads some instructions into a lap, once the devices
    /// have caught up.
    pub(crate) fn count(&self, (lap, at): (u64, usize)) -> Option<(u32, u32)> {
        let wait = self.wait.as_ref()?;
        let into = at.checked_sub(1).map_or(0, |i| self.steps[i].elapsed);
        let counts = wait.counts(lap * self.period() + into);
        let count = u64::from(wait.timer.count).checked_sub(counts);
        // No counter reads this, so one that has started again is noticed.
        Some((wait.addr, count.map_or(u32::MAX, |count| count as u32)))
    }

    /// The CPU after a number of whole laps, and when it gets there.
    pub(crate) fn turns(&self, laps: u64) -> (u64, Cpu) {
        let cpu = match (&self.wait, laps.checked_sub(1)) {
            (Some(wait), Some(lap)) => {
                let end = &self.steps[self.steps.len() - 1];
                end.cpu.moved(&end.gain, self.counts(wait, lap))
            }
            _ => self.start.moved(&self.gain, laps),
        };
        (laps * self.period(), cpu)
    }

    /// The CPU at the first instruction boundary `cycles` or more after the
    /// start, when it gets there, and how many instructions into which lap
    /// that is. `None` if the loop may have ended by then.
    pub(crate) fn after(&self, cycles: u64) -> Option<(u64, Cpu, (u64, usize))> {
        let lap = cycles.saturating_sub(1) / self.period();
        if lap > self.last {
            return None;
        }
        let rest = cycles - lap * self.period();
        let at = self.steps.partition_point(|step| step.elapsed < rest);
        let step = &self.steps[at];
        let elapsed = lap * self.period() + step.elapsed;
        let cpu = if let Some(wait) = &self.wait {
            // Some registers still have what the CPU came with in the first.
            let before = self.counts(wait, lap.checked_sub(1)?);
            let counts = self.counts(wait, lap);
            if counts > wait.last {
                return None;
            }
            step.cpu
                .moved(&step.gain, counts)
                .moved(&step.before, before)
        } else {
            step.cpu.moved(&step.gain, lap)
        };
        Some((elapsed, cpu, (lap, at + 1)))
    }

    /// What is in each place the loop stores to, `at` instructions into a
    /// lap: the address, size and value.
    pub(crate) fn stored(
        &self,
        (lap, at): (u64, usize),
    ) -> impl Iterator<Item = (u32, usize, u32)> + '_ {
        // Instructions still to come last stored one lap ago. If there was
        // none, `unchanged` has made sure that it would have left what is
        // there.
        let value = move |s: &Store| {
            let laps = if s.at < at { lap } else { lap.wrapping_sub(1) };
            s.value.wrapping_add(s.step.wrapping_mul(laps as u32))
        };
        let later = move |s: &Store| (s.at < at, s.at);
        self.stores
            .iter()
            .enumerate()
            .filter(move |&(i, store)| {
                !self.stores.iter().enumerate().any(|(j, other)| {
                    other.place == store.place && (later(other), j) > (later(store), i)
                })
            })
            .map(move |(_, store)| (store.addr, store.size, value(store)))
    }

    /// Everything the loop reads that it does not store.
    pub(crate) fn reads(&self) -> &[(u32, usize, u32)] {
        &self.reads
    }

    /// The BIOS calls the loop makes, and the answers it goes by.
    pub(crate) fn calls(&self) -> &[(Cpu, Answer)] {
        &self.calls
    }
}

impl Cpu {
    fn moved(&self, gain: &[u32; 16], times: u64) -> Self {
        let mut cpu = self.clone();
        for (r, gain) in cpu.r.iter_mut().zip(gain) {
            *r = r.wrapping_add(gain.wrapping_mul(times as u32));
        }
        cpu
    }
}
