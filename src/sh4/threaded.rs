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
//! Static direct-threaded pre-decoded SH-4 basic-block interpreter.
//! Pure ahead-of-time compiled Rust function pointers (no JIT / no runtime codegen).

use super::control::Flow;
use super::timing::{self, Handler as Class, Timing};
use super::{BLOCKED, Bus, Cpu, Fault};
use crate::board::Board;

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

const DN: u32 = 1 << 18;
const PR: u32 = 1 << 19;
const SZ: u32 = 1 << 20;
const FPSCR_KEY_MASK: u32 = DN | PR | SZ | 3;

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

#[cold]
#[inline(never)]
fn raise_fault(cpu: &mut Cpu, fault: Fault, aux: u16, ip: usize, cycles: i32) -> i32 {
    cpu.fault = Some((Some(fault), aux, ip, cycles));
    FAULT_SENTINEL
}

/// Go on to the next op after an access that may have reached RAM or a
/// control register, unless it changed code that is already decoded.
#[inline(always)]
fn next_if_current(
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
    next(cpu, board, arena, ip, cycles)
}

/// State before one instruction of a decoded block: the place to stop at a
/// deadline and to continue from in the next slice.
#[derive(Clone, Default)]
struct Boundary {
    timing: Timing,
    ip: u32,
}

/// The boundary a deadline interrupted. On any mismatch with the live CPU the
/// ordinary block lookup takes over, so this needs no invalidation of its own.
struct Suspended {
    timing: Timing,
    pc: u32,
    fpscr_key: u32,
    slot: usize,
    op_start: u32,
    index: usize,
}

#[derive(Clone)]
struct BlockEntry {
    pc: u32,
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
}

impl Default for BlockEntry {
    fn default() -> Self {
        Self {
            pc: u32::MAX,
            fpscr_key: 0,
            timing: Timing::default(),
            generation: 0,
            op_start: 0,
            cycles: 0,
            boundary_start: 0,
            boundary_end: 0,
            can_chain_in: false,
            end_timing: Timing::default(),
        }
    }
}

pub(crate) struct BlockCache {
    slots: Box<[BlockEntry]>,
    arena: Box<Arena>,
    boundaries: Vec<Boundary>,
    // Every block in the arena, in address order. A chain can still lead to
    // one whose slot has been reused.
    decoded: Vec<BlockEntry>,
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
            decoded: Vec::new(),
            suspended: None,
            // Chain word zero means unlinked, so no block may start there.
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
    pub(super) fn boundary_rows(&self) -> usize {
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
        self.decoded.clear();
        self.suspended = None;
    }

    /// Run threaded basic blocks until `budget` cycles are exhausted or a slow-path
    /// condition requires `step_decoded`. Returns cycles consumed, or `(fault, consumed)`
    /// on a fatal fault so the caller can publish elapsed cycles before reporting it.
    pub(crate) fn run(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        budget: u32,
    ) -> Result<u32, (Fault, u32)> {
        self.refresh(board);
        let mut left = budget as i32;
        let mut prev_chain: usize = 0;
        let mut prev_fkey: u32 = 0;
        while left > 0 && !cpu.sleeping {
            if cpu.sr & 0x8000 != 0 {
                prev_chain = 0;
                left -= self.step(cpu, board, budget as i32 - left)?;
                continue;
            }
            let timing = std::mem::take(&mut cpu.timing);
            // Credit the cycles already issued: the block's end, and any
            // fault, charge from the start of the issue group.
            let credit = left + timing.elapsed() as i32;
            if timing != Timing::default()
                && let Some((slot, index)) = self.resume_point(cpu, &timing)
            {
                (left, prev_chain) = self.enter(cpu, board, slot, index, credit, budget as i32)?;
                prev_fkey = cpu.fpscr & FPSCR_KEY_MASK;
                continue;
            }
            let pc = cpu.pc;
            let fkey = cpu.fpscr & FPSCR_KEY_MASK;
            let slot_idx = ((pc as usize >> 1)
                ^ (pc as usize >> 16)
                ^ (fkey as usize >> 15)
                ^ (timing.elapsed() as usize) << 8)
                & SLOT_MASK;
            let hit = {
                let s = &self.slots[slot_idx];
                s.generation == self.generation
                    && s.pc == pc
                    && s.fpscr_key == fkey
                    && s.timing == timing
            };
            if !hit {
                let len_before = self.arena_len;
                let rows = self.boundaries.len();
                if !self.compile(slot_idx, pc, fkey, &timing, board) {
                    self.boundaries.truncate(rows.min(self.boundaries.len()));
                    // Remember code that must be stepped. Both words count as
                    // decoded, so replacing either one drops this entry.
                    if board.fetch_ram_word(pc).is_some()
                        && board.fetch_ram_word(pc.wrapping_add(2)).is_some()
                    {
                        self.slots[slot_idx] = BlockEntry {
                            pc,
                            fpscr_key: fkey,
                            timing: timing.clone(),
                            generation: self.generation,
                            ..BlockEntry::default()
                        };
                    }
                    cpu.timing = timing;
                    prev_chain = 0;
                    left -= self.step(cpu, board, budget as i32 - left)?;
                    continue;
                }
                if self.arena_len < len_before {
                    prev_chain = 0;
                }
            }
            let (cycles, op_start, can_chain_in) = {
                let s = &self.slots[slot_idx];
                (s.cycles as i32, s.op_start as usize, s.can_chain_in)
            };
            if op_start == 0 {
                cpu.timing = timing;
                prev_chain = 0;
                left -= self.step(cpu, board, budget as i32 - left)?;
                continue;
            }
            // Patch previous block's exit chain slot directly to this block!
            if prev_chain != 0 && prev_fkey == fkey && can_chain_in {
                let is_ind = (prev_chain & 0x8000_0000) != 0;
                let idx = prev_chain & ARENA_MASK;
                let chain = (op_start as u64) | ((cycles as u64) << 32);
                self.arena[idx].data = chain;
                if is_ind {
                    self.arena[(idx + 1) & ARENA_MASK].data = u64::from(pc);
                    let row = target_row(pc);
                    self.arena[row].data = target_key(pc, fkey, self.cached_epoch);
                    self.arena[row + 1].data = chain;
                }
            }
            (left, prev_chain) = self.enter(cpu, board, slot_idx, 0, credit, budget as i32)?;
            prev_fkey = cpu.fpscr & FPSCR_KEY_MASK;
        }
        Ok((budget as i32 - left) as u32)
    }

    /// Interpret one instruction that has no decoded block. `spent` is what
    /// the slice had already consumed, reported along with a fatal fault.
    #[inline(always)]
    fn step(&mut self, cpu: &mut Cpu, board: &mut Board, spent: i32) -> Result<i32, (Fault, u32)> {
        let cost = cpu
            .step_decoded(board)
            .map_err(|fault| (fault, spent as u32))?;
        self.refresh(board);
        Ok(cost as i32)
    }

    /// Match the CPU against the boundary where the last deadline stopped.
    #[inline(always)]
    fn resume_point(&self, cpu: &Cpu, timing: &Timing) -> Option<(usize, usize)> {
        let s = self.suspended.as_ref()?;
        // Another block may have taken the slot since, but not the ops.
        (s.op_start == self.slots[s.slot].op_start
            && s.pc == cpu.pc
            && s.timing == *timing
            && s.fpscr_key == cpu.fpscr & FPSCR_KEY_MASK
            && cpu.sr & 0x8000 == 0)
            .then_some((s.slot, s.index))
    }

