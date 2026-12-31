#![cfg_attr(
    feature = "profile",
    allow(
        dead_code,
        reason = "profile builds step via step_decoded for per-opcode counters"
    )
)]
#![allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::cognitive_complexity,
    reason = "flat direct-threaded SH-4 block compiler and tail-call handlers avoid extra indirection"
)]
//! Direct-threaded pre-decoded SH-4 basic-block interpreter.
//! Each op holds a pointer to the Rust function that runs it.

mod fused;
#[cfg(test)]
mod tests;

use self::fused::alone;
use super::control::Flow;
use super::division::Division;
use super::lap::is_long_load;
use super::timing::{self, Handler as Class, Timing};
use super::{BLOCKED, Bus, CODE_PAGE, Cpu, Fault, NEXT, is_delayed};
use crate::board::Board;
use std::collections::HashMap;

const SLOTS: usize = 65536;
const SLOT_MASK: usize = SLOTS - 1;
const ARENA_CAP: usize = 524_288;
const ARENA_MASK: usize = ARENA_CAP - 1;
// Issue timing restarts after 224 cycles, which ends any block well before
// this. It only bounds the arena space one block can need.
const MAX_BLOCK_OPS: usize = 512;
// The arena starts with a table of indirect branch targets: pairs of a key
// and a chain word in the data of otherwise unused ops.
const TARGETS: usize = 1024;
const ARENA_START: usize = 2 * TARGETS;
const FAULT_SENTINEL: i32 = i32::MIN;
// More cycles than any slice holds. Taking them away stops every chain.
const NO_CHAIN: i32 = 1 << 24;

const PR: u32 = 1 << 19;
const SZ: u32 = 1 << 20;
const DN: u32 = 1 << 18;
const FPSCR_KEY_MASK: u32 = PR | SZ | 3;
/// In SR, that the FPU is off. FPSCR has nothing there that a block depends on.
const FD: u32 = 1 << 15;
/// Privilege, which is in SR further up than a key has room for.
const MD: u32 = 1 << 14;

type Arena = [Op; ARENA_CAP];
type Handler = fn(&mut Cpu, &mut Board, &Arena, usize, i32, u64) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct Op {
    handler: Handler,
    data: u64,
}

#[inline(always)]
const fn pack(rn: u8, rm: u8, aux: u16, imm: u32) -> u64 {
    (rn as u64) | ((rm as u64) << 8) | ((aux as u64) << 16) | ((imm as u64) << 32)
}

#[inline(always)]
const fn unpack_rn(d: u64) -> usize {
    (d & 15) as usize
}

#[inline(always)]
const fn unpack_rm(d: u64) -> usize {
    ((d >> 8) & 15) as usize
}

/// Note in the spare bits by the registers of a load how many cycles its block
/// has. Zero, as in a slot or a very long block, says that it is unknown.
fn stamp(op: &mut Op, cycles: u32) {
    let cycles = if cycles < 256 { u64::from(cycles) } else { 0 };
    op.data |= (cycles & 15) << 4 | (cycles >> 4) << 12;
}

#[inline(always)]
const fn unpack_cycles(d: u64) -> Option<i32> {
    match d >> 4 & 15 | d >> 8 & 0xf0 {
        0 => None,
        cycles => Some(cycles as i32),
    }
}

#[inline(always)]
const fn unpack_aux(d: u64) -> u16 {
    (d >> 16) as u16
}

#[inline(always)]
const fn unpack_imm(d: u64) -> u32 {
    (d >> 32) as u32
}

