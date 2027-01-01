//! Runs the SH-4 as generated code, with the SDK's `retroflux-recompiler`.
//!
//! Registers and memory hold what the interpreter would leave there. When
//! things happen is loose:
//!
//! - A block runs to its end, so interrupts and devices can be late by one.
//! - Devices catch up when a program looks at them, and otherwise when one of
//!   them is due.
//! - An interrupt from the sound hardware can be a sample late.
//! - Code that only waits for a timer can pass many deadlines at once.
//! - Issue pairing starts afresh with each block, and blocks end elsewhere.
//! - A store queue that overwrites the rest of its own block shows once that
//!   runs again.
//!
//! What a block does and how long it takes depends on nothing but its code and
//! the state of the machine, so a loaded state goes on as when it was saved.
pub(crate) use follow::FOLLOWS;

use super::division::Division;
use super::{Bus, Cpu, Fault, Registers, SR_MASK, Timing};
use crate::board::{Board, Horizon};
use follow::Follower;
use retroflux_recompiler::{
    At, Burst, Clock, Compiler, Layout, Machine, Next, Parts, Receives, Region, Stats, record,
};
use std::mem::{offset_of, size_of};

mod follow;
mod record;
#[cfg(test)]
mod tests;

// The words of `Registers`, which generated code goes by.
macro_rules! slots {
    ($($name:ident = $field:ident;)*) => {
        $(const $name: usize = offset_of!(Registers, $field) / 4;)*
    };
}
slots! {
    R = r;
    FR = fr;
    XF = xf;
    PC = pc;
    SR = sr;
    PR = pr;
    MACH = mach;
    MACL = macl;
    FPUL = fpul;
    FPSCR = fpscr;
    T = t;
    GBR = gbr;
    BANK = bank;
    SSR = ssr;
    SPC = spc;
    SGR = sgr;
    VBR = vbr;
    DBR = dbr;
}
const SLOTS: usize = size_of::<Registers>() / 4;

// Status bits other than T.
const S_BIT: u32 = 1 << 1;
const Q_BIT: u32 = 1 << 8;
const M_BIT: u32 = 1 << 9;
/// Privileged mode, the register bank and whether the FPU is off.
const PRIVILEGES: u32 = 3 << 29 | 1 << 15;
/// What keeps interrupts out: all of them, or those up to a level.
const MASKS: u32 = 1 << 28 | 0xf0;

// What blocks depend on besides their code. FPSCR, as far as it matters:
/// It rounds toward zero.
const CHOPS: u32 = 1;
const FLUSHES: u32 = 1 << 1;
const DOUBLES: u32 = 1 << 2;
/// Moves take two registers.
const PAIRS: u32 = 1 << 3;
/// `xf` is in front, not `fr`. So changing banks moves nothing.
const SWAPPED: u32 = 1 << 4;
/// The status register disables the FPU.
const NO_FPU: u32 = 1 << 5;

/// The bits of FPSCR in there.
const MODES: u32 = 0xf << 18 | 3;
/// These read as zero after every write.
const CAUSES: u32 = 0x3f000;

const fn of_fpscr(value: u32) -> u32 {
    (value & 3 == 1) as u32 | (value >> 18 & 15) << 1
}

const RAM: u8 = 0;
const QUEUES: u8 = 1;
const RAM_SIZE: u32 = 16 << 20;
/// While addresses are not translated.
const REGIONS: [Region; 2] = [
    Region {
        mask: 0x5c00_0000,
        value: 0x0c00_0000,
        size: RAM_SIZE,
        holds_code: true,
    },
    Region {
        mask: 0xfc00_0000,
        value: 0xe000_0000,
        size: 64,
        holds_code: false,
    },
];

/// To the TA while both queues lead there, as `Board::queues_lead_to` tells.
/// Only what ends a list, with none of these bits, raises an interrupt.
const BURST: Burst = Burst {
    mask: 0xfd80_0000,
    value: 0xe000_0000,
    needs: 7 << 29,
};

const MOST_INSTRUCTIONS: u32 = 64;