    /// Execute from boundary `index` until a chain ends, `left` runs out or a
    /// fault is taken. Returns the remaining cycles and any open chain slot.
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
        let cycles = i32::from(entry.cycles);
        let ip = if index == 0 {
            entry.op_start as usize
        } else {
            self.boundaries[entry.boundary_start as usize + index].ip as usize
        };
        cpu.scratch_chain = 0;
        cpu.scratch_epoch = self.cached_epoch;
        let res = if left <= cycles {
            self.enter_until(cpu, board, slot, index, ip, left)
        } else {
            next(cpu, board, &self.arena, ip, left)
        };
        if res == FAULT_SENTINEL {
            let left = self.leave_early(cpu, board, budget)?;
            self.refresh(board);
            return Ok((left, 0));
        }
        let end = &self.slots[slot].end_timing;
        let chain = cpu.scratch_chain as usize;
        // Suspension already published its own issue state.
        if chain == 0 && cpu.timing == Timing::default() && *end != Timing::default() {
            cpu.timing = end.clone();
        }
        // Check if a store inside the block changed decoded code.
        Ok((res, if self.refresh(board) { 0 } else { chain }))
    }

    /// The deadline falls inside this block. Everything before its final
    /// issue is straight-line code, so plant a stop after the instruction
    /// that reaches the deadline, run, and put the original handler back.
    #[inline(never)]
    fn enter_until(
        &mut self,
        cpu: &mut Cpu,
        board: &mut Board,
        slot: usize,
        index: usize,
        ip: usize,
        left: i32,
    ) -> i32 {
        let entry = &self.slots[slot];
        let op_start = entry.op_start;
        let rows = &self.boundaries[entry.boundary_start as usize..entry.boundary_end as usize];
        let Some(stop) = (index + 1..rows.len()).find(|&i| rows[i].timing.elapsed() as i32 >= left)
        else {
            // Only the last issue reaches the deadline.
            return next(cpu, board, &self.arena, ip, left);
        };
        let Boundary { timing, ip: at } = rows[stop].clone();
        let pc = entry.pc.wrapping_add(2 * stop as u32);
        let at = at as usize & ARENA_MASK;
        let saved = self.arena[at];
        self.arena[at] = Op {
            handler: op_end_plain,
            data: pack(0, 0, timing.elapsed() as u16, pc),
        };
        let res = next(cpu, board, &self.arena, ip, left);
        self.arena[at] = saved;
        if res != FAULT_SENTINEL {
            cpu.timing = timing.clone();
            self.suspended = Some(Suspended {
                timing,
                pc,
                fpscr_key: cpu.fpscr & FPSCR_KEY_MASK,
                slot,
                op_start,
                index: stop,
            });
        }
        res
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
        &self,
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
            let left = next(cpu, board, &self.arena, ip, left - NO_CHAIN) + NO_CHAIN;
            cpu.timing = block.end_timing.clone();
            return Ok(left);
        };
        // A slot fault restarts at its branch.
        let limit = if in_slot { idx - 1 } else { idx };
        let partial = rows[limit].timing.elapsed() as i32;
        let fault = if in_slot { fault.in_slot() } else { fault };
        let fault_pc = block.pc.wrapping_add((limit as u32) * 2);
        cpu.pc = fault_pc;
        if cpu.sr & BLOCKED != 0 || matches!(fault, Fault::Unsupported | Fault::FatalReturnSlot) {
            // Cycles carried into the slice can exceed those spent in it.
            return Err((fault, (budget - left + partial) as u32));
        }
        cpu.timing = Timing::default();
        board.event(0x24, fault as u32);
        let miss = matches!(fault, Fault::TlbRead | Fault::TlbWrite);
        cpu.enter(board, fault_pc, if miss { 0x400 } else { 0x100 });
        Ok(left - (partial + 5))
    }

    fn compile(
        &mut self,
        slot_idx: usize,
        start_pc: u32,
        fpscr_key: u32,
        entry_timing: &Timing,
        board: &mut Board,
    ) -> bool {
        if board.code_ram_phys(start_pc).is_none() {
            return false;
        }
        let icache_on = board.icache_enabled() && (start_pc >> 29) != 5;
        let mut last_ic_base: u32 = u32::MAX;
        let mut touches: Vec<usize> = Vec::new();

        if self.arena_len + MAX_BLOCK_OPS + 24 > ARENA_CAP {
            self.clear();
        }
        let op_start = self.arena_len;
        let mut out_len = 0usize;
        macro_rules! emit {
            ($arena:expr, $op:expr $(,)?) => {{
                $arena[op_start + out_len] = $op;
                out_len += 1;
            }};
        }

        let mut timing = entry_timing.clone();
        let mut total_cycles = timing.elapsed();
        let mut pc = start_pc;
        let mut raw_len = 0usize;
        let boundary_start = self.boundaries.len() as u32;
        let single_nearest = (fpscr_key & (PR | 3)) == 0;
        let dn = (fpscr_key & DN) != 0;
        let mut sz8 = (fpscr_key & SZ) != 0;

        // Leave the current instruction to whatever runs next, including the
        // fetch of its line: a deadline may come first.
        macro_rules! stop_before {
            () => {{
                let ip = self.boundaries.last().map_or(0, |row| row.ip as usize);
                if touches.last() == Some(&ip) {
                    touches.pop();
                    out_len = ip - op_start;
                }
                emit!(
                    &mut self.arena,
                    Op {
                        handler: op_end_plain,
                        data: pack(0, 0, total_cycles as u16, pc),
                    },
                );
            }};
        }
        // Bring in the line holding `pc` as execution reaches it.
        macro_rules! touch {
            ($pc:expr) => {{
                let pc: u32 = $pc;
                if icache_on && pc & !31 != last_ic_base {
                    touches.push(op_start + out_len);
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_icache_touch,
                            data: pack(0, 0, (pc >> 5 & 0xff) as u16, pc & 0x1fff_ffe0),
                        },
                    );
                }
            }};
        }

        loop {
            self.boundaries.push(Boundary {
                timing: timing.clone(),
                ip: (op_start + out_len) as u32,
            });
            if raw_len >= MAX_BLOCK_OPS - 2 {
                // Reached max block length without branch; end cleanly.
                stop_before!();
                break;
            }
            let Some(op) = board.fetch_ram_word(pc) else {
                // If we haven't hit MAX_LINES yet, this is an uncached line: let step_decoded fill it once!
                if raw_len == 0 {
                    return false;
                }
                stop_before!();
                break;
            };

            touch!(pc);
            last_ic_base = pc & !31;
            // Check if this instruction is a branch or block-ender.
            let cls = timing::handler(op);
            let is_end = timing::ends_block(op);

            // Handle delayed branches (BRA, BSR, BT/S, BF/S, JMP, JSR, BRAF, BSRF, RTS).
            if cls == Class::Control {
                // Unconditional direct delayed branch: BRA / BSR
                if op >> 13 == 5 {
                    let Some(slot_op) = board.fetch_ram_word(pc.wrapping_add(2)) else {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    };
                    if is_illegal_slot(slot_op) {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    }
                    let call = (op & 0x1000) != 0;
                    let disp = (i32::from((op << 4) as i16) >> 3) as u32;
                    let base = pc.wrapping_add(4);
                    let target = base.wrapping_add(disp);
                    touch!(pc.wrapping_add(2));
                    let slot_idx_flag = (raw_len + 1) as u16 | 0x8000;
                    raw_len += 2;
                    let c1 = timing.charge(op);
                    let c2 = timing.charge(slot_op);
                    let (target, extra, _) = fold_trampoline(board, &mut timing, pc, target, true);
                    total_cycles += c1 + c2 + extra;
                    timing = Timing::default();
                    let mode_change = match slot_op {
                        0xfbfd => Some(op_frchg as Handler),
                        0xf3fd => {
                            sz8 = !sz8;
                            Some(op_fschg as Handler)
                        }
                        _ => None,
                    };
                    if let Some(handler) = mode_change {
                        emit!(&mut self.arena, Op { handler, data: 0 });
                    } else if let Some(decoded_slot) = decode_non_branch(
                        slot_op,
                        pc.wrapping_add(2),
                        slot_idx_flag,
                        single_nearest,
                        dn,
                        sz8,
                    ) {
                        if let Some(d) = decoded_slot {
                            emit!(&mut self.arena, d);
                        }
                    } else {
                        return false;
                    }
                    if call {
                        emit!(
                            &mut self.arena,
                            Op {
                                handler: op_set_pr,
                                data: pack(0, 0, 0, base),
                            },
                        );
                    }
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_end_chain,
                            data: pack(0, 0, total_cycles as u16, target),
                        },
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0,
                        },
                    );
                    break;
                }

                // Conditional non-delayed branch: BT (0x89xx) / BF (0x8bxx)
                if op & 0xfd00 == 0x8900 {
                    let clear = (op & 0x0200) != 0; // BF if true
                    let disp = (i32::from(op as i8) * 2) as u32;
                    let fall = pc.wrapping_add(2);
                    let target = pc.wrapping_add(4).wrapping_add(disp);
                    raw_len += 1;
                    let c = timing.charge(op);
                    let (target, extra1, folded) =
                        fold_trampoline(board, &mut timing, pc, target, true);
                    let (fall, extra2, _) = fold_trampoline(board, &mut timing, pc, fall, !folded);
                    total_cycles += c + extra1 + extra2;
                    timing = Timing::default();
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: if clear { op_end_bf } else { op_end_bt },
                            data: pack(0, 0, total_cycles as u16, target),
                        },
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0
                        }
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0
                        }
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: fall as u64
                        }
                    );
                    break;
                }

                // Conditional delayed branch: BT/S (0x8dxx) / BF/S (0x8fxx)
                if op & 0xfd00 == 0x8d00 {
                    let Some(slot_op) = board.fetch_ram_word(pc.wrapping_add(2)) else {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    };
                    if is_illegal_slot(slot_op) {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    }
                    let clear = (op & 0x0200) != 0;
                    let disp = (i32::from(op as i8) * 2) as u32;
                    let fall = pc.wrapping_add(4);
                    let target = fall.wrapping_add(disp);
                    touch!(pc.wrapping_add(2));
                    let slot_idx_flag = (raw_len + 1) as u16 | 0x8000;
                    raw_len += 2;
                    let c1 = timing.charge(op);
                    let c2 = timing.charge(slot_op);
                    let (target, extra1, folded) =
                        fold_trampoline(board, &mut timing, pc, target, true);
                    let (fall, extra2, _) = fold_trampoline(board, &mut timing, pc, fall, !folded);
                    total_cycles += c1 + c2 + extra1 + extra2;
                    timing = Timing::default();
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_save_t,
                            data: 0,
                        },
                    );
                    let mode_change = match slot_op {
                        0xfbfd => Some(op_frchg as Handler),
                        0xf3fd => {
                            sz8 = !sz8;
                            Some(op_fschg as Handler)
                        }
                        _ => None,
                    };
                    if let Some(handler) = mode_change {
                        emit!(&mut self.arena, Op { handler, data: 0 });
                    } else if let Some(decoded_slot) = decode_non_branch(
                        slot_op,
                        pc.wrapping_add(2),
                        slot_idx_flag,
                        single_nearest,
                        dn,
                        sz8,
                    ) {
                        if let Some(d) = decoded_slot {
                            emit!(&mut self.arena, d);
                        }
                    } else {
                        return false;
                    }
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: if clear {
                                op_end_saved_bf
                            } else {
                                op_end_saved_bt
                            },
                            data: pack(0, 0, total_cycles as u16, target),
                        },
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0
                        }
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0
                        }
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: fall as u64
                        }
                    );
                    break;
                }

                // RTS (0x000b), JMP @Rn (0x4n2b), JSR @Rn (0x4n0b), BRAF Rn (0x0n23), BSRF Rn (0x0n03)
                if op == 0x000b || (op & 0xf0df) == 0x400b || (op & 0xf0df) == 0x0003 {
                    let Some(slot_op) = board.fetch_ram_word(pc.wrapping_add(2)) else {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    };
                    if is_illegal_slot(slot_op) {
                        if raw_len == 0 {
                            return false;
                        }
                        stop_before!();
                        break;
                    }
                    let rn = ((op >> 8) & 15) as u8;
                    let base = pc.wrapping_add(4);
                    touch!(pc.wrapping_add(2));
                    let slot_idx_flag = (raw_len + 1) as u16 | 0x8000;
                    raw_len += 2;
                    let c1 = timing.charge(op);
                    let c2 = timing.charge(slot_op);
                    total_cycles += c1 + c2;
                    timing = Timing::default();
                    if op == 0x000b {
                        emit!(
                            &mut self.arena,
                            Op {
                                handler: op_save_pr,
                                data: 0,
                            },
                        );
                    } else if (op & 0xf0df) == 0x400b {
                        let call = (op & 0x0020) == 0;
                        emit!(
                            &mut self.arena,
                            Op {
                                handler: op_save_reg,
                                data: pack(rn, 0, call as u16, base),
                            },
                        );
                    } else {
                        let call = (op & 0x0020) == 0;
                        emit!(
                            &mut self.arena,
                            Op {
                                handler: op_save_rel,
                                data: pack(rn, 0, call as u16, base),
                            },
                        );
                    }
                    let mode_change = match slot_op {
                        0xfbfd => Some(op_frchg as Handler),
                        0xf3fd => {
                            sz8 = !sz8;
                            Some(op_fschg as Handler)
                        }
                        _ => None,
                    };
                    if let Some(handler) = mode_change {
                        emit!(&mut self.arena, Op { handler, data: 0 });
                    } else if let Some(decoded_slot) = decode_non_branch(
                        slot_op,
                        pc.wrapping_add(2),
                        slot_idx_flag,
                        single_nearest,
                        dn,
                        sz8,
                    ) {
                        if let Some(d) = decoded_slot {
                            emit!(&mut self.arena, d);
                        }
                    } else {
                        return false;
                    }
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_end_indirect,
                            data: pack(0, 0, total_cycles as u16, 0),
                        },
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0
                        }
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: u64::MAX
                        }
                    );
                    break;
                }

                // Other control ops (NOP, STS, LDS, PREF, OCBP, etc.):
                // If it's a block-ender (RTE, TRAPA, SLEEP, REIOS, LDC SR/FPSCR) or illegal/system,
                // stop BEFORE it if we already have ops, else bail to step_decoded.
                if is_end || op == 0x002b {
                    if raw_len == 0 {
                        return false;
                    }
                    stop_before!();
                    break;
                }
            }

            // Handle FRCHG and FSCHG directly inside the block!
            if op == 0xfbfd || op == 0xf3fd {
                raw_len += 1;
                let c = timing.charge(op);
                timing.retire(c, is_end);
                total_cycles += c;
                if op == 0xfbfd {
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_frchg,
                            data: 0
                        }
                    );
                } else {
                    sz8 = !sz8;
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_fschg,
                            data: 0
                        }
                    );
                }
                pc = pc.wrapping_add(2);
                if timing == Timing::default() {
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_end_chain,
                            data: pack(0, 0, total_cycles as u16, pc),
                        },
                    );
                    emit!(
                        &mut self.arena,
                        Op {
                            handler: op_nop_end,
                            data: 0,
                        },
                    );
                    break;
                }
                continue;
            }
            if is_end {
                if raw_len == 0 {
                    return false;
                }
                stop_before!();
                break;
            }

            // Regular non-branch instruction!
            let Some(decoded) = decode_non_branch(op, pc, raw_len as u16, single_nearest, dn, sz8)
            else {
                if raw_len == 0 {
                    return false;
                }
                stop_before!();
                break;
            };
            raw_len += 1;
            let c = timing.charge(op);
            timing.retire(c, false);
            total_cycles += c;
            if let Some(d) = decoded {
                emit!(&mut self.arena, d);
            }
            pc = pc.wrapping_add(2);
            // If timing wrapped at 224 cycles, end the block cleanly.
            if timing == Timing::default() {
                emit!(
                    &mut self.arena,
                    Op {
                        handler: op_end_chain,
                        data: pack(0, 0, total_cycles as u16, pc),
                    },
                );
                emit!(
                    &mut self.arena,
                    Op {
                        handler: op_nop_end,
                        data: 0,
                    },
                );
                break;
            }
        }

        if raw_len == 0 {
            return false;
        }
        self.arena_len = op_start + out_len;
        // Without a branch, the last boundary is the end of the block. It has
        // nothing left to execute, so it must not be a place to resume.
        self.boundaries.truncate(boundary_start as usize + raw_len);
        for touch in touches {
            // A stop can be planted at any boundary, so only absorb an op of
            // the instruction whose own fetch this is.
            let rows = &self.boundaries[boundary_start as usize..];
            let following = touch as u32 + 1;
            if rows.binary_search_by_key(&following, |row| row.ip).is_err()
                && let Some(handler) = fetch_with(self.arena[touch + 1].handler)
            {
                self.arena[touch].handler = handler;
            }
        }
        let s = &mut self.slots[slot_idx];
        let end_is_clean = timing == Timing::default();
        let sz_unchanged = sz8 == ((fpscr_key & SZ) != 0);
        s.pc = start_pc;
        s.fpscr_key = fpscr_key;
        s.timing = entry_timing.clone();
        s.generation = self.generation;
        s.cycles = total_cycles as u16;
        s.op_start = op_start as u32;
        s.boundary_start = boundary_start;
        s.boundary_end = self.boundaries.len() as u32;
        s.end_timing = timing;
        // Chains carry no issue state between blocks.
        s.can_chain_in = end_is_clean && sz_unchanged && *entry_timing == Timing::default();
        self.decoded.push(s.clone());
        true
    }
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
        board.mark_code_word(addr);
        if branch >> 12 != 10 || branch == 0xaffe {
            break;
        }
        board.mark_code_word(addr + 2);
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

