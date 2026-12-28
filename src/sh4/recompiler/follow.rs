//! Checks generated code on real programs. The interpreter goes the same way
//! after each run, in memory of its own, and is told what devices answered. It
//! has to arrive where generated code stopped, with the same registers and
//! memory, having asked devices for the same things in the same order.
//!
//! Each instruction counts as one cycle, to tell how far generated code got. So
//! a game takes another course than usual, which cannot fail this. But a store
//! queue that overwrites the rest of its own block would, see the parent.
use super::{BURST, Board, Bus, Cpu, Fault, RAM_SIZE, REGIONS};
use std::collections::VecDeque;

/// Whether this is built in. It copies memory and interprets everything again.
pub(crate) const FOLLOWS: bool = cfg!(any(test, feature = "follow"));

/// Which 64 MiB of the address space the TA is in.
const TA_AREA: u32 = 4;

/// In the status register.
const PRIVILEGED: u32 = 1 << 30;

/// How often to look for stores that only generated code made.
const RUNS_PER_LOOK: u64 = 4096;

fn is_ram(addr: u32) -> bool {
    REGIONS[0].contains(addr)
}

fn is_queue(addr: u32) -> bool {
    REGIONS[1].contains(addr)
}

trait Contains {
    fn contains(&self, addr: u32) -> bool;
}

impl Contains for retroflux_recompiler::Region {
    fn contains(&self, addr: u32) -> bool {
        addr & self.mask == self.value
    }
}

/// What a program asked of something other than RAM and store queues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Load {
        addr: u32,
        width: u32,
    },
    Store {
        addr: u32,
        width: u32,
        value: u32,
    },
    Flush {
        addr: u32,
        data: [u8; 32],
    },
    /// A burst that waited in generated code, which leaves no address.
    Fill {
        data: [u8; 32],
    },
}

/// Bytes that a device left in RAM.
struct Patch {
    at: usize,
    bytes: Vec<u8>,
}

struct Event {
    request: Request,
    /// What a load gave, or where a store queue went.
    answer: u32,
    /// Where the store queues lead after a store.
    leads: Option<[u32; 2]>,
    before: Vec<Patch>,
    after: Vec<Patch>,
}

/// What happens while generated code runs.
#[derive(Default)]
struct Log {
    events: VecDeque<Event>,
    // By devices, since the last event.
    patches: Vec<Patch>,
}

#[derive(Default)]
pub(super) struct Follower {
    // Where it starts from.
    cpu: Cpu,
    leads: [u32; 2],
    memory: Memory,
    has_memory: bool,
    log: Log,
    runs: u64,
    steps: u64,
}

struct Memory {
    ram: Vec<u8>,
    queues: [u8; 64],
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            ram: vec![0; RAM_SIZE as usize],
            queues: [0; 64],
        }
    }
}

impl Memory {
    fn patch(&mut self, patches: &[Patch]) {
        for patch in patches {
            self.ram[patch.at..][..patch.bytes.len()].copy_from_slice(&patch.bytes);
        }
    }

    fn place(&mut self, addr: u32) -> Option<&mut [u8]> {
        if is_ram(addr) {
            return Some(&mut self.ram[(addr % RAM_SIZE) as usize..]);
        }
        is_queue(addr).then(|| &mut self.queues[addr as usize % 64..])
    }
}

/// Changes to RAM since the last time, other than by generated code.
fn changes(board: &mut Board) -> Vec<Patch> {
    let places = board.take_changes().unwrap_or_default();
    let patch = |(at, len)| Patch {
        at,
        bytes: board.ram()[at..at + len].to_vec(),
    };
    places.into_iter().map(patch).collect()
}

fn leads(board: &Board) -> [u32; 2] {
    [0, 32].map(|queue| board.burst_target(queue))
}

impl Follower {
    /// Generated code is about to run from here. Returns the most cycles to
    /// give it. Short runs pin a mistake to a block, and long ones have blocks
    /// continue in each other.
    pub(super) fn start(&mut self, cpu: &Cpu, board: &mut Board) -> u64 {
        match board.take_changes() {
            Some(places) if self.has_memory => {
                for (at, len) in places {
                    self.memory.ram[at..at + len].copy_from_slice(&board.ram()[at..at + len]);
                }
            }
            // This or the board is new.
            _ => {
                self.memory.ram.copy_from_slice(board.ram());
                board.note_changes();
                self.has_memory = true;
            }
        }
        self.memory.queues.copy_from_slice(board.parts().1);
        self.cpu = cpu.clone();
        self.leads = leads(board);
        self.log = Log::default();
        1 << (self.runs % 12)
    }