// What `Machine::call` is asked for. The first takes an address.
const FLUSH: u32 = 0;
/// With an instruction in the low half, and above that whether banks are
/// swapped.
const COMPUTE: u32 = 1 << 17;
/// Steps of a division. The argument has their number above the registers.
const DIVIDE: u32 = 1 << 18;

/// How a checker can tell how far generated code got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "for tests")]
enum Counting {
    None,
    /// Every instruction takes one cycle.
    AsTime,
}

struct Session<'a> {
    cpu: &'a mut Cpu,
    board: &'a mut Board,
    horizon: &'a mut Horizon,
    /// Something changed what devices do next, or went wrong.
    stopped: bool,
    fault: Option<Fault>,
    follower: Option<&'a mut Follower>,
}

impl Session<'_> {
    /// Whether every access has to be told, which the short ones are not.
    #[inline(always)]
    fn is_followed(&self) -> bool {
        FOLLOWS && self.follower.is_some()
    }

    /// Tell whoever checks this, if anyone.
    #[inline(always)]
    fn tell(&mut self, what: impl FnOnce(&mut Follower, &mut Board)) {
        if FOLLOWS && let Some(follower) = &mut self.follower {
            what(follower, self.board);
        }
    }

    /// Before anything that depends on what devices have done until now.
    fn settle(&mut self, now: u64) {
        if let Err(fault) = self.board.settle(self.horizon, now) {
            self.fault = Some(fault);
        }
        self.tell(Follower::settled);
    }

    fn stop(&mut self, clock: &mut Clock<'_>) {
        self.stopped = true;
        // What comes next may no longer be only for counting.
        self.horizon.quiet = 0;
        clock.stop();
    }

    /// Send a store queue.
    #[inline(always)]
    fn flush(&mut self, clock: &mut Clock<'_>, addr: u32) {
        if self.board.send_simple_burst(addr) {
            return;
        }
        let timed = self.board.burst_is_timed(addr);
        if timed {
            self.settle(clock.now());
        }
        if let Err(fault) = self.board.pref_fast(addr) {
            self.fault = Some(fault);
        }
        if timed || self.fault.is_some() {
            self.stop(clock);
        }
    }

    fn divide(&mut self, arg: u32) {
        let [divisor, high, low] = [0, 4, 8].map(|at| (arg >> at & 15) as usize);
        let regs = &mut self.cpu.regs;
        let end = Division {
            low: regs.r[low],
            high: regs.r[high],
            q: regs.sr & Q_BIT != 0,
            t: regs.t != 0,
        }
        .run(regs.r[divisor], regs.sr & M_BIT != 0, arg >> 12);
        (regs.r[low], regs.r[high]) = (end.low, end.high);
        regs.sr = regs.sr & !Q_BIT | if end.q { Q_BIT } else { 0 };
        regs.t = u32::from(end.t);
    }

    // The interpreter expects the bank in front to be where it belongs.
    fn compute(&mut self, op: u16, swapped: bool) {
        if swapped {
            self.cpu.regs.swap_banks();
        }
        if let Err(fault) = self.cpu.fpu(op, self.board) {
            self.fault = Some(fault);
        }
        if swapped {
            self.cpu.regs.swap_banks();
        }
    }
}