#[inline(always)]
fn next(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32 {
    let op = arena[ip & ARENA_MASK];
    (op.handler)(cpu, board, arena, ip + 1, cycles, op.data)
}

/// What a handler goes on to: an indirect jump to whatever the arena holds
/// next, or in fused code the body of an op known when Rust compiled it.
trait Follow {
    /// How many ops of the arena it reads beyond the jump.
    const OPS: usize = 0;
    /// How far before its first op the links in it reach. See `fused::Link`.
    const REACH: usize = 0;
    fn go(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32;
}

enum Dispatch {}

impl Follow for Dispatch {
    #[inline(always)]
    fn go(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32 {
        next(cpu, board, arena, ip, cycles)
    }
}

#[cold]
#[inline(never)]
fn raise_fault(cpu: &mut Cpu, fault: Fault, aux: u16, ip: usize, cycles: i32) -> i32 {
    cpu.fault = Some((Some(fault), aux, ip, cycles));
    FAULT_SENTINEL
}

/// Go on to the next op after an access that may have reached RAM or a
/// control register, unless it changed code that is already decoded.
#[inline(always)]
fn next_if_current<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    if board.global_code_epoch() != cpu.scratch_epoch {
        cpu.fault = Some((None, unpack_aux(d), ip, cycles));
        return FAULT_SENTINEL;
    }
    N::go(cpu, board, arena, ip, cycles)
}

/// State before one instruction of a decoded block: a place to stop at, and to
/// continue from.
#[derive(Clone, Default)]
struct Boundary {
    timing: Timing,
    ip: u32,
}

/// Where an access had to wait for the devices. On any mismatch with the live CPU the
/// ordinary block lookup takes over. `BlockCache::clear` must drop it, because a
/// new block may start where the old one did.
struct Suspended {
    timing: Timing,
    pc: u32,
    place: u32,
    fpscr_key: u32,
    slot: usize,
    op_start: u32,
    index: usize,
}

#[derive(Clone)]
struct BlockEntry {
    pc: u32,
    // Where that is in RAM for a guest that maps pages, zero for others.
    place: u32,
    fpscr_key: u32,
    // Issue state on entry. A block that stops mid-group, at an instruction
    // left to single steps, is continued by one that starts mid-group.
    timing: Timing,
    generation: u32,
    op_start: u32,
    cycles: u16,
    // Range in `BlockCache::boundaries`, indexed by instruction.
    boundary_start: u32,
    boundary_end: u32,
    can_chain_in: bool,
    end_timing: Timing,
    /// The branch that ends the block and its slot, or `NEXT` and the
    /// instruction before that. Decoding it followed where that leads.
    branch: Option<[u16; 2]>,
}

impl Default for BlockEntry {
    fn default() -> Self {
        Self {
            pc: u32::MAX,
            place: 0,
            fpscr_key: 0,
            timing: Timing::default(),
            generation: 0,
            op_start: 0,
            cycles: 0,
            boundary_start: 0,
            boundary_end: 0,
            can_chain_in: false,
            end_timing: Timing::default(),
            branch: None,
        }
    }
}

pub(crate) struct BlockCache {
    slots: Box<[BlockEntry]>,
    arena: Box<Arena>,
    boundaries: Vec<Boundary>,
    sequences: fused::Sequences,
    // How many ops each run of fused code replaced.
    #[cfg(test)]
    fused: Vec<usize>,
    // Every block in the arena, in address order. A chain can still lead to
    // one whose slot has been reused.
    decoded: Vec<BlockEntry>,
    // Which of those a block is, by all that identifies one.
    places: HashMap<(u32, u32, u32, Timing), usize>,
    suspended: Option<Suspended>,
    arena_len: usize,
    cached_epoch: u32,
    generation: u32,
}

impl Default for BlockCache {
    fn default() -> Self {
        let v: Vec<Op> = vec![
            Op {
                handler: op_nop_end,
                data: u64::MAX
            };
            ARENA_CAP
        ];
        Self {
            slots: vec![BlockEntry::default(); SLOTS].into_boxed_slice(),
            arena: v.into_boxed_slice().try_into().ok().unwrap(),
            boundaries: Vec::new(),
            sequences: fused::Sequences::default(),
            #[cfg(test)]
            fused: Vec::new(),
            decoded: Vec::new(),
            places: HashMap::new(),
            suspended: None,
            arena_len: ARENA_START,
            cached_epoch: 0,
            generation: 1,
        }
    }
}

impl Clone for BlockCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl BlockCache {
    #[cfg(test)]
    pub(crate) fn boundary_rows(&self) -> usize {
        self.boundaries.len()
    }

    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            for s in self.slots.iter_mut() {
                s.generation = 0;
            }
            self.generation = 1;
        }
        self.arena_len = ARENA_START;
        for op in &mut self.arena[..ARENA_START] {
            op.data = u64::MAX;
        }
        self.boundaries.clear();
        #[cfg(test)]
        self.fused.clear();
        self.decoded.clear();
        self.places.clear();
        self.suspended = None;
    }

    /// Run whole blocks for `budget` cycles, or while the CPU is ahead of the
    /// devices, until something needs their clock. Returns the cycles issued.
    pub(crate) fn run(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        budget: u32,
    ) -> Result<u32, (Fault, u32)> {
        // Optimized handlers jump to one another. Without that each op takes
        // a stack frame, so return after about as many as one slice holds.
        let most = if cfg!(debug_assertions) { 448 } else { budget };
        let ahead = board.is_ahead();
        let mut elapsed = 0;
        let mut asked = false;
        loop {
            // Only finish the block that needs to know when it ends.
            let part = if asked { 1 } else { most.min(budget - elapsed) };
            board.set_end(elapsed + part);
            if asked {
                board.note_step(cpu, part as i32);
            }
            let cost = self
                .run_part(cpu, board, part)
                .map_err(|(fault, consumed)| (fault, elapsed + consumed))?;
            board.forget_block();
            elapsed += cost;
            let short = cost < part && !asked;
            asked = board.take_asked();
            if !asked && (short || elapsed >= budget || cpu.sleeping || board.is_ahead() != ahead) {
                return Ok(elapsed);
            }
        }
    }

    /// Run threaded basic blocks until `budget` cycles are exhausted or a slow-path
    /// condition requires `step_decoded`. Returns cycles consumed, or `(fault, consumed)`
    /// on a fatal fault so the caller can publish elapsed cycles before reporting it.
    fn run_part(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        budget: u32,
    ) -> Result<u32, (Fault, u32)> {
        self.refresh(board);
        let mut left = budget as i32;
        let mut prev_chain: usize = 0;
        // Ahead of the devices, stop as soon as something needs their clock.
        let ahead = board.is_ahead();
        while (left > 0 || cpu.timing != Timing::default())
            && !cpu.sleeping
            && board.is_ahead() == ahead
            && !board.has_asked()
        {
            // Without a page, looking for it is up to a single step.
            let place = if board.mapped() {
                board.code_ram_phys(cpu.pc)
            } else {
                Some(0)
            };
            let Some(place) = place else {
                prev_chain = 0;
                left -= self.step(cpu, board, budget as i32, left)?;
                continue;
            };
            let timing = std::mem::take(&mut cpu.timing);
            // Credit the cycles already issued: the block's end, and any
            // fault, charge from the start of the issue group.
            let credit = left + timing.elapsed() as i32;
            if timing != Timing::default()
                && let Some((slot, index)) = self.resume_point(cpu, place, &timing)
            {
                (left, prev_chain) =
                    self.enter_any(cpu, board, slot, index, credit, budget as i32)?;
                continue;
            }
            let pc = cpu.pc;
            let fkey = mode_key(cpu);
            let slot_idx = slot_index(pc, fkey, &timing);
            let hit = {
                let s = &self.slots[slot_idx];
                s.generation == self.generation
                    && s.pc == pc
                    && s.place == place
                    && s.fpscr_key == fkey
                    && s.timing == timing
            };
            if !hit {
                let len_before = self.arena_len;
                let rows = self.boundaries.len();
                if !self.find_or_compile(slot_idx, (pc, place), fkey, &timing, board) {
                    self.boundaries.truncate(rows.min(self.boundaries.len()));
                    // Remember code that must be stepped. Both words count as
                    // decoded, so replacing either one drops this entry.
                    let ends_page = pc & 4095 == 4094 && board.mapped();
                    if board.fetch_ram_word(pc).is_some()
                        && (ends_page || board.fetch_ram_word(pc.wrapping_add(2)).is_some())
                    {
                        self.slots[slot_idx] = BlockEntry {
                            pc,
                            place,
                            fpscr_key: fkey,
                            timing: timing.clone(),
                            generation: self.generation,
                            ..BlockEntry::default()
                        };
                    }
                    cpu.timing = timing;
                    if ahead && !board.answers_ahead(cpu) {
                        break;
                    }
                    prev_chain = 0;
                    left -= self.step(cpu, board, budget as i32, left)?;
                    continue;
                }
                if self.arena_len < len_before {
                    prev_chain = 0;
                }
            }
            let (op_start, can_chain_in) = {
                let s = &self.slots[slot_idx];
                (s.op_start as usize, s.can_chain_in)
            };
            if op_start == 0 {
                cpu.timing = timing;
                if ahead && !board.answers_ahead(cpu) {
                    break;
                }
                prev_chain = 0;
                left -= self.step(cpu, board, budget as i32, left)?;
                continue;
            }
            // Link the exit just taken to this block. The FPSCR key at an exit
            // follows from the block's own, except where a load replaced it,
            // and those exits look the key up each time.
            if prev_chain != 0 && can_chain_in {
                let is_ind = prev_chain & VARIES as usize != 0;
                let idx = prev_chain & ARENA_MASK;
                let chain = link_to(op_start);
                self.arena[idx].data = chain;
                if is_ind {
                    self.arena[(idx + 1) & ARENA_MASK].data = u64::from(pc);
                    let row = target_row(pc);
                    self.arena[row].data = target_key(pc, fkey, self.cached_epoch);
                    self.arena[row + 1].data = chain;
                }
            }
            (left, prev_chain) = self.enter_any(cpu, board, slot_idx, 0, credit, budget as i32)?;
        }
        Ok((budget as i32 - left) as u32)
    }

    /// Interpret one instruction that has no decoded block, with `left` of the
    /// `budget`. What that had already consumed is reported with a fatal fault.
    #[inline(always)]
    fn step(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        budget: i32,
        left: i32,
    ) -> Result<i32, (Fault, u32)> {
        board.note_step(cpu, left);
        let cost = cpu
            .step_decoded(board)
            .map_err(|fault| (fault, (budget - left) as u32))?;
        board.forget_block();
        self.refresh(board);
        Ok(cost as i32)
    }

    /// Match the CPU against the boundary where an access last had to wait.
    #[inline(always)]
    fn resume_point(&self, cpu: &Cpu, place: u32, timing: &Timing) -> Option<(usize, usize)> {
        let s = self.suspended.as_ref()?;
        // Another block may have taken the slot since, but not the ops.
        (s.op_start == self.slots[s.slot].op_start
            && s.pc == cpu.pc
            && s.place == place
            && s.timing == *timing
            && s.fpscr_key == mode_key(cpu))
        .then_some((s.slot, s.index))
    }

    #[inline(always)]
    fn enter_any(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        slot: usize,
        index: usize,
        left: i32,
        budget: i32,
    ) -> Result<(i32, usize), (Fault, u32)> {
        if board.mapped() {
            self.enter_mapped(cpu, board, slot, index, left, budget)
        } else {
            self.enter(cpu, board, slot, index, left, budget)
        }
    }

    /// Run one block of a guest that maps pages, and look for the next one as
    /// `Cpu::retire` does. That can take time or raise something, so there are
    /// no chains.
    #[inline(never)]
    fn enter_mapped(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        slot: usize,
        index: usize,
        left: i32,
        budget: i32,
    ) -> Result<(i32, usize), (Fault, u32)> {
        board.walk_for(Some(cpu.kernel_thread()));
        let result = self.enter(cpu, board, slot, index, left, budget);
        board.walk_for(None);
        let walks = board.take_walks();
        let (mut left, _) = result.map_err(|(fault, consumed)| (fault, consumed + walks))?;
        left -= walks as i32;
        if board.mapped() && cpu.timing == Timing::default() && !cpu.sleeping {
            let cost = cpu
                .find_block(board)
                .map_err(|fault| (fault, (budget - left) as u32))?;
            left -= cost as i32;
        }
        Ok((left, 0))
    }

    /// Execute from boundary `index` until a chain ends, which it does at the
    /// first block that starts with nothing `left`, or a fault is taken. Returns the remaining cycles and any open chain slot.
    #[inline(always)]
    fn enter(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        slot: usize,
        index: usize,
        left: i32,
        budget: i32,
    ) -> Result<(i32, usize), (Fault, u32)> {
        let entry = &self.slots[slot];
        let ip = if index == 0 {
            entry.op_start as usize
        } else {
            self.boundaries[entry.boundary_start as usize + index].ip as usize
        };
        cpu.scratch_chain = 0;
        cpu.scratch_epoch = self.cached_epoch;
        let res = next(cpu, board, &self.arena, ip, left);
        if res == FAULT_SENTINEL {
            let left = self.leave_early(cpu, board, budget)?;
            self.refresh(board);
            return Ok((left, 0));
        }
        let end = &self.slots[slot].end_timing;
        let chain = cpu.scratch_chain as usize;
        if chain == 0 && cpu.timing == Timing::default() && *end != Timing::default() {
            cpu.timing = end.clone();
        }
        // Check if a store inside the block changed decoded code.
        Ok((res, if self.refresh(board) { 0 } else { chain }))
    }

    /// Drop decoded code if a store inside the block changed it.
    #[inline(always)]
    fn refresh(&mut self, board: &Board) -> bool {
        let epoch = board.global_code_epoch();
        if epoch == self.cached_epoch {
            return false;
        }
        self.clear();
        self.cached_epoch = epoch;
        true
    }

    /// Settle a block that stopped inside: at a fault, or after a store that
    /// changed decoded code. Returns the remaining cycles.
    #[cold]
    #[inline(never)]
    fn leave_early(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        budget: i32,
    ) -> Result<i32, (Fault, u32)> {
        // `left` is the budget at the start of the stopped block, which may
        // have been reached through a chain. `ip` is past the stopped op.
        let (fault, aux, ip, left) = cpu.fault.take().expect("reason to stop");
        let owner = self
            .decoded
            .partition_point(|block| (block.op_start as usize) < ip)
            - 1;
        let block = &self.decoded[owner];
        let rows = &self.boundaries[block.boundary_start as usize..block.boundary_end as usize];
        let in_slot = (aux & 0x8000) != 0;
        let idx = (aux & 0x7fff) as usize;
        let Some(fault) = fault else {
            if let Some(row) = rows.get(idx + 1).filter(|_| !in_slot) {
                cpu.pc = block.pc.wrapping_add(2 * (idx as u32 + 1));
                cpu.timing = row.timing.clone();
                return Ok(left - row.timing.elapsed() as i32);
            }
            // Only the block's exit remains. Take it, but not into old code.
            let after = next(cpu, board, &self.arena, ip, left - NO_CHAIN) + NO_CHAIN;
            let Some([op, slot]) = block.branch else {
                cpu.timing = block.end_timing.clone();
                return Ok(after);
            };
            // The store may have replaced a branch that this exit was folded
            // with, or ended that for its page, so find out again.
            if op == NEXT && !in_slot {
                let pc = block.pc.wrapping_add(2 * idx as u32);
                cpu.pc = pc.wrapping_add(2);
                cpu.timing = rows[idx].timing.clone();
                let issued = cpu.timing.elapsed() + cpu.charge(board, slot);
                let cycles = issued + cpu.fold_exits(board, pc, NEXT);
                cpu.timing = Timing::default();
                return Ok(left - cycles as i32);
            }
            let pc = block.pc.wrapping_add(2 * (idx as u32 - 1));
            if op >> 13 != 5 && op >> 12 != 8 {
                // Where this one leads stays the same.
                cpu.timing = rows[idx - 1].timing.clone();
                let issued = cpu.timing.elapsed();
                let cycles = cpu.charge(board, op) + cpu.charge(board, slot);
                let cycles = issued + cycles + cpu.fold_exits(board, pc, op);
                cpu.timing = Timing::default();
                return Ok(after + i32::from(block.cycles) - cycles as i32);
            }
            let t = if Writes::of(slot).t {
                cpu.scratch_t != 0
            } else {
                cpu.sr & 1 != 0
            };
            cpu.pc = if op >> 13 == 5 {
                pc.wrapping_add_signed(4 + (i32::from((op << 4) as i16) >> 3))
            } else if t == (op & 0x0200 == 0) {
                pc.wrapping_add_signed(4 + i32::from(op as i8) * 2)
            } else {
                pc.wrapping_add(4)
            };
            cpu.timing = rows[idx - 1].timing.clone();
            let issued = cpu.timing.elapsed();
            let cycles = cpu.charge(board, op) + cpu.charge(board, slot);
            let cycles = issued + cycles + cpu.fold_exits(board, pc, op);
            cpu.timing = Timing::default();
            return Ok(left - cycles as i32);
        };
        // A slot fault restarts at its branch.
        let limit = if in_slot { idx - 1 } else { idx };
        let partial = rows[limit].timing.elapsed() as i32;
        if fault == Fault::Clock {
            let timing = rows[limit].timing.clone();
            cpu.pc = block.pc.wrapping_add(limit as u32 * 2);
            cpu.timing = timing.clone();
            self.suspended = Some(Suspended {
                timing,
                pc: cpu.pc,
                place: match block.place {
                    0 => 0,
                    place => place + limit as u32 * 2,
                },
                fpscr_key: mode_key(cpu),
                slot: slot_index(block.pc, block.fpscr_key, &block.timing),
                op_start: block.op_start,
                index: limit,
            });
            return Ok(left - partial);
        }
        let fault = if in_slot { fault.in_slot() } else { fault };
        let fault_pc = block.pc.wrapping_add((limit as u32) * 2);
        cpu.pc = fault_pc;
        if cpu.sr & BLOCKED != 0 || matches!(fault, Fault::Unsupported | Fault::FatalReturnSlot) {
            // Cycles carried into the slice can exceed those spent in it.
            return Err((fault, (budget - left + partial) as u32));
        }
        cpu.timing = Timing::default();
        let rest = Cpu::rest_of_block(board, fault_pc, &rows[limit].timing);
        let cost = partial + rest.map_or(0, |(cost, _)| cost as i32);
        board.event(0x24, fault as u32);
        let miss = matches!(fault, Fault::TlbRead | Fault::TlbWrite);
        cpu.enter(board, fault_pc, if miss { 0x400 } else { 0x100 });
        Ok(left - cost)
    }

    /// Replace runs of a new block that have fused code, longest first.
    fn fuse(&mut self, start: usize, end: usize) {
        let mut at = start;
        while at < end {
            let ops = &self.arena[at..end];
            let steps = division_steps(ops);
            let found = if steps > 1 {
                // Alone, ROTCL has no use for an immediate.
                self.arena[at].data |= pack(0, 0, 0, steps as u32);
                Some((2 * steps, op_divide as Handler))
            } else {
                self.sequences.find(ops)
            };
            let Some((len, handler)) = found else {
                at += 1;
                continue;
            };
            // The ops behind it keep their own, so execution can enter there.
            self.arena[at].handler = handler;
            #[cfg(test)]
            self.fused.push(len);
            at += len;
        }
    }

    /// Put a block in its slot. Another may have taken that since this one was
    /// decoded, but not its ops.
    fn find_or_compile(
        &mut self,
        slot_idx: usize,
        (pc, place): (u32, u32),
        fpscr_key: u32,
        timing: &Timing,
        board: &mut Board,
    ) -> bool {
        let key = (pc, place, fpscr_key, timing.clone());
        if let Some(&known) = self.places.get(&key) {
            self.slots[slot_idx] = self.decoded[known].clone();
            return true;
        }
        self.compile(slot_idx, (pc, place), fpscr_key, timing, board)
    }

    fn compile(
        &mut self,
        slot_idx: usize,
        (start_pc, place): (u32, u32),
        fpscr_key: u32,
        entry_timing: &Timing,
        board: &mut Board,
    ) -> bool {
        if board.code_ram_phys(start_pc).is_none() {
            return false;
        }
        if self.arena_len + MAX_BLOCK_OPS + 24 > ARENA_CAP {
            self.clear();
        }
        let op_start = self.arena_len;
        let boundary_start = self.boundaries.len();
        let mut code = Vec::with_capacity(64);
        let mut timing = entry_timing.clone();
        let mut total_cycles = timing.elapsed();
        let mut mode = Mode::new(fpscr_key);
        let mut pc = start_pc;
        let mut len = 0usize;
        let mut branch = None;
        let mut loads = Vec::new();
        let ended = loop {
            self.boundaries.push(Boundary {
                timing: timing.clone(),
                ip: (op_start + code.len()) as u32,
            });
            if len >= MAX_BLOCK_OPS - 2 {
                break false;
            }
            if timing == Timing::default() || pc.is_multiple_of(CODE_PAGE) {
                board.note_block(pc);
            }
            let Some(op) = board.fetch_ram_word(pc) else {
                break false;
            };
            if is_exit(op) {
                let exit = decode_exit(board, &mut code, &mut timing, &mut mode, op, pc, len);
                let Some((instructions, cycles)) = exit else {
                    break false;
                };
                if is_delayed(op) {
                    branch = board
                        .fetch_ram_word(pc.wrapping_add(2))
                        .map(|slot| [op, slot]);
                }
                len += instructions;
                total_cycles += cycles;
                timing = Timing::default();
                break true;
            }
            let Some(decoded) = decode(board, op, pc, len as u16, &mut mode) else {
                break false;
            };
            if decoded.is_some() && is_long_load(op) {
                loads.push(code.len());
            }
            code.extend(decoded);
            len += 1;
            pc = pc.wrapping_add(2);
            let cycles = charge(board, &mut timing, op);
            total_cycles += cycles;
            // Issue timing starts over after 224 cycles.
            if timing.reaches_limit(cycles) {
                let last = pc.wrapping_sub(2);
                let (target, extra, _) = fold_trampoline(board, &mut timing, last, pc, true);
                total_cycles += extra;
                branch = Some([NEXT, op]);
                timing = Timing::default();
                let data = pack(0, 0, total_cycles as u16, target);
                code.push(Op {
                    handler: alone::<fused::op_end_chain>,
                    data,
                });
                code.push(LINK);
                break true;
            }
            timing.retire(cycles, false);
            if pc & 4095 == 0 && board.mapped() {
                timing = Timing::default();
                code.push(Op {
                    handler: op_end_plain,
                    data: pack(0, 0, total_cycles as u16, pc),
                });
                break true;
            }
        };
        if len == 0 {
            return false;
        }
        if ended {
            for at in loads {
                stamp(&mut code[at], total_cycles);
            }
        } else {
            // Leave the current instruction to whatever runs next.
            code.push(Op {
                handler: op_end_plain,
                data: pack(0, 0, total_cycles as u16, pc),
            });
        }
        let op_end = op_start + code.len();
        self.arena[op_start..op_end].copy_from_slice(&code);
        self.arena_len = op_end;
        // Without a branch, the last boundary is the end of the block. It has
        // nothing left to execute, so it must not be a place to resume.
        self.boundaries.truncate(boundary_start + len);
        self.fuse(op_start, op_end);
        let block = BlockEntry {
            pc: start_pc,
            place,
            fpscr_key,
            timing: entry_timing.clone(),
            generation: self.generation,
            op_start: op_start as u32,
            cycles: total_cycles as u16,
            boundary_start: boundary_start as u32,
            boundary_end: self.boundaries.len() as u32,
            // Chains carry no issue state between blocks.
            can_chain_in: ended && *entry_timing == Timing::default(),
            end_timing: timing,
            branch,
        };
        self.slots[slot_idx] = block.clone();
        let key = (start_pc, place, fpscr_key, entry_timing.clone());
        self.places.insert(key, self.decoded.len());
        self.decoded.push(block);
        true
    }
}