    /// That run ended with a fault, so its stores are not known.
    pub(super) fn lose(&mut self) {
        self.has_memory = false;
    }

    /// Devices caught up.
    pub(super) fn settled(&mut self, board: &mut Board) {
        self.log.patches.extend(changes(board));
    }

    pub(super) fn loaded(&mut self, addr: u32, width: u32, value: u32) {
        if !is_ram(addr) && !is_queue(addr) {
            self.note(Request::Load { addr, width }, value, Vec::new());
        }
    }

    pub(super) fn stored(&mut self, board: &mut Board, addr: u32, width: u32, value: u32) {
        let after = changes(board);
        if !is_ram(addr) && !is_queue(addr) {
            let value = value & (u32::MAX >> (32 - 8 * width));
            self.note(Request::Store { addr, width, value }, 0, after);
            let event = self.log.events.back_mut().expect("it was just noted");
            event.leads = Some(leads(board));
        }
    }

    /// Before a store queue goes.
    pub(super) fn flushes(&mut self, board: &mut Board, addr: u32) {
        let target = board.burst_target(addr);
        let queues = board.parts().1.as_chunks::<32>().0;
        let data = queues[(addr & 32) as usize / 32];
        self.note(Request::Flush { addr, data }, target, Vec::new());
    }

    /// Bursts for the lists of the TA waited until now.
    pub(super) fn received(&mut self, bursts: &[[u8; 32]]) {
        for &data in bursts {
            self.note(Request::Fill { data }, 0, Vec::new());
        }
    }

    pub(super) fn flushed(&mut self, board: &mut Board) {
        let mut after = std::mem::take(&mut self.log.patches);
        after.extend(changes(board));
        let event = self.log.events.back_mut().expect("it was noted before");
        // Otherwise that is what the program stored.
        if !is_ram(event.answer) {
            event.after = after;
        }
    }

    fn note(&mut self, request: Request, answer: u32, after: Vec<Patch>) {
        self.log.events.push_back(Event {
            request,
            answer,
            leads: None,
            before: std::mem::take(&mut self.log.patches),
            after,
        });
    }

    /// Follow generated code for as many instructions as it says it ran.
    pub(super) fn finish(
        &mut self,
        cpu: &Cpu,
        board: &mut Board,
        count: u64,
    ) -> Result<(), String> {
        let start = self.cpu.pc;
        let mut road = Road {
            memory: &mut self.memory,
            log: &mut self.log,
            leads: self.leads,
            written: Vec::new(),
            fetched: 0,
            privileged: self.cpu.sr & PRIVILEGED,
            problem: None,
        };
        while road.fetched < count && road.problem.is_none() {
            if let Err(fault) = self.cpu.step_decoded(&mut road) {
                road.problem.get_or_insert_with(|| format!("{fault:?}"));
            }
        }
        let fetched = road.fetched;
        let problem = road.problem.take();
        let lost = problem.or_else(|| road.difference(&self.cpu, cpu, board));
        self.runs += 1;
        self.steps += fetched;
        let look = self.runs.is_multiple_of(RUNS_PER_LOOK);
        let lost = lost.or_else(|| look.then(|| self.look(board).err()).flatten());
        lost.map_or(Ok(()), |lost| {
            Err(format!(
                "{start:08x} to {:08x} after {fetched} of {count} instructions: {lost}",
                cpu.pc
            ))
        })
    }

    /// Compare all of RAM.
    pub(super) fn look(&self, board: &Board) -> Result<(), String> {
        let (own, live) = (&self.memory.ram[..], board.ram());
        if own == live {
            return Ok(());
        }
        let at = own.iter().zip(live).position(|(a, b)| a != b).unwrap_or(0);
        Err(format!("only generated code stored at {at:06x}"))
    }

    /// How many runs it followed, and for how many instructions.
    pub(super) fn covered(&self) -> (u64, u64) {
        (self.runs, self.steps)
    }
}

/// What the interpreter sees.
struct Road<'a> {
    memory: &'a mut Memory,
    log: &'a mut Log,
    leads: [u32; 2],
    // Longwords of RAM.
    written: Vec<usize>,
    // Instructions, with those in slots.
    fetched: u64,
    /// This cannot change in generated code.
    privileged: u32,
    problem: Option<String>,
}