impl Machine for Session<'_> {
    const SIMPLE: bool = true;

    #[inline]
    fn parts(&mut self) -> Parts<'_> {
        let (ram, queues, code_map) = self.board.parts();
        Parts {
            registers: self.cpu.regs.words(),
            regions: [ram, queues, &mut []],
            code_map,
        }
    }

    fn load(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, _: u8) -> Option<u32> {
        if width == 4
            && let Some(count) = self.board.count_at(self.horizon, clock.now(), addr)
        {
            self.horizon.timed += 1;
            self.tell(|follower, _| follower.loaded(addr, width, count));
            return Some(count);
        }
        if self.board.is_timed(addr, None) {
            self.settle(clock.now());
        }
        let value = match width {
            1 => self.board.read8(addr).map(u32::from),
            2 => self.board.read16(addr).map(u32::from),
            _ => self.board.read32(addr),
        };
        let value = value.ok()?;
        self.tell(|follower, _| follower.loaded(addr, width, value));
        Some(value)
    }

    fn store(&mut self, clock: &mut Clock<'_>, addr: u32, width: u32, value: u32) -> Option<()> {
        // The rest of the block could not go on without translation. And a
        // store that overwrites itself must not be found out only afterwards,
        // because then another instruction would be repeated.
        if Board::is_translation(addr) || Board::is_other_mirror(addr) {
            return None;
        }
        let timed = self.board.is_timed(addr, Some(value));
        if timed {
            self.settle(clock.now());
        }
        let done = match width {
            1 => self.board.write8(addr, value as u8),
            2 => self.board.write16(addr, value as u16),
            _ => self.board.write32(addr, value),
        };
        if done.is_ok() {
            self.tell(|follower, board| follower.stored(board, addr, width, value));
        }
        if timed && !Board::is_sound_memory(addr) {
            self.stop(clock);
        }
        done.ok()
    }

    #[inline]
    fn simple_load(&mut self, now: u64, addr: u32, width: u32, _: u8) -> Option<u32> {
        if self.is_followed() {
            return None;
        }
        let settled = self.horizon.is_settled(now);
        self.board.simple_load(settled, addr, width as usize)
    }

    #[inline]
    fn simple_store(&mut self, now: u64, addr: u32, width: u32, value: u32) -> bool {
        let settled = self.horizon.is_settled(now);
        !self.is_followed() && (self.board).simple_store(settled, addr, width as usize, value)
    }

    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        if id == DIVIDE {
            self.divide(arg);
            return 0;
        }
        if id != FLUSH {
            self.compute(id as u16, id & 1 << 16 != 0);
            // T has a slot of its own, and only comparisons may change it.
            if id & 0xf00e == 0xf004 {
                self.cpu.t = self.cpu.sr & 1;
            }
            self.cpu.sr &= !1;
            return 0;
        }
        if arg >> 26 != 0x38 {
            return 0;
        }
        self.tell(|follower, board| follower.flushes(board, arg));
        self.flush(clock, arg);
        self.tell(Follower::flushed);
        0
    }

    #[inline]
    fn receives(&mut self) -> Receives {
        self.board.queues_lead_to()
    }

    fn receive(&mut self, bursts: &[[u8; 32]]) {
        self.tell(|follower, _| follower.received(bursts));
        self.board.fill_lists(bursts);
    }
}

impl Registers {
    fn words(&mut self) -> &mut [u32] {
        bytemuck::cast_slice_mut(std::slice::from_mut(self))
    }

    fn swap_banks(&mut self) {
        std::mem::swap(&mut self.fr, &mut self.xf);
    }

    /// Take registers apart as generated code has them, and say in which
    /// context.
    fn unpack(&mut self) -> u32 {
        self.t = self.sr & 1;
        self.sr &= !1;
        let context = of_fpscr(self.fpscr) | if self.sr & 0x8000 != 0 { NO_FPU } else { 0 };
        if context & SWAPPED != 0 {
            self.swap_banks();
        }
        context
    }

    fn pack(&mut self, context: u32) {
        self.sr = (self.sr | self.t) & SR_MASK;
        self.t = 0;
        if context & SWAPPED != 0 {
            self.swap_banks();
        }
    }
}

/// The CPU as generated code.
pub(crate) struct Recompiler {
    compiler: Compiler,
    counting: Counting,
    follower: Option<Box<Follower>>,
}

impl Recompiler {
    /// `None` if this host cannot run generated code.
    pub(crate) fn new() -> Option<Self> {
        let compiler = Compiler::new(layout())?;
        let mut recompiler = Self {
            compiler,
            counting: Counting::None,
            follower: None,
        };
        if cfg!(feature = "follow") {
            recompiler.follow();
        }
        Some(recompiler)
    }

    /// Forget all code, for example because all of memory is another.
    pub(crate) fn clear(&mut self, board: &mut Board) {
        self.compiler.clear(board.parts().2);
    }

    /// Whether everything is checked, which only covers what runs here.
    pub(crate) fn is_followed(&self) -> bool {
        self.follower.is_some()
    }