/// What of FPSCR and SR a block depends on.
#[inline(always)]
fn mode_key(cpu: &Cpu) -> u32 {
    cpu.fpscr & FPSCR_KEY_MASK | cpu.sr & FD | cpu.sr >> 16 & MD
}

/// The fields of `mode_key`, which decide what an instruction does.
struct Mode {
    off: bool,
    double: bool,
    chop: bool,
    pairs: bool,
}

impl Mode {
    fn new(fpscr_key: u32) -> Self {
        Self {
            off: fpscr_key & FD != 0,
            double: fpscr_key & PR != 0,
            chop: fpscr_key & 3 == 1,
            pairs: fpscr_key & SZ != 0,
        }
    }
}

const RTS: u16 = 0x000b;
const RTE: u16 = 0x002b;
const LDS_FPSCR: u16 = 0x406a;

/// Whether an instruction raises an exception while the FPU is off: its own, and
/// those that move FPUL or FPSCR.
fn needs_fpu(op: u16) -> bool {
    match op >> 12 {
        0x0 => matches!(op & 0xff, 0x5a | 0x6a),
        0x4 => matches!(op & 0xff, 0x52 | 0x62 | 0x56 | 0x66 | 0x5a | 0x6a),
        0xf => true,
        _ => false,
    }
}

/// Whether an instruction ends its block, whatever it then does.
fn is_exit(op: u16) -> bool {
    is_delayed(op) || timing::ends_block(op)
}

/// What an instruction may change that a branch before it has yet to read.
/// Claiming too much only costs an op.
struct Writes {
    t: bool,
    pr: bool,
    registers: u16,
}

impl Writes {
    fn of(op: u16) -> Self {
        let n = 1 << (op >> 8 & 15);
        let m = 1 << (op >> 4 & 15);
        let low = op & 15;
        Self {
            t: match op >> 12 {
                0x0 => matches!(op, 0x0008 | 0x0018 | 0x0019),
                0x2 => matches!(low, 7 | 8 | 12),
                0x3 => !matches!(low, 5 | 8 | 12 | 13),
                0x4 => matches!(
                    op & 0xff,
                    0x00 | 0x01
                        | 0x04
                        | 0x05
                        | 0x10
                        | 0x11
                        | 0x15
                        | 0x1b
                        | 0x20
                        | 0x21
                        | 0x24
                        | 0x25
                ),
                0x6 => low == 10,
                0x8 => op >> 8 == 0x88,
                0xc => matches!(op >> 8, 0xc8 | 0xcc),
                0xf => matches!(low, 4 | 5),
                _ => false,
            },
            pr: matches!(op & 0xf0ff, 0x4026 | 0x402a),
            registers: match op >> 12 {
                0x3 | 0x5 | 0x7 | 0x9 | 0xd | 0xe => n,
                0x6 if !matches!(low, 4..=6) => n,
                0x1 => 0,
                0x8 | 0xc => 1,
                _ => n | m | 1,
            },
        }
    }
}

/// Decode the end of a block: a branch with its slot, or an instruction that
/// changes the mode later ones execute in. Returns the instructions taken and
/// their cycles. `None` leaves the block to end before this one, and `code`
/// and `timing` as they were.
fn decode_exit(
    board: &mut Board,
    code: &mut Vec<Op>,
    timing: &mut Timing,
    mode: &mut Mode,
    op: u16,
    pc: u32,
    idx: usize,
) -> Option<(usize, u32)> {
    if mode.off && needs_fpu(op) {
        return None;
    }
    let delayed = is_delayed(op);
    let mut slot = None;
    let mut writes = Writes::of(0x0009);
    let mut slot_word = None;
    if delayed {
        // Finding the next page can take time, or fail.
        if pc & 4095 == 4094 && board.mapped() {
            return None;
        }
        let word = board.fetch_ram_word(pc.wrapping_add(2))?;
        let conditional = op & 0xfd00 == 0x8d00;
        if mode.off && needs_fpu(word) {
            return None;
        }
        if op != RTE && !conditional && word & 0xf0ff == LDS_FPSCR {
            return decode_mode_branch(board, code, timing, op, word, pc);
        }
        if is_exit(word) {
            return None;
        }
        // RTE's slot runs in the restored mode, and may not fault in it.
        if op == RTE && word != 0x0009 && timing::handler(word) != Class::Alu {
            return None;
        }
        slot = decode(
            board,
            word,
            pc.wrapping_add(2),
            (idx + 1) as u16 | 0x8000,
            mode,
        )?;
        writes = Writes::of(word);
        slot_word = Some(word);
    }
    let mut after = pc.wrapping_add(if delayed { 4 } else { 2 });
    let base = pc.wrapping_add(4);
    let n = (op >> 8 & 15) as u8;
    let start = timing.clone();
    let mut cycles =
        charge(board, timing, op) + slot_word.map_or(0, |word| charge(board, timing, word));
    // What a block would fall through to counts if nothing else is known.
    if op >> 13 != 5 && op & 0xf900 != 0x8900 {
        let (next, extra, _) = fold_trampoline(board, timing, pc, after, true);
        after = next;
        cycles += extra;
    }
    let at = |handler: Handler, data: u64| Op { handler, data };

    match op {
        _ if op >> 13 == 5 => {
            let target = base.wrapping_add_signed(i32::from((op << 4) as i16) >> 3);
            let (target, extra, _) = fold_trampoline(board, timing, pc, target, true);
            cycles += extra;
            code.extend(slot);
            if op & 0x1000 != 0 {
                code.push(at(alone::<fused::op_set_pr>, pack(0, 0, 0, base)));
            }
            code.push(at(
                alone::<fused::op_end_chain>,
                pack(0, 0, cycles_at(&start, cycles), target),
            ));
            code.push(LINK);
        }
        _ if op & 0xf900 == 0x8900 => {
            let clear = op & 0x0200 != 0;
            let target = base.wrapping_add_signed(i32::from(op as i8) * 2);
            let (target, extra, folded) = fold_trampoline(board, timing, pc, target, true);
            cycles += extra;
            let (fall, extra, _) = fold_trampoline(board, timing, pc, after, !folded);
            cycles += extra;
            let handler: Handler = match (writes.t, clear) {
                (false, false) => alone::<fused::op_end_bt>,
                (false, true) => alone::<fused::op_end_bf>,
                (true, false) => alone::<fused::op_end_saved_bt>,
                (true, true) => alone::<fused::op_end_saved_bf>,
            };
            if writes.t {
                code.push(at(alone::<fused::op_save_t>, 0));
            }
            code.extend(slot);
            code.push(at(handler, pack(0, 0, cycles_at(&start, cycles), target)));
            code.extend([LINK, LINK, at(op_nop_end, u64::from(fall))]);
        }
        RTS | RTE => {
            let handler: Handler = if op == RTE {
                code.push(at(alone::<fused::op_restore>, 0));
                op_end_rte
            } else if writes.pr {
                code.push(at(alone::<fused::op_save_pr>, 0));
                alone::<fused::op_end_indirect>
            } else {
                alone::<fused::op_end_rts>
            };
            code.extend(slot);
            code.push(at(handler, pack(0, 0, cycles_at(&start, cycles), 0)));
            code.extend([LINK, NO_TARGET]);
        }
        _ if delayed => {
            let call = op & 0x0020 == 0;
            let relative = op >> 12 == 0;
            // BSRF is too rare for an exit of its own.
            let handler: Handler = if writes.registers >> n & 1 != 0 || (relative && call) {
                let save = if relative {
                    alone::<fused::op_save_rel>
                } else {
                    alone::<fused::op_save_reg>
                };
                code.push(at(save, pack(n, 0, u16::from(call), base)));
                alone::<fused::op_end_indirect>
            } else if relative {
                alone::<fused::op_end_braf>
            } else if call {
                alone::<fused::op_end_jsr>
            } else {
                alone::<fused::op_end_jmp>
            };
            code.extend(slot);
            code.push(at(handler, pack(n, 0, cycles_at(&start, cycles), base)));
            code.extend([LINK, NO_TARGET]);
        }
        _ => {
            let handler: Handler = match op & 0xf0ff {
                0x400e => alone::<fused::op_end_ldc_sr>,
                0x4007 => op_end_ldc_l_sr,
                LDS_FPSCR => op_end_lds_fpscr,
                0x4066 => op_end_lds_l_fpscr,
                // Traps, SLEEP and the BIOS calls are rare.
                _ => {
                    *timing = start;
                    return None;
                }
            };
            code.push(at(
                handler,
                pack(n, cycles_at(&start, cycles) as u8, idx as u16, after),
            ));
            code.extend([LINK, NO_TARGET]);
        }
    }
    Some((1 + usize::from(delayed), cycles))
}

/// A branch with LDS Rn,FPSCR in its slot, as code has that switches between
/// tasks. The slot cannot fault, and the branch goes on in the new mode.
fn decode_mode_branch(
    board: &mut Board,
    code: &mut Vec<Op>,
    timing: &mut Timing,
    op: u16,
    slot: u16,
    pc: u32,
) -> Option<(usize, u32)> {
    let start = timing.clone();
    let direct = op >> 13 == 5;
    let base = pc.wrapping_add(4);
    let mut target = base.wrapping_add_signed(i32::from((op << 4) as i16) >> 3);
    let mut cycles = charge(board, timing, op) + charge(board, timing, slot);
    if direct {
        let (end, extra, _) = fold_trampoline(board, timing, pc, target, true);
        target = end;
        cycles += extra;
    } else {
        cycles += fold_trampoline(board, timing, pc, base, true).1;
    }
    let Ok(total) = u8::try_from(cycles_at(&start, cycles)) else {
        *timing = start;
        return None;
    };
    let mut push = |handler, data| code.push(Op { handler, data });
    let register = (slot >> 8 & 15) as u8;
    if direct {
        if op & 0x1000 != 0 {
            push(alone::<fused::op_set_pr>, pack(0, 0, 0, base));
        }
        push(op_end_lds_fpscr, pack(register, total, 0, target));
    } else {
        let n = (op >> 8 & 15) as u8;
        let call = u16::from(op & 0x0020 == 0);
        if op == RTS {
            push(alone::<fused::op_save_pr>, 0);
        } else if op >> 12 == 0 {
            push(alone::<fused::op_save_rel>, pack(n, 0, call, base));
        } else {
            push(alone::<fused::op_save_reg>, pack(n, 0, call, base));
        }
        push(op_end_indirect_lds_fpscr, pack(register, total, 0, 0));
    }
    code.extend([LINK, NO_TARGET]);
    Some((2, cycles))
}

/// Charge for an instruction as `Cpu::charge` does.
fn charge(board: &Board, timing: &mut Timing, op: u16) -> u32 {
    if board.mapped() {
        timing.charge_mapped(op)
    } else {
        timing.charge(op)
    }
}

/// What a block has issued in all, once its exit has.
fn cycles_at(start: &Timing, cycles: u32) -> u16 {
    (start.elapsed() + cycles) as u16
}

fn fold_trampoline(
    board: &mut Board,
    timing: &mut Timing,
    pc: u32,
    mut addr: u32,
    charge: bool,
) -> (u32, u32, bool) {
    let mut cycles = 0u32;
    let mut folded = false;
    for _ in 0..5 {
        if addr >> 12 != pc >> 12 || addr & 4095 > 4092 {
            break;
        }
        let Some(branch) = board.peek_code(addr) else {
            break;
        };
        // Even a rejected fold depends on the opcode that stopped it.
        board.depend_on_code(addr);
        if branch >> 12 != 10 || branch == 0xaffe {
            break;
        }
        board.depend_on_code(addr + 2);
        let Some(slot @ (0 | 9)) = board.peek_code(addr + 2) else {
            break;
        };
        folded = true;
        if charge {
            cycles += timing.charge(branch) + timing.charge(slot);
        }
        let displacement = i32::from((branch << 4) as i16) >> 3;
        addr = addr.wrapping_add_signed(4 + displacement);
    }
    (addr, cycles, folded)
}