impl Road<'_> {
    fn difference(&mut self, own: &Cpu, live: &Cpu, board: &mut Board) -> Option<String> {
        if own.sleeping {
            return Some("generated code did not sleep".into());
        }
        if own.regs != live.regs {
            let (mut own, mut live) = (own.regs, live.regs);
            let pairs = own.words().iter().zip(live.words().iter()).enumerate();
            let differing = pairs.filter(|(_, (a, b))| a != b);
            let words = differing.map(|(i, (a, b))| format!("{} is {b:08x}, not {a:08x}", name(i)));
            return Some(words.collect::<Vec<_>>().join("; "));
        }
        if let Some(event) = self.log.events.front() {
            return Some(format!(
                "only generated code asked for {:x?}",
                event.request
            ));
        }
        self.memory.patch(&self.log.patches);
        self.written.sort_unstable();
        self.written.dedup();
        for &at in &self.written {
            let (a, b) = (&self.memory.ram[at..at + 4], &board.ram()[at..at + 4]);
            if a != b {
                return Some(format!("RAM at {at:06x} has {b:02x?}, not {a:02x?}"));
            }
        }
        if self.memory.queues != *board.parts().1 {
            return Some("the store queues differ".into());
        }
        None
    }

    /// Generated code has to leave this to the interpreter.
    fn refuse<T>(&mut self, what: &str) -> Result<T, Fault> {
        self.problem = Some(format!("generated code went on after {what}"));
        Err(Fault::Unsupported)
    }

    fn ask(&mut self, request: Request) -> Result<u32, Fault> {
        let event = self.log.events.pop_front();
        let Some(event) = event.filter(|event| event.request == request) else {
            self.problem = Some(format!("generated code did not ask for {request:x?} there"));
            return Err(Fault::Unsupported);
        };
        self.memory.patch(&event.before);
        self.memory.patch(&event.after);
        self.leads = event.leads.unwrap_or(self.leads);
        Ok(event.answer)
    }

    fn load<const N: usize>(&mut self, addr: u32) -> Result<[u8; N], Fault> {
        if !(addr as usize).is_multiple_of(N) {
            return self.refuse("a misaligned load");
        }
        if let Some(from) = self.memory.place(addr) {
            return Ok(from[..N].try_into().expect("that many"));
        }
        let width = N as u32;
        let value = self.ask(Request::Load { addr, width })?;
        Ok(value.to_le_bytes()[..N].try_into().expect("that many"))
    }

    fn store<const N: usize>(&mut self, addr: u32, bytes: [u8; N]) -> Result<(), Fault> {
        if !(addr as usize).is_multiple_of(N) || is_queue(addr) && N != 4 {
            return self.refuse("a store that faults");
        }
        if let Some(to) = self.memory.place(addr) {
            to[..N].copy_from_slice(&bytes);
            if is_ram(addr) {
                self.written.push(((addr % RAM_SIZE) & !3) as usize);
            }
            return Ok(());
        }
        let mut word = [0; 4];
        word[..N].copy_from_slice(&bytes);
        let (width, value) = (N as u32, u32::from_le_bytes(word));
        self.ask(Request::Store { addr, width, value }).map(|_| ())
    }
}

impl Bus for Road<'_> {
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        self.fetched += 1;
        self.read16(addr)
    }
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        self.load(addr).map(u8::from_le_bytes)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        self.load(addr).map(u16::from_le_bytes)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        self.load(addr).map(u32::from_le_bytes)
    }
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault> {
        self.store(addr, value.to_le_bytes())
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault> {
        self.store(addr, value.to_le_bytes())
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        self.store(addr, value.to_le_bytes())
    }
    fn status(&mut self, sr: u32) {
        if sr & PRIVILEGED != self.privileged {
            self.problem = Some("generated code went on after a change of privilege".into());
        }
    }
    fn cache(&mut self, op: u16, addr: u32) -> Result<(), Fault> {
        // Of the others, only PREF does anything, and only to a store queue.
        if !matches!(op & 0xf0ff, 0x0083 | 0x0093 | 0x00a3 | 0x00b3) {
            return self.refuse("a change of the TLB");
        }
        if op & 0xf0ff != 0x0083 || !is_queue(addr) {
            return Ok(());
        }
        let queue = (addr & 32) as usize;
        let data = self.memory.queues[queue..queue + 32].try_into();
        let data = data.expect("32 bytes");
        let target = self.leads[queue / 32] | addr & 0x03ff_ffe0;
        let flush = Request::Flush { addr, data };
        match self.log.events.front().map(|event| event.request) {
            Some(Request::Fill { .. })
                if target >> 26 == TA_AREA && addr & BURST.mask == BURST.value =>
            {
                self.ask(Request::Fill { data })?;
            }
            // Generated code copies within RAM without asking.
            next if is_ram(target) && next != Some(flush) => {}
            _ => {
                self.ask(flush)?;
            }
        }
        if is_ram(target) {
            let at = (target % RAM_SIZE) as usize;
            self.memory.ram[at..at + 32].copy_from_slice(&data);
            self.written.extend((at..at + 32).step_by(4));
        }
        Ok(())
    }
}