#[test]
fn folded_exit_tracks_the_slot_and_the_first_non_branch_across_ram_mirrors() {
    let mut board = Board::default();
    let pc = 0x8c01_0000;
    let alias = 0xad01_0000;
    // BRA at +2 targets +10; its delay slot occupies a different longword.
    board.write16(alias + 2, 0xa002).unwrap();
    board.write16(alias + 4, 9).unwrap();
    for changed in [4, 10] {
        let (_, _, folded) = fold_trampoline(&mut board, &mut Timing::default(), pc, pc + 2, true);
        assert!(folded);
        let epoch = board.global_code_epoch();
        board.write16(alias + 16, 1).unwrap();
        assert_eq!(board.global_code_epoch(), epoch);
        board.write16(alias + changed, 0xe001).unwrap();
        assert_ne!(board.global_code_epoch(), epoch);
        board.write16(alias + changed, 9).unwrap();
    }
}

fn is_illegal_slot(op: u16) -> bool {
    // Reject branches/traps/sleep/reios/SR/FPSCR writes in delay slots (let step_decoded handle them).
    timing::ends_block(op)
        || op >> 13 == 5
        || op == 0x000b
        || op == 0x002b
        || (op & 0xf0df) == 0x400b
        || (op & 0xf0df) == 0x0003
        || (op & 0xfd00) == 0x8d00
}