/// Decode an instruction that does not end its block. `Some(None)` is one
/// that does nothing, and `None` one a block cannot hold. `idx` is what a
/// fault reports: the place in the block, with the top bit set in a slot.
fn decode(board: &mut Board, op: u16, pc: u32, idx: u16, mode: &mut Mode) -> Option<Option<Op>> {
    if mode.off && needs_fpu(op) {
        return None;
    }
    // LDC to R4_BANK, where Windows CE has the thread that `enter_mapped` notes.
    if matches!(op & 0xf0ff, 0x40ce | 0x40c7) && board.mapped() {
        return None;
    }
    macro_rules! at {
        ($handler:ident, $data:expr) => {
            (alone::<fused::$handler> as Handler, $data)
        };
    }
    let rn = ((op >> 8) & 15) as u8;
    let rm = ((op >> 4) & 15) as u8;
    let low = u32::from(op & 15);
    let byte = u32::from(op & 255);
    let signed = i32::from(op as i8) as u32;
    let pc4 = pc.wrapping_add(4);
    // Most handlers take two registers. Those that can fault take `idx` too.
    let nm = pack(rn, rm, idx, 0);
    let imm = |value| pack(rn, rm, idx, value);
    let r0 = |value| pack(0, 0, idx, value);
    let any = at!(op_fallback_any, imm(u32::from(op)));
    let alu = at!(op_fallback_alu, pack(0, 0, op, 0));

    let (handler, data) = match op >> 12 {
        0x0 => match op & 0xff {
            0x00 | 0x09 if rn == 0 => return Some(None),
            0x08 if rn == 0 => at!(op_clrt, 0),
            0x18 if rn == 0 => at!(op_sett, 0),
            0x19 if rn == 0 => at!(op_div0u, 0),
            0x28 if rn == 0 => at!(op_clrmac, 0),
            0x02 => at!(op_stc_sr, nm),
            0x12 => at!(op_stc_gbr, nm),
            0x22 => at!(op_stc_vbr, nm),
            0x32 => at!(op_stc_ssr, nm),
            0x42 => at!(op_stc_spc, nm),
            0x82 | 0x92 | 0xa2 | 0xb2 | 0xc2 | 0xd2 | 0xe2 | 0xf2 => at!(op_stc_bank, nm),
            0x0a => at!(op_sts_mach, nm),
            0x1a => at!(op_sts_macl, nm),
            0x2a => at!(op_sts_pr, nm),
            0x3a => at!(op_stc_sgr, nm),
            0x5a => at!(op_sts_fpul, nm),
            0x6a => at!(op_sts_fpscr, nm),
            0xfa => at!(op_stc_dbr, nm),
            0x29 => at!(op_movt, nm),
            0x83 => at!(op_pref, nm),
            0x93 | 0xa3 | 0xb3 => at!(op_ocb, imm(u32::from(op))),
            // MOVCA.L stores R0. There is no cache for it to allocate in.
            0xc3 => at!(op_store_l, pack(rn, 0, idx, 0)),
            _ => match low {
                0x4 => at!(op_store_idx_b, nm),
                0x5 => at!(op_store_idx_w, nm),
                0x6 => at!(op_store_idx_l, nm),
                0x7 => at!(op_mul_l, nm),
                0xc => at!(op_load_idx_b, nm),
                0xd => at!(op_load_idx_w, nm),
                0xe => at!(op_load_idx_l, nm),
                _ => any,
            },
        },
        0x1 => at!(op_store_disp_l, imm(low * 4)),
        0x2 => match low {
            0x0 => at!(op_store_b, nm),
            0x1 => at!(op_store_w, nm),
            0x2 => at!(op_store_l, nm),
            0x4 => at!(op_store_pre_b, nm),
            0x5 => at!(op_store_pre_w, nm),
            0x6 => at!(op_store_pre_l, nm),
            0x7 => at!(op_div0s, nm),
            0x8 => at!(op_tst, nm),
            0x9 => at!(op_and, nm),
            0xa => at!(op_xor, nm),
            0xb => at!(op_or, nm),
            0xc => at!(op_cmp_str, nm),
            0xd => at!(op_xtrct, nm),
            0xe => at!(op_mulu_w, nm),
            0xf => at!(op_muls_w, nm),
            _ => any,
        },
        0x3 => match low {
            0x0 => at!(op_cmp_eq, nm),
            0x2 => at!(op_cmp_hs, nm),
            0x3 => at!(op_cmp_ge, nm),
            0x4 => at!(op_div1, nm),
            0x5 => at!(op_dmulu_l, nm),
            0x6 => at!(op_cmp_hi, nm),
            0x7 => at!(op_cmp_gt, nm),
            0x8 => at!(op_sub, nm),
            0xa => at!(op_subc, nm),
            0xc => at!(op_add, nm),
            0xd => at!(op_dmuls_l, nm),
            0xe => at!(op_addc, nm),
            0xb | 0xf => alu,
            _ => any,
        },
        0x4 => match op & 0xff {
            0x00 | 0x20 => at!(op_shll, nm),
            0x01 => at!(op_shlr, nm),
            0x21 => at!(op_shar, nm),
            0x04 => at!(op_rotl, nm),
            0x05 => at!(op_rotr, nm),
            0x24 => at!(op_rotcl, nm),
            0x25 => at!(op_rotcr, nm),
            0x08 => at!(op_shll2, nm),
            0x18 => at!(op_shll8, nm),
            0x28 => at!(op_shll16, nm),
            0x09 => at!(op_shlr2, nm),
            0x19 => at!(op_shlr8, nm),
            0x29 => at!(op_shlr16, nm),
            0x10 => at!(op_dt, nm),
            0x11 => at!(op_cmp_pz, nm),
            0x15 => at!(op_cmp_pl, nm),
            0x03 => at!(op_stc_l_sr, nm),
            0x13 => at!(op_stc_l_gbr, nm),
            0x23 => at!(op_stc_l_vbr, nm),
            0x33 => at!(op_stc_l_ssr, nm),
            0x43 => at!(op_stc_l_spc, nm),
            0x83 | 0x93 | 0xa3 | 0xb3 | 0xc3 | 0xd3 | 0xe3 | 0xf3 => at!(op_stc_l_bank, nm),
            0x02 => at!(op_sts_l_mach, nm),
            0x12 => at!(op_sts_l_macl, nm),
            0x22 => at!(op_sts_l_pr, nm),
            0x32 => at!(op_stc_l_sgr, nm),
            0x52 => at!(op_sts_l_fpul, nm),
            0x62 => at!(op_sts_l_fpscr, nm),
            0xf2 => at!(op_stc_l_dbr, nm),
            0x17 => at!(op_ldc_l_gbr, nm),
            0x27 => at!(op_ldc_l_vbr, nm),
            0x37 => at!(op_ldc_l_ssr, nm),
            0x47 => at!(op_ldc_l_spc, nm),
            0x87 | 0x97 | 0xa7 | 0xb7 | 0xc7 | 0xd7 | 0xe7 | 0xf7 => at!(op_ldc_l_bank, nm),
            0x06 => at!(op_lds_l_mach, nm),
            0x16 => at!(op_lds_l_macl, nm),
            0x26 => at!(op_lds_l_pr, nm),
            0x36 => at!(op_ldc_l_sgr, nm),
            0x56 => at!(op_lds_l_fpul, nm),
            0xf6 => at!(op_ldc_l_dbr, nm),
            0x1e => at!(op_ldc_gbr, nm),
            0x2e => at!(op_ldc_vbr, nm),
            0x3e => at!(op_ldc_ssr, nm),
            0x4e => at!(op_ldc_spc, nm),
            0x8e | 0x9e | 0xae | 0xbe | 0xce | 0xde | 0xee | 0xfe => at!(op_ldc_bank, nm),
            0x0a => at!(op_lds_mach, nm),
            0x1a => at!(op_lds_macl, nm),
            0x2a => at!(op_lds_pr, nm),
            0x3a => at!(op_ldc_sgr, nm),
            0x5a => at!(op_lds_fpul, nm),
            0xfa => at!(op_ldc_dbr, nm),
            _ => match low {
                0xc => at!(op_shad, nm),
                0xd => at!(op_shld, nm),
                _ => any,
            },
        },
        0x5 => at!(op_load_disp_l, imm(low * 4)),
        0x6 => match low {
            0x0 => at!(op_load_b, nm),
            0x1 => at!(op_load_w, nm),
            0x2 => at!(op_load_l, nm),
            0x3 => at!(op_mov, nm),
            0x4 => at!(op_load_post_b, nm),
            0x5 => at!(op_load_post_w, nm),
            0x6 => at!(op_load_post_l, nm),
            0x7 => at!(op_not, nm),
            0x8 => at!(op_swap_b, nm),
            0x9 => at!(op_swap_w, nm),
            0xa => at!(op_negc, nm),
            0xb => at!(op_neg, nm),
            0xc => at!(op_extu_b, nm),
            0xd => at!(op_extu_w, nm),
            0xe => at!(op_exts_b, nm),
            _ => at!(op_exts_w, nm),
        },
        0x7 => at!(op_add_imm, imm(signed)),
        0x8 => match rn {
            0x0 => at!(op_store_disp_b, pack(rm, 0, idx, low)),
            0x1 => at!(op_store_disp_w, pack(rm, 0, idx, low * 2)),
            0x4 => at!(op_load_disp_b, pack(0, rm, idx, low)),
            0x5 => at!(op_load_disp_w, pack(0, rm, idx, low * 2)),
            0x8 => at!(op_cmp_eq_imm, r0(signed)),
            _ => return None,
        },
        0x9 => {
            let addr = pc4.wrapping_add(byte * 2);
            match board.literal(addr, 2) {
                Some(value) => at!(op_mov_imm, imm(value as i16 as u32)),
                None => at!(op_load_pc_w, imm(addr)),
            }
        }
        0xc => match rn {
            0x0 => at!(op_store_gbr_b, r0(byte)),
            0x1 => at!(op_store_gbr_w, r0(byte * 2)),
            0x2 => at!(op_store_gbr_l, r0(byte * 4)),
            0x4 => at!(op_load_gbr_b, r0(byte)),
            0x5 => at!(op_load_gbr_w, r0(byte * 2)),
            0x6 => at!(op_load_gbr_l, r0(byte * 4)),
            0x7 => at!(op_mov_imm, r0((pc4 & !3).wrapping_add(byte * 4))),
            0x8 => at!(op_tst_imm, r0(byte)),
            0x9 => at!(op_and_imm, r0(byte)),
            0xa => at!(op_xor_imm, r0(byte)),
            0xb => at!(op_or_imm, r0(byte)),
            _ => any,
        },
        0xd => {
            let addr = (pc4 & !3).wrapping_add(byte * 4);
            match board.literal(addr, 4) {
                Some(value) => at!(op_mov_imm, imm(value)),
                None => at!(op_load_pc_l, imm(addr)),
            }
        }
        0xe => at!(op_mov_imm, imm(signed)),
        0xf => {
            // Arithmetic carries its opcode, for what the fast path leaves.
            let fpu = pack(rn, rm, op, 0);
            macro_rules! by_mode {
                ($double:expr, $nearest:ident, $chop:ident) => {
                    match (mode.double, mode.chop) {
                        (true, _) => $double,
                        (false, false) => at!($nearest, fpu),
                        (false, true) => at!($chop, fpu),
                    }
                };
            }
            macro_rules! by_size {
                ($single:ident, $pair:ident) => {
                    if mode.pairs {
                        at!($pair, nm)
                    } else {
                        at!($single, nm)
                    }
                };
            }
            let any = at!(op_fallback_fpu, imm(u32::from(op)));
            match low {
                0x0 => by_mode!(any, op_fadd, op_fadd_chop),
                0x1 => by_mode!(any, op_fsub, op_fsub_chop),
                0x2 => by_mode!(any, op_fmul, op_fmul_chop),
                0x3 => by_mode!(any, op_fdiv, op_fdiv_chop),
                0x4 => by_mode!(any, op_fcmp_eq, op_fcmp_eq),
                0x5 => by_mode!(any, op_fcmp_gt, op_fcmp_gt),
                0x6 => by_size!(op_fload_idx32, op_fload_idx64),
                0x7 => by_size!(op_fstore_idx32, op_fstore_idx64),
                0x8 => by_size!(op_fload32, op_fload64),
                0x9 => by_size!(op_fload_post32, op_fload_post64),
                0xa => by_size!(op_fstore32, op_fstore64),
                0xb => by_size!(op_fstore_pre32, op_fstore_pre64),
                0xc => by_size!(op_fmov32, op_fmov64),
                0xe => by_mode!(any, op_fmac, op_fmac_chop),
                0xd => match op & 0xff {
                    0x0d => at!(op_fsts, nm),
                    0x1d => at!(op_flds, nm),
                    0x2d => by_mode!(any, op_float, op_float_chop),
                    0x3d => by_mode!(any, op_ftrc, op_ftrc),
                    0x4d => at!(op_fneg, nm),
                    0x5d => by_mode!(any, op_fabs, op_fabs),
                    0x6d => by_mode!(any, op_fsqrt, op_fsqrt_chop),
                    0x7d => by_mode!(any, op_fsrra, op_fsrra_chop),
                    0x8d if !mode.double => at!(op_fldi0, nm),
                    0x9d if !mode.double => at!(op_fldi1, nm),
                    0xed => by_mode!(any, op_fipr, op_fipr_chop),
                    0xfd if rn == 11 => at!(op_frchg, 0),
                    0xfd if rn == 3 => {
                        mode.pairs = !mode.pairs;
                        at!(op_fschg, 0)
                    }
                    0xfd if rn & 3 == 1 => by_mode!(any, op_ftrv, op_ftrv_chop),
                    0xfd if rn & 1 == 0 && !mode.double => at!(op_fsca, nm),
                    _ => any,
                },
                _ => any,
            }
        }
        _ => return None,
    };
    Some(Some(Op { handler, data }))
}