fn name(word: usize) -> String {
    match word {
        0..16 => format!("R{word}"),
        super::FR..super::XF => format!("FR{}", word - super::FR),
        super::XF..=47 => format!("XF{}", word - super::XF),
        super::PC => "PC".into(),
        super::SR => "SR".into(),
        super::PR => "PR".into(),
        super::MACH => "MACH".into(),
        super::MACL => "MACL".into(),
        super::FPUL => "FPUL".into(),
        super::FPSCR => "FPSCR".into(),
        _ => format!("word {word}"),
    }
}

impl Drop for Follower {
    // Nothing else tells a check that passed from one that never ran.
    fn drop(&mut self) {
        if cfg!(feature = "follow") {
            let (runs, steps) = self.covered();
            eprintln!("followed generated code {runs} times, for {steps} instructions");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Horizon;
    use crate::sh4::Recompiler;

    const CODE: u32 = 0x8c01_0000;
    const DATA: u32 = 0x8c02_0000;

    /// A loop that asks a device, stores the sum in RAM, and sends it there
    /// again through a store queue. PREF takes any address within one.
    fn machine() -> (Cpu, Board) {
        // MOV.L @R3,R4; ADD R4,R5; MOV.L R5,@R2; PREF @R6; MOV.L R5,@R1;
        // ADD #1,R5; BRA to the start; NOP.
        let words = [0x6432, 0x354c, 0x2252, 0x0683, 0x2152, 0x7501, 0xaff8, 9];
        let (mut cpu, mut board) = (Cpu::default(), Board::default());
        cpu.set_sr(0x4000_0000);
        board.status(cpu.sr);
        for (at, word) in (CODE..).step_by(2).zip(words) {
            board.write16(at, word).unwrap();
        }
        board.write32(0xff00_0038, 0xc).unwrap();
        board.refresh_direct_ram();
        // Holly's interrupt status, which reads differently as pictures go by.
        (cpu.r[1], cpu.r[2], cpu.r[3]) = (DATA, 0xe003_0000, 0xa05f_6900);
        cpu.r[6] = cpu.r[2] + 16;
        cpu.pc = CODE;
        (cpu, board)
    }

    fn followed() -> (Cpu, Board, Follower) {
        let (cpu, mut board) = machine();
        let mut follower = Follower::default();
        follower.start(&cpu, &mut board);
        (cpu, board, follower)
    }

    #[test]
    fn right_code_is_followed_through_ram_queues_and_devices() {
        // Generated code copies the queue itself if the other leads to RAM too.
        for other in [0, 0xc] {
            let (mut cpu, mut board) = machine();
            board.write32(0xff00_003c, other).unwrap();
            let Some(mut recompiler) = Recompiler::new() else {
                return;
            };
            recompiler.follow();
            let mut horizon = Horizon {
                next: u64::MAX,
                quiet: 0,
                slice: 448,
                timed: 0,
            };
            let mut now = 0;
            while now < 200_000 {
                let result;
                (now, result) = recompiler.run(&mut cpu, &mut board, &mut horizon, now, 200_000);
                result.unwrap();
            }
            let (runs, steps) = recompiler.follow();
            assert!(runs > 100 && steps > 20_000, "{runs} {steps}");
            let last = board.read32(DATA).unwrap();
            assert!(last > 1000);
            assert_eq!(board.read32(0x8c03_0000).unwrap(), last);
            recompiler.follower.unwrap().look(&board).unwrap();
        }
    }

    #[test]
    fn another_follower_starts_with_all_of_memory() {
        let (cpu, mut board, _) = followed();
        let mut other = Follower::default();
        other.start(&cpu, &mut board);
        other.look(&board).unwrap();
    }

    #[test]
    fn a_wrong_register_is_found() {
        let (mut cpu, mut board, mut follower) = followed();
        cpu.pc = CODE;
        cpu.r[9] ^= 1;
        let lost = follower.finish(&cpu, &mut board, 0).unwrap_err();
        assert!(lost.contains("R9 is 00000001, not 00000000"), "{lost}");
    }

    #[test]
    fn what_generated_code_has_to_leave_to_the_interpreter_is_found() {
        // MOV.B R5,@R2; MOV.W R5,@R2; MOV.L @R6,R7; LDTLB; SLEEP; LDC R8,SR.
        for op in [0x2250, 0x2251, 0x6762, 0x0038, 0x001b, 0x480e] {
            let (mut cpu, mut board) = machine();
            board.write16(CODE, op).unwrap();
            (cpu.r[6], cpu.r[8]) = (DATA + 1, 0);
            let mut follower = Follower::default();
            follower.start(&cpu, &mut board);
            // As if that had done what it does anywhere else.
            cpu.pc += 2;
            if op == 0x480e {
                cpu.sr = 0;
            }
            assert!(follower.finish(&cpu, &mut board, 1).is_err(), "{op:04x}");
        }
    }

    #[test]
    fn a_transfer_can_go_past_the_end_of_ram() {
        let (cpu, mut board, mut follower) = followed();
        board.wrote_past_the_end();
        follower.settled(&mut board);
        follower.finish(&cpu, &mut board, 0).unwrap();
        follower.look(&board).unwrap();
    }

    #[test]
    fn a_wrong_answer_or_order_from_devices_is_found() {
        let (mut cpu, mut board, mut follower) = followed();
        follower.loaded(0xa05f_6904, 4, 0);
        cpu.pc = CODE + 2;
        let lost = follower.finish(&cpu, &mut board, 1).unwrap_err();
        assert!(lost.contains("did not ask"), "{lost}");
        let (mut cpu, mut board, mut follower) = followed();
        follower.loaded(0xa05f_6900, 4, 5);
        cpu.pc = CODE + 2;
        let lost = follower.finish(&cpu, &mut board, 1).unwrap_err();
        assert!(lost.contains("R4 is 00000000, not 00000005"), "{lost}");
    }

    #[test]
    fn a_missing_or_stray_store_is_found() {
        let (mut cpu, mut board, mut follower) = followed();
        // From the store of R5 on.
        (follower.cpu.r[5], follower.cpu.pc) = (7, CODE + 8);
        (cpu.r[5], cpu.pc) = (7, CODE + 10);
        let lost = follower.finish(&cpu, &mut board, 1).unwrap_err();
        assert!(lost.contains("RAM at 020000"), "{lost}");
        let (_, mut board, follower) = followed();
        follower.look(&board).unwrap();
        board.parts().0[0x4_0000] = 1;
        let lost = follower.look(&board).unwrap_err();
        assert!(lost.contains("040000"), "{lost}");
    }

    #[test]
    fn a_burst_that_went_to_the_wrong_place_is_found() {
        // To RAM, while the queue leads to the TA, its textures or VRAM.
        for area in [0x10, 0x13, 0] {
            let (mut cpu, mut board) = machine();
            cpu.pc = CODE + 6;
            board.write32(0xff00_0038, area).unwrap();
            let mut follower = Follower::default();
            follower.start(&cpu, &mut board);
            cpu.pc += 2;
            let lost = follower.finish(&cpu, &mut board, 1).unwrap_err();
            assert!(lost.contains("did not ask"), "{area:x} {lost}");
        }
        // To the TA, while it leads to RAM.
        let (mut cpu, mut board) = machine();
        cpu.pc = CODE + 6;
        let mut follower = Follower::default();
        follower.start(&cpu, &mut board);
        follower.received(&[[0; 32]]);
        cpu.pc += 2;
        let lost = follower.finish(&cpu, &mut board, 1).unwrap_err();
        assert!(lost.contains("only generated code asked"), "{lost}");
    }

    #[test]
    fn a_program_can_lead_a_queue_elsewhere() {
        // MOV.L R0,@R7; PREF @R6.
        let (mut cpu, mut board) = machine();
        board.write16(CODE, 0x2702).unwrap();
        board.write16(CODE + 2, 0x0683).unwrap();
        (cpu.r[0], cpu.r[7]) = (0x10, 0xff00_0038);
        let mut follower = Follower::default();
        follower.start(&cpu, &mut board);
        board.write32(cpu.r[7], cpu.r[0]).unwrap();
        follower.stored(&mut board, cpu.r[7], 4, cpu.r[0]);
        cpu.pc += 4;
        // As if generated code had not noticed.
        let lost = follower.finish(&cpu, &mut board, 2).unwrap_err();
        assert!(lost.contains("did not ask"), "{lost}");
    }

    #[test]
    fn what_devices_store_is_no_mistake() {
        let (mut cpu, mut board, mut follower) = followed();
        board.write32(DATA + 64, 3).unwrap();
        follower.settled(&mut board);
        follower.loaded(0xa05f_6900, 4, 0);
        cpu.pc = CODE + 2;
        follower.finish(&cpu, &mut board, 1).unwrap();
        follower.look(&board).unwrap();
        // Nor is what changes between runs.
        board.write32(DATA + 68, 4).unwrap();
        follower.start(&cpu, &mut board);
        follower.look(&board).unwrap();
    }
}