/// Decode a non-branch instruction.
/// Returns:
/// - `Some(None)` for NOP (0 runtime ops needed!)
/// - `Some(Some(Op))` for a decoded handler
/// - `None` if this instruction should not be included in a threaded block
fn decode_non_branch(
    op: u16,
    pc: u32,
    idx: u16,
    single_nearest: bool,
    dn: bool,
    sz8: bool,
) -> Option<Option<Op>> {
    if op == 0x0009 || op == 0x0000 {
        return Some(None);
    }
    let rn = ((op >> 8) & 15) as u8;
    let rm = ((op >> 4) & 15) as u8;
    let lo4 = op & 15;
    let hi4 = op >> 12;
    let pc4 = pc.wrapping_add(4);

    let decoded = match hi4 {
        0xE => Op {
            handler: op_mov_imm,
            data: pack(rn, 0, 0, i32::from(op as i8) as u32),
        },
        0x7 => Op {
            handler: op_add_imm,
            data: pack(rn, 0, 0, i32::from(op as i8) as u32),
        },
        0xD => Op {
            handler: op_load_pc_l,
            data: pack(rn, 0, idx, (pc4 & !3).wrapping_add(u32::from(op & 255) * 4)),
        },
        0x9 => Op {
            handler: op_load_pc_w,
            data: pack(rn, 0, idx, pc4.wrapping_add(u32::from(op & 255) * 2)),
        },
        0x5 => Op {
            handler: op_load_disp_l,
            data: pack(rn, rm, idx, u32::from(lo4) * 4),
        },
        0x1 => Op {
            handler: op_store_disp_l,
            data: pack(rn, rm, idx, u32::from(lo4) * 4),
        },
        0x6 => match lo4 {
            0x0 => Op {
                handler: op_load_b,
                data: pack(rn, rm, idx, 0),
            },
            0x1 => Op {
                handler: op_load_w,
                data: pack(rn, rm, idx, 0),
            },
            0x2 => Op {
                handler: op_load_l,
                data: pack(rn, rm, idx, 0),
            },
            0x3 => Op {
                handler: op_mov,
                data: pack(rn, rm, 0, 0),
            },
            0x4 => Op {
                handler: op_load_post_b,
                data: pack(rn, rm, idx, 0),
            },
            0x5 => Op {
                handler: op_load_post_w,
                data: pack(rn, rm, idx, 0),
            },
            0x6 => Op {
                handler: op_load_post_l,
                data: pack(rn, rm, idx, 0),
            },
            0x7 => Op {
                handler: op_not,
                data: pack(rn, rm, 0, 0),
            },
            0x8 => Op {
                handler: op_swap_b,
                data: pack(rn, rm, 0, 0),
            },
            0x9 => Op {
                handler: op_swap_w,
                data: pack(rn, rm, 0, 0),
            },
            0xB => Op {
                handler: op_neg,
                data: pack(rn, rm, 0, 0),
            },
            0xC => Op {
                handler: op_extu_b,
                data: pack(rn, rm, 0, 0),
            },
            0xD => Op {
                handler: op_extu_w,
                data: pack(rn, rm, 0, 0),
            },
            0xE => Op {
                handler: op_exts_b,
                data: pack(rn, rm, 0, 0),
            },
            0xF => Op {
                handler: op_exts_w,
                data: pack(rn, rm, 0, 0),
            },
            _ => Op {
                handler: op_fallback_alu,
                data: pack(0, 0, op, 0),
            },
        },
        0x2 => match lo4 {
            0x0 => Op {
                handler: op_store_b,
                data: pack(rn, rm, idx, 0),
            },
            0x1 => Op {
                handler: op_store_w,
                data: pack(rn, rm, idx, 0),
            },
            0x2 => Op {
                handler: op_store_l,
                data: pack(rn, rm, idx, 0),
            },
            0x4 => Op {
                handler: op_store_pre_b,
                data: pack(rn, rm, idx, 0),
            },
            0x5 => Op {
                handler: op_store_pre_w,
                data: pack(rn, rm, idx, 0),
            },
            0x6 => Op {
                handler: op_store_pre_l,
                data: pack(rn, rm, idx, 0),
            },
            0x8 => Op {
                handler: op_tst,
                data: pack(rn, rm, 0, 0),
            },
            0x9 => Op {
                handler: op_and,
                data: pack(rn, rm, 0, 0),
            },
            0xA => Op {
                handler: op_xor,
                data: pack(rn, rm, 0, 0),
            },
            0xB => Op {
                handler: op_or,
                data: pack(rn, rm, 0, 0),
            },
            0x7 => Op {
                handler: op_div0s,
                data: pack(rn, rm, 0, 0),
            },
            0xD => Op {
                handler: op_xtrct,
                data: pack(rn, rm, 0, 0),
            },
            0xE => Op {
                handler: op_mulu_w,
                data: pack(rn, rm, 0, 0),
            },
            0xF => Op {
                handler: op_muls_w,
                data: pack(rn, rm, 0, 0),
            },
            _ => Op {
                handler: op_fallback_alu,
                data: pack(0, 0, op, 0),
            },
        },
        0x3 => match lo4 {
            0x0 => Op {
                handler: op_cmp_eq,
                data: pack(rn, rm, 0, 0),
            },
            0x2 => Op {
                handler: op_cmp_hs,
                data: pack(rn, rm, 0, 0),
            },
            0x3 => Op {
                handler: op_cmp_ge,
                data: pack(rn, rm, 0, 0),
            },
            0x4 => Op {
                handler: op_div1,
                data: pack(rn, rm, 0, 0),
            },
            0x5 => Op {
                handler: op_dmulu_l,
                data: pack(rn, rm, 0, 0),
            },
            0x6 => Op {
                handler: op_cmp_hi,
                data: pack(rn, rm, 0, 0),
            },
            0x7 => Op {
                handler: op_cmp_gt,
                data: pack(rn, rm, 0, 0),
            },
            0x8 => Op {
                handler: op_sub,
                data: pack(rn, rm, 0, 0),
            },
            0xC => Op {
                handler: op_add,
                data: pack(rn, rm, 0, 0),
            },
            0xA => Op {
                handler: op_subc,
                data: pack(rn, rm, 0, 0),
            },
            0xD => Op {
                handler: op_dmuls_l,
                data: pack(rn, rm, 0, 0),
            },
            0xE => Op {
                handler: op_addc,
                data: pack(rn, rm, 0, 0),
            },
            _ => Op {
                handler: op_fallback_alu,
                data: pack(0, 0, op, 0),
            },
        },
        0x8 => match (op >> 8) & 15 {
            0x0 => Op {
                handler: op_store_disp_b,
                data: pack(rm, 0, idx, u32::from(lo4)),
            },
            0x1 => Op {
                handler: op_store_disp_w,
                data: pack(rm, 0, idx, u32::from(lo4) * 2),
            },
            0x4 => Op {
                handler: op_load_disp_b,
                data: pack(0, rm, idx, u32::from(lo4)),
            },
            0x5 => Op {
                handler: op_load_disp_w,
                data: pack(0, rm, idx, u32::from(lo4) * 2),
            },
            0x8 => Op {
                handler: op_cmp_eq_imm,
                data: pack(0, 0, 0, i32::from(op as i8) as u32),
            },
            _ => return None,
        },
        0xC => match (op >> 8) & 15 {
            0x7 => Op {
                handler: op_mov_imm,
                data: pack(0, 0, 0, (pc4 & !3).wrapping_add(u32::from(op & 255) * 4)),
            },
            0x8 => Op {
                handler: op_tst_imm,
                data: pack(0, 0, 0, u32::from(op & 255)),
            },
            0x9 => Op {
                handler: op_and_imm,
                data: pack(0, 0, 0, u32::from(op & 255)),
            },
            0xA => Op {
                handler: op_xor_imm,
                data: pack(0, 0, 0, u32::from(op & 255)),
            },
            0xB => Op {
                handler: op_or_imm,
                data: pack(0, 0, 0, u32::from(op & 255)),
            },
            _ => Op {
                handler: op_fallback_any,
                data: pack(
                    0,
                    0,
                    idx,
                    u32::from(op) | ((pc.wrapping_add(2) & 0xffff) << 16),
                ),
            },
        },
        0x0 => match op & 0xff {
            0x83 => Op {
                handler: op_pref,
                data: pack(rn, 0, idx, 0),
            },
            0x0A => Op {
                handler: op_sts_mach,
                data: pack(rn, 0, 0, 0),
            },
            0x1A => Op {
                handler: op_sts_macl,
                data: pack(rn, 0, 0, 0),
            },
            0x2A => Op {
                handler: op_sts_pr,
                data: pack(rn, 0, 0, 0),
            },
            0x08 if rn == 0 => Op {
                handler: op_clrt,
                data: 0,
            },
            0x18 if rn == 0 => Op {
                handler: op_sett,
                data: 0,
            },
            0x19 if rn == 0 => Op {
                handler: op_div0u,
                data: 0,
            },
            0x28 if rn == 0 => Op {
                handler: op_clrmac,
                data: 0,
            },
            0x29 => Op {
                handler: op_movt,
                data: pack(rn, 0, 0, 0),
            },
            0x5A => Op {
                handler: op_sts_fpul,
                data: pack(rn, 0, 0, 0),
            },
            0x6A => Op {
                handler: op_sts_fpscr,
                data: pack(rn, 0, 0, 0),
            },
            _ => match lo4 {
                0x4 => Op {
                    handler: op_store_idx_b,
                    data: pack(rn, rm, idx, 0),
                },
                0x5 => Op {
                    handler: op_store_idx_w,
                    data: pack(rn, rm, idx, 0),
                },
                0x6 => Op {
                    handler: op_store_idx_l,
                    data: pack(rn, rm, idx, 0),
                },
                0x7 => Op {
                    handler: op_mul_l,
                    data: pack(rn, rm, 0, 0),
                },
                0xC => Op {
                    handler: op_load_idx_b,
                    data: pack(rn, rm, idx, 0),
                },
                0xD => Op {
                    handler: op_load_idx_w,
                    data: pack(rn, rm, idx, 0),
                },
                0xE => Op {
                    handler: op_load_idx_l,
                    data: pack(rn, rm, idx, 0),
                },
                _ => Op {
                    handler: op_fallback_any,
                    data: pack(0, 0, idx, u32::from(op)),
                },
            },
        },
        0x4 => match op & 0xff {
            0x00 | 0x20 => Op {
                handler: op_shll,
                data: pack(rn, 0, 0, 0),
            },
            0x01 => Op {
                handler: op_shlr,
                data: pack(rn, 0, 0, 0),
            },
            0x21 => Op {
                handler: op_shar,
                data: pack(rn, 0, 0, 0),
            },
            0x08 => Op {
                handler: op_shll2,
                data: pack(rn, 0, 0, 0),
            },
            0x18 => Op {
                handler: op_shll8,
                data: pack(rn, 0, 0, 0),
            },
            0x28 => Op {
                handler: op_shll16,
                data: pack(rn, 0, 0, 0),
            },
            0x09 => Op {
                handler: op_shlr2,
                data: pack(rn, 0, 0, 0),
            },
            0x19 => Op {
                handler: op_shlr8,
                data: pack(rn, 0, 0, 0),
            },
            0x29 => Op {
                handler: op_shlr16,
                data: pack(rn, 0, 0, 0),
            },
            0x10 => Op {
                handler: op_dt,
                data: pack(rn, 0, 0, 0),
            },
            0x11 => Op {
                handler: op_cmp_pz,
                data: pack(rn, 0, 0, 0),
            },
            0x15 => Op {
                handler: op_cmp_pl,
                data: pack(rn, 0, 0, 0),
            },
            0x22 => Op {
                handler: op_sts_l_pr,
                data: pack(rn, 0, idx, 0),
            },
            0x04 => Op {
                handler: op_rotl,
                data: pack(rn, 0, 0, 0),
            },
            0x05 => Op {
                handler: op_rotr,
                data: pack(rn, 0, 0, 0),
            },
            0x24 => Op {
                handler: op_rotcl,
                data: pack(rn, 0, 0, 0),
            },
            0x25 => Op {
                handler: op_rotcr,
                data: pack(rn, 0, 0, 0),
            },
            0x26 => Op {
                handler: op_lds_l_pr,
                data: pack(rn, 0, idx, 0),
            },
            0x5A => Op {
                handler: op_lds_fpul,
                data: pack(rn, 0, 0, 0),
            },
            _ => match lo4 {
                0xC => Op {
                    handler: op_shad,
                    data: pack(rn, rm, 0, 0),
                },
                0xD => Op {
                    handler: op_shld,
                    data: pack(rn, rm, 0, 0),
                },
                _ => Op {
                    handler: op_fallback_any,
                    data: pack(0, 0, idx, u32::from(op)),
                },
            },
        },
        0xF => {
            if single_nearest {
                match lo4 {
                    0x0 => Op {
                        handler: if dn { op_fadd_dn } else { op_fadd },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x1 => Op {
                        handler: if dn { op_fsub_dn } else { op_fsub },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x2 => Op {
                        handler: if dn { op_fmul_dn } else { op_fmul },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x3 => Op {
                        handler: if dn { op_fdiv_dn } else { op_fdiv },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x4 => Op {
                        handler: if dn { op_fcmp_eq_dn } else { op_fcmp_eq },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x5 => Op {
                        handler: if dn { op_fcmp_gt_dn } else { op_fcmp_gt },
                        data: pack(rn, rm, 0, 0),
                    },
                    0x6 => Op {
                        handler: if sz8 { op_fload_idx64 } else { op_fload_idx32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x7 => Op {
                        handler: if sz8 {
                            op_fstore_idx64
                        } else {
                            op_fstore_idx32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x8 => Op {
                        handler: if sz8 { op_fload64 } else { op_fload32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x9 => Op {
                        handler: if sz8 {
                            op_fload_post64
                        } else {
                            op_fload_post32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xA => Op {
                        handler: if sz8 { op_fstore64 } else { op_fstore32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xB => Op {
                        handler: if sz8 {
                            op_fstore_pre64
                        } else {
                            op_fstore_pre32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xC => Op {
                        handler: if sz8 { op_fmov64 } else { op_fmov32 },
                        data: pack(rn, rm, 0, 0),
                    },
                    0xE => Op {
                        handler: if dn { op_fmac_dn } else { op_fmac },
                        data: pack(rn, rm, 0, 0),
                    },
                    0xD => match op & 0xff {
                        0x0D => Op {
                            handler: op_fsts,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x1D => Op {
                            handler: op_flds,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x2D => Op {
                            handler: op_float_s,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x3D => Op {
                            handler: if dn { op_ftrc_dn } else { op_ftrc },
                            data: pack(rn, 0, 0, 0),
                        },
                        0x4D => Op {
                            handler: op_fneg,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x5D => Op {
                            handler: op_fabs_s,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x6D => Op {
                            handler: if dn { op_fsqrt_dn } else { op_fsqrt },
                            data: pack(rn, 0, 0, 0),
                        },
                        0x7D => Op {
                            handler: if dn { op_fsrra_dn } else { op_fsrra },
                            data: pack(rn, 0, 0, 0),
                        },
                        0x8D => Op {
                            handler: op_fldi0,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x9D => Op {
                            handler: op_fldi1,
                            data: pack(rn, 0, 0, 0),
                        },
                        0xED => Op {
                            handler: if dn { op_fipr_dn } else { op_fipr },
                            data: pack(rn & 0xc, (rn & 3) << 2, 0, 0),
                        },
                        0xFD if (rn & 3) == 1 => Op {
                            handler: if dn { op_ftrv_dn } else { op_ftrv },
                            data: pack(rn & 0xc, 0, 0, 0),
                        },
                        _ => Op {
                            handler: op_fallback_fpu,
                            data: pack(0, 0, idx, u32::from(op)),
                        },
                    },
                    _ => Op {
                        handler: op_fallback_fpu,
                        data: pack(0, 0, idx, u32::from(op)),
                    },
                }
            } else {
                // FMOV memory/reg transfers and bit-level ops don't depend on RM (single_chop)!
                match lo4 {
                    0x6 => Op {
                        handler: if sz8 { op_fload_idx64 } else { op_fload_idx32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x7 => Op {
                        handler: if sz8 {
                            op_fstore_idx64
                        } else {
                            op_fstore_idx32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x8 => Op {
                        handler: if sz8 { op_fload64 } else { op_fload32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0x9 => Op {
                        handler: if sz8 {
                            op_fload_post64
                        } else {
                            op_fload_post32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xA => Op {
                        handler: if sz8 { op_fstore64 } else { op_fstore32 },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xB => Op {
                        handler: if sz8 {
                            op_fstore_pre64
                        } else {
                            op_fstore_pre32
                        },
                        data: pack(rn, rm, idx, 0),
                    },
                    0xC => Op {
                        handler: if sz8 { op_fmov64 } else { op_fmov32 },
                        data: pack(rn, rm, 0, 0),
                    },
                    0xD => match op & 0xff {
                        0x0D => Op {
                            handler: op_fsts,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x1D => Op {
                            handler: op_flds,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x8D => Op {
                            handler: op_fldi0,
                            data: pack(rn, 0, 0, 0),
                        },
                        0x9D => Op {
                            handler: op_fldi1,
                            data: pack(rn, 0, 0, 0),
                        },
                        _ => Op {
                            handler: op_fallback_fpu,
                            data: pack(0, 0, idx, u32::from(op)),
                        },
                    },
                    _ => Op {
                        handler: op_fallback_fpu,
                        data: pack(0, 0, idx, u32::from(op)),
                    },
                }
            }
        }
        _ => return None,
    };
    Some(Some(decoded))
}

// ===== Block terminators & helpers =====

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

#[cold]
#[inline(never)]
fn slow_icache_touch(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    board.fill_icache_line(unpack_aux(d) as u8, unpack_imm(d));
    next(cpu, board, arena, ip, cycles)
}

fn op_icache_touch(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    if !board.icache_tag_matches(unpack_aux(d) as u8, unpack_imm(d)) {
        return slow_icache_touch(cpu, board, arena, ip, cycles, d);
    }
    next(cpu, board, arena, ip, cycles)
}

/// Combine an I-cache touch with the op after it, which most touches lead
/// to directly: a block entry is a touch followed by the first instruction.
fn fetch_with(handler: Handler) -> Option<Handler> {
    macro_rules! fused {
        ($($op:ident)*) => {
            [$({
                fn touched(
                    cpu: &mut Cpu,
                    board: &mut Board,
                    arena: &Arena,
                    ip: usize,
                    cycles: i32,
                    d: u64,
                ) -> i32 {
                    if !board.icache_tag_matches(unpack_aux(d) as u8, unpack_imm(d)) {
                        return slow_icache_touch(cpu, board, arena, ip, cycles, d);
                    }
                    $op(cpu, board, arena, ip + 1, cycles, arena[ip & ARENA_MASK].data)
                }
                ($op as Handler, touched as Handler)
            }),*]
        };
    }
    let pairs = fused!(
        op_mov op_mov_imm op_add op_add_imm op_sub op_dt op_and op_and_imm op_or op_tst op_tst_imm
        op_cmp_eq op_cmp_eq_imm op_cmp_ge op_cmp_gt op_cmp_hs op_cmp_hi op_cmp_pl op_cmp_pz
        op_extu_b op_extu_w op_exts_b op_exts_w op_shll op_shll2 op_shll8 op_shll16 op_shlr
        op_shlr2 op_shlr8 op_shlr16 op_shar op_shad op_shld op_sett op_addc op_sts_macl
        op_load_l op_load_w op_load_b op_load_post_l op_load_post_w op_load_post_b
        op_load_disp_l op_load_disp_w op_load_disp_b op_load_idx_l op_load_idx_w op_load_idx_b
        op_load_pc_l op_load_pc_w op_store_l op_store_w op_store_b op_store_pre_l
        op_store_disp_l op_store_disp_w op_store_disp_b op_store_idx_l op_store_idx_w
        op_sts_l_pr op_lds_l_pr op_pref op_fldi0 op_fldi1 op_fmov32 op_fmov64
        op_fload32 op_fload64 op_fload_post32 op_fload_post64 op_fload_idx32
        op_fstore32 op_fstore64 op_fstore_pre32 op_fstore_pre64 op_fstore_idx32
        op_fadd op_fadd_dn op_fsub op_fsub_dn op_fmul op_fmul_dn op_fmac op_fmac_dn
        op_fcmp_gt op_fcmp_gt_dn op_fipr_dn op_ftrv_dn op_ftrc op_sts_fpul op_lds_fpul
        op_save_t op_save_pr op_save_reg op_save_rel op_set_pr op_end_bt op_end_bf op_end_chain
    );
    pairs
        .into_iter()
        .find_map(|(op, touched)| std::ptr::fn_addr_eq(op, handler).then_some(touched))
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

fn op_end_chain(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    let chain = arena[ip & ARENA_MASK].data;
    if chain != 0 && left > (chain >> 32) as i32 {
        return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
    }
    cpu.pc = unpack_imm(d);
    if chain == 0 {
        cpu.scratch_chain = (ip & ARENA_MASK) as u32;
    }
    left
}

fn op_set_pr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.pr = unpack_imm(d);
    next(cpu, board, arena, ip, cycles)
}

fn op_end_bt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    if cpu.sr & 1 != 0 {
        let chain = arena[ip & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = unpack_imm(d);
        if chain == 0 {
            cpu.scratch_chain = (ip & ARENA_MASK) as u32;
        }
        left
    } else {
        let chain = arena[(ip + 1) & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = arena[(ip + 2) & ARENA_MASK].data as u32;
        if chain == 0 {
            cpu.scratch_chain = ((ip + 1) & ARENA_MASK) as u32;
        }
        left
    }
}

fn op_end_bf(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    if cpu.sr & 1 == 0 {
        let chain = arena[ip & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = unpack_imm(d);
        if chain == 0 {
            cpu.scratch_chain = (ip & ARENA_MASK) as u32;
        }
        left
    } else {
        let chain = arena[(ip + 1) & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = arena[(ip + 2) & ARENA_MASK].data as u32;
        if chain == 0 {
            cpu.scratch_chain = ((ip + 1) & ARENA_MASK) as u32;
        }
        left
    }
}

fn op_save_t(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.scratch_t = (cpu.sr & 1) as u8;
    next(cpu, board, arena, ip, cycles)
}

fn op_end_saved_bt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    if cpu.scratch_t != 0 {
        let chain = arena[ip & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = unpack_imm(d);
        if chain == 0 {
            cpu.scratch_chain = (ip & ARENA_MASK) as u32;
        }
        left
    } else {
        let chain = arena[(ip + 1) & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = arena[(ip + 2) & ARENA_MASK].data as u32;
        if chain == 0 {
            cpu.scratch_chain = ((ip + 1) & ARENA_MASK) as u32;
        }
        left
    }
}

fn op_end_saved_bf(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let left = cycles - unpack_aux(d) as i32;
    if cpu.scratch_t == 0 {
        let chain = arena[ip & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = unpack_imm(d);
        if chain == 0 {
            cpu.scratch_chain = (ip & ARENA_MASK) as u32;
        }
        left
    } else {
        let chain = arena[(ip + 1) & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
        cpu.pc = arena[(ip + 2) & ARENA_MASK].data as u32;
        if chain == 0 {
            cpu.scratch_chain = ((ip + 1) & ARENA_MASK) as u32;
        }
        left
    }
}

fn op_save_pr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.scratch_target = cpu.pr;
    cpu.scratch_link = 0;
    next(cpu, board, arena, ip, cycles)
}

fn op_save_reg(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.scratch_target = cpu.r[unpack_rn(d)];
    cpu.scratch_link = if unpack_aux(d) != 0 { unpack_imm(d) } else { 0 };
    next(cpu, board, arena, ip, cycles)
}

fn op_save_rel(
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
    next(cpu, board, arena, ip, cycles)
}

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
    let cached_pc = arena[(ip + 1) & ARENA_MASK].data;
    if cached_pc == u64::from(target) {
        let chain = arena[ip & ARENA_MASK].data;
        if chain != 0 && left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
    }
    // Returns and dispatch tables change target too often for one entry.
    let row = target_row(target);
    if arena[row].data
        == target_key(
            target,
            cpu.fpscr & FPSCR_KEY_MASK,
            board.global_code_epoch(),
        )
    {
        let chain = arena[row + 1].data;
        if left > (chain >> 32) as i32 {
            return next(cpu, board, arena, (chain as usize) & ARENA_MASK, left);
        }
    }
    cpu.pc = target;
    cpu.scratch_chain = ((ip & ARENA_MASK) as u32) | 0x8000_0000;
    left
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

fn op_clrt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr &= !1;
    next(cpu, board, arena, ip, cycles)
}
fn op_sett(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr |= 1;
    next(cpu, board, arena, ip, cycles)
}
fn op_clrmac(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.mach = 0;
    cpu.macl = 0;
    next(cpu, board, arena, ip, cycles)
}
fn op_div0u(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.sr &= !0x301;
    next(cpu, board, arena, ip, cycles)
}
fn op_div0s(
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
    next(cpu, board, arena, ip, cycles)
}
fn op_div1(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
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
    next(cpu, board, arena, ip, cycles)
}
fn op_rotcl(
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
    next(cpu, board, arena, ip, cycles)
}
fn op_rotcr(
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
    next(cpu, board, arena, ip, cycles)
}
fn op_rotl(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    cpu.r[n] = x.rotate_left(1);
    cpu.sr = (cpu.sr & !1) | (x >> 31);
    next(cpu, board, arena, ip, cycles)
}
fn op_rotr(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let x = cpu.r[n];
    cpu.r[n] = x.rotate_right(1);
    cpu.sr = (cpu.sr & !1) | (x & 1);
    next(cpu, board, arena, ip, cycles)
}
fn op_addc(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let sum = u64::from(cpu.r[n]) + u64::from(cpu.r[unpack_rm(d)]) + u64::from(cpu.sr & 1);
    cpu.r[n] = sum as u32;
    cpu.sr = (cpu.sr & !1) | ((sum >> 32) as u32);
    next(cpu, board, arena, ip, cycles)
}
fn op_subc(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let a = cpu.r[n];
    let b = cpu.r[unpack_rm(d)];
    let c = cpu.sr & 1;
    let (r1, o1) = a.overflowing_sub(b);
    let (r2, o2) = r1.overflowing_sub(c);
    cpu.r[n] = r2;
    cpu.sr = (cpu.sr & !1) | u32::from(o1 || o2);
    next(cpu, board, arena, ip, cycles)
}
fn op_xtrct(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = (cpu.r[unpack_rm(d)] << 16) | (cpu.r[n] >> 16);
    next(cpu, board, arena, ip, cycles)
}
fn op_lds_fpul(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fpul = cpu.r[unpack_rn(d)];
    next(cpu, board, arena, ip, cycles)
}
fn op_sts_fpul(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.fpul;
    next(cpu, board, arena, ip, cycles)
}
fn op_sts_fpscr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.fpscr;
    next(cpu, board, arena, ip, cycles)
}

// ===== Universal Fallbacks =====

fn op_fallback_alu(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.alu(unpack_aux(d));
    next(cpu, board, arena, ip, cycles)
}

fn op_fallback_fpu(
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
    next_if_current(cpu, board, arena, ip, cycles, d)
}

fn op_pref(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let addr = cpu.r[unpack_rn(d)];
    if let Err(f) = board.pref_fast(addr) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current(cpu, board, arena, ip, cycles, d)
}

fn op_fallback_any(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let op = unpack_imm(d) as u16;
    match cpu.execute(board, op) {
        Ok(Flow::Next) => next_if_current(cpu, board, arena, ip, cycles, d),
        Ok(_) => raise_fault(cpu, Fault::SlotIllegal, unpack_aux(d), ip, cycles),
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

// ===== Hot ALU Handlers =====

fn op_mov_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = unpack_imm(d);
    next(cpu, board, arena, ip, cycles)
}

fn op_mov(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_movt(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.sr & 1;
    next(cpu, board, arena, ip, cycles)
}

fn op_add_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_add(unpack_imm(d));
    next(cpu, board, arena, ip, cycles)
}

fn op_add(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_add(cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_sub(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] = cpu.r[n].wrapping_sub(cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_dt(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n].wrapping_sub(1);
    cpu.r[n] = v;
    cpu.sr = (cpu.sr & !1) | u32::from(v == 0);
    next(cpu, board, arena, ip, cycles)
}

fn op_neg(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)].wrapping_neg();
    next(cpu, board, arena, ip, cycles)
}

fn op_not(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.r[unpack_rn(d)] = !cpu.r[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_and(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] &= cpu.r[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_or(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] |= cpu.r[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_xor(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] ^= cpu.r[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_and_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] &= unpack_imm(d);
    next(cpu, board, arena, ip, cycles)
}

fn op_or_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] |= unpack_imm(d);
    next(cpu, board, arena, ip, cycles)
}

fn op_xor_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[0] ^= unpack_imm(d);
    next(cpu, board, arena, ip, cycles)
}

fn op_tst(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let z = (cpu.r[unpack_rn(d)] & cpu.r[unpack_rm(d)]) == 0;
    cpu.sr = (cpu.sr & !1) | u32::from(z);
    next(cpu, board, arena, ip, cycles)
}

fn op_tst_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let z = (cpu.r[0] & unpack_imm(d)) == 0;
    cpu.sr = (cpu.sr & !1) | u32::from(z);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_eq_imm(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[0] == unpack_imm(d));
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_eq(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] == cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_hs(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] >= cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_hi(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] > cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_ge(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 >= cpu.r[unpack_rm(d)] as i32);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_gt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 > cpu.r[unpack_rm(d)] as i32);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_pz(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 >= 0);
    next(cpu, board, arena, ip, cycles)
}

fn op_cmp_pl(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.sr = (cpu.sr & !1) | u32::from(cpu.r[unpack_rn(d)] as i32 > 0);
    next(cpu, board, arena, ip, cycles)
}

fn op_extu_b(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] & 0xff;
    next(cpu, board, arena, ip, cycles)
}

fn op_extu_w(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] & 0xffff;
    next(cpu, board, arena, ip, cycles)
}

fn op_exts_b(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] as i8 as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_exts_w(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)] as i16 as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_swap_b(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let x = cpu.r[unpack_rm(d)];
    cpu.r[unpack_rn(d)] = (x & 0xffff_0000) | (x as u16).swap_bytes() as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_swap_w(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.r[unpack_rm(d)].rotate_left(16);
    next(cpu, board, arena, ip, cycles)
}

fn op_shll(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v >> 31);
    cpu.r[n] = v << 1;
    next(cpu, board, arena, ip, cycles)
}

fn op_shlr(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v & 1);
    cpu.r[n] = v >> 1;
    next(cpu, board, arena, ip, cycles)
}

fn op_shar(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let v = cpu.r[n];
    cpu.sr = (cpu.sr & !1) | (v & 1);
    cpu.r[n] = (v as i32 >> 1) as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_shll2(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 2;
    next(cpu, board, arena, ip, cycles)
}

fn op_shll8(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 8;
    next(cpu, board, arena, ip, cycles)
}

fn op_shll16(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] <<= 16;
    next(cpu, board, arena, ip, cycles)
}

fn op_shlr2(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 2;
    next(cpu, board, arena, ip, cycles)
}

fn op_shlr8(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 8;
    next(cpu, board, arena, ip, cycles)
}

fn op_shlr16(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.r[n] >>= 16;
    next(cpu, board, arena, ip, cycles)
}

fn op_shad(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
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
    next(cpu, board, arena, ip, cycles)
}

fn op_shld(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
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
    next(cpu, board, arena, ip, cycles)
}

fn op_mul_l(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = cpu.r[unpack_rn(d)].wrapping_mul(cpu.r[unpack_rm(d)]);
    next(cpu, board, arena, ip, cycles)
}

fn op_mulu_w(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = (cpu.r[unpack_rn(d)] & 0xffff) * (cpu.r[unpack_rm(d)] & 0xffff);
    next(cpu, board, arena, ip, cycles)
}

fn op_muls_w(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.macl = (cpu.r[unpack_rn(d)] as i16 as i32 * cpu.r[unpack_rm(d)] as i16 as i32) as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_dmulu_l(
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
    next(cpu, board, arena, ip, cycles)
}

fn op_dmuls_l(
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
    next(cpu, board, arena, ip, cycles)
}

fn op_sts_mach(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.mach;
    next(cpu, board, arena, ip, cycles)
}

fn op_sts_macl(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.macl;
    next(cpu, board, arena, ip, cycles)
}

fn op_sts_pr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.r[unpack_rn(d)] = cpu.pr;
    next(cpu, board, arena, ip, cycles)
}

// ===== Zero-Stack-Frame Cold Slow Paths for Memory Ops =====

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
    match board.read32(addr) {
        Ok(v) => {
            cpu.r[unpack_rn(d)] = v;
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
    if let Err(f) = board.write32(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    match board.read32(addr) {
        Ok(v) => {
            cpu.r[unpack_rm(d)] = addr.wrapping_add(4);
            cpu.r[unpack_rn(d)] = v;
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
    if let Err(f) = board.write32(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    next_if_current(cpu, board, arena, ip, cycles, d)
}

#[cold]
#[inline(never)]
fn slow_lds_l_pr(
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
            cpu.r[unpack_rn(d)] = addr.wrapping_add(4);
            cpu.pr = v;
            next_if_current(cpu, board, arena, ip, cycles, d)
        }
        Err(f) => raise_fault(cpu, f, unpack_aux(d), ip, cycles),
    }
}

// ===== Hot Transfer Handlers (zero-stack-frame O-cache hit path!) =====

fn op_load_pc_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_pc_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_disp_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_disp_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_load_disp_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_disp_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_load_disp_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_disp_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_load_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_load_post_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read_post32(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_post_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read_post16(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_post_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read_post8(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_pre_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write_pre32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_pre_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write_pre16(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_pre_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write_pre8(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_load_idx_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read32_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_idx_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read16_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_load_idx_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_read8_r(cpu, board, arena, ip, cycles, d, addr)
}

fn op_store_idx_l(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_idx_w(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write16(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_store_idx_b(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write8(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_sts_l_pr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n].wrapping_sub(4);
    let val = cpu.pr;
    if board.try_write32(addr, val) {
        cpu.r[n] = addr;
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write_pre32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_lds_l_pr(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let addr = cpu.r[n];
    if let Some(v) = board.try_read32(addr) {
        cpu.r[n] = addr.wrapping_add(4);
        cpu.pr = v;
        return next(cpu, board, arena, ip, cycles);
    }
    slow_lds_l_pr(cpu, board, arena, ip, cycles, d, addr)
}

// ===== Hot FPU Handlers (PR=0, RM=nearest, SR.FD=0) =====

#[inline(always)]
fn in_f32_dn(bits: u32) -> f32 {
    f32::from_bits(if bits & 0x7f80_0000 == 0 {
        bits & 0x8000_0000
    } else {
        bits
    })
}

#[inline(always)]
fn out_f32(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

#[inline(always)]
fn out_f32_dn(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        let b = v.to_bits();
        if b & 0x7f80_0000 == 0 {
            b & 0x8000_0000
        } else {
            b
        }
    }
}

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

fn op_fadd(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32(f32::from_bits(cpu.fr[n]) + f32::from_bits(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fadd_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32_dn(in_f32_dn(cpu.fr[n]) + in_f32_dn(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fsub(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32(f32::from_bits(cpu.fr[n]) - f32::from_bits(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fsub_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32_dn(in_f32_dn(cpu.fr[n]) - in_f32_dn(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fmul(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32(f32::from_bits(cpu.fr[n]) * f32::from_bits(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fmul_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32_dn(in_f32_dn(cpu.fr[n]) * in_f32_dn(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fdiv(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32(f32::from_bits(cpu.fr[n]) / f32::from_bits(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fdiv_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    cpu.fr[n] = out_f32_dn(in_f32_dn(cpu.fr[n]) / in_f32_dn(cpu.fr[unpack_rm(d)]));
    next(cpu, board, arena, ip, cycles)
}

fn op_fmac(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let r = f32::from_bits(cpu.fr[0]).mul_add(
        f32::from_bits(cpu.fr[unpack_rm(d)]),
        f32::from_bits(cpu.fr[n]),
    );
    cpu.fr[n] = out_f32(r);
    next(cpu, board, arena, ip, cycles)
}

fn op_fmac_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let r = in_f32_dn(cpu.fr[0]).mul_add(in_f32_dn(cpu.fr[unpack_rm(d)]), in_f32_dn(cpu.fr[n]));
    cpu.fr[n] = out_f32_dn(r);
    next(cpu, board, arena, ip, cycles)
}

fn op_fcmp_eq(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let eq = f32::from_bits(cpu.fr[unpack_rn(d)]) == f32::from_bits(cpu.fr[unpack_rm(d)]);
    cpu.sr = (cpu.sr & !1) | u32::from(eq);
    next(cpu, board, arena, ip, cycles)
}

fn op_fcmp_eq_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let eq = in_f32_dn(cpu.fr[unpack_rn(d)]) == in_f32_dn(cpu.fr[unpack_rm(d)]);
    cpu.sr = (cpu.sr & !1) | u32::from(eq);
    next(cpu, board, arena, ip, cycles)
}

fn op_fcmp_gt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let gt = f32::from_bits(cpu.fr[unpack_rn(d)]) > f32::from_bits(cpu.fr[unpack_rm(d)]);
    cpu.sr = (cpu.sr & !1) | u32::from(gt);
    next(cpu, board, arena, ip, cycles)
}

fn op_fcmp_gt_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let gt = in_f32_dn(cpu.fr[unpack_rn(d)]) > in_f32_dn(cpu.fr[unpack_rm(d)]);
    cpu.sr = (cpu.sr & !1) | u32::from(gt);
    next(cpu, board, arena, ip, cycles)
}

fn op_fmov32(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = cpu.fr[unpack_rm(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_fmov64(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let v = get_pair(cpu, unpack_rm(d));
    set_pair(cpu, unpack_rn(d), v);
    next(cpu, board, arena, ip, cycles)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
            next_if_current(cpu, board, arena, ip, cycles, d)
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
    if let Err(f) = board.write64(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    next_if_current(cpu, board, arena, ip, cycles, d)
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
    if let Err(f) = board.write64(addr, val) {
        return raise_fault(cpu, f, unpack_aux(d), ip, cycles);
    }
    cpu.r[unpack_rn(d)] = addr;
    next_if_current(cpu, board, arena, ip, cycles, d)
}

fn op_frchg(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.fr.swap_with_slice(&mut cpu.xf);
    cpu.fpscr ^= 1 << 21;
    next(cpu, board, arena, ip, cycles)
}

fn op_fschg(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    _d: u64,
) -> i32 {
    cpu.fpscr ^= 1 << 20;
    next(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn single_in(bits: u32, dn: bool) -> f64 {
    if dn {
        f64::from(in_f32_dn(bits))
    } else {
        f64::from(f32::from_bits(bits))
    }
}

#[inline(always)]
fn narrow_single(v: f64, dn: bool) -> u32 {
    if dn {
        out_f32_dn(v as f32)
    } else {
        out_f32(v as f32)
    }
}

fn op_fsqrt(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let a = f32::from_bits(cpu.fr[n]);
    let r = f64::from(a).sqrt();
    cpu.fr[n] = narrow_single(r, false);
    next(cpu, board, arena, ip, cycles)
}

fn op_fsqrt_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let a = single_in(cpu.fr[n], true);
    let r = a.sqrt();
    cpu.fr[n] = narrow_single(r, true);
    next(cpu, board, arena, ip, cycles)
}

fn op_fsrra(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let a = single_in(cpu.fr[n], false);
    let sq = narrow_single(a.sqrt(), false);
    let r = single_in(sq, false).recip();
    cpu.fr[n] = narrow_single(r, false);
    next(cpu, board, arena, ip, cycles)
}

fn op_fsrra_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let a = single_in(cpu.fr[n], true);
    let sq = narrow_single(a.sqrt(), true);
    let r = single_in(sq, true).recip();
    cpu.fr[n] = narrow_single(r, true);
    next(cpu, board, arena, ip, cycles)
}

#[inline(always)]
fn dot4_s(a: &[u32], b: &[u32], dn: bool) -> u32 {
    let s = ((single_in(a[0], dn) * single_in(b[0], dn)
        + single_in(a[1], dn) * single_in(b[1], dn))
        + single_in(a[2], dn) * single_in(b[2], dn))
        + single_in(a[3], dn) * single_in(b[3], dn);
    narrow_single(s, dn)
}

fn op_fipr(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let m = unpack_rm(d);
    cpu.fr[n + 3] = dot4_s(&cpu.fr[n..n + 4], &cpu.fr[m..m + 4], false);
    next(cpu, board, arena, ip, cycles)
}

fn op_fipr_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let m = unpack_rm(d);
    cpu.fr[n + 3] = dot4_s(&cpu.fr[n..n + 4], &cpu.fr[m..m + 4], true);
    next(cpu, board, arena, ip, cycles)
}

fn op_ftrv(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let n = unpack_rn(d);
    let v0 = single_in(cpu.fr[n], false);
    let v1 = single_in(cpu.fr[n + 1], false);
    let v2 = single_in(cpu.fr[n + 2], false);
    let v3 = single_in(cpu.fr[n + 3], false);
    let xf = &cpu.xf;
    let r0 = narrow_single(
        ((v0 * single_in(xf[0], false) + v1 * single_in(xf[4], false))
            + v2 * single_in(xf[8], false))
            + v3 * single_in(xf[12], false),
        false,
    );
    let r1 = narrow_single(
        ((v0 * single_in(xf[1], false) + v1 * single_in(xf[5], false))
            + v2 * single_in(xf[9], false))
            + v3 * single_in(xf[13], false),
        false,
    );
    let r2 = narrow_single(
        ((v0 * single_in(xf[2], false) + v1 * single_in(xf[6], false))
            + v2 * single_in(xf[10], false))
            + v3 * single_in(xf[14], false),
        false,
    );
    let r3 = narrow_single(
        ((v0 * single_in(xf[3], false) + v1 * single_in(xf[7], false))
            + v2 * single_in(xf[11], false))
            + v3 * single_in(xf[15], false),
        false,
    );
    cpu.fr[n] = r0;
    cpu.fr[n + 1] = r1;
    cpu.fr[n + 2] = r2;
    cpu.fr[n + 3] = r3;
    next(cpu, board, arena, ip, cycles)
}

fn op_ftrv_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let n = unpack_rn(d);
    let v0 = single_in(cpu.fr[n], true);
    let v1 = single_in(cpu.fr[n + 1], true);
    let v2 = single_in(cpu.fr[n + 2], true);
    let v3 = single_in(cpu.fr[n + 3], true);
    let xf = &cpu.xf;
    let r0 = narrow_single(
        ((v0 * single_in(xf[0], true) + v1 * single_in(xf[4], true)) + v2 * single_in(xf[8], true))
            + v3 * single_in(xf[12], true),
        true,
    );
    let r1 = narrow_single(
        ((v0 * single_in(xf[1], true) + v1 * single_in(xf[5], true)) + v2 * single_in(xf[9], true))
            + v3 * single_in(xf[13], true),
        true,
    );
    let r2 = narrow_single(
        ((v0 * single_in(xf[2], true) + v1 * single_in(xf[6], true))
            + v2 * single_in(xf[10], true))
            + v3 * single_in(xf[14], true),
        true,
    );
    let r3 = narrow_single(
        ((v0 * single_in(xf[3], true) + v1 * single_in(xf[7], true))
            + v2 * single_in(xf[11], true))
            + v3 * single_in(xf[15], true),
        true,
    );
    cpu.fr[n] = r0;
    cpu.fr[n + 1] = r1;
    cpu.fr[n + 2] = r2;
    cpu.fr[n + 3] = r3;
    next(cpu, board, arena, ip, cycles)
}

fn op_fload32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload32(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fload64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload64(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fload_post32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload_post32(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fload_post64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload_post64(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fload_idx32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload32(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fload_idx64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fload64(cpu, board, arena, ip, cycles, d, addr)
}

fn op_fstore32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fstore64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fstore64(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fstore_pre32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write_pre32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fstore_pre64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fstore_pre64(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fstore_idx32(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_write32(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fstore_idx64(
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
        return next(cpu, board, arena, ip, cycles);
    }
    slow_fstore64(cpu, board, arena, ip, cycles, d, addr, val)
}

fn op_fsts(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.fr[unpack_rn(d)] = cpu.fpul;
    next(cpu, board, arena, ip, cycles)
}

fn op_flds(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.fpul = cpu.fr[unpack_rn(d)];
    next(cpu, board, arena, ip, cycles)
}

fn op_float_s(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = (cpu.fpul as i32 as f32).to_bits();
    next(cpu, board, arena, ip, cycles)
}

fn op_ftrc(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    let v = f32::from_bits(cpu.fr[unpack_rn(d)]);
    cpu.fpul = if v.is_nan() { i32::MIN } else { v as i32 } as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_ftrc_dn(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    let v = in_f32_dn(cpu.fr[unpack_rn(d)]);
    cpu.fpul = if v.is_nan() { i32::MIN } else { v as i32 } as u32;
    next(cpu, board, arena, ip, cycles)
}

fn op_fneg(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32, d: u64) -> i32 {
    cpu.fr[unpack_rn(d)] ^= 1 << 31;
    next(cpu, board, arena, ip, cycles)
}

fn op_fabs_s(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] &= 0x7fff_ffff;
    next(cpu, board, arena, ip, cycles)
}

fn op_fldi0(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = 0;
    next(cpu, board, arena, ip, cycles)
}

fn op_fldi1(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    cpu.fr[unpack_rn(d)] = 0x3f80_0000;
    next(cpu, board, arena, ip, cycles)
}