// ===== Block exits =====

/// What a link holds until its block is known. No slice has this many cycles
/// left, so the check for whether any are also finds it unlinked.
const UNLINKED: u64 = (i32::MAX as u64) << 32;
const LINK: Op = Op {
    handler: op_nop_end,
    data: UNLINKED,
};
/// Follows the link of an exit whose target varies: the target it is for.
const NO_TARGET: Op = Op {
    handler: op_nop_end,
    data: u64::MAX,
};
/// In `Cpu::scratch_chain`, a link followed by its target.
const VARIES: u32 = 1 << 31;

const fn link_to(op_start: usize) -> u64 {
    op_start as u64
}

fn op_nop_end(
    _cpu: &mut Cpu,
    _board: &mut Board,
    _arena: &Arena,
    _ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cycles
}

fn op_end_plain(
    cpu: &mut Cpu,
    _board: &mut Board,
    _arena: &Arena,
    _ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.pc = unpack_imm(d);
    cycles - unpack_aux(d) as i32
}

/// Go on to the block a link leads to, if any cycles are left. Otherwise stop
/// at `pc`, and ask for a missing link to be made.
#[inline(always)]
fn follow_link(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    link: usize,
    left: i32,
    pc: impl FnOnce() -> u32,
) -> i32 {
    let chain = arena[link & ARENA_MASK].data;
    if left > (chain >> 32) as i32 {
        return next(cpu, board, arena, chain as usize & ARENA_MASK, left);
    }
    cpu.pc = pc();
    if chain == UNLINKED {
        cpu.scratch_chain = (link & ARENA_MASK) as u32;
    }
    left
}

#[inline(always)]
fn op_end_chain(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    follow_link(cpu, board, arena, ip, left, || unpack_imm(d))
}

#[inline(always)]
fn op_set_pr<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.pr = unpack_imm(d);
    N::go(cpu, board, arena, ip, cycles)
}

/// The exit of a conditional branch. Its links are for the target, then the
/// next instruction, whose address follows them.
#[inline(always)]
fn end_conditional(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    taken: bool,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    if taken {
        follow_link(cpu, board, arena, ip, left, || unpack_imm(d))
    } else {
        follow_link(cpu, board, arena, ip + 1, left, || {
            arena[(ip + 2) & ARENA_MASK].data as u32
        })
    }
}

macro_rules! conditional_exits {
    ($($op:ident |$cpu:ident| $taken:expr;)*) => {$(
        #[inline(always)]
        fn $op(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let taken = $taken;
            end_conditional($cpu, board, arena, ip, cycles, d, taken)
        }
    )*};
}

conditional_exits! {
    op_end_bt |cpu| cpu.sr & 1 != 0;
    op_end_bf |cpu| cpu.sr & 1 == 0;
    op_end_saved_bt |cpu| cpu.scratch_t != 0;
    op_end_saved_bf |cpu| cpu.scratch_t == 0;
}

// A branch reads what decides it before its slot runs. These keep that for
// the exit, when the slot may change it.

#[inline(always)]
fn op_save_t<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.scratch_t = (cpu.sr & 1) as u8;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_save_pr<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.scratch_target = cpu.pr;
    cpu.scratch_link = 0;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_save_reg<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.scratch_target = cpu.r[unpack_rn(d)];
    cpu.scratch_link = if unpack_aux(d) != 0 { unpack_imm(d) } else { 0 };
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_save_rel<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let base = unpack_imm(d);
    cpu.scratch_target = base.wrapping_add(cpu.r[unpack_rn(d)]);
    cpu.scratch_link = if unpack_aux(d) != 0 { base } else { 0 };
    N::go(cpu, board, arena, ip, cycles)
}

/// Go on to the block at `target`, if it is the one this exit last went to.
#[inline(always)]
fn follow_target(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    left: i32,
    target: u32,
) -> i32 {
    if arena[(ip + 1) & ARENA_MASK].data == u64::from(target) {
        let chain = arena[ip & ARENA_MASK].data;
        if left > (chain >> 32) as i32 {
            return next(cpu, board, arena, chain as usize & ARENA_MASK, left);
        }
    }
    // Returns and dispatch tables change target too often for one entry.
    find_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn find_target(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    left: i32,
    target: u32,
) -> i32 {
    let row = target_row(target);
    let key = target_key(target, mode_key(cpu), board.global_code_epoch());
    if arena[row].data == key {
        let chain = arena[row + 1].data;
        if left > (chain >> 32) as i32 {
            return next(cpu, board, arena, chain as usize & ARENA_MASK, left);
        }
    }
    cpu.pc = target;
    cpu.scratch_chain = (ip & ARENA_MASK) as u32 | VARIES;
    left
}

#[inline(always)]
fn op_end_indirect(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let target = cpu.scratch_target;
    if cpu.scratch_link != 0 {
        cpu.pr = cpu.scratch_link;
    }
    let left = cycles - unpack_aux(d) as i32;
    follow_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn op_end_rts(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    let target = cpu.pr;
    follow_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn op_end_jmp(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    let target = cpu.r[unpack_rn(d)];
    follow_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn op_end_jsr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    let target = cpu.r[unpack_rn(d)];
    cpu.pr = unpack_imm(d);
    follow_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn op_end_braf(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    let target = unpack_imm(d).wrapping_add(cpu.r[unpack_rn(d)]);
    follow_target(cpu, board, arena, ip, left, target)
}

// Exits that change SR or FPSCR hold their cycles where `rm` would be, since
// a load among them can fault. Where to go on is in `imm`, unless a branch
// has saved it.

#[inline(always)]
const fn unpack_mode_cycles(d: u64) -> i32 {
    (d >> 8 & 255) as i32
}

/// Go on after a write to SR, which may have unmasked an interrupt, changed
/// what may be accessed or turned the FPU on or off. That is part of what
/// identifies a block, so the exit's own link is no use.
#[inline(always)]
fn follow_status(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    left: i32,
    pc: u32,
) -> i32 {
    cpu.pc = pc;
    cpu.poll_interrupt(board);
    if board.global_code_epoch() != cpu.scratch_epoch {
        return left;
    }
    let target = cpu.pc;
    find_target(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn write_sr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    value: u32,
) -> i32 {
    cpu.set_sr(value);
    board.status(cpu.sr);
    let left = cycles - unpack_mode_cycles(d);
    follow_status(cpu, board, arena, ip, left, unpack_imm(d))
}

#[inline(always)]
fn op_end_ldc_sr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let value = cpu.r[unpack_rn(d)];
    write_sr(cpu, board, arena, ip, cycles, d, value)
}

fn op_end_ldc_l_sr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    match board.read32(addr) {
        Ok(value) => {
            cpu.r[unpack_rn(d)] = addr.wrapping_add(4);
            write_sr(cpu, board, arena, ip, cycles, d, value)
        }
        Err(fault) => raise_fault(cpu, fault, unpack_aux(d), ip, cycles),
    }
}

/// Go on after a write to FPSCR. The mode is part of what identifies a
/// block, so the exit's own link, which goes by address alone, is no use.
#[inline(always)]
fn write_fpscr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    left: i32,
    target: u32,
    value: u32,
) -> i32 {
    cpu.set_fpscr(value);
    find_target(cpu, board, arena, ip, left, target)
}

fn op_end_lds_fpscr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let value = cpu.r[unpack_rn(d)];
    let left = cycles - unpack_mode_cycles(d);
    write_fpscr(cpu, board, arena, ip, left, unpack_imm(d), value)
}

/// The same in the slot of a branch whose target has been saved.
fn op_end_indirect_lds_fpscr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    if cpu.scratch_link != 0 {
        cpu.pr = cpu.scratch_link;
    }
    let value = cpu.r[unpack_rn(d)];
    let left = cycles - unpack_mode_cycles(d);
    let target = cpu.scratch_target;
    write_fpscr(cpu, board, arena, ip, left, target, value)
}

fn op_end_lds_l_fpscr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    match board.read32(addr) {
        Ok(value) => {
            cpu.r[unpack_rn(d)] = addr.wrapping_add(4);
            let left = cycles - unpack_mode_cycles(d);
            write_fpscr(cpu, board, arena, ip, left, unpack_imm(d), value)
        }
        Err(fault) => raise_fault(cpu, fault, unpack_aux(d), ip, cycles),
    }
}

/// RTE before its slot, which sees the restored SR but the old registers.
#[inline(always)]
fn op_restore<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.scratch_target = cpu.spc;
    cpu.scratch_link = cpu.sr;
    cpu.sr = cpu.ssr & super::SR_MASK;
    board.status(cpu.sr);
    N::go(cpu, board, arena, ip, cycles)
}

fn op_end_rte(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    cpu.update_bank(cpu.scratch_link);
    let target = cpu.scratch_target;
    follow_status(cpu, board, arena, ip, left, target)
}

#[inline(always)]
fn slot_index(pc: u32, fpscr_key: u32, timing: &Timing) -> usize {
    ((pc as usize >> 1)
        ^ (pc as usize >> 16)
        ^ (fpscr_key as usize >> 15)
        ^ (fpscr_key as usize & 3) << 14
        ^ (timing.elapsed() as usize) << 8)
        & SLOT_MASK
}

#[inline(always)]
const fn target_row(pc: u32) -> usize {
    ((pc >> 1 ^ pc >> 11) as usize & (TARGETS - 1)) * 2
}

/// Identify a block the way a slot does. The epoch's low bits keep a chain
/// from reaching code that was overwritten since it was entered.
#[inline(always)]
const fn target_key(pc: u32, fpscr_key: u32, epoch: u32) -> u64 {
    pc as u64 | ((fpscr_key | epoch << 21) as u64) << 32
}

#[inline(always)]
fn op_clrt<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr &= !1;
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_sett<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr |= 1;
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_clrmac<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.mach = 0;
    cpu.macl = 0;
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_div0u<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr &= !0x301;
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_div0s<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let q = cpu.r[unpack_rn(d)] >> 31;
    let m = cpu.r[unpack_rm(d)] >> 31;
    cpu.sr = (cpu.sr & !0x301) | (q << 8) | (m << 9) | (q ^ m);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_div1<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let divisor = cpu.r[unpack_rm(d)];
    let m = (cpu.sr & 0x200) != 0;
    let old_q = (cpu.sr & 0x100) != 0;
    let dividend = cpu.r[n];
    let shifted = (dividend << 1) | (cpu.sr & 1);
    let (result, crossed) = if old_q == m {
        shifted.overflowing_sub(divisor)
    } else {
        shifted.overflowing_add(divisor)
    };
    let q = ((dividend >> 31) != 0) ^ crossed ^ m;
    cpu.r[n] = result;
    cpu.sr = (cpu.sr & !0x101) | ((q as u32) << 8) | u32::from(q == m);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_rotcl<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    let t = cpu.sr & 1;
    cpu.r[n] = (x << 1) | t;
    cpu.sr = (cpu.sr & !1) | (x >> 31);
    N::go(cpu, board, arena, ip, cycles)
}

/// How often ROTCL and DIV1 follow each other here with the same three
/// registers. The SH-4 divides like that, one bit at a time.
fn division_steps(ops: &[Op]) -> usize {
    let is = |op: &Op, handler: Handler| std::ptr::fn_addr_eq(op.handler, handler);
    let (pairs, _) = ops.as_chunks::<2>();
    let Some([shift, step]) = pairs.first() else {
        return 0;
    };
    let registers = |op: &Op| (unpack_rn(op.data), unpack_rm(op.data));
    let (low, (high, divisor)) = (unpack_rn(shift.data), registers(step));
    if low == high || low == divisor || high == divisor {
        return 0;
    }
    let same = |[shift, step]: &&[Op; 2]| {
        is(shift, alone::<fused::op_rotcl>)
            && is(step, alone::<fused::op_div1>)
            && unpack_rn(shift.data) == low
            && registers(step) == (high, divisor)
    };
    pairs.iter().take(32).take_while(same).count()
}

