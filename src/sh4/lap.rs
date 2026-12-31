//! Prove that a loop does nothing but wait or count, and say where it gets.
//!
//! Two laps are interpreted on the side. A value may differ between them by a
//! step, as long as only operations that carry a step through unchanged use
//! it: moves, sums, and stores of whole words. If the step from the first lap
//! to the second is the one that the first started with, each later lap adds
//! it again (modulo 2^32), and everything else in the loop stays as it is.
//! Comparisons of such values limit how many laps that is true for.
//!
//! A loop may also wait for a timer. Then nothing else may change from lap to
//! lap but what it makes of the count. Such a lap starts where it reads that,
//! after a lead of some instructions. `range` proves for how many counts it
//! goes the same way, and another lap on the side says what it leaves.
//!
//! Or for something that another device shows. That stays the same until the
//! next deadline, and whoever passes that has to look again.
//!
//! The ordinary interpreter supplies the results and costs, so this checks
//! only the algebra (Flycast 6c97987, core/hw/sh4/interpr/sh4_opcodes.cpp,
//! flyinghead and contributors, GPL v2).
use super::{Bus, Cpu, Fault, PRIVILEGED_BANK, reios::Answer};
use crate::board::Access;
use range::{Values, Varied};
use std::cell::RefCell;

mod range;

/// How many instructions a lap can have, and one that reads a timer. Such
/// loops often divide by software.
const LONGEST: usize = 160;
const LONGEST_WAIT: usize = 400;

/// Stands for the place of any timer.
const TIMER: u32 = u32::MAX;
/// Stands for the place of anything else in a device.
const DEVICE: u32 = u32::MAX - 1;
/// More cycles than a field has.
const FIELD: u64 = 4_000_000;