    /// Check everything from now on. Returns what that covered until now, in
    /// runs of generated code and in instructions.
    pub(crate) fn follow(&mut self) -> (u64, u64) {
        self.counting = Counting::AsTime;
        self.follower.get_or_insert_default().covered()
    }

    #[allow(dead_code, reason = "for tests and tuning")]
    pub(crate) fn stats(&self) -> Stats {
        self.compiler.stats()
    }

    /// Run until about `deadline`, or until something changes what devices do
    /// next. Returns when that is, also with a fault.
    pub(crate) fn run(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        horizon: &mut Horizon,
        mut now: u64,
        deadline: u64,
    ) -> (u64, Result<(), Fault>) {
        cpu.timing = Timing::default();
        while now < deadline && !cpu.sleeping {
            if board.runs_directly() {
                let (left, stopped, fault) = self.enter(cpu, board, horizon, now, deadline);
                now = left.0;
                if let Some(fault) = fault {
                    return (now, Err(fault));
                }
                if stopped {
                    break;
                }
                if left.1 == Next::Run {
                    continue;
                }
            }
            let direct = board.runs_directly();
            // Games ask the BIOS about the disc all the time.
            let answers = direct && board.answers_ahead(cpu);
            if !answers && let Err(fault) = board.settle(horizon, now) {
                return (now, Err(fault));
            }
            let quick = answers || direct && stays_inside(board, cpu.pc);
            let result = cpu.step_decoded(board);
            cpu.timing = Timing::default();
            match result {
                Ok(cost) => now += u64::from(cost),
                Err(fault) => return (now, Err(fault)),
            }
            if !quick {
                break;
            }
        }
        (now, Ok(()))
    }

    #[inline]
    fn enter(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        horizon: &mut Horizon,
        now: u64,
        deadline: u64,
    ) -> ((u64, Next), bool, Option<Fault>) {
        let mut deadline = deadline;
        if FOLLOWS && let Some(follower) = &mut self.follower {
            deadline = deadline.min(now + follower.start(cpu, board));
        }
        let at = At {
            pc: cpu.pc,
            context: cpu.regs.unpack(),
        };
        let counting = self.counting;
        let mut follower = self.follower.as_deref_mut().filter(|_| FOLLOWS);
        let mut session = Session {
            cpu,
            board,
            horizon,
            stopped: false,
            fault: None,
            follower: follower.as_deref_mut(),
        };
        let left = self
            .compiler
            .run(&mut session, at, now, deadline, |session, builder| {
                record(
                    &mut recorder(session, counting),
                    builder,
                    at,
                    MOST_INSTRUCTIONS,
                );
            });
        let Session { stopped, fault, .. } = session;
        cpu.regs.pack(left.context);
        cpu.pc = left.pc;
        if FOLLOWS && let Some(follower) = follower {
            if fault.is_some() {
                follower.lose();
            } else if let Err(lost) = follower.finish(cpu, board, left.now - now) {
                panic!("generated code went astray from {lost}");
            }
        }
        ((left.now, left.next), stopped, fault)
    }
}

fn layout() -> Layout {
    Layout {
        slots: SLOTS,
        lines: 0,
        regions: REGIONS.to_vec(),
        burst: Some(BURST),
        shortest: 2,
        exact: false,
    }
}

fn recorder<'a>(session: &'a mut Session<'_>, counting: Counting) -> record::Recorder<'a> {
    let live = session.cpu.regs.words().try_into().expect("that many");
    record::Recorder {
        board: session.board,
        live,
        counting,
        timing: Timing::default(),
        last: None,
    }
}

/// Whether interpreting the instruction there changes only the CPU, so that
/// devices are due when they were before.
fn stays_inside(board: &Board, pc: u32) -> bool {
    let word = |pc: u32| {
        board
            .code_ram_phys(pc)
            .map(|_| board.code_word(pc))
            .unwrap_or_default()
    };
    match word(pc) {
        // RTE runs its slot too.
        0x002b => {
            let slot = word(pc.wrapping_add(2));
            super::timing::handler(slot) == super::Handler::Alu || slot == 9
        }
        op => op & 0xf0ff == 0x400e || op & 0xf0ff == 0x406a,
    }
}