/// A run of `division_steps`, with their number in the immediate.
fn op_divide(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let step = arena[ip & ARENA_MASK].data;
    let (low, high) = (unpack_rn(d), unpack_rn(step));
    let divisor = cpu.r[unpack_rm(step)];
    let count = unpack_imm(d);
    let m = cpu.sr & 0x200 != 0;
    let state = Division {
        low: cpu.r[low],
        high: cpu.r[high],
        q: cpu.sr & 0x100 != 0,
        t: cpu.sr & 1 != 0,
    }
    .run(divisor, m, count);
    cpu.r[low] = state.low;
    cpu.r[high] = state.high;
    cpu.sr = (cpu.sr & !0x101) | u32::from(state.q) << 8 | u32::from(state.t);
    next(cpu, board, arena, ip + 2 * count as usize - 1, cycles)
}

#[inline(always)]
fn op_rotcr<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    let t = cpu.sr & 1;
    cpu.r[n] = (x >> 1) | (t << 31);
    cpu.sr = (cpu.sr & !1) | (x & 1);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_rotl<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    cpu.r[n] = x.rotate_left(1);
    cpu.sr = (cpu.sr & !1) | (x >> 31);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_rotr<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    cpu.r[n] = x.rotate_right(1);
    cpu.sr = (cpu.sr & !1) | (x & 1);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_addc<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let sum = u64::from(cpu.r[n]) + u64::from(cpu.r[unpack_rm(d)]) + u64::from(cpu.sr & 1);
    cpu.r[n] = sum as u32;
    cpu.sr = (cpu.sr & !1) | ((sum >> 32) as u32);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_subc<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let a = cpu.r[n];
    let b = cpu.r[unpack_rm(d)];
    let c = cpu.sr & 1;
    let (r1, o1) = a.overflowing_sub(b);
    let (r2, o2) = r1.overflowing_sub(c);
    cpu.r[n] = r2;
    cpu.sr = (cpu.sr & !1) | u32::from(o1 || o2);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_xtrct<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = (cpu.r[unpack_rm(d)] << 16) | (cpu.r[n] >> 16);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_negc<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let (negated, below) = 0u32.overflowing_sub(cpu.r[unpack_rm(d)]);
    let (result, further) = negated.overflowing_sub(cpu.sr & 1);
    cpu.r[unpack_rn(d)] = result;
    cpu.sr = (cpu.sr & !1) | u32::from(below || further);
    N::go(cpu, board, arena, ip, cycles)
}
#[inline(always)]
fn op_cmp_str<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let differ = (cpu.r[unpack_rn(d)] ^ cpu.r[unpack_rm(d)]).to_ne_bytes();
    cpu.sr = (cpu.sr & !1) | u32::from(differ.contains(&0));
    N::go(cpu, board, arena, ip, cycles)
}

// ===== Universal Fallbacks =====

#[inline(always)]
fn op_fallback_alu<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.alu(unpack_aux(d));
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fallback_fpu<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    if let Err(f) = cpu.fpu(unpack_imm(d) as u16, board) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<N>(cpu, board, arena, ip, cycles, d)
}

#[inline(always)]
fn op_pref<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    if let Err(f) = board.pref_fast(addr) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<N>(cpu, board, arena, ip, cycles, d)
}

#[inline(always)]
fn op_fallback_any<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let op = unpack_imm(d) as u16;
    match cpu.execute(board, op) {
        Ok(Flow::Next) => next_if_current::<N>(cpu, board, arena, ip, cycles, d),
        Ok(_) => raise_fault(cpu, Fault::SlotIllegal, unpack_aux(d), ip, cycles),
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

// ===== Hot ALU Handlers =====

#[inline(always)]
fn op_mov_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = unpack_imm(d);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_mov<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_movt<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.sr & 1;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_add_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_add(unpack_imm(d));
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_add<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_add(cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_sub<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_sub(cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_dt<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n].wrapping_sub(1);
    cpu.r[n] = v;
    cpu.sr = (cpu.sr & !1) | u32::from(v == 0);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_neg<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)].wrapping_neg();
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_not<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = !cpu.r[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_and<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] &= cpu.r[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_or<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] |= cpu.r[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_xor<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] ^= cpu.r[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_and_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] &= unpack_imm(d);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_or_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] |= unpack_imm(d);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_xor_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] ^= unpack_imm(d);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_tst<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let z = (cpu.r[unpack_rn(d)] & cpu.r[unpack_rm(d)]) == 0;
    cpu.sr = (cpu.sr & !1) | u32::from(z);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_tst_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let z = (cpu.r[0] & unpack_imm(d)) == 0;
    cpu.sr = (cpu.sr & !1) | u32::from(z);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_eq_imm<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[0] == unpack_imm(d));
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_eq<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] == cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_hs<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] >= cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_hi<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] > cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_ge<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 >= cpu.r[unpack_rm(d)] as i32);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_gt<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 > cpu.r[unpack_rm(d)] as i32);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_pz<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 >= 0);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_cmp_pl<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 > 0);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_extu_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] & 0xff;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_extu_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] & 0xffff;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_exts_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] as i8 as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_exts_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] as i16 as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_swap_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let x = cpu.r[unpack_rm(d)];
    cpu.r[unpack_rn(d)] = (x & 0xffff_0000) | (x as u16).swap_bytes() as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_swap_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)].rotate_left(16);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shll<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v >> 31);
    cpu.r[n] = v << 1;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shlr<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v & 1);
    cpu.r[n] = v >> 1;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shar<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v & 1);
    cpu.r[n] = (v as i32 >> 1) as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shll2<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 2;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shll8<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 8;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shll16<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 16;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shlr2<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 2;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shlr8<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 8;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shlr16<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 16;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shad<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let c = cpu.r[unpack_rm(d)] as i32;
    let v = cpu.r[n];
    cpu.r[n] = if c >= 0 {
        v << (c & 31)
    } else if c & 31 == 0 {
        (v as i32 >> 31) as u32
    } else {
        (v as i32 >> (32 - (c & 31))) as u32
    };
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_shld<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let c = cpu.r[unpack_rm(d)] as i32;
    let v = cpu.r[n];
    cpu.r[n] = if c >= 0 {
        v << (c & 31)
    } else if c & 31 == 0 {
        0
    } else {
        v >> (32 - (c & 31))
    };
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_mul_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = cpu.r[unpack_rn(d)].wrapping_mul(cpu.r[unpack_rm(d)]);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_mulu_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = (cpu.r[unpack_rn(d)] & 0xffff) * (cpu.r[unpack_rm(d)] & 0xffff);
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_muls_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = (cpu.r[unpack_rn(d)] as i16 as i32 * cpu.r[unpack_rm(d)] as i16 as i32) as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_dmulu_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let p = u64::from(cpu.r[unpack_rn(d)]) * u64::from(cpu.r[unpack_rm(d)]);
    cpu.macl = p as u32;
    cpu.mach = (p >> 32) as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_dmuls_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let p = (i64::from(cpu.r[unpack_rn(d)] as i32) * i64::from(cpu.r[unpack_rm(d)] as i32)) as u64;
    cpu.macl = p as u32;
    cpu.mach = (p >> 32) as u32;
    N::go(cpu, board, arena, ip, cycles)
}

// ===== Zero-Stack-Frame Cold Slow Paths for Memory Ops =====

/// Read a longword that may be a timer. Knowing when the block ends, that does
/// not have to stop to ask.
#[inline(always)]
fn read_long(board: &mut Board, addr: u32, left: i32, d: u64) -> Result<u32, Fault> {
    match unpack_cycles(d) {
        Some(cycles) => board.read_in_block(addr, left - cycles),
        None => board.read32(addr),
    }
}