/// Memory that only the CPU changes until the next deadline.
pub(crate) trait Still {
    /// The value at an address, and the same place for all its mirrors.
    /// Fails for anything that is not plain memory.
    fn look(&self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault>;
    fn look_ahead(&self, addr: u32) -> Option<u16>;
    /// See `Bus::mapped`.
    fn mapped(&self) -> bool;
    /// The answer to a BIOS call that changes nothing, if this is one.
    fn answer(&self, cpu: &Cpu) -> Option<Answer>;
    /// The timer whose counter is at an address.
    fn timer(&self, addr: u32) -> Option<Counter>;
    /// What a device shows at an address, if looking changes nothing. Unlike
    /// memory, it may show something else after any deadline.
    fn device(&self, _addr: u32, _size: usize) -> Option<u32> {
        None
    }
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
    /// How far it has counted some cycles after the devices were updated.
    fn counts(&self, cycles: u64) -> u64 {
        ((u64::from(self.phase) + cycles) >> self.shift) - u64::from(self.phase >> self.shift)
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

impl Store {
    fn overlaps(&self, place: u32, size: usize) -> bool {
        place < self.place + self.size as u32 && self.place < place + size as u32
    }

    /// The value of some bytes, if all of them are in here.
    fn part(&self, place: u32, size: usize) -> Option<u32> {
        let at = place.checked_sub(self.place)? as usize;
        let mask = u32::MAX >> (32 - 8 * size);
        (at + size <= self.size).then(|| self.value >> (8 * at) & mask)
    }
}

struct Trial<'a, M> {
    memory: &'a M,
    /// Every store so far, over all laps.
    stores: Vec<Store>,
    /// Everything read from memory as it was at the start.
    reads: RefCell<Vec<(u32, usize, u32)>>,
    /// Where instructions are, also those only looked at to pair or cost
    /// others.
    words: RefCell<Vec<u32>>,
    /// Words fetched and loaded by the current instruction.
    code: Vec<u16>,
    loads: Vec<u32>,
    /// Where those are.
    places: Vec<u32>,
    /// Everything read from other devices than timers.
    devices: Vec<(u32, usize, u32)>,
    /// BIOS calls, with the CPU that made them.
    calls: Vec<(Cpu, Answer)>,
    /// Timers read, by which instruction, and how many counts from now.
    timers: Vec<(u32, usize, Counter)>,
    /// What a timer reads, if not what it does now.
    count: Option<u32>,
    at: usize,
    /// It loaded a part of what it had stored.
    partly: bool,
    /// The status register was loaded.
    status: bool,
    changed: bool,
}

impl<'a, M: Still> Trial<'a, M> {
    fn new(memory: &'a M) -> Self {
        Self {
            memory,
            stores: Vec::with_capacity(64),
            reads: RefCell::new(Vec::with_capacity(4 * LONGEST)),
            words: RefCell::new(Vec::with_capacity(4 * LONGEST)),
            code: Vec::with_capacity(LONGEST_WAIT),
            loads: Vec::with_capacity(LONGEST),
            places: Vec::with_capacity(LONGEST),
            devices: Vec::new(),
            calls: Vec::new(),
            timers: Vec::new(),
            count: None,
            at: 0,
            partly: false,
            status: false,
            changed: false,
        }
    }

    fn read(&self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let (place, value) = self.memory.look(addr, size, access)?;
        if let Some(store) = self.stores.iter().rev().find(|s| s.overlaps(place, size)) {
            if store.place != place || store.size != size {
                return Err(Fault::Unsupported);
            }
            return Ok(store.value);
        }
        self.reads.borrow_mut().push((addr, size, value));
        Ok(value)
    }

    /// What is somewhere inside of the last store there. Stores themselves
    /// never overlap others in part.
    fn stored_part(&self, place: u32, size: usize) -> Option<u32> {
        let store = self.stores.iter().rev().find(|s| s.overlaps(place, size))?;
        store.part(place, size).filter(|_| size < store.size)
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
            self.places.push(TIMER);
            return Ok(self.count.unwrap_or(timer.count));
        }
        if let Some(value) = self.memory.device(addr, size) {
            self.devices.push((addr, size, value));
            self.loads.push(value);
            self.places.push(DEVICE);
            return Ok(value);
        }
        let (place, _) = self.memory.look(addr, size, Access::Read)?;
        let value = if let Some(value) = self.stored_part(place, size) {
            self.partly = true;
            value
        } else {
            self.read(addr, size, Access::Read)?
        };
        self.loads.push(value);
        self.places.push(place);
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
    fn mapped(&self) -> bool {
        self.memory.mapped()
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
    // Which interrupts to take may change, as long as there are none. The mode
    // and the bank may not.
    fn status(&mut self, value: u32) {
        self.changed |= value & PRIVILEGED_BANK != 1 << 30;
        self.status = true;
    }
    fn event(&mut self, _: u32, _: u32) {
        self.changed = true;
    }
}

/// MOV.L from memory at a general register into another.
pub(super) fn is_long_load(op: u16) -> bool {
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

/// The CPU after an instruction, and what its registers gain each lap.
struct Step {
    cpu: Cpu,
    gain: [u32; 16],
}

/// A loop that counts: whatever differs from lap to lap does so by a step.
struct Count {
    steps: Vec<Step>,
    /// What the registers gain each lap.
    gain: [u32; 16],
    stores: Vec<Store>,
    /// The last lap, counted from zero, sure to go as the first did.
    last: u64,
}

/// A loop that waits for a timer. It starts each lap by reading that.
struct Wait {
    addr: u32,
    timer: Counter,
    /// The cycles from the last update of the devices to the start.
    since: u64,
    /// Those from the read to the end of its block, which is when it reads.
    rest: u64,
    /// How many counts later the loop still does the same.
    last: u64,
    /// What has been stored on the way to the first lap.
    led: Vec<(u32, usize, u32)>,
    /// Where a lap stores, and the size.
    stores: Vec<(u32, usize)>,
    /// How many laps decide what is left in memory.
    memory: u64,
}

impl Wait {
    /// How far the timer has counted when an instruction starts.
    fn counts(&self, start: u64) -> u64 {
        self.timer.counts(self.since + start + self.rest)
    }
}

enum Kind {
    Count(Count),
    Wait(Box<Wait>),
}

/// A number of whole laps, and of instructions in the next.
pub(crate) type Place = (u64, usize);

/// What the CPU holds somewhere in a loop, and what is in each place that the
/// loop stores to: the address, size and value.
pub(crate) type Settled = (Cpu, Vec<(u32, usize, u32)>);

/// A loop that comes back to where it started with the same steps every time.
pub(crate) struct Lap {
    /// How many cycles it takes to the first lap.
    lead: u64,
    /// When in a lap each instruction ends.
    ends: Vec<u64>,
    /// Which of them end a block.
    exits: Vec<usize>,
    /// The CPU at the start of the first.
    start: Cpu,
    reads: Vec<(u32, usize, u32)>,
    devices: Vec<(u32, usize, u32)>,
    calls: Vec<(Cpu, Answer)>,
    /// It loads the status register, and so may block interrupts for a while.
    loads_status: bool,
    kind: Kind,
}

struct Traced {
    /// Which instructions end a block.
    exits: Vec<usize>,
    /// When each instruction ends, and what the CPU holds then.
    steps: Vec<(u64, Values)>,
    /// The rest of the CPU after each, if asked for.
    cpus: Vec<Cpu>,
    end: Cpu,
    /// Which words and loads each instruction ends with.
    ends: Vec<(usize, usize)>,
    code: Vec<u16>,
    loads: Vec<u32>,
    places: Vec<u32>,
}

/// One lap from `cpu`, back to the same instruction of the same call.
/// Most of the time there is none, so `whole` CPUs are for later laps.
/// Unless it starts by reading a timer, it ends early where it does.
fn trace<M: Still>(cpu: &Cpu, bus: &mut Trial<M>, whole: bool) -> Option<Traced> {
    let mut trial = cpu.clone();
    let mut cpus = Vec::new();
    let mut steps = Vec::with_capacity(LONGEST);
    let mut ends = Vec::with_capacity(LONGEST);
    let mut exits = Vec::new();
    let mut elapsed = 0;
    bus.code.clear();
    bus.loads.clear();
    bus.places.clear();
    let mut longest = LONGEST;
    while steps.len() < longest {
        bus.at = steps.len();
        elapsed += u64::from(trial.step_decoded(bus).ok()?);
        if bus.changed || trial.sleeping {
            return None;
        }
        match bus.timers[..] {
            [] => {}
            [(_, 0, _)] => longest = LONGEST_WAIT,
            _ => return None,
        }
        if trial.in_block() == 0 {
            exits.push(steps.len());
        }
        steps.push((elapsed, Values::of(&trial)));
        if whole {
            cpus.push(trial.clone());
        }
        ends.push((bus.code.len(), bus.loads.len()));
        // A function called twice each lap returns to different places.
        if trial.pc == cpu.pc && trial.r[15] == cpu.r[15] && trial.pr == cpu.pr {
            return (elapsed > 0 && !exits.is_empty()).then(|| Traced {
                exits,
                steps,
                cpus,
                end: trial,
                ends,
                code: std::mem::take(&mut bus.code),
                loads: std::mem::take(&mut bus.loads),
                places: std::mem::take(&mut bus.places),
            });
        }
    }
    None
}

fn gains(from: &[u32; 16], to: &[u32; 16]) -> [u32; 16] {
    std::array::from_fn(|i| to[i].wrapping_sub(from[i]))
}

/// What the loop reads but never stores. `None` if it also stores to its own
/// code, even what is there, or reads a part of what it stores. `end` allows
/// that where each lap leaves it as it was, whatever the count.
fn only_read(
    memory: &impl Still,
    stores: &[Store],
    mut reads: Vec<(u32, usize, u32)>,
    words: &[u32],
    end: Option<&Varied>,
) -> Option<Vec<(u32, usize, u32)>> {
    if !stores.is_empty() {
        for &addr in words {
            let (place, _) = memory.look(addr, 2, Access::Fetch).ok()?;
            if stores.iter().any(|s| s.overlaps(place, 2)) {
                return None;
            }
        }
    }
    reads.sort_unstable();
    reads.dedup();
    let mut stored = false;
    reads.retain(|&(addr, size, value)| {
        let place = memory
            .look(addr, size, Access::Read)
            .map(|(place, _)| place);
        let Some(store) = stores
            .iter()
            .rfind(|s| place.is_ok_and(|p| s.overlaps(p, size)))
        else {
            return true;
        };
        // Read in part, or with something else.
        let whole = place == Ok(store.place) && size == store.size;
        let stays = place.is_ok_and(|p| store.part(p, size) == Some(value))
            && end.is_some_and(|end| !end.holds(store.place));
        stored |= !whole && !stays;
        false
    });
    (!stored).then_some(reads)
}

/// Whether the first lap also stores a step more than what was there.
fn go_on(memory: &impl Still, stores: &[Store]) -> bool {
    stores.iter().enumerate().all(|(i, store)| {
        let again = stores[i + 1..].iter().any(|s| s.place == store.place);
        let before = memory.look(store.addr, store.size, Access::Read);
        again || before.is_ok_and(|(_, value)| store.value.wrapping_sub(value) == store.step)
    })
}

/// Whether a lap that reads something before it stores there also leaves it
/// that way, whatever the count.
fn leaves_what_it_reads(lap: &Traced, stores: &[Store], end: &Varied) -> bool {
    let mut from = 0;
    lap.ends.iter().enumerate().all(|(i, &(_, to))| {
        let loads = lap.places[from..to].iter().zip(&lap.loads[from..to]);
        from = to;
        loads.into_iter().all(|(&place, &value)| {
            let mut here = stores.iter().filter(|s| s.place == place);
            let stored_before = here.clone().any(|s| s.at < i);
            let last = here.next_back();
            stored_before || last.is_none_or(|last| last.value == value && !end.holds(place))
        })
    })
}

impl Lap {
    /// Follow the CPU around the loop it is in, if it is in one like that.
    /// It is `since` cycles after the last update of the devices.
    pub(crate) fn find(cpu: &Cpu, memory: &impl Still, since: u64) -> Option<Self> {
        let mut bus = Trial::new(memory);
        let first = trace(cpu, &mut bus, false);
        if let &[(_, at, _)] = &bus.timers[..] {
            return Self::find_wait(cpu, at, memory, since);
        }
        let first = first?;
        let half = bus.stores.len();
        let next = &first.end;
        let gain = gains(&cpu.r, &next.r);
        // Only general registers and memory can differ from lap to lap.
        let mut same = next.clone();
        same.r = cpu.r;
        if same != *cpu {
            return None;
        }
        let second = trace(next, &mut bus, true)?;
        // A part can stay the same for two laps and still change later.
        if bus.partly {
            return None;
        }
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
        if !go_on(memory, &stores) {
            return None;
        }
        let reads = only_read(memory, &stores, bus.reads.into_inner(), &words, None)?;
        let mut devices = bus.devices;
        devices.sort_unstable();
        devices.dedup();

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
            before = (first.steps[i].1.registers(), second.steps[i].1.registers());
            from = to;
        }
        if last == 0 {
            return None;
        }
        // Only general registers differ from those of the second lap.
        let ends = first.steps.iter().map(|&(elapsed, _)| elapsed).collect();
        let steps = first.steps.iter().zip(second.cpus);
        let steps = steps
            .map(|((_, first), mut again)| {
                let gain = gains(first.registers(), &again.r);
                again.r = *first.registers();
                Step { gain, cpu: again }
            })
            .collect();
        Some(Self {
            lead: 0,
            ends,
            exits: first.exits,
            start: cpu.clone(),
            reads,
            devices,
            calls: bus.calls,
            loads_status: bus.status,
            kind: Kind::Count(Count {
                steps,
                gain,
                stores,
                last,
            }),
        })
    }

    /// `find` for a loop that reads a timer once a lap, the first time after
    /// `lead` instructions. Only what it makes of that count may differ from
    /// lap to lap.
    fn find_wait(cpu: &Cpu, lead: usize, memory: &impl Still, since: u64) -> Option<Self> {
        let mut bus = Trial::new(memory);
        let mut start = cpu.clone();
        let mut before = 0;
        for _ in 0..lead {
            before += u64::from(start.step_decoded(&mut bus).ok()?);
        }
        let led = std::mem::take(&mut bus.stores);
        bus.stores.clone_from(&led);
        // The CPU is done with these before a device can change anything.
        bus.reads.get_mut().clear();
        bus.words.get_mut().clear();
        bus.calls.clear();
        let lap = trace(&start, &mut bus, false)?;
        let &[(addr, 0, timer)] = &bus.timers[..] else {
            return None;
        };
        // `replay` would need what devices showed.
        if !bus.devices.is_empty() || !Values::alone_differ(&start, &lap.end) {
            return None;
        }
        let stores = bus.stores.split_off(led.len());
        // One that is not repeated could get lost.
        let repeated = |s: &Store| stores.iter().any(|again| again.place == s.place);
        if !led.iter().all(repeated) {
            return None;
        }

        // Follow every count through this lap.
        let stored: Vec<_> = stores.iter().map(|s| s.place).collect();
        let mut steps = Vec::with_capacity(lap.steps.len());
        let mut before_step = Values::of(&start);
        let (mut from, mut kept) = ((0, 0), 0);
        for (i, &to) in lap.ends.iter().enumerate() {
            let end = kept + stores[kept..].iter().take_while(|s| s.at == i).count();
            steps.push(range::Step {
                code: &lap.code[from.0..to.0],
                loads: &lap.places[from.1..to.1],
                stores: &stored[kept..end],
                before: before_step,
            });
            before_step = lap.steps[i].1;
            (from, kept) = (to, end);
        }
        let varied = Varied::between(&start, &lap.end);
        let most = u64::from(timer.count).min(timer.counts(FIELD)) as u32;
        let (last, end) = range::fit(&steps, varied, timer.count, most)?;

        if !leaves_what_it_reads(&lap, &stores, &end) {
            return None;
        }

        let rest = lap.steps[lap.exits[0]].0;
        let words = bus.words.into_inner();
        let reads = only_read(memory, &stores, bus.reads.into_inner(), &words, Some(&end))?;
        let values = |s: &Store| (s.addr, s.size, s.value);
        Some(Self {
            lead: before,
            ends: lap.steps.iter().map(|&(elapsed, _)| elapsed).collect(),
            exits: lap.exits,
            start,
            reads,
            devices: Vec::new(),
            calls: bus.calls,
            loads_status: bus.status,
            kind: Kind::Wait(Box::new(Wait {
                addr,
                timer,
                since,
                rest,
                last: last.into(),
                led: led.iter().map(values).collect(),
                stores: stores.iter().map(|s| (s.addr, s.size)).collect(),
                memory: if end.is_memory_stale() { 2 } else { 1 },
            })),
        })
    }

    /// How many cycles a lap takes.
    fn period(&self) -> u64 {
        self.ends[self.ends.len() - 1]
    }

    /// Whether passing over some cycles was worth looking for the loop. That
    /// interprets a few laps, which takes about as long as running this many:
    /// with 58 a time, Marvel vs. Capcom 2 still was slower for it.
    pub(crate) fn pays(&self, cycles: u64) -> bool {
        cycles > 64 * self.period()
    }

    /// Whether `settle` takes less than running for some cycles would. After a
    /// wait it interprets up to three laps.
    pub(crate) fn settles_within(&self, cycles: u64) -> bool {
        matches!(self.kind, Kind::Count(_)) || cycles > 32 * self.period()
    }

    /// How many whole laps end before `cycles` have passed. None at all if
    /// the first has not even started by then.
    pub(crate) fn whole(&self, cycles: u64) -> u64 {
        // The last instruction may be paired and cost nothing. A slice that
        // ended with the lap would stop before it, so stay clear of that.
        let laps = cycles.saturating_sub(self.lead + 1) / self.period();
        let wait = match &self.kind {
            Kind::Count(count) => return laps.min(count.last.saturating_add(1)),
            Kind::Wait(wait) => wait,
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
        wait.counts(self.elapsed((lap, 0)))
    }

    /// When the CPU gets somewhere.
    pub(crate) fn elapsed(&self, (lap, at): Place) -> u64 {
        self.lead + lap * self.period() + at.checked_sub(1).map_or(0, |i| self.ends[i])
    }

    /// What the timer is at once the devices have been updated for some cycles.
    pub(crate) fn count(&self, passed: u64) -> Option<(u32, u32)> {
        let Kind::Wait(wait) = &self.kind else {
            return None;
        };
        let counts = wait.timer.counts(passed);
        let count = u64::from(wait.timer.count).checked_sub(counts);
        // No counter reads this, so one that has started again is noticed.
        Some((wait.addr, count.map_or(u32::MAX, |count| count as u32)))
    }

    /// Where the first block starts that does so more than `cycles` after the
    /// start. `None` if that is before the first lap, or the loop may have
    /// ended.
    pub(crate) fn after(&self, cycles: u64) -> Option<Place> {
        let cycles = cycles.checked_sub(self.lead)?;
        let (mut lap, rest) = (cycles / self.period(), cycles % self.period());
        let mut exit = self.exits.partition_point(|&i| self.ends[i] <= rest);
        if exit == self.exits.len() {
            (lap, exit) = (lap + 1, 0);
        }
        let sure = match &self.kind {
            Kind::Count(count) => lap <= count.last,
            Kind::Wait(wait) => self.counts(wait, lap) <= wait.last,
        };
        sure.then_some((lap, self.exits[exit] + 1))
    }

    /// Everything as the loop has it somewhere that `whole` or `after` say it
    /// gets to, given what is in memory at the start or anywhere before that.
    pub(crate) fn settle(&self, memory: &impl Still, place: Place) -> Settled {
        match &self.kind {
            Kind::Count(count) => (count.cpu(&self.start, place), count.stored(place)),
            Kind::Wait(wait) => self.replay(wait, memory, place),
        }
    }

    /// Go through the last laps before a place, which decide everything.
    fn replay(&self, wait: &Wait, memory: &impl Still, (lap, at): Place) -> Settled {
        let first = lap.saturating_sub(wait.memory);
        // What laps before that left in registers makes no difference.
        let mut cpu = self.start.clone();
        let mut bus = Trial::new(memory);
        // A lap may start with what the way there or the last lap has stored,
        // which is the same. Memory need not have it yet.
        for &(addr, size, value) in &wait.led {
            bus.store(addr, size, value).expect("it did before");
        }
        for i in first..=lap {
            let count = u64::from(wait.timer.count).checked_sub(self.counts(wait, i));
            bus.count = count.map(|count| count as u32);
            for _ in 0..if i < lap { self.ends.len() } else { at } {
                cpu.step_decoded(&mut bus).expect("it did before");
            }
        }
        let mut stored = Vec::with_capacity(wait.stores.len());
        for &(addr, size) in &wait.stores {
            // Also if it is still to come.
            let value = bus.read(addr, size, Access::Read);
            stored.push((addr, size, value.expect("it did before")));
        }
        (cpu, stored)
    }

    /// Everything the loop reads that it does not store.
    pub(crate) fn reads(&self) -> &[(u32, usize, u32)] {
        &self.reads
    }

    /// Whether it only goes on like this while no interrupt is pending, even
    /// one that the CPU does not take where it is.
    pub(crate) fn loads_status(&self) -> bool {
        self.loads_status
    }

    /// What it reads from devices other than a timer.
    pub(crate) fn devices(&self) -> &[(u32, usize, u32)] {
        &self.devices
    }

    /// The BIOS calls the loop makes, and the answers it goes by.
    pub(crate) fn calls(&self) -> &[(Cpu, Answer)] {
        &self.calls
    }
}

impl Count {
    fn cpu(&self, start: &Cpu, (lap, at): Place) -> Cpu {
        match at.checked_sub(1) {
            Some(i) => self.steps[i].cpu.moved(&self.steps[i].gain, lap),
            None => start.moved(&self.gain, lap),
        }
    }

    fn stored(&self, (lap, at): Place) -> Vec<(u32, usize, u32)> {
        // Instructions still to come last stored one lap ago. If there was
        // none, `go_on` has made sure that it would have left what is there.
        let value = move |s: &Store| {
            let laps = if s.at < at { lap } else { lap.wrapping_sub(1) };
            s.value.wrapping_add(s.step.wrapping_mul(laps as u32))
        };
        let later = move |s: &Store| (s.at < at, s.at);
        let last = |&(i, store): &(usize, &Store)| {
            !self.stores.iter().enumerate().any(|(j, other)| {
                other.place == store.place && (later(other), j) > (later(store), i)
            })
        };
        self.stores
            .iter()
            .enumerate()
            .filter(last)
            .map(|(_, store)| (store.addr, store.size, value(store)))
            .collect()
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