#[cold]
#[inline(never)]
fn slow_read32_r(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match read_long(board, addr, cycles, d) {
        Ok(v) => {
            cpu.r[unpack_rn(d)] = v;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_read16_r(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read16(addr) {
        Ok(v) => {
            cpu.r[unpack_rn(d)] = v as i16 as u32;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_read8_r(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read8(addr) {
        Ok(v) => {
            cpu.r[unpack_rn(d)] = v as i8 as u32;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_write32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u32,
) -> i32 {
    if let Err(f) = board.write_aside32(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_write16(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u16,
) -> i32 {
    if let Err(f) = board.write16(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_write8(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u8,
) -> i32 {
    if let Err(f) = board.write8(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_read_post32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match read_long(board, addr, cycles, d) {
        Ok(v) => {
            cpu.r[unpack_rm(d)] = addr.wrapping_add(4);
            cpu.r[unpack_rn(d)] = v;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_read_post16(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read16(addr) {
        Ok(v) => {
            cpu.r[unpack_rm(d)] = addr.wrapping_add(2);
            cpu.r[unpack_rn(d)] = v as i16 as u32;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_read_post8(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read8(addr) {
        Ok(v) => {
            cpu.r[unpack_rm(d)] = addr.wrapping_add(1);
            cpu.r[unpack_rn(d)] = v as i8 as u32;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_write_pre32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u32,
) -> i32 {
    if let Err(f) = board.write_aside32(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_write_pre16(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u16,
) -> i32 {
    if let Err(f) = board.write16(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_write_pre8(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u8,
) -> i32 {
    if let Err(f) = board.write8(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

// ===== Hot Transfer Handlers (no stack frame when RAM is direct) =====

#[inline(always)]
fn op_load_pc_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = unpack_imm(d);
    if let Some(v) = board.try_read32(addr) {
        cpu.r[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_pc_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = unpack_imm(d);
    if let Some(v) = board.try_read16(addr) {
        cpu.r[unpack_rn(d)] = v as i16 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_disp_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(unpack_imm(d));
    if let Some(v) = board.try_read32(addr) {
        cpu.r[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_disp_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(unpack_imm(d));
    let val = cpu.r[unpack_rm(d)];
    if board.try_write32(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_load_disp_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(unpack_imm(d));
    if let Some(v) = board.try_read16(addr) {
        cpu.r[0] = v as i16 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_disp_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(unpack_imm(d));
    let val = cpu.r[0] as u16;
    if board.try_write16(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_load_disp_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(unpack_imm(d));
    if let Some(v) = board.try_read8(addr) {
        cpu.r[0] = v as i8 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_disp_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(unpack_imm(d));
    let val = cpu.r[0] as u8;
    if board.try_write8(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_load_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)];
    if let Some(v) = board.try_read32(addr) {
        cpu.r[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)];
    if let Some(v) = board.try_read16(addr) {
        cpu.r[unpack_rn(d)] = v as i16 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)];
    if let Some(v) = board.try_read8(addr) {
        cpu.r[unpack_rn(d)] = v as i8 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    let val = cpu.r[unpack_rm(d)];
    if board.try_write32(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    let val = cpu.r[unpack_rm(d)] as u16;
    if board.try_write16(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    let val = cpu.r[unpack_rm(d)] as u8;
    if board.try_write8(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_load_post_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let m = unpack_rm(d);
    let addr = cpu.r[m];
    if let Some(v) = board.try_read32(addr) {
        cpu.r[m] = addr.wrapping_add(4);
        cpu.r[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read_post32(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_post_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let m = unpack_rm(d);
    let addr = cpu.r[m];
    if let Some(v) = board.try_read16(addr) {
        cpu.r[m] = addr.wrapping_add(2);
        cpu.r[unpack_rn(d)] = v as i16 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read_post16(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_post_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let m = unpack_rm(d);
    let addr = cpu.r[m];
    if let Some(v) = board.try_read8(addr) {
        cpu.r[m] = addr.wrapping_add(1);
        cpu.r[unpack_rn(d)] = v as i8 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read_post8(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_pre_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(4);
    let val = cpu.r[unpack_rm(d)];
    if board.try_write32(addr, val) {
        cpu.r[n] = addr;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write_pre32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_pre_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(2);
    let val = cpu.r[unpack_rm(d)] as u16;
    if board.try_write16(addr, val) {
        cpu.r[n] = addr;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write_pre16(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_pre_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(1);
    let val = cpu.r[unpack_rm(d)] as u8;
    if board.try_write8(addr, val) {
        cpu.r[n] = addr;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write_pre8(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_load_idx_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(cpu.r[0]);
    if let Some(v) = board.try_read32(addr) {
        cpu.r[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_idx_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(cpu.r[0]);
    if let Some(v) = board.try_read16(addr) {
        cpu.r[unpack_rn(d)] = v as i16 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_load_idx_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(cpu.r[0]);
    if let Some(v) = board.try_read8(addr) {
        cpu.r[unpack_rn(d)] = v as i8 as u32;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_store_idx_l<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(cpu.r[0]);
    let val = cpu.r[unpack_rm(d)];
    if board.try_write32(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_idx_w<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(cpu.r[0]);
    let val = cpu.r[unpack_rm(d)] as u16;
    if board.try_write16(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_store_idx_b<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(cpu.r[0]);
    let val = cpu.r[unpack_rm(d)] as u8;
    if board.try_write8(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

// ===== Control registers =====

/// STC or STS, and the form that pushes.
macro_rules! readable {
    ($($read:ident $push:ident |$cpu:ident, $d:ident| $register:expr;)*) => {$(
        #[inline(always)]
        fn $read<N: Follow>(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
        ) -> i32 {
            $cpu.r[unpack_rn($d)] = $register;
            N::go($cpu, board, arena, ip, cycles)
        }

        #[inline(always)]
        fn $push<N: Follow>(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
        ) -> i32 {
            let n = unpack_rn($d);
            let addr = $cpu.r[n].wrapping_sub(4);
            let value = $register;
            if board.try_write32(addr, value) {
                $cpu.r[n] = addr;
                return N::go($cpu, board, arena, ip, cycles);
            }
            slow_write_pre32($cpu, board, arena, ip, cycles, $d, addr, value)
        }
    )*};
}

/// LDC or LDS, and the form that pops.
macro_rules! writable {
    ($($write:ident $pop:ident $slow:ident |$cpu:ident, $d:ident| $register:expr;)*) => {$(
        #[inline(always)]
        fn $write<N: Follow>(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
        ) -> i32 {
            $register = $cpu.r[unpack_rn($d)];
            N::go($cpu, board, arena, ip, cycles)
        }

        #[inline(always)]
        fn $pop<N: Follow>(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
        ) -> i32 {
            let n = unpack_rn($d);
            let addr = $cpu.r[n];
            if let Some(value) = board.try_read32(addr) {
                $cpu.r[n] = addr.wrapping_add(4);
                $register = value;
                return N::go($cpu, board, arena, ip, cycles);
            }
            $slow($cpu, board, arena, ip, cycles, $d, addr)
        }

        #[cold]
        #[inline(never)]
        fn $slow(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
            addr: u32,
        ) -> i32 {
            match board.read32(addr) {
                Ok(value) => {
                    $cpu.r[unpack_rn($d)] = addr.wrapping_add(4);
                    $register = value;
                    next_if_current::<Dispatch>($cpu, board, arena, ip, cycles, $d)
                }
                Err(fault) => raise_fault($cpu, fault, unpack_aux($d), ip, cycles),
            }
        }
    )*};
}

readable! {
    op_stc_sr op_stc_l_sr |cpu, d| cpu.sr;
    op_stc_gbr op_stc_l_gbr |cpu, d| cpu.gbr;
    op_stc_vbr op_stc_l_vbr |cpu, d| cpu.vbr;
    op_stc_ssr op_stc_l_ssr |cpu, d| cpu.ssr;
    op_stc_spc op_stc_l_spc |cpu, d| cpu.spc;
    op_stc_sgr op_stc_l_sgr |cpu, d| cpu.sgr;
    op_stc_dbr op_stc_l_dbr |cpu, d| cpu.dbr;
    op_stc_bank op_stc_l_bank |cpu, d| cpu.bank[unpack_rm(d) & 7];
    op_sts_mach op_sts_l_mach |cpu, d| cpu.mach;
    op_sts_macl op_sts_l_macl |cpu, d| cpu.macl;
    op_sts_pr op_sts_l_pr |cpu, d| cpu.pr;
    op_sts_fpul op_sts_l_fpul |cpu, d| cpu.fpul;
    op_sts_fpscr op_sts_l_fpscr |cpu, d| cpu.fpscr;
}

writable! {
    op_ldc_gbr op_ldc_l_gbr slow_ldc_l_gbr |cpu, d| cpu.gbr;
    op_ldc_vbr op_ldc_l_vbr slow_ldc_l_vbr |cpu, d| cpu.vbr;
    op_ldc_ssr op_ldc_l_ssr slow_ldc_l_ssr |cpu, d| cpu.ssr;
    op_ldc_spc op_ldc_l_spc slow_ldc_l_spc |cpu, d| cpu.spc;
    op_ldc_sgr op_ldc_l_sgr slow_ldc_l_sgr |cpu, d| cpu.sgr;
    op_ldc_dbr op_ldc_l_dbr slow_ldc_l_dbr |cpu, d| cpu.dbr;
    op_ldc_bank op_ldc_l_bank slow_ldc_l_bank |cpu, d| cpu.bank[unpack_rm(d) & 7];
    op_lds_mach op_lds_l_mach slow_lds_l_mach |cpu, d| cpu.mach;
    op_lds_macl op_lds_l_macl slow_lds_l_macl |cpu, d| cpu.macl;
    op_lds_pr op_lds_l_pr slow_lds_l_pr |cpu, d| cpu.pr;
    op_lds_fpul op_lds_l_fpul slow_lds_l_fpul |cpu, d| cpu.fpul;
}

// ===== GBR-relative transfers =====

macro_rules! gbr_transfers {
    ($($load:ident $try_read:ident $slow_read:ident $signed:ty,
       $store:ident $try_write:ident $slow_write:ident $width:ty;)*) => {$(
        #[inline(always)]
        fn $load<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let addr = cpu.gbr.wrapping_add(unpack_imm(d));
            if let Some(value) = board.$try_read(addr) {
                cpu.r[0] = value as $signed as u32;
                return N::go(cpu, board, arena, ip, cycles);
            }
            $slow_read(cpu, board, arena, ip, cycles, d, addr)
        }

        #[inline(always)]
        fn $store<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let addr = cpu.gbr.wrapping_add(unpack_imm(d));
            let value = cpu.r[0] as $width;
            if board.$try_write(addr, value) {
                return N::go(cpu, board, arena, ip, cycles);
            }
            $slow_write(cpu, board, arena, ip, cycles, d, addr, value)
        }
    )*};
}

gbr_transfers! {
    op_load_gbr_b try_read8 slow_read8_r i8, op_store_gbr_b try_write8 slow_write8 u8;
    op_load_gbr_w try_read16 slow_read16_r i16, op_store_gbr_w try_write16 slow_write16 u16;
    op_load_gbr_l try_read32 slow_read32_r i32, op_store_gbr_l try_write32 slow_write32 u32;
}

/// OCBI, OCBP or OCBWB: no effect without a cache, but the address may fault.
#[inline(always)]
fn op_ocb<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    if board.is_direct(cpu.r[unpack_rn(d)]) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    op_fallback_any::<N>(cpu, board, arena, ip, cycles, d)
}

// ===== FPU arithmetic (PR=0, SR.FD=0) =====
//
// The host does what the SH-4 does for ordinary numbers. It differs on NaN
// results, and with FPSCR.DN set also on denormal numbers. Both are rare, so
// test for them and leave them to `Cpu::fpu`, which handles every mode.

/// Above the `denormal_key` of every denormal number and of nothing else.
const ABOVE_DENORMAL: u32 = 0x00ff_ffff;

/// Zero wraps to the top.
#[inline(always)]
fn denormal_key(bits: u32) -> u32 {
    (bits << 1).wrapping_sub(1)
}

#[inline(always)]
fn denormal(v: f32) -> bool {
    denormal_key(v.to_bits()) < ABOVE_DENORMAL
}

/// 2^-101. Half the spacing of the numbers just below is 2^-126, so adding a
/// denormal number to a sum this large does not change it.
const PLAIN: f32 = f32::from_bits(0x0d00_0000);

/// Whether a result rounded to nearest needs nothing more.
#[inline(always)]
fn ordinary(v: f32) -> bool {
    v.abs() >= PLAIN || v == 0.
}

/// A result rounded to nearest, if it needs nothing more.
#[inline(always)]
fn nearest(v: f32) -> Option<f32> {
    ordinary(v).then_some(v)
}

/// Whether neither factor can be a denormal number that matters. One would
/// need the other to be at least 2^25 for an ordinary product but zero, and
/// zero is right with or without it.
#[inline(always)]
fn moderate(a: f32, b: f32) -> bool {
    const LIMIT: f32 = (1 << 25) as f32;
    a.abs() < LIMIT && b.abs() < LIMIT
}

/// Anything `Cpu::fpu` does without accessing memory.
#[inline(always)]
fn op_slow_fpu<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fpu(unpack_aux(d), board)
        .expect("FPU arithmetic does not fault");
    N::go(cpu, board, arena, ip, cycles)
}

#[cold]
#[inline(never)]
fn slow_fpu(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    op_slow_fpu::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

const BELOW_SINGLE: u64 = (1 << 29) - 1;

/// Round toward zero what was computed in double precision, where `v` is the
/// nearest double to the exact result. Dropping the extra bits is right
/// unless there were none and `v` is itself rounded, perhaps up. That and
/// what single precision cannot hold as a normal number or zero is left to
/// the slow path.
#[inline(always)]
fn chop(v: f64, exact: impl FnOnce() -> bool) -> Option<f32> {
    // The exponents of normal singles, as doubles have them.
    const LOWEST: u32 = 1023 - 126;
    const COUNT: u32 = 254;
    let bits = v.to_bits();
    let normal = ((bits >> 52) as u32 & 0x7ff).wrapping_sub(LOWEST) < COUNT;
    let fits = if bits & BELOW_SINGLE != 0 {
        normal
    } else {
        (normal || v == 0.) && exact()
    };
    fits.then_some(f64::from_bits(bits & !BELOW_SINGLE) as f32)
}

#[inline(always)]
fn chopped_sum(a: f64, b: f64) -> Option<f32> {
    let sum = a + b;
    chop(sum, || sum - a == b && sum - b == a)
}

#[inline(always)]
fn root_chopped(a: f32) -> Option<f32> {
    let a = f64::from(a);
    let root = a.sqrt();
    // One as short as a single squares exactly, if it is the root.
    chop(root, || root * root == a)
}

macro_rules! arithmetic {
    ($($op:ident |$a:ident, $b:ident| $result:expr, if $plain:expr;)*) => {$(
        #[inline(always)]
        fn $op<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let n = unpack_rn(d);
            let $a = f32::from_bits(cpu.fr[n]);
            let $b = f32::from_bits(cpu.fr[unpack_rm(d)]);
            let result: Option<f32> = $result;
            let Some(result) = result.filter(|_| $plain) else {
                return slow_fpu(cpu, board, arena, ip, cycles, d);
            };
            cpu.fr[n] = result.to_bits();
            N::go(cpu, board, arena, ip, cycles)
        }
    )*};
}

arithmetic! {
    // A denormal term leaves a sum that is ordinary as it was.
    op_fadd |a, b| nearest(a + b), if true;
    op_fsub |a, b| nearest(a - b), if true;
    op_fmul |a, b| nearest(a * b), if moderate(a, b) || !(denormal(a) || denormal(b));
    op_fdiv |a, b| nearest(a / b), if !(denormal(a) || denormal(b));
    op_fadd_chop |a, b| chopped_sum(f64::from(a), f64::from(b)),
        if !(denormal(a) || denormal(b));
    op_fsub_chop |a, b| chopped_sum(f64::from(a), -f64::from(b)),
        if !(denormal(a) || denormal(b));
    // The product of two singles is exact in double precision.
    op_fmul_chop |a, b| chop(f64::from(a) * f64::from(b), || true),
        if !(denormal(a) || denormal(b));
    op_fdiv_chop |a, b| {
        let quotient = f64::from(a) / f64::from(b);
        // Never close enough to a single to be rounded onto one.
        chop(quotient, || true)
    }, if !(denormal(a) || denormal(b));
}

macro_rules! multiply_add {
    ($($op:ident |$a:ident, $b:ident, $c:ident| $result:expr;)*) => {$(
        #[inline(always)]
        fn $op<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let n = unpack_rn(d);
            let $a = f32::from_bits(cpu.fr[0]);
            let $b = f32::from_bits(cpu.fr[unpack_rm(d)]);
            let $c = f32::from_bits(cpu.fr[n]);
            let result: Option<f32> = $result;
            let plain = !(denormal($a) || denormal($b) || denormal($c));
            let Some(result) = result.filter(|_| plain) else {
                return slow_fpu(cpu, board, arena, ip, cycles, d);
            };
            cpu.fr[n] = result.to_bits();
            N::go(cpu, board, arena, ip, cycles)
        }
    )*};
}

multiply_add! {
    op_fmac |a, b, c| nearest(a.mul_add(b, c));
    op_fmac_chop |a, b, c| chopped_sum(f64::from(a) * f64::from(b), f64::from(c));
}

macro_rules! comparisons {
    ($($op:ident |$a:ident, $b:ident| $result:expr;)*) => {$(
        #[inline(always)]
        fn $op<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let $a = f32::from_bits(cpu.fr[unpack_rn(d)]);
            let $b = f32::from_bits(cpu.fr[unpack_rm(d)]);
            if denormal($a) || denormal($b) {
                return slow_fpu(cpu, board, arena, ip, cycles, d);
            }
            cpu.sr = (cpu.sr & !1) | u32::from($result);
            N::go(cpu, board, arena, ip, cycles)
        }
    )*};
}

comparisons! {
    op_fcmp_eq |a, b| a == b;
    op_fcmp_gt |a, b| a > b;
}

macro_rules! roots {
    ($($op:ident |$a:ident| $result:expr;)*) => {$(
        #[inline(always)]
        fn $op<N: Follow>(
            cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            d: u64,
        ) -> i32 {
            let n = unpack_rn(d);
            let $a = f32::from_bits(cpu.fr[n]);
            let result: Option<f32> = $result;
            let Some(result) = result.filter(|_| !denormal($a)) else {
                return slow_fpu(cpu, board, arena, ip, cycles, d);
            };
            cpu.fr[n] = result.to_bits();
            N::go(cpu, board, arena, ip, cycles)
        }
    )*};
}

roots! {
    op_fsqrt |a| nearest(a.sqrt());
    op_fsrra |a| nearest(1. / a.sqrt());
    op_fsqrt_chop |a| root_chopped(a);
    op_fsrra_chop |a| root_chopped(a).and_then(|root| chop(1. / f64::from(root), || true));
}

#[inline(always)]
fn op_float<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = (cpu.fpul as i32 as f32).to_bits();
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_float_chop<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    // Every integer is exact in double precision and in range.
    let v = f64::from(cpu.fpul as i32).to_bits() & !BELOW_SINGLE;
    cpu.fr[unpack_rn(d)] = (f64::from_bits(v) as f32).to_bits();
    N::go(cpu, board, arena, ip, cycles)
}

/// Truncates in every rounding mode, and denormals to zero either way.
#[inline(always)]
fn op_ftrc<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let v = f32::from_bits(cpu.fr[unpack_rn(d)]);
    cpu.fpul = if v.is_nan() { i32::MIN } else { v as i32 } as u32;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fsca<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fsca(unpack_rn(d) & 14);
    N::go(cpu, board, arena, ip, cycles)
}

type Vector = [u32; 4];

/// The lowest `denormal_key` of any of these. Written for one SIMD minimum
/// per vector.
#[inline(always)]
fn lowest_key<const N: usize>(vectors: [Vector; N]) -> u32 {
    let mut lowest = [u32::MAX; 4];
    for vector in vectors {
        for (low, bits) in lowest.iter_mut().zip(vector) {
            *low = (*low).min(denormal_key(bits));
        }
    }
    let [a, b, c, d] = lowest;
    a.min(b).min(c.min(d))
}

/// `a * b + sum`. Products of singles are exact in double precision, so
/// fusing changes nothing but the speed.
#[inline(always)]
fn add_product(sum: f64, a: u32, b: u32) -> f64 {
    let (a, b) = (f64::from(f32::from_bits(a)), f64::from(f32::from_bits(b)));
    if cfg!(any(target_arch = "aarch64", target_feature = "fma")) {
        a.mul_add(b, sum)
    } else {
        sum + a * b
    }
}

#[inline(always)]
fn product(a: u32, b: u32) -> f64 {
    f64::from(f32::from_bits(a)) * f64::from(f32::from_bits(b))
}

#[inline(always)]
fn vector(bank: &[u32; 16], index: usize) -> Vector {
    bank.as_chunks().0[index & 3]
}

/// `a + b` rounded toward zero, for finite sums of products of singles,
/// which are far from the limits of double precision.
#[inline(always)]
fn add_chopped(a: f64, b: f64) -> f64 {
    let sum = a + b;
    // What rounding to nearest left out, exactly.
    let part = sum - a;
    let error = (a - (sum - part)) + (b - part);
    // It was rounded away from zero if the rest has the other sign.
    f64::from_bits(sum.to_bits() - u64::from(error * sum < 0.))
}

/// A finite double rounded toward zero. Others stay infinite or NaN.
#[inline(always)]
fn narrow_chopped(v: f64) -> f32 {
    let r = v as f32;
    f32::from_bits(r.to_bits() - u32::from(f64::from(r).abs() > v.abs()))
}

/// Whether a chopped result needs nothing more.
#[inline(always)]
fn ordinary_chopped(v: f32) -> bool {
    v.is_finite() & ((v.abs() >= f32::MIN_POSITIVE) | (v == 0.))
}

/// Whether no lane of a result needs anything more. Without branches, for SIMD.
#[inline(always)]
fn all_ordinary<const CHOP: bool>(result: [f32; 4]) -> bool {
    let [a, b, c, d] = result.map(|v| {
        if CHOP {
            ordinary_chopped(v)
        } else {
            (v.abs() >= PLAIN) | (v == 0.)
        }
    });
    a & b & c & d
}

/// The inner product of two vectors, unless `Cpu::fpu` has to find it.
#[inline(always)]
fn inner_product<const CHOP: bool>([a, b]: [Vector; 2]) -> Option<u32> {
    let mut sum = product(a[0], b[0]);
    for i in 1..4 {
        sum = if CHOP {
            add_chopped(sum, product(a[i], b[i]))
        } else {
            add_product(sum, a[i], b[i])
        };
    }
    let (sum, plain) = if CHOP {
        let sum = narrow_chopped(sum);
        (sum, ordinary_chopped(sum))
    } else {
        (sum as f32, ordinary(sum as f32))
    };
    plain.then_some(sum.to_bits())
}

/// A vector transformed by a matrix of four columns, unless `Cpu::fpu` has to
/// do it.
#[inline(always)]
fn transform<const CHOP: bool>([x, y, z, w, by]: [Vector; 5]) -> Option<Vector> {
    let mut sums: [f64; 4] = std::array::from_fn(|lane| product(x[lane], by[0]));
    for (column, by) in [(y, by[1]), (z, by[2]), (w, by[3])] {
        if CHOP {
            let terms: [f64; 4] = std::array::from_fn(|lane| product(column[lane], by));
            sums = std::array::from_fn(|lane| add_chopped(sums[lane], terms[lane]));
        } else {
            for (sum, v) in sums.iter_mut().zip(column) {
                *sum = add_product(*sum, v, by);
            }
        }
    }
    let result = if CHOP {
        sums.map(narrow_chopped)
    } else {
        sums.map(|sum| sum as f32)
    };
    all_ordinary::<CHOP>(result).then_some(result.map(f32::to_bits))
}

/// Vectors with their denormal numbers replaced by zeros, if that is what the
/// FPU does with them. Games leave small integers in lanes they do not use.
#[inline(always)]
fn flushed<const N: usize>(cpu: &Cpu, vectors: [Vector; N]) -> Option<[Vector; N]> {
    let flush = |bits: u32| {
        if denormal_key(bits) < ABOVE_DENORMAL {
            bits & 1 << 31
        } else {
            bits
        }
    };
    (cpu.fpscr & DN != 0).then(|| vectors.map(|v| v.map(flush)))
}

macro_rules! vector_operations {
    ($($op:ident |$cpu:ident, $d:ident| $inputs:expr, $function:expr, $to:expr;)*) => {$(
        #[inline(always)]
        fn $op<N: Follow>(
            $cpu: &mut Cpu,
            board: &mut Board,
            arena: &Arena,
            ip: usize,
            cycles: i32,
            $d: u64,
        ) -> i32 {
            // This goes on by itself. If it returned here, the usual case
            // would have to save registers for the call.
            #[inline(never)]
            fn with_denormals(
                $cpu: &mut Cpu,
                board: &mut Board,
                arena: &Arena,
                ip: usize,
                cycles: i32,
                $d: u64,
            ) -> i32 {
                let Some(result) = flushed($cpu, $inputs).and_then($function) else {
                    return slow_fpu($cpu, board, arena, ip, cycles, $d);
                };
                *$to = result;
                Dispatch::go($cpu, board, arena, ip, cycles)
            }
            let inputs = $inputs;
            if lowest_key(inputs) < ABOVE_DENORMAL {
                return with_denormals($cpu, board, arena, ip, cycles, $d);
            }
            let Some(result) = $function(inputs) else {
                return slow_fpu($cpu, board, arena, ip, cycles, $d);
            };
            *$to = result;
            N::go($cpu, board, arena, ip, cycles)
        }
    )*};
}

/// The operands of FIPR, the one that takes the result first.
#[inline(always)]
fn two_vectors(cpu: &Cpu, d: u64) -> [Vector; 2] {
    [unpack_rn(d) >> 2, unpack_rn(d)].map(|index| vector(&cpu.fr, index))
}

/// The columns of the matrix for FTRV, then the vector.
#[inline(always)]
fn matrix_and_vector(cpu: &Cpu, d: u64) -> [Vector; 5] {
    let [x, y, z, w] = *cpu.xf.as_chunks::<4>().0 else {
        unreachable!("sixteen registers make four vectors")
    };
    [x, y, z, w, vector(&cpu.fr, unpack_rn(d) >> 2)]
}

vector_operations! {
    op_fipr |cpu, d| two_vectors(cpu, d), inner_product::<false>,
        &mut cpu.fr[unpack_rn(d) | 3];
    op_fipr_chop |cpu, d| two_vectors(cpu, d), inner_product::<true>,
        &mut cpu.fr[unpack_rn(d) | 3];
    op_ftrv |cpu, d| matrix_and_vector(cpu, d), transform::<false>,
        &mut cpu.fr.as_chunks_mut().0[unpack_rn(d) >> 2];
    op_ftrv_chop |cpu, d| matrix_and_vector(cpu, d), transform::<true>,
        &mut cpu.fr.as_chunks_mut().0[unpack_rn(d) >> 2];
}

// ===== FPU transfers and sign changes (SR.FD=0) =====

#[inline(always)]
fn get_pair(cpu: &Cpu, reg: usize) -> u64 {
    let bank = if reg & 1 == 0 { &cpu.fr } else { &cpu.xf };
    u64::from(bank[reg & !1]) | (u64::from(bank[reg | 1]) << 32)
}

#[inline(always)]
fn set_pair(cpu: &mut Cpu, reg: usize, value: u64) {
    let bank = if reg & 1 == 0 {
        &mut cpu.fr
    } else {
        &mut cpu.xf
    };
    bank[reg & !1] = value as u32;
    bank[reg | 1] = (value >> 32) as u32;
}

#[inline(always)]
fn op_fmov32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = cpu.fr[unpack_rm(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fmov64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let v = get_pair(cpu, unpack_rm(d));
    set_pair(cpu, unpack_rn(d), v);
    N::go(cpu, board, arena, ip, cycles)
}

#[cold]
#[inline(never)]
fn slow_fload32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read32(addr) {
        Ok(v) => {
            cpu.fr[unpack_rn(d)] = v;
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_fload64(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read64(addr) {
        Ok(v) => {
            set_pair(cpu, unpack_rn(d), v);
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_fload_post32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read32(addr) {
        Ok(v) => {
            cpu.fr[unpack_rn(d)] = v;
            cpu.r[unpack_rm(d)] = addr.wrapping_add(4);
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_fload_post64(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
) -> i32 {
    match board.read64(addr) {
        Ok(v) => {
            set_pair(cpu, unpack_rn(d), v);
            cpu.r[unpack_rm(d)] = addr.wrapping_add(8);
            next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

#[cold]
#[inline(never)]
fn slow_fstore64(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u64,
) -> i32 {
    if let Err(f) = board.write_aside64(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_fstore_pre64(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
    addr: u32,
    val: u64,
) -> i32 {
    if let Err(f) = board.write_aside64(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

#[inline(always)]
fn op_frchg<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    let regs = &mut cpu.regs;
    std::mem::swap(&mut regs.fr, &mut regs.xf);
    cpu.fpscr ^= 1 << 21;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fschg<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.fpscr ^= 1 << 20;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fload32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)];
    if let Some(v) = board.try_read32(addr) {
        cpu.fr[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload32(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fload64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)];
    if let Some(v) = board.try_read64(addr) {
        set_pair(cpu, unpack_rn(d), v);
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload64(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fload_post32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let m = unpack_rm(d);
    let addr = cpu.r[m];
    if let Some(v) = board.try_read32(addr) {
        cpu.fr[unpack_rn(d)] = v;
        cpu.r[m] = addr.wrapping_add(4);
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload_post32(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fload_post64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let m = unpack_rm(d);
    let addr = cpu.r[m];
    if let Some(v) = board.try_read64(addr) {
        set_pair(cpu, unpack_rn(d), v);
        cpu.r[m] = addr.wrapping_add(8);
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload_post64(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fload_idx32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(cpu.r[0]);
    if let Some(v) = board.try_read32(addr) {
        cpu.fr[unpack_rn(d)] = v;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload32(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fload_idx64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rm(d)].wrapping_add(cpu.r[0]);
    if let Some(v) = board.try_read64(addr) {
        set_pair(cpu, unpack_rn(d), v);
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fload64(cpu, board, arena, ip, cycles, d, addr)
}

#[inline(always)]
fn op_fstore32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    let val = cpu.fr[unpack_rm(d)];
    if board.try_write32(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fstore64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    let val = get_pair(cpu, unpack_rm(d));
    if board.try_write64(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fstore64(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fstore_pre32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(4);
    let val = cpu.fr[unpack_rm(d)];
    if board.try_write32(addr, val) {
        cpu.r[n] = addr;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write_pre32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fstore_pre64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(8);
    let val = get_pair(cpu, unpack_rm(d));
    if board.try_write64(addr, val) {
        cpu.r[n] = addr;
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fstore_pre64(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fstore_idx32<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(cpu.r[0]);
    let val = cpu.fr[unpack_rm(d)];
    if board.try_write32(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fstore_idx64<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let addr = cpu.r[unpack_rn(d)].wrapping_add(cpu.r[0]);
    let val = get_pair(cpu, unpack_rm(d));
    if board.try_write64(addr, val) {
        return N::go(cpu, board, arena, ip, cycles);
    }
    slow_fstore64(cpu, board, arena, ip, cycles, d, addr, val)
}

#[inline(always)]
fn op_fsts<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = cpu.fpul;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_flds<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fpul = cpu.fr[unpack_rn(d)];
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fneg<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] ^= 1 << 31;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fabs<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] &= 0x7fff_ffff;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fldi0<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = 0;
    N::go(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn op_fldi1<N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = 0x3f80_0000;
    N::go(cpu, board, arena, ip, cycles)
}
