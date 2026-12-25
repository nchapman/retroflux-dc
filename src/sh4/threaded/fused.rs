//! Handlers for common runs of ops, composed from the single handlers when
//! Rust compiles this file. An indirect jump per op is what costs most: the
//! host often mispredicts it, and then waits for instructions.
use super::*;
use std::collections::HashMap;
use std::marker::PhantomData;

/// One op's code, named by a type so that sequences can be composed.
pub(super) trait Code {
    fn run<N: Follow>(
        cpu: &mut Cpu,
        board: &mut Board,
        arena: &Arena,
        ip: usize,
        cycles: i32,
        d: u64,
    ) -> i32;
}

/// The handler of a single op. Decoded code is matched with fused runs by
/// address, so an op in `code!` must not be named in any other way. The ops
/// themselves are inlined, and then each part of the crate has its own copy.
#[inline(never)]
pub(super) fn alone<C: Code>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    C::run::<Dispatch>(cpu, board, arena, ip, cycles, d)
}

/// Where an op of a run finds the number of a register: in its own data if
/// this is zero, or else in that of the op `link / 2` before it. It is `rm`
/// there if the link is odd, and `rn` if not.
///
/// The number is the same either way, or the run does not match. But only if
/// it has one source does Rust see that the registers are one, and hand over
/// the value itself. By way of memory each op of a chain waits several cycles
/// for the one before, so links go to the last op that wrote the register.
type Link = u8;

#[inline(always)]
const fn field(d: u64, link: Link) -> u64 {
    if link & 1 == 0 { d & 15 } else { d >> 8 & 15 }
}

/// Take the number of one register, at bit `AT`, from `other`, and leave the
/// rest: loads keep more than registers down there. See `stamp`.
#[inline(always)]
const fn relink<const AT: u32>(d: u64, other: u64, link: Link) -> u64 {
    d & !(15 << AT) | field(other, link) << AT
}

const fn furthest([a, b, c]: [usize; 3]) -> usize {
    let most = if a > b { a } else { b };
    if most > c { most } else { c }
}

/// The op `C` with links for its `rn` and `rm`, and what follows it.
struct Then<C, N, const RN: Link, const RM: Link>(PhantomData<(C, N)>);

impl<C: Code, N: Follow, const RN: Link, const RM: Link> Follow for Then<C, N, RN, RM> {
    const OPS: usize = 1 + N::OPS;
    const REACH: usize = furthest([
        (RN / 2) as usize,
        (RM / 2) as usize,
        N::REACH.saturating_sub(1),
    ]);
    #[inline(always)]
    fn go(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32 {
        // `start` has checked the whole run.
        let mut d = arena[ip].data;
        if RN != 0 {
            d = relink::<0>(d, arena[ip - usize::from(RN / 2)].data, RN);
        }
        if RM != 0 {
            d = relink::<8>(d, arena[ip - usize::from(RM / 2)].data, RM);
        }
        C::run::<N>(cpu, board, arena, ip + 1, cycles, d)
    }
}

/// The handler of a run: `C`, then the ops in `N`. One bounds check covers
/// them all, so each finds its data at a constant offset from the first.
fn start<C: Code, N: Follow>(
    cpu: &mut Cpu,
    board: &mut Board,
    arena: &Arena,
    ip: usize,
    cycles: i32,
    d: u64,
) -> i32 {
    // The first half lets Rust see that no link reaches before the arena.
    if ip == 0 || ip > ARENA_CAP - N::OPS {
        unreachable!("runs are found within the arena");
    }
    // The same data. But ops that link to this one read it from the arena, so
    // it has to come from there for Rust to see that the registers are one.
    let d = if N::REACH > 0 { arena[ip - 1].data } else { d };
    C::run::<N>(cpu, board, arena, ip, cycles, d)
}

macro_rules! code {
    ($($op:ident)*; $($end:ident)*) => {
        $(code!(@ $op, $op::<N>);)*
        // The end of a block always jumps, whatever it is composed with.
        $(code!(@ $end, $end);)*
    };
    (@ $op:ident, $run:expr) => {
        #[allow(non_camel_case_types, reason = "types name the handlers they stand for")]
        pub(super) enum $op {}
        impl Code for $op {
            #[inline(always)]
            fn run<N: Follow>(
                cpu: &mut Cpu,
                board: &mut Board,
                arena: &Arena,
                ip: usize,
                cycles: i32,
                d: u64,
            ) -> i32 {
                $run(cpu, board, arena, ip, cycles, d)
            }
        }
    };
}

macro_rules! follow {
    () => { Dispatch };
    ($op:ident [$rn:literal $rm:literal] $($rest:tt)*) => {
        Then<$op, follow!($($rest)*), $rn, $rm>
    };
    ($op:ident $($rest:tt)*) => { Then<$op, follow!($($rest)*), 0, 0> };
}

macro_rules! links {
    () => {
        [0, 0]
    };
    ($rn:literal $rm:literal) => {
        [$rn, $rm]
    };
}

macro_rules! sequences {
    ($($first:ident $($rest:ident $([$rn:literal $rm:literal])?)+;)*) => {
        &[$(Sequence {
            ops: &[
                (alone::<$first>, [0, 0]),
                $((alone::<$rest>, links!($($rn $rm)?))),+
            ],
            fused: start::<$first, follow!($($rest $([$rn $rm])?)+)>,
        }),*]
    };
}

struct Sequence {
    ops: &'static [(Handler, [Link; 2])],
    fused: Handler,
}

impl Sequence {
    fn links(&self) -> usize {
        self.ops
            .iter()
            .flat_map(|(_, links)| links)
            .filter(|&&link| link != 0)
            .count()
    }

    fn matches(&self, ops: &[Op]) -> bool {
        self.ops.len() <= ops.len()
            && self.ops.iter().enumerate().all(|(i, &(code, links))| {
                std::ptr::fn_addr_eq(code, ops[i].handler)
                    // As links, 0 and 1 are the op's own `rn` and `rm`.
                    && [0, 1].into_iter().zip(links).all(|(own, link)| {
                        link == 0
                            || field(ops[i].data, own)
                                == field(ops[i - usize::from(link / 2)].data, link)
                    })
            })
    }
}

/// Fused code by its first op, longest first, then that with the most links.
pub(super) struct Sequences(HashMap<usize, Vec<&'static Sequence>>);

impl Default for Sequences {
    fn default() -> Self {
        let mut first: HashMap<usize, Vec<&Sequence>> = HashMap::new();
        for sequence in SEQUENCES {
            first
                .entry(sequence.ops[0].0 as usize)
                .or_default()
                .push(sequence);
        }
        for list in first.values_mut() {
            list.sort_by_key(|run| std::cmp::Reverse((run.ops.len(), run.links())));
        }
        Self(first)
    }
}

impl Sequences {
    pub(super) fn find(&self, ops: &[Op]) -> Option<(usize, Handler)> {
        let list = self.0.get(&(ops.first()?.handler as usize))?;
        let run = list.iter().find(|run| run.matches(ops))?;
        Some((run.ops.len(), run.fused))
    }
}

code! {
    op_add op_add_imm op_addc op_and op_and_imm op_clrmac op_clrt op_cmp_eq op_cmp_eq_imm
    op_cmp_ge op_cmp_gt op_cmp_hi op_cmp_hs op_cmp_pl op_cmp_pz op_cmp_str op_div0s op_div0u
    op_div1 op_dmuls_l op_dmulu_l op_dt op_exts_b op_exts_w op_extu_b op_extu_w op_fabs op_fadd
    op_fadd_chop op_fallback_alu op_fallback_any op_fallback_fpu op_fcmp_eq op_fcmp_gt op_fdiv
    op_fdiv_chop op_fipr op_fipr_chop op_fldi0 op_fldi1 op_flds op_fload32 op_fload64
    op_fload_idx32 op_fload_idx64 op_fload_post32 op_fload_post64 op_float op_float_chop op_fmac
    op_fmac_chop op_fmov32 op_fmov64 op_fmul op_fmul_chop op_fneg op_frchg op_fsca op_fschg
    op_fsqrt op_fsqrt_chop op_fsrra op_fsrra_chop op_fstore32 op_fstore64 op_fstore_idx32
    op_fstore_idx64 op_fstore_pre32 op_fstore_pre64 op_fsts op_fsub op_fsub_chop op_ftrc op_ftrv
    op_ftrv_chop op_ldc_bank op_ldc_dbr op_ldc_gbr op_ldc_l_bank op_ldc_l_dbr op_ldc_l_gbr
    op_ldc_l_sgr op_ldc_l_spc op_ldc_l_ssr op_ldc_l_vbr op_ldc_sgr op_ldc_spc op_ldc_ssr
    op_ldc_vbr op_lds_fpul op_lds_l_fpul op_lds_l_mach op_lds_l_macl op_lds_l_pr op_lds_mach
    op_lds_macl op_lds_pr op_load_b op_load_disp_b op_load_disp_l op_load_disp_w op_load_gbr_b
    op_load_gbr_l op_load_gbr_w op_load_idx_b op_load_idx_l op_load_idx_w op_load_l op_load_pc_l
    op_load_pc_w op_load_post_b op_load_post_l op_load_post_w op_load_w op_mov op_mov_imm
    op_movt op_mul_l op_muls_w op_mulu_w op_neg op_negc op_not op_ocb op_or op_or_imm op_pref
    op_restore op_rotcl op_rotcr op_rotl op_rotr op_save_pr op_save_reg op_save_rel op_save_t
    op_set_pr op_sett op_shad op_shar op_shld op_shll op_shll16 op_shll2 op_shll8 op_shlr
    op_shlr16 op_shlr2 op_shlr8 op_stc_bank op_stc_dbr op_stc_gbr op_stc_l_bank
    op_stc_l_dbr op_stc_l_gbr op_stc_l_sgr op_stc_l_spc op_stc_l_sr op_stc_l_ssr op_stc_l_vbr
    op_stc_sgr op_stc_spc op_stc_sr op_stc_ssr op_stc_vbr op_store_b op_store_disp_b
    op_store_disp_l op_store_disp_w op_store_gbr_b op_store_gbr_l op_store_gbr_w op_store_idx_b
    op_store_idx_l op_store_idx_w op_store_l op_store_pre_b op_store_pre_l op_store_pre_w
    op_store_w op_sts_fpscr op_sts_fpul op_sts_l_fpscr op_sts_l_fpul op_sts_l_mach op_sts_l_macl
    op_sts_l_pr op_sts_mach op_sts_macl op_sts_pr op_sub op_subc op_swap_b op_swap_w op_tst
    op_tst_imm op_xor op_xor_imm op_xtrct;
    op_end_bf op_end_braf op_end_bt op_end_chain op_end_indirect op_end_jmp op_end_jsr
    op_end_ldc_sr op_end_rts op_end_saved_bf op_end_saved_bt
}

// Chosen by repeatedly merging the pair of adjacent ops, or runs, executed
// most often in traces of ten games, each with the same weight. Runs of the
// same ops with other links count as others. Any choice executes the same.
// There are 2,000 of up to eight ops; more, or longer ones, gained nothing.
// They also save jumps in games that were left out of the choice, if fewer.
//
// The numbers after an op are the links of its `rn` and `rm`.
#[rustfmt::skip]
static SEQUENCES: &[Sequence] = sequences! {
    op_add op_add;
    op_add op_add op_add_imm op_load_idx_b op_add_imm op_add[0 2];
    op_add op_add op_mov_imm op_mov_imm op_end_jsr;
    op_add op_add[0 2];
    op_add op_add[2 0];
    op_add op_add[2 0] op_end_rts;
    op_add op_add_imm;
    op_add op_cmp_gt[0 2] op_end_bt;
    op_add op_cmp_hs[2 0] op_end_bf;
    op_add op_end_bf;
    op_add op_end_bt;
    op_add op_end_chain;
    op_add op_end_jsr;
    op_add op_end_rts;
    op_add op_exts_w;
    op_add op_exts_w op_add[0 2] op_end_rts;
    op_add op_fload32[0 2] op_fstore32[0 2] op_load_l op_add_imm[2 0] op_store_l[0 2] op_store_l[4 0] op_load_l;
    op_add op_fload64 op_fload64;
    op_add op_fload64 op_fload64 op_fload64[0 6] op_fschg op_fsub_chop op_fsub_chop;
    op_add op_fload_idx32;
    op_add op_fload_idx32 op_add_imm;
    op_add op_fload_idx32[0 2];
    op_add op_fload_idx32[0 2] op_fstore32[0 2] op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_l;
    op_add op_fmov32;
    op_add op_fmov32 op_fmul[2 0];
    op_add op_fmov32 op_fmul[2 0] op_fload32[0 6] op_fmov32 op_fmul;
    op_add op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_add op_fstore_pre64 op_add_imm op_fstore_pre64 op_pref[2 0] op_end_bt;
    op_add op_load_b[0 2];
    op_add op_load_disp_l[0 2];
    op_add op_load_disp_l[0 2] op_end_rts;
    op_add op_load_disp_l[0 2] op_tst[2 2] op_end_bt;
    op_add op_load_l[0 2];
    op_add op_load_post_l op_load_post_l op_end_rts;
    op_add op_load_w[0 2];
    op_add op_mov;
    op_add op_mov op_load_b;
    op_add op_mov op_load_l op_shll2;
    op_add op_mov op_load_l op_shll2 op_mov op_shll2[2 0] op_store_l op_shll;
    op_add op_mov[0 2];
    op_add op_mov[0 2] op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_add op_mov_imm;
    op_add op_mov_imm op_cmp_ge[0 2] op_end_bf;
    op_add op_mov_imm op_fload_idx32 op_fload32;
    op_add op_mov_imm op_load_disp_l op_load_l;
    op_add op_mov_imm op_load_disp_l op_load_l op_load_l op_cmp_eq[2 0] op_end_bf;
    op_add op_mov_imm op_store_disp_l op_load_disp_l;
    op_add op_shll2[2 0];
    op_add op_store_disp_l;
    op_add op_store_disp_l op_store_pre_l[0 4] op_mov op_set_pr op_end_chain;
    op_add op_store_disp_l[0 2];
    op_add op_sts_macl;
    op_add_imm op_add;
    op_add_imm op_add op_store_disp_w op_add_imm op_load_disp_l;
    op_add_imm op_add[0 2];
    op_add_imm op_add_imm;
    op_add_imm op_add_imm op_cmp_pz[2 0] op_end_bf;
    op_add_imm op_add_imm op_end_bf;
    op_add_imm op_add_imm op_end_bt;
    op_add_imm op_add_imm op_fmul;
    op_add_imm op_add_imm op_fmul op_fsub[0 2] op_fmac[0 2] op_fstore_idx32[0 2] op_tst op_end_bf;
    op_add_imm op_add_imm op_mov_imm op_cmp_ge[0 2] op_end_bf;
    op_add_imm op_cmp_eq[2 0];
    op_add_imm op_cmp_ge[2 0];
    op_add_imm op_cmp_ge[2 0] op_add_imm op_add_imm op_end_bf;
    op_add_imm op_cmp_ge[2 0] op_add_imm op_end_bf;
    op_add_imm op_cmp_ge[2 0] op_end_bf;
    op_add_imm op_cmp_ge[2 0] op_end_bt;
    op_add_imm op_cmp_ge[2 0] op_store_l[0 4] op_end_bf;
    op_add_imm op_cmp_hi[2 0] op_end_bf;
    op_add_imm op_cmp_hs[2 0];
    op_add_imm op_cmp_hs[2 0] op_add_imm op_end_bf;
    op_add_imm op_cmp_hs[2 0] op_add_imm op_end_bt;
    op_add_imm op_cmp_hs[2 0] op_end_bf;
    op_add_imm op_cmp_pl op_save_t op_tst_imm op_end_saved_bf;
    op_add_imm op_cmp_pz[2 0] op_end_bt;
    op_add_imm op_end_bf;
    op_add_imm op_end_bt;
    op_add_imm op_end_chain;
    op_add_imm op_end_jsr;
    op_add_imm op_fcmp_gt;
    op_add_imm op_fcmp_gt op_flds op_fipr;
    op_add_imm op_fcmp_gt op_fsub_chop op_end_bf;
    op_add_imm op_fcmp_gt op_save_t op_fcmp_gt op_end_saved_bf;
    op_add_imm op_fldi0;
    op_add_imm op_fldi0 op_add_imm op_fload_post64;
    op_add_imm op_fldi0 op_add_imm op_fload_post64 op_ftrv;
    op_add_imm op_fldi1;
    op_add_imm op_fldi1 op_fdiv[2 0];
    op_add_imm op_fldi1 op_fdiv_chop[2 0] op_end_bf;
    op_add_imm op_fload_post32;
    op_add_imm op_fload_post32 op_mov op_fload_post32;
    op_add_imm op_fload_post32 op_mov op_fload_post32 op_add_imm op_end_bf;
    op_add_imm op_fload_post64;
    op_add_imm op_fload_post64 op_end_bf;
    op_add_imm op_fload_post64 op_pref op_fload64[0 5] op_add_imm[7 0] op_fldi1;
    op_add_imm op_float;
    op_add_imm op_float op_lds_fpul op_cmp_ge[6 0] op_float op_fmov32 op_fmul[0 2];
    op_add_imm op_float_chop;
    op_add_imm op_float_chop op_lds_fpul op_cmp_ge[6 0] op_float_chop op_fmov32;
    op_add_imm op_frchg;
    op_add_imm op_fstore32 op_fstore32;
    op_add_imm op_fstore32 op_fstore32 op_tst[6 6] op_add_imm op_add_imm op_end_bf;
    op_add_imm op_fstore64[2 0];
    op_add_imm op_fstore64[2 0] op_add_imm[4 0] op_fstore64[2 0];
    op_add_imm op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_add_imm op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_end_rts;
    op_add_imm op_fstore_pre64;
    op_add_imm op_fstore_pre64 op_store_l[2 0] op_fschg op_pref[6 0] op_add_imm[8 0] op_end_rts;
    op_add_imm op_fsts op_end_bf;
    op_add_imm op_ftrv_chop op_tst[0 4] op_end_bf;
    op_add_imm op_lds_fpul op_shlr8 op_extu_b[0 2];
    op_add_imm op_lds_l_pr[2 0];
    op_add_imm op_lds_l_pr[2 0] op_end_rts;
    op_add_imm op_lds_l_pr[2 0] op_fload_post32[0 2];
    op_add_imm op_lds_l_pr[2 0] op_fload_post32[0 2] op_end_rts;
    op_add_imm op_lds_l_pr[2 0] op_fload_post32[0 2] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_add_imm op_lds_l_pr[2 0] op_load_post_l[0 2] op_end_rts;
    op_add_imm op_lds_l_pr[2 0] op_load_post_l[0 2] op_load_post_l op_end_rts;
    op_add_imm op_lds_l_pr[2 0] op_mov_imm op_end_rts;
    op_add_imm op_load_disp_l;
    op_add_imm op_load_disp_l op_cmp_ge;
    op_add_imm op_load_disp_l op_end_bf;
    op_add_imm op_load_disp_l op_tst op_add op_end_bt;
    op_add_imm op_load_disp_l[0 2];
    op_add_imm op_load_idx_b;
    op_add_imm op_load_idx_b op_add_imm op_add[0 2];
    op_add_imm op_load_l;
    op_add_imm op_load_l op_cmp_hi[2 0] op_end_bf;
    op_add_imm op_load_l op_end_jsr;
    op_add_imm op_load_post_w;
    op_add_imm op_load_post_w op_extu_w op_cmp_ge[2 0] op_store_w op_add_imm op_end_bf;
    op_add_imm op_load_w;
    op_add_imm op_load_w op_extu_w op_cmp_ge[2 0] op_store_w op_add_imm op_end_bf;
    op_add_imm op_mov;
    op_add_imm op_mov[0 2] op_add_imm[2 0];
    op_add_imm op_mov[0 2] op_add_imm[2 0] op_fstore32[2 0];
    op_add_imm op_mov[0 2] op_add_imm[2 0] op_store_l[0 2] op_load_disp_l op_add[2 0];
    op_add_imm op_mov[0 2] op_shll op_add[2 0];
    op_add_imm op_mov_imm;
    op_add_imm op_mov_imm op_fldi1;
    op_add_imm op_mov_imm op_fldi1 op_fstore_pre32 op_fload32 op_fstore_pre32[4 0] op_fstore_pre32[2 0];
    op_add_imm op_mov_imm op_ftrv_chop op_load_b op_mov_imm op_extu_b op_mov_imm;
    op_add_imm op_mov_imm op_lds_l_pr op_end_jmp;
    op_add_imm op_mov_imm op_store_l op_load_l;
    op_add_imm op_pref[2 0] op_add_imm[4 0];
    op_add_imm op_pref[2 0] op_add_imm[4 0] op_fmov64 op_fmov64 op_end_chain;
    op_add_imm op_pref[2 0] op_fcmp_gt op_add[0 6];
    op_add_imm op_set_pr op_end_chain;
    op_add_imm op_shar[2 0];
    op_add_imm op_shar[2 0] op_store_b[0 2] op_add_imm;
    op_add_imm op_shll;
    op_add_imm op_shll op_cmp_pz op_end_bt;
    op_add_imm op_shll2 op_shll[2 0];
    op_add_imm op_shll2 op_shll[2 0] op_cmp_ge op_add[0 4] op_end_bf;
    op_add_imm op_shlr;
    op_add_imm op_shlr op_cmp_ge op_end_bf;
    op_add_imm op_shlr2[2 0];
    op_add_imm op_shlr2[2 0] op_store_disp_b[0 2];
    op_add_imm op_store_b;
    op_add_imm op_store_b op_cmp_hs[4 0] op_add_imm op_end_bf;
    op_add_imm op_store_disp_l[0 2];
    op_add_imm op_store_idx_l[0 2];
    op_add_imm op_store_l;
    op_add_imm op_store_l op_fload64;
    op_add_imm op_store_l[0 2];
    op_add_imm op_store_l[0 2] op_end_bf;
    op_add_imm op_store_l[0 2] op_load_disp_l;
    op_add_imm op_store_l[0 2] op_load_disp_l op_add[2 0];
    op_add_imm op_store_l[0 2] op_load_disp_l op_add_imm[2 0];
    op_add_imm op_store_l[0 2] op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_load_l;
    op_add_imm op_store_l[0 2] op_load_disp_l op_load_l[0 2] op_cmp_eq[2 0] op_end_bf;
    op_add_imm op_store_l[0 2] op_load_l;
    op_add_imm op_store_l[0 2] op_shll;
    op_add_imm op_tst;
    op_add_imm op_tst op_or_imm op_end_bt;
    op_add_imm op_tst[2 2];
    op_addc op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_addc op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_dt op_add_imm op_end_bf;
    op_addc op_mov[0 2] op_load_post_l op_load_post_l op_end_rts;
    op_addc op_sett op_shar[4 0];
    op_addc op_sett op_shar[4 0] op_extu_b;
    op_addc op_sett op_shar[4 0] op_extu_b op_store_disp_b;
    op_addc op_sett op_shar[4 0] op_extu_b op_store_idx_b;
    op_and op_add[0 2];
    op_and op_add[0 2] op_store_b[0 2] op_end_bf;
    op_and op_and;
    op_and op_and op_load_l op_or op_mov_imm op_tst[2 0] op_load_disp_l op_end_bf;
    op_and op_and op_shld op_shld;
    op_and op_and op_shld op_shld op_add op_add;
    op_and op_cmp_eq[2 0] op_end_bf;
    op_and op_cmp_eq_imm op_end_bt;
    op_and op_end_bf;
    op_and op_end_bt;
    op_and op_fsts;
    op_and op_fsts op_or[4 0] op_lds_fpul[2 0] op_add_imm;
    op_and op_fsts op_shll8 op_fcmp_gt[0 4] op_shll16[4 0] op_or[2 0];
    op_and op_fsts op_shll8 op_fcmp_gt[0 4] op_shll16[4 0] op_or[2 0] op_fsub_chop;
    op_and op_mov[0 2];
    op_and op_mov_imm;
    op_and op_mov_imm op_and op_shlr16;
    op_and op_mov_imm op_store_l;
    op_and op_or[2 0];
    op_and op_or[2 0] op_and op_store_disp_l op_store_disp_l[0 4] op_store_disp_l op_end_bf;
    op_and op_or_imm op_end_ldc_sr;
    op_and op_set_pr;
    op_and op_shld[2 0];
    op_and op_shll2;
    op_and op_shll2 op_or[2 0] op_end_ldc_sr;
    op_and op_shlr16;
    op_and op_store_disp_l op_store_disp_l[0 4] op_store_disp_l op_end_bf;
    op_and op_store_disp_l[0 2];
    op_and_imm op_mov_imm op_shll2;
    op_and_imm op_mov_imm op_shll2 op_and op_shll2 op_or[2 0] op_end_ldc_sr;
    op_and_imm op_shld;
    op_and_imm op_shld op_mov_imm op_and[0 2];
    op_and_imm op_shll2;
    op_and_imm op_shll2 op_and op_shll2 op_or[2 0] op_end_ldc_sr;
    op_cmp_eq op_end_bf;
    op_cmp_eq op_end_bt;
    op_cmp_eq op_mov op_mov_imm;
    op_cmp_eq_imm op_end_bf;
    op_cmp_eq_imm op_end_bt;
    op_cmp_eq_imm op_mov op_end_bf;
    op_cmp_eq_imm op_mov op_end_bt;
    op_cmp_eq_imm op_mov_imm op_end_bt;
    op_cmp_ge op_add op_end_bf;
    op_cmp_ge op_add_imm op_end_bf;
    op_cmp_ge op_and op_end_bt;
    op_cmp_ge op_end_bf;
    op_cmp_ge op_end_bt;
    op_cmp_ge op_fsub;
    op_cmp_ge op_fsub_chop;
    op_cmp_ge op_fsub_chop op_add_imm op_end_bf;
    op_cmp_ge op_or;
    op_cmp_ge op_or op_store_l[2 0] op_add_imm op_end_bf;
    op_cmp_ge op_shll2;
    op_cmp_ge op_shll2 op_load_w op_add op_mov;
    op_cmp_ge op_store_w op_add_imm op_end_bf;
    op_cmp_ge op_sub op_end_bt;
    op_cmp_gt op_end_bf;
    op_cmp_gt op_end_bt;
    op_cmp_gt op_fstore_pre64 op_movt;
    op_cmp_gt op_shll2 op_end_bf;
    op_cmp_hi op_add_imm op_end_bt;
    op_cmp_hi op_end_bf;
    op_cmp_hi op_end_bt;
    op_cmp_hi op_end_rts;
    op_cmp_hs op_add_imm op_end_bf;
    op_cmp_hs op_end_bf;
    op_cmp_hs op_end_bt;
    op_cmp_pl op_end_bf;
    op_cmp_pl op_end_bt;
    op_cmp_pl op_extu_b;
    op_cmp_pl op_extu_b op_ftrv op_end_bf;
    op_cmp_pl op_fsts;
    op_cmp_pl op_fsts op_mov op_save_t op_shar[4 0] op_end_saved_bf;
    op_cmp_pl op_fsts op_mov_imm op_end_bf;
    op_cmp_pl op_load_b op_mov_imm op_extu_b;
    op_cmp_pl op_load_b op_mov_imm op_extu_b op_and[0 2] op_add[0 2] op_store_b[0 2] op_end_bf;
    op_cmp_pl op_load_post_l op_end_bf;
    op_cmp_pl op_mov op_end_bf;
    op_cmp_pl op_mov_imm;
    op_cmp_pl op_mov_imm op_end_bf;
    op_cmp_pl op_mov_imm op_save_t op_cmp_pz op_end_saved_bt;
    op_cmp_pl op_pref op_add_imm op_end_bt;
    op_cmp_pl op_save_t op_tst_imm op_end_saved_bf;
    op_cmp_pz op_add_imm op_end_bt;
    op_cmp_pz op_and op_and op_shld op_shld op_add op_add;
    op_cmp_pz op_end_bf;
    op_cmp_pz op_end_bt;
    op_cmp_pz op_mov_imm op_and_imm;
    op_cmp_pz op_mov_imm op_and_imm op_end_bt;
    op_div0s op_movt;
    op_div0s op_movt op_subc op_subc op_div0s;
    op_div0s op_movt op_xor[2 0] op_rotcr[2 0] op_end_bf;
    op_div0s op_shar op_div1[2 0];
    op_div0s op_subc op_subc op_div0s;
    op_div1 op_div1[2 0];
    op_div1 op_div1[2 0] op_div1[2 0] op_div1[2 0];
    op_dt op_add_imm;
    op_dt op_add_imm op_end_bf;
    op_dt op_add_imm op_fload_post32[0 2] op_end_bf;
    op_dt op_end_bf;
    op_dt op_end_bt;
    op_dt op_fstore32;
    op_dt op_fstore32 op_add_imm op_end_bf;
    op_dt op_fstore64 op_add_imm op_end_bf;
    op_dt op_fstore_idx32;
    op_dt op_fstore_idx32 op_fschg op_fload_post64 op_fload_post64[0 3] op_add_imm op_end_bf;
    op_dt op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_dt op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_add_imm[2 0] op_end_bf;
    op_dt op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_end_bf;
    op_dt op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_dt op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_store_b[2 0] op_end_bf;
    op_dt op_fstore_pre64;
    op_dt op_fstore_pre64 op_ftrv op_store_l[4 0];
    op_dt op_fstore_pre64 op_ftrv op_store_l[4 0] op_fsub op_load_post_l op_mov;
    op_dt op_load_post_l op_load_post_l op_end_bt;
    op_dt op_pref op_add_imm;
    op_dt op_pref op_add_imm op_mov[0 2];
    op_dt op_save_t;
    op_dt op_save_t op_shlr op_end_saved_bf;
    op_dt op_store_b op_add_imm;
    op_dt op_store_b op_add_imm op_end_bf;
    op_dt op_store_l op_add_imm op_end_bf;
    op_dt op_store_pre_l op_end_bf;
    op_dt op_sub op_store_idx_w[0 2] op_add_imm op_load_disp_l op_end_bf;
    op_exts_b op_add[2 0] op_load_b[0 2];
    op_exts_b op_cmp_ge[2 0] op_fsub_chop op_add_imm op_end_bf;
    op_exts_b op_exts_b;
    op_exts_b op_fmul_chop;
    op_exts_b op_fmul_chop op_exts_b op_cmp_ge[2 0] op_fsub_chop[0 6] op_add_imm op_end_bf;
    op_exts_b op_mov op_shll2;
    op_exts_b op_mov[0 2] op_cmp_eq_imm op_end_bf;
    op_exts_b op_shll2;
    op_exts_b op_shll2[2 0];
    op_exts_w op_cmp_ge op_store_w[0 4] op_add_imm op_end_bf;
    op_extu_b op_add[0 2];
    op_extu_b op_add[0 2] op_load_post_b op_mov op_add[2 0] op_load_post_b op_add_imm;
    op_extu_b op_add[2 0];
    op_extu_b op_lds_fpul[2 0] op_shlr8;
    op_extu_b op_lds_fpul[2 0] op_shlr8 op_float;
    op_extu_b op_load_idx_b;
    op_extu_b op_load_idx_b op_extu_b op_add[2 0];
    op_extu_b op_load_post_b;
    op_extu_b op_load_post_b op_add;
    op_extu_b op_load_post_b op_extu_b op_load_post_b op_add;
    op_extu_b op_mov_imm op_cmp_eq[0 2] op_end_bt;
    op_extu_w op_cmp_ge[2 0] op_store_w op_add_imm op_end_bf;
    op_extu_w op_fldi1 op_lds_fpul[4 0] op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2];
    op_fabs op_fmov32[0 2];
    op_fabs op_fstore_idx32[0 2] op_mov_imm op_fstore32 op_load_l[0 4];
    op_fadd op_fadd;
    op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fschg op_fstore32 op_fadd op_fstore_idx32;
    op_fadd op_fadd op_ftrc op_sts_fpul op_ftrc op_sts_fpul op_sub op_store_w[0 2];
    op_fadd op_fldi0;
    op_fadd op_fldi0 op_dt op_fstore_pre64 op_fsub;
    op_fadd op_fldi0 op_end_bf;
    op_fadd op_fldi0 op_fcmp_eq[0 2] op_end_bt;
    op_fadd op_fldi0 op_fstore_pre64 op_fsub;
    op_fadd op_fldi1;
    op_fadd op_fldi1 op_add_imm op_fldi0 op_add_imm op_fload_post64 op_ftrv;
    op_fadd op_fldi1 op_fldi0 op_fload_post64;
    op_fadd op_fldi1 op_fldi0 op_fload_post64 op_ftrv;
    op_fadd op_fldi1 op_fmul;
    op_fadd op_fldi1 op_fmul op_add_imm op_fstore_pre64;
    op_fadd op_float;
    op_fadd op_fmul;
    op_fadd op_fmul op_fadd op_fmul op_fmov32[0 2] op_fdiv[2 0] op_end_bt;
    op_fadd op_fmul op_fmov32[0 2] op_fdiv[2 0] op_end_bt;
    op_fadd op_fstore_idx32;
    op_fadd op_fstore_pre32[0 2];
    op_fadd op_ftrc op_fldi0 op_sts_fpul op_cmp_gt[2 0] op_shll2[4 0] op_end_bf;
    op_fadd op_ftrc[2 0] op_sts_fpul;
    op_fadd op_load_disp_l;
    op_fadd op_pref op_cmp_pz op_fadd[0 6] op_fldi0 op_end_bf;
    op_fadd op_store_disp_l op_fadd op_load_disp_l op_fadd op_fadd op_fadd op_fadd;
    op_fadd_chop op_dt op_fstore_pre32[0 4] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_store_b[2 0] op_end_bf;
    op_fadd_chop op_end_indirect;
    op_fadd_chop op_fadd_chop;
    op_fadd_chop op_fadd_chop op_fadd_chop;
    op_fadd_chop op_fadd_chop op_fadd_chop op_dt op_fstore_pre32[0 4] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_end_bf;
    op_fadd_chop op_fcmp_gt op_fadd_chop;
    op_fadd_chop op_fldi0 op_dt;
    op_fadd_chop op_fldi1;
    op_fadd_chop op_fldi1 op_fmul_chop op_fload_post64 op_add_imm op_fstore_pre64;
    op_fadd_chop op_fstore_idx32[0 2] op_mov_imm op_fload_idx32;
    op_fadd_chop op_ftrc[2 0] op_sts_fpul;
    op_fadd_chop op_mov_imm;
    op_fadd_chop op_mov_imm op_mov_imm;
    op_fadd_chop op_save_t op_fcmp_gt op_end_saved_bt;
    op_fadd_chop op_tst op_fldi0;
    op_fadd_chop op_tst op_fldi0 op_end_bt;
    op_fadd_chop op_tst op_fldi0 op_save_t op_cmp_pz op_end_saved_bt;
    op_fcmp_eq op_end_bf;
    op_fcmp_eq op_end_bt;
    op_fcmp_eq op_fload_idx32;
    op_fcmp_eq op_fload_idx32 op_end_bt;
    op_fcmp_gt op_add;
    op_fcmp_gt op_add_imm op_end_bf;
    op_fcmp_gt op_end_bf;
    op_fcmp_gt op_end_bt;
    op_fcmp_gt op_fabs;
    op_fcmp_gt op_fabs op_end_bf;
    op_fcmp_gt op_fadd_chop;
    op_fcmp_gt op_fdiv_chop op_add_imm op_end_bf;
    op_fcmp_gt op_fdiv_chop op_end_bt;
    op_fcmp_gt op_fldi0;
    op_fcmp_gt op_fldi1;
    op_fcmp_gt op_fldi1 op_fmul_chop op_end_bf;
    op_fcmp_gt op_flds op_fipr_chop;
    op_fcmp_gt op_flds op_fipr_chop op_add_imm op_fsts op_end_bf;
    op_fcmp_gt op_fload32 op_fmul op_fmul;
    op_fcmp_gt op_fload32 op_fmul op_fmul op_end_bf;
    op_fcmp_gt op_fload_post32 op_end_bt;
    op_fcmp_gt op_fload_post32 op_fmul;
    op_fcmp_gt op_fload_post32 op_fmul op_fstore_pre32 op_end_bt;
    op_fcmp_gt op_fload_post32 op_fmul op_fsub[2 0] op_end_bf;
    op_fcmp_gt op_save_t op_fcmp_gt op_end_saved_bf;
    op_fcmp_gt op_save_t op_fcmp_gt op_end_saved_bt;
    op_fcmp_gt op_shll16 op_or[2 0];
    op_fcmp_gt op_store_pre_l;
    op_fcmp_gt op_sts_fpul;
    op_fdiv op_add_imm op_fcmp_gt op_flds op_fipr;
    op_fdiv_chop op_add_imm op_end_bf;
    op_fdiv_chop op_end_bf;
    op_fdiv_chop op_end_bt;
    op_fipr op_fmov32;
    op_fipr op_fmov32 op_fsqrt[2 0];
    op_fipr op_fmov32 op_fsqrt[2 0] op_end_rts;
    op_fipr op_tst_imm op_load_post_l op_fldi1 op_end_bf;
    op_fipr_chop op_fmov32 op_end_bf;
    op_fipr_chop op_load_disp_l op_tst_imm;
    op_fipr_chop op_load_disp_l op_tst_imm op_add_imm op_fldi1 op_fdiv_chop[2 0] op_end_bf;
    op_fipr_chop op_pref op_add_imm op_flds op_sts_fpul;
    op_fldi0 op_cmp_hi op_end_rts;
    op_fldi0 op_dt;
    op_fldi0 op_dt op_fmul op_end_bt;
    op_fldi0 op_dt op_fstore_pre64 op_fsub;
    op_fldi0 op_dt op_load_post_l op_mov op_end_bt;
    op_fldi0 op_dt op_mov op_end_bt;
    op_fldi0 op_fadd_chop[2 0] op_fldi1;
    op_fldi0 op_fadd_chop[2 0] op_fldi1 op_add_imm op_fldi0 op_add_imm op_fload_post64;
    op_fldi0 op_fcmp_eq[0 2] op_end_bf;
    op_fldi0 op_fcmp_eq[0 2] op_end_bt;
    op_fldi0 op_fcmp_gt[0 2];
    op_fldi0 op_fcmp_gt[0 2] op_end_bf;
    op_fldi0 op_fcmp_gt[0 2] op_fload64;
    op_fldi0 op_fcmp_gt[0 2] op_fload64 op_add_imm op_fload_post64 op_end_bf;
    op_fldi0 op_fcmp_gt[0 2] op_fload64 op_end_bf;
    op_fldi0 op_fcmp_gt[0 2] op_fload_post64 op_add_imm;
    op_fldi0 op_fcmp_gt[0 2] op_fload_post64 op_add_imm op_fload64 op_end_bf;
    op_fldi0 op_fcmp_gt[2 0] op_end_bf;
    op_fldi0 op_fldi0;
    op_fldi0 op_fldi0 op_fldi0;
    op_fldi0 op_fldi0 op_fldi0 op_fmov32 op_fmov32;
    op_fldi0 op_fload64 op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0];
    op_fldi0 op_fload64 op_fmul_chop op_fstore_pre64 op_fmul_chop op_fstore_pre64[4 0];
    op_fldi0 op_fload_post64;
    op_fldi0 op_fmul op_fstore_pre64 op_end_bf;
    op_fldi0 op_fstore_pre64 op_fsub;
    op_fldi0 op_fstore_pre64 op_fsub_chop op_pref op_add_imm op_fload_post64 op_fmul_chop op_fstore_pre64;
    op_fldi0 op_fsub;
    op_fldi0 op_fsub op_fipr op_fmov32 op_fsqrt[2 0] op_end_rts;
    op_fldi0 op_fsub op_fload_post32 op_fload_idx32 op_mov_imm op_fsub;
    op_fldi0 op_fsub op_fmov32[0 2] op_fmul[2 0];
    op_fldi0 op_fsub_chop;
    op_fldi0 op_mov op_add_imm op_fldi0;
    op_fldi0 op_save_t op_fcmp_gt op_end_saved_bf;
    op_fldi0 op_sts_fpul;
    op_fldi0 op_sts_fpul op_end_bf;
    op_fldi1 op_add_imm;
    op_fldi1 op_add_imm op_load_disp_b op_load_disp_l op_cmp_pl op_extu_b[0 4] op_ftrv op_end_bf;
    op_fldi1 op_end_bf;
    op_fldi1 op_end_bt;
    op_fldi1 op_fcmp_gt[2 0];
    op_fldi1 op_fcmp_gt[2 0] op_mov op_add_imm[2 0] op_pref[2 0] op_end_bf;
    op_fldi1 op_fdiv[2 0];
    op_fldi1 op_fdiv[2 0] op_dt op_load_post_l op_load_post_l op_end_bt;
    op_fldi1 op_fdiv[2 0] op_end_bt;
    op_fldi1 op_fdiv[2 0] op_load_post_l op_fipr op_end_bt;
    op_fldi1 op_fdiv[2 0] op_load_post_l op_load_post_l op_end_bt;
    op_fldi1 op_fdiv_chop[2 0];
    op_fldi1 op_fdiv_chop[2 0] op_end_bt;
    op_fldi1 op_fdiv_chop[2 0] op_fsts op_fcmp_gt;
    op_fldi1 op_fdiv_chop[2 0] op_fsts op_fcmp_gt op_fipr_chop op_fmov32 op_end_bf;
    op_fldi1 op_fneg[2 0];
    op_fldi1 op_fneg[2 0] op_fcmp_gt[2 0] op_end_bf;
    op_fldi1 op_fstore_idx32 op_mov_imm;
    op_fldi1 op_fstore_idx32 op_mov_imm op_fabs op_fstore_idx32[0 2] op_mov_imm op_fstore32 op_load_l[0 4];
    op_fldi1 op_ftrv op_fschg op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_fldi1 op_lds_fpul op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2];
    op_fldi1 op_mov_imm op_fmov32[0 4];
    op_fldi1 op_mov_imm op_fmov32[0 4] op_fsub[2 0];
    op_fldi1 op_mov_imm op_fmov32[0 4] op_fsub[2 0] op_tst[0 6] op_fdiv[0 4];
    op_flds op_dt;
    op_flds op_fipr;
    op_flds op_fipr op_fldi1 op_fdiv[2 0] op_end_bt;
    op_flds op_fipr_chop;
    op_flds op_fipr_chop op_pref op_fsts op_end_bf;
    op_flds op_fmov32 op_fsts;
    op_flds op_fmov32 op_fsts op_flds op_fmov32 op_fsts;
    op_flds op_fmov32 op_fsts op_flds op_fmov32 op_fsts op_frchg op_end_rts;
    op_flds op_sts_fpul;
    op_fload32 op_add_imm;
    op_fload32 op_add_imm op_lds_l_pr[2 0] op_end_rts;
    op_fload32 op_end_bt;
    op_fload32 op_fload32;
    op_fload32 op_fload32 op_fsub;
    op_fload32 op_fload_idx32;
    op_fload32 op_fload_idx32 op_mov_imm;
    op_fload32 op_float;
    op_fload32 op_fmov32;
    op_fload32 op_fmov32 op_fmul;
    op_fload32 op_fmul op_fmul;
    op_fload32 op_fmul[0 2] op_ftrc[2 0] op_sts_fpul;
    op_fload32 op_fmul[0 2] op_ftrc[2 0] op_sts_fpul op_end_rts;
    op_fload32 op_fmul[2 0];
    op_fload32 op_fmul[2 0] op_fneg op_fmul[0 2] op_fstore_pre32 op_fsub op_fload_post32;
    op_fload32 op_fstore32[0 2] op_load_l op_add_imm[2 0] op_store_l[0 2] op_store_l[4 0] op_load_l;
    op_fload32 op_mov;
    op_fload32 op_mov_imm;
    op_fload32 op_mov_imm op_fload32;
    op_fload32 op_mov_imm op_fload32[0 2];
    op_fload32 op_mov_imm op_fload32[0 2] op_mov_imm;
    op_fload32 op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2];
    op_fload32 op_mov_imm op_fload_idx32;
    op_fload32 op_mov_imm op_fmov32;
    op_fload32 op_mov_imm op_fmov32 op_fmul[2 0] op_fmov32 op_fmul[2 0];
    op_fload32 op_mov_imm op_fstore32[0 4] op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_l;
    op_fload64 op_add;
    op_fload64 op_add_imm;
    op_fload64 op_add_imm op_fldi1;
    op_fload64 op_end_bf;
    op_fload64 op_fload64;
    op_fload64 op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0];
    op_fload64 op_fmul_chop op_fstore_pre64 op_fmul_chop op_fstore_pre64[4 0];
    op_fload64 op_fschg op_fsub_chop op_fsub_chop;
    op_fload64 op_fsub op_fload_post64 op_fsub op_fload_post64[0 5];
    op_fload64 op_mov;
    op_fload64 op_mov op_fldi0 op_fmul op_fstore_pre64 op_end_bf;
    op_fload_idx32 op_add_imm;
    op_fload_idx32 op_add_imm op_fmul[4 0] op_fstore_idx32[0 2];
    op_fload_idx32 op_end_jsr;
    op_fload_idx32 op_fload32;
    op_fload_idx32 op_fload32 op_fadd_chop[0 2];
    op_fload_idx32 op_fmul[2 0] op_fstore_idx32[0 2];
    op_fload_idx32 op_fmul[2 0] op_fstore_idx32[0 2] op_cmp_hs op_end_bf;
    op_fload_idx32 op_fschg;
    op_fload_idx32 op_mov;
    op_fload_idx32 op_mov op_fmov32 op_fmov32;
    op_fload_idx32 op_mov_imm;
    op_fload_idx32 op_mov_imm op_fload32;
    op_fload_idx32 op_mov_imm op_fload32 op_fstore_idx32 op_mov_imm op_fmov32 op_fmul_chop[2 0];
    op_fload_idx32 op_mov_imm op_fload_idx32;
    op_fload_idx32 op_mov_imm op_fload_idx32 op_fsub_chop[2 0] op_fmul_chop[0 2] op_fsub_chop[0 2];
    op_fload_idx32 op_mov_imm op_fload_idx32 op_fsub_chop[2 0] op_fmul_chop[0 2] op_fsub_chop[0 2] op_fmov32 op_fmul_chop[2 0];
    op_fload_idx32 op_mov_imm op_fload_idx32 op_mov_imm;
    op_fload_idx32 op_mov_imm op_fmov32;
    op_fload_idx32 op_mov_imm op_fstore32[0 4] op_fstore32[0 6];
    op_fload_idx32 op_mov_imm op_fstore_idx32[0 4];
    op_fload_idx32 op_mov_imm op_fsub;
    op_fload_idx32 op_mov_imm op_fsub[0 4] op_fmov32 op_fmac[2 0];
    op_fload_idx32 op_mov_imm op_mov_imm;
    op_fload_idx32 op_save_reg op_fadd_chop[4 0] op_end_indirect;
    op_fload_post32 op_add_imm;
    op_fload_post32 op_and_imm op_mov_imm op_shll2;
    op_fload_post32 op_dt op_fstore32[0 4] op_add_imm op_end_bf;
    op_fload_post32 op_end_bf;
    op_fload_post32 op_end_bt;
    op_fload_post32 op_end_chain;
    op_fload_post32 op_flds;
    op_fload_post32 op_fload_idx32 op_add_imm;
    op_fload_post32 op_fload_idx32 op_mov_imm op_fsub;
    op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32 op_fload_post32 op_fsub op_fload32 op_fload32[0 7] op_fsub;
    op_fload_post32 op_fload_post32[0 3];
    op_fload_post32 op_fload_post32[0 3] op_fldi1;
    op_fload_post32 op_fload_post32[0 3] op_fldi1 op_fcmp_gt op_fdiv_chop[4 0] op_end_bt;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3];
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fldi0;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fldi0 op_add_imm[5 0];
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fldi1;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fldi1 op_load_post_l[0 5] op_ftrv_chop op_tst;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_add_imm op_ftrv_chop op_tst[0 4] op_end_bf;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_end_rts;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_load_l[0 3] op_fload_post32;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_load_w[0 3] op_fload_post32 op_flds;
    op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_load_w[0 3] op_fload_post32 op_flds op_cmp_pz op_end_bf;
    op_fload_post32 op_fload_post32[0 3] op_fmov32;
    op_fload_post32 op_fload_post32[0 3] op_ftrv_chop;
    op_fload_post32 op_fload_post32[0 3] op_ftrv_chop op_fload_post32[0 5];
    op_fload_post32 op_fload_post32[0 3] op_ftrv_chop op_fload_post32[0 5] op_fldi0 op_mov[0 5] op_add_imm op_fldi0;
    op_fload_post32 op_fload_post32[0 3] op_ftrv_chop op_fload_post32[0 5] op_fload_post32[0 3] op_fmov32;
    op_fload_post32 op_fmul;
    op_fload_post32 op_fmul_chop;
    op_fload_post32 op_load_post_l[0 3];
    op_fload_post32 op_load_post_l[0 3] op_fload_post32 op_end_chain;
    op_fload_post32 op_load_post_l[0 3] op_or[2 0] op_fload_post32 op_end_bf;
    op_fload_post32 op_mov_imm;
    op_fload_post32 op_mov_imm op_add_imm;
    op_fload_post32 op_mov_imm op_fldi0 op_fsub op_fload_post32 op_fload_idx32 op_mov_imm op_fsub;
    op_fload_post32 op_or op_fldi1 op_fcmp_gt[2 0] op_mov op_add_imm[2 0] op_pref[2 0] op_end_bf;
    op_fload_post32 op_save_t op_fcmp_gt op_end_saved_bf;
    op_fload_post32 op_shlr8;
    op_fload_post32 op_store_disp_l op_fload_post32[0 5] op_fload_post32[0 3];
    op_fload_post64 op_add_imm;
    op_fload_post64 op_add_imm op_fstore_pre64;
    op_fload_post64 op_add_imm op_fstore_pre64 op_fsub op_fstore_pre64[4 0];
    op_fload_post64 op_add_imm op_fstore_pre64 op_ftrv op_fstore_pre64[4 0] op_store_l[2 0] op_mov[0 4];
    op_fload_post64 op_add_imm op_ftrv op_fstore_pre64;
    op_fload_post64 op_add_imm op_pref[2 0] op_fload64 op_add_imm op_fldi1;
    op_fload_post64 op_dt op_fstore64 op_add_imm op_end_bf;
    op_fload_post64 op_fldi0 op_fadd_chop[2 0] op_fldi1 op_add_imm op_fldi0 op_add_imm op_fload_post64;
    op_fload_post64 op_fload64[0 3] op_mov[0 5];
    op_fload_post64 op_fload_post64[0 3];
    op_fload_post64 op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3];
    op_fload_post64 op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3] op_fload_post64[0 3];
    op_fload_post64 op_fstore_pre64 op_fload_post64 op_add_imm op_ftrv op_fstore_pre64;
    op_fload_post64 op_mov op_fldi0;
    op_fload_post64 op_mov op_fload_post64;
    op_fload_post64 op_mov op_fload_post64 op_fadd op_fldi1 op_fldi0 op_fload_post64[0 9] op_ftrv;
    op_fload_post64 op_pref op_end_chain;
    op_float op_fmov32 op_fmul[0 2];
    op_float op_fsub[2 0];
    op_float op_fsub[2 0] op_fmov32 op_fdiv[2 0] op_end_bt;
    op_float_chop op_fmov32;
    op_fmac op_add_imm op_fstore32[0 4] op_fstore32 op_tst[6 6] op_add_imm op_add_imm op_end_bf;
    op_fmac op_fload64;
    op_fmac op_fload64 op_fload_post64 op_add_imm op_fstore_pre64 op_fsub op_fstore_pre64[4 0];
    op_fmac op_fmov32 op_mov_imm op_fmov32 op_ftrc[2 0];
    op_fmac op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm op_fload_idx32;
    op_fmac op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm op_fload_idx32 op_fmac[0 2];
    op_fmac op_shll2 op_fload_idx32[0 2] op_mov[0 4] op_fmov32 op_fmov32;
    op_fmac_chop op_fmov32 op_fmac_chop;
    op_fmac_chop op_fmov32 op_mov_imm op_fmov32 op_ftrc[2 0];
    op_fmac_chop op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm op_fload_idx32;
    op_fmac_chop op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm op_fload_idx32 op_fmac_chop[0 2];
    op_fmac_chop op_shll2 op_fload_idx32[0 2] op_mov[0 4] op_fmov32 op_fmov32;
    op_fmov32 op_add_imm;
    op_fmov32 op_add_imm op_end_rts;
    op_fmov32 op_end_bf;
    op_fmov32 op_end_chain;
    op_fmov32 op_end_jsr;
    op_fmov32 op_end_rts;
    op_fmov32 op_fabs[2 0];
    op_fmov32 op_fabs[2 0] op_fadd_chop op_fcmp_gt op_fadd_chop;
    op_fmov32 op_fadd[2 0];
    op_fmov32 op_fadd_chop[2 0];
    op_fmov32 op_fadd_chop[2 0] op_fldi0 op_fcmp_gt[0 2] op_end_bf;
    op_fmov32 op_fcmp_gt[0 2] op_end_bf;
    op_fmov32 op_fdiv[2 0];
    op_fmov32 op_fdiv[2 0] op_end_bf;
    op_fmov32 op_fdiv[2 0] op_end_bt;
    op_fmov32 op_fdiv[2 0] op_fadd[2 0] op_ftrc[2 0] op_sts_fpul;
    op_fmov32 op_fdiv[2 0] op_fmov32[0 2] op_fdiv[2 0] op_fadd[2 0] op_ftrc[2 0] op_sts_fpul;
    op_fmov32 op_fdiv_chop[2 0];
    op_fmov32 op_fdiv_chop[2 0] op_end_bt;
    op_fmov32 op_fload_idx32;
    op_fmov32 op_fload_idx32 op_fmac_chop op_fmov32 op_fmac_chop;
    op_fmov32 op_fmac;
    op_fmov32 op_fmac_chop;
    op_fmov32 op_fmov32;
    op_fmov32 op_fmov32 op_fadd_chop[2 0];
    op_fmov32 op_fmov32 op_fadd_chop[2 0] op_fmov32 op_fmul_chop[2 0] op_fmac_chop[2 0] op_fmov32 op_fmac_chop;
    op_fmov32 op_fmul[0 2];
    op_fmov32 op_fmul[2 0];
    op_fmov32 op_fmul[2 0] op_fmov32 op_fmac;
    op_fmov32 op_fmul[2 0] op_fmov32 op_fmac op_fmov32 op_fdiv[2 0] op_end_bf;
    op_fmov32 op_fmul[2 0] op_fmov32 op_fmul[2 0];
    op_fmov32 op_fmul[2 0] op_fmov32 op_sts_fpul;
    op_fmov32 op_fmul[2 0] op_load_post_b op_fmov32 op_mov_imm op_extu_b;
    op_fmov32 op_fmul_chop;
    op_fmov32 op_fmul_chop op_fmul_chop op_fadd_chop op_fadd_chop op_fstore_pre32 op_fstore_pre32[2 4] op_fstore_pre32[2 0];
    op_fmov32 op_fmul_chop[2 0];
    op_fmov32 op_fmul_chop[2 0] op_fmac_chop[2 0] op_fmov32 op_fmac_chop;
    op_fmov32 op_fmul_chop[2 0] op_fmov32 op_fmac_chop;
    op_fmov32 op_fmul_chop[2 0] op_fmov32 op_sts_fpul;
    op_fmov32 op_fmul_chop[2 0] op_load_post_b op_fmov32 op_mov_imm op_extu_b;
    op_fmov32 op_fneg[2 0];
    op_fmov32 op_fsts;
    op_fmov32 op_fsub[2 0];
    op_fmov32 op_ftrc[2 0];
    op_fmov32 op_ftrc[2 0] op_fmov32 op_sts_fpul;
    op_fmov32 op_ftrc[2 0] op_fmov32 op_sts_fpul op_shlr16[2 0] op_add_imm;
    op_fmov32 op_ftrv op_fldi0;
    op_fmov32 op_mov_imm;
    op_fmov32 op_mov_imm op_extu_b;
    op_fmov32 op_mov_imm op_fmov32 op_ftrc[2 0];
    op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm;
    op_fmov32 op_shlr16 op_store_w[0 2] op_add_imm op_fload_idx32;
    op_fmov32 op_sts_fpul;
    op_fmov64 op_fmov64;
    op_fmov64 op_fmov64 op_end_chain;
    op_fmov64 op_fmov64 op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_fmul op_add;
    op_fmul op_add_imm;
    op_fmul op_add_imm op_fmul op_fstore_pre64 op_fstore_pre64[2 0];
    op_fmul op_end_bt;
    op_fmul op_fcmp_gt[2 0];
    op_fmul op_fcmp_gt[2 0] op_end_chain;
    op_fmul op_fdiv[2 0];
    op_fmul op_fload_post32 op_fmul;
    op_fmul op_fload_post64;
    op_fmul op_fload_post64 op_fadd op_fldi1 op_fmul op_add_imm op_fstore_pre64;
    op_fmul op_fmov32;
    op_fmul op_fmov32 op_fneg;
    op_fmul op_fmov32 op_fneg op_fsub[2 0] op_fmac[0 2];
    op_fmul op_fmul;
    op_fmul op_fmul op_fmul op_fmul;
    op_fmul op_fstore_idx32[0 2];
    op_fmul op_fstore_pre32;
    op_fmul op_fstore_pre64;
    op_fmul op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_fmul op_fstore_pre64 op_add_imm op_fstore_pre64 op_fmul op_store_l[4 0] op_pref[6 0] op_mov;
    op_fmul op_fstore_pre64 op_end_bf;
    op_fmul op_fstore_pre64 op_fadd op_fldi1 op_fmul;
    op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0];
    op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0] op_add_imm op_fstore_pre64;
    op_fmul op_fstore_pre64 op_fstore_pre64[2 0];
    op_fmul op_ftrc[2 0] op_sts_fpul;
    op_fmul op_mov_imm;
    op_fmul op_shll16 op_load_idx_l op_end_bt;
    op_fmul op_store_l;
    op_fmul op_store_l op_pref op_mov;
    op_fmul_chop op_end_bf;
    op_fmul_chop op_fadd_chop;
    op_fmul_chop op_fadd_chop op_fadd_chop;
    op_fmul_chop op_fadd_chop op_fadd_chop op_fstore_pre32 op_fstore_pre32[2 4] op_fstore_pre32[2 0];
    op_fmul_chop op_fadd_chop op_fmul_chop;
    op_fmul_chop op_fadd_chop op_fmul_chop op_fadd_chop op_fmul_chop op_fmov32[0 2] op_fdiv_chop[2 0] op_end_bt;
    op_fmul_chop op_fadd_chop op_fmul_chop op_fmov32[0 2] op_fdiv_chop[2 0] op_end_bt;
    op_fmul_chop op_fdiv_chop[2 0];
    op_fmul_chop op_fload_post32 op_fmul_chop;
    op_fmul_chop op_fload_post64 op_add_imm op_fstore_pre64;
    op_fmul_chop op_fmul_chop;
    op_fmul_chop op_fmul_chop op_fcmp_gt[2 0] op_end_bf;
    op_fmul_chop op_fmul_chop op_fmul_chop;
    op_fmul_chop op_fmul_chop op_fmul_chop op_fmov32 op_fabs[2 0] op_fadd_chop op_fcmp_gt op_fadd_chop;
    op_fmul_chop op_fmul_chop op_fmul_chop op_fmul_chop;
    op_fmul_chop op_fstore_pre64;
    op_fmul_chop op_fstore_pre64 op_fmul_chop op_fstore_pre64[4 0];
    op_fmul_chop op_fsub_chop[0 2];
    op_fmul_chop op_mov_imm;
    op_fmul_chop op_shll16 op_load_idx_l op_end_bt;
    op_fneg op_fadd[0 2] op_fldi0 op_fcmp_eq[0 2] op_end_bt;
    op_fneg op_fmul;
    op_fneg op_fmul op_mov op_add_imm[2 0] op_fload_idx32 op_fload32[0 4];
    op_fneg op_fmul[0 2] op_fstore_pre32;
    op_fneg op_fmul[0 2] op_fstore_pre32 op_fsub op_fload_post32;
    op_frchg op_end_rts;
    op_frchg op_flds op_fmov32 op_fsts op_flds op_fmov32 op_fsts;
    op_frchg op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_end_rts;
    op_frchg op_fschg;
    op_frchg op_mov op_end_rts;
    op_fschg op_add_imm;
    op_fschg op_end_bt;
    op_fschg op_end_rts;
    op_fschg op_fload_idx32 op_fschg;
    op_fschg op_fload_idx32 op_fschg op_end_chain;
    op_fschg op_fload_post64 op_fload_post64[0 3];
    op_fschg op_fload_post64 op_fload_post64[0 3] op_add_imm op_end_bf;
    op_fschg op_frchg op_end_rts;
    op_fschg op_fstore32 op_fadd op_fstore_idx32;
    op_fschg op_fstore_pre64 op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fschg op_add_imm[4 0];
    op_fschg op_fsub_chop op_fsub_chop;
    op_fschg op_load_l;
    op_fschg op_load_l op_and[2 0] op_shld[2 0];
    op_fschg op_load_w op_add_imm;
    op_fschg op_load_w op_add_imm op_cmp_ge op_sub op_end_bt;
    op_fschg op_pref op_add_imm op_end_rts;
    op_fschg op_shld;
    op_fstore32 op_add_imm;
    op_fstore32 op_cmp_pl op_pref op_add_imm op_end_bt;
    op_fstore32 op_end_bf;
    op_fstore32 op_end_bt;
    op_fstore32 op_fadd op_fstore_idx32;
    op_fstore32 op_fload32;
    op_fstore32 op_fload32 op_mov_imm op_fload32;
    op_fstore32 op_fload_idx32;
    op_fstore32 op_fload_idx32 op_mov_imm;
    op_fstore32 op_fstore32;
    op_fstore32 op_fstore_idx32 op_mov_imm;
    op_fstore32 op_load_l;
    op_fstore32 op_load_l op_add_imm[2 0] op_store_l[0 2];
    op_fstore32 op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_disp_l op_add[0 2];
    op_fstore32 op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_l;
    op_fstore32 op_load_l op_add_imm[2 0] op_store_l[0 2] op_store_l[4 0] op_load_l;
    op_fstore32 op_load_l op_mov op_shll2[2 0];
    op_fstore32 op_mov;
    op_fstore64 op_add_imm op_end_bf;
    op_fstore_idx32 op_add_imm;
    op_fstore_idx32 op_add_imm op_end_bt;
    op_fstore_idx32 op_dt op_fstore_idx32 op_fschg op_fload_post64 op_fload_post64[0 3] op_add_imm op_end_bf;
    op_fstore_idx32 op_end_bf;
    op_fstore_idx32 op_end_chain;
    op_fstore_idx32 op_fload32;
    op_fstore_idx32 op_fstore_idx32 op_mov_imm op_fload_idx32;
    op_fstore_idx32 op_load_disp_l;
    op_fstore_idx32 op_load_l;
    op_fstore_idx32 op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_load_l;
    op_fstore_idx32 op_mov op_end_jsr;
    op_fstore_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fload_idx32;
    op_fstore_idx32 op_mov_imm op_fload_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fload_idx32 op_mov_imm op_fload_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fload_idx32 op_mov_imm op_fstore_idx32[0 4] op_mov_imm op_fload_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fload_idx32 op_mov_imm op_fsub_chop;
    op_fstore_idx32 op_mov_imm op_fload_idx32 op_mov_imm op_fsub_chop[4 0] op_fsub_chop op_fmul_chop;
    op_fstore_idx32 op_mov_imm op_fmov32 op_fmul_chop[2 0];
    op_fstore_idx32 op_mov_imm op_fstore32 op_load_l[0 4];
    op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm op_fstore_idx32;
    op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm op_fstore_idx32 op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3];
    op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_load_idx_l;
    op_fstore_idx32 op_shlr2;
    op_fstore_idx32 op_tst op_end_bf;
    op_fstore_pre32 op_end_bt;
    op_fstore_pre32 op_fload32;
    op_fstore_pre32 op_fload32 op_fstore_pre32[4 0] op_fstore_pre32[2 0];
    op_fstore_pre32 op_fload_idx32 op_mov_imm;
    op_fstore_pre32 op_fload_idx32 op_mov_imm op_fstore_pre32[0 4] op_fload_idx32 op_mov_imm;
    op_fstore_pre32 op_fstore_pre32[2 0];
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_dt op_store_b op_add_imm op_end_bf;
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fschg;
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0];
    op_fstore_pre32 op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_sts_l_pr[2 0] op_add_imm[2 0];
    op_fstore_pre32 op_sts_l_pr[2 0];
    op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_fstore_pre64 op_add_imm op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_fstore_pre64 op_add_imm op_fstore_pre64 op_add_imm op_fstore_pre64 op_store_disp_l op_end_bf;
    op_fstore_pre64 op_add_imm op_fstore_pre64 op_fschg;
    op_fstore_pre64 op_dt op_fstore_pre64;
    op_fstore_pre64 op_dt op_fstore_pre64 op_fschg op_end_bt;
    op_fstore_pre64 op_exts_w;
    op_fstore_pre64 op_exts_w op_fstore_pre64;
    op_fstore_pre64 op_exts_w op_fstore_pre64 op_cmp_gt op_fstore_pre64[4 0] op_movt;
    op_fstore_pre64 op_fload_post64 op_add_imm op_ftrv op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64[2 0];
    op_fstore_pre64 op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0];
    op_fstore_pre64 op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fschg op_add_imm[4 0];
    op_fstore_pre64 op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0] op_fstore_pre64[2 0];
    op_fstore_pre64 op_fsub;
    op_fstore_pre64 op_fsub_chop;
    op_fstore_pre64 op_fsub_chop op_pref op_add_imm op_fload_post64 op_fmul_chop op_fstore_pre64;
    op_fstore_pre64 op_movt;
    op_fsts op_add_imm op_fload_post64;
    op_fsts op_add_imm op_fload_post64 op_fstore_pre64 op_add_imm op_fstore_pre64 op_fschg;
    op_fsts op_end_bf;
    op_fsts op_end_bt;
    op_fsts op_fcmp_gt;
    op_fsub op_and op_mov_imm;
    op_fsub op_and op_mov_imm op_fsub[6 0] op_end_bf;
    op_fsub op_end_bf;
    op_fsub op_fload32 op_fload32 op_fsub;
    op_fsub op_fload_post32;
    op_fsub op_fload_post32 op_fcmp_gt op_fload_post32[0 5] op_fmul op_fsub[2 0] op_end_bf;
    op_fsub op_fload_post64;
    op_fsub op_fload_post64 op_fsub op_fload_post64[0 5];
    op_fsub op_fmac[0 2];
    op_fsub op_fmac[0 2] op_fstore_idx32[0 2] op_tst op_end_bf;
    op_fsub op_fmov32;
    op_fsub op_fmov32 op_fdiv[2 0];
    op_fsub op_fmov32 op_fdiv[2 0] op_cmp_ge op_end_bt;
    op_fsub op_fmov32 op_fmac[2 0];
    op_fsub op_fstore_idx32;
    op_fsub op_fstore_idx32 op_fsub op_fstore_idx32;
    op_fsub op_fstore_idx32 op_fsub op_fstore_idx32 op_fsub op_fstore_idx32 op_fsub op_fstore_idx32;
    op_fsub op_fstore_pre64;
    op_fsub op_fstore_pre64 op_ftrv;
    op_fsub op_fstore_pre64 op_ftrv op_store_l[4 0] op_mov[0 6] op_pref op_add_imm op_end_chain;
    op_fsub op_fsub;
    op_fsub op_fsub op_fload64 op_fsub op_fload_post64 op_fsub op_fload_post64[0 5];
    op_fsub op_load_post_l op_mov;
    op_fsub op_store_pre_l op_mov_imm op_fcmp_gt[0 6] op_fload_post32 op_end_bt;
    op_fsub_chop op_end_bf;
    op_fsub_chop op_fmov32 op_fdiv_chop[2 0] op_end_bt;
    op_fsub_chop op_fmul_chop[0 2] op_fsub_chop[0 2];
    op_fsub_chop op_fsub_chop;
    op_fsub_chop op_fsub_chop op_fmul_chop;
    op_fsub_chop op_fsub_chop op_fmul_chop op_fmul_chop op_fcmp_gt[2 0] op_end_bf;
    op_ftrc op_fldi0 op_sts_fpul;
    op_ftrc op_fldi0 op_sts_fpul op_cmp_gt[2 0] op_shll2[4 0] op_end_bf;
    op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_ftrc op_sts_fpul op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_ftrc op_sts_fpul op_sub op_store_w[0 2];
    op_ftrc op_sts_fpul op_lds_fpul[2 0] op_float_chop;
    op_ftrc op_sts_fpul op_lds_fpul[2 0] op_float_chop op_fstore32[0 2] op_load_l;
    op_ftrc op_sts_fpul op_sub op_store_idx_w[0 2];
    op_ftrc op_sts_fpul op_sub op_store_idx_w[0 2] op_ftrc op_sts_fpul op_sub op_store_idx_w[0 2];
    op_ftrv op_add_imm op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_end_rts;
    op_ftrv op_end_bf;
    op_ftrv op_fldi0;
    op_ftrv op_fload_post32;
    op_ftrv op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_ftrv op_fload_post32 op_shll8 op_fload_post32 op_cmp_eq op_mov op_mov_imm;
    op_ftrv op_fload_post64 op_fload_post64[0 3];
    op_ftrv op_fload_post64 op_fload_post64[0 3] op_fmov64 op_fmov64;
    op_ftrv op_fschg;
    op_ftrv op_fschg op_fmov64 op_fmov64 op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_ftrv op_fschg op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_ftrv op_fstore_pre64;
    op_ftrv op_fstore_pre64 op_add_imm op_store_l op_fload64;
    op_ftrv op_fstore_pre64 op_add_imm op_store_l op_fload64 op_pref op_add_imm op_end_chain;
    op_ftrv op_fstore_pre64 op_store_l[2 0] op_mov[0 4];
    op_ftrv op_ftrv;
    op_ftrv op_store_l;
    op_ftrv_chop op_add;
    op_ftrv_chop op_add op_fload_post32[0 2] op_fload_post32[0 3] op_fload_post32[0 3];
    op_ftrv_chop op_add_imm op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_fstore_pre32[2 0] op_end_rts;
    op_ftrv_chop op_fldi0;
    op_ftrv_chop op_fldi0 op_dt op_mov op_end_bt;
    op_ftrv_chop op_fload_post32;
    op_ftrv_chop op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_ftrv_chop op_fload_post32 op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3] op_fadd_chop;
    op_ftrv_chop op_fload_post32 op_shll8 op_fload_post32 op_cmp_eq op_mov op_mov_imm;
    op_ftrv_chop op_fschg;
    op_ftrv_chop op_fschg op_fmov64 op_fmov64 op_fmov64 op_fmov64 op_fschg op_end_rts;
    op_ftrv_chop op_fstore_pre64;
    op_ftrv_chop op_fstore_pre64 op_store_l[2 0] op_mov[0 4];
    op_ftrv_chop op_fstore_pre64 op_store_l[2 0] op_mov[0 4] op_pref op_add_imm op_end_chain;
    op_ftrv_chop op_ftrv_chop;
    op_ftrv_chop op_load_b op_mov_imm op_extu_b op_mov_imm;
    op_ftrv_chop op_tst;
    op_ftrv_chop op_tst op_end_bf;
    op_lds_fpul op_add_imm;
    op_lds_fpul op_add_imm op_cmp_ge[2 0];
    op_lds_fpul op_add_imm op_cmp_ge[2 0] op_float op_fsub[2 0] op_fmov32 op_fdiv[2 0] op_end_bt;
    op_lds_fpul op_add_imm op_cmp_ge[2 0] op_float_chop;
    op_lds_fpul op_add_imm op_cmp_ge[2 0] op_float_chop op_fsub_chop[2 0] op_fmov32 op_fdiv_chop[2 0] op_end_bt;
    op_lds_fpul op_add_imm op_float;
    op_lds_fpul op_add_imm op_float op_fsub[2 0] op_fmov32 op_fdiv[2 0] op_cmp_ge[10 0] op_end_bt;
    op_lds_fpul op_cmp_ge;
    op_lds_fpul op_cmp_ge op_float op_fmov32 op_fmul[0 2];
    op_lds_fpul op_cmp_ge op_float_chop op_fmov32;
    op_lds_fpul op_end_bf;
    op_lds_fpul op_fload32 op_float;
    op_lds_fpul op_fload32 op_float op_fmul op_fcmp_gt[2 0] op_end_chain;
    op_lds_fpul op_float;
    op_lds_fpul op_float op_extu_b op_lds_fpul[2 0] op_shlr8 op_float;
    op_lds_fpul op_float op_fmul[2 0];
    op_lds_fpul op_float op_fmul[2 0] op_fldi0 op_fsub op_fmov32[0 2] op_fmul[2 0];
    op_lds_fpul op_float op_load_disp_l op_shll2 op_fstore_idx32[2 6] op_shlr2[4 0];
    op_lds_fpul op_float op_load_disp_l op_shll2 op_fstore_idx32[2 6] op_shlr2[4 0] op_end_chain;
    op_lds_fpul op_float_chop;
    op_lds_fpul op_float_chop op_fmul_chop[2 0];
    op_lds_fpul op_fsca;
    op_lds_fpul op_fsca op_fldi0 op_fldi0 op_fldi0 op_fmov32 op_fmov32;
    op_lds_fpul op_fsca op_fldi0 op_fldi0 op_fldi0 op_fmov32 op_fmov32 op_fneg;
    op_lds_fpul op_fsca op_fldi0 op_fldi0 op_fldi0 op_fmov32 op_fmov32 op_fneg[2 0];
    op_lds_fpul op_fsts;
    op_lds_fpul op_mov op_shll[2 0];
    op_lds_fpul op_mov_imm;
    op_lds_fpul op_mov_imm op_fadd;
    op_lds_fpul op_mov_imm op_fadd_chop;
    op_lds_fpul op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2];
    op_lds_fpul op_mov_imm op_float;
    op_lds_fpul op_mov_imm op_float op_fload32[0 4] op_fmul[0 2] op_ftrc[2 0] op_sts_fpul op_end_rts;
    op_lds_fpul op_shlr8;
    op_lds_fpul op_shlr8 op_extu_b[0 2];
    op_lds_l_pr op_end_chain;
    op_lds_l_pr op_end_jmp;
    op_lds_l_pr op_end_rts;
    op_lds_l_pr op_load_post_l[0 2] op_end_rts;
    op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_load_post_l op_end_rts;
    op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_load_post_l op_load_post_l;
    op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_lds_l_pr op_mov_imm;
    op_lds_l_pr op_mov_imm op_load_post_l;
    op_lds_l_pr op_mov_imm op_load_post_l op_end_rts;
    op_lds_l_pr op_mov_imm op_load_post_l op_load_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_b op_add;
    op_load_b op_add op_store_b op_sub op_add op_tst op_end_bf;
    op_load_b op_add_imm op_cmp_ge[2 0];
    op_load_b op_cmp_eq_imm op_end_bf;
    op_load_b op_end_bt;
    op_load_b op_extu_b;
    op_load_b op_extu_b[0 2];
    op_load_b op_extu_b[0 2] op_cmp_eq_imm op_end_bf;
    op_load_b op_mov op_add[2 0];
    op_load_b op_mov_imm op_extu_b;
    op_load_b op_mov_imm op_extu_b op_mov_imm;
    op_load_b op_mul_l;
    op_load_b op_mul_l op_load_idx_b[0 4] op_sts_macl op_extu_b;
    op_load_b op_store_disp_b[0 2];
    op_load_b op_tst[2 2] op_end_bf;
    op_load_b op_tst[2 2] op_end_bt;
    op_load_disp_b op_add_imm op_fload_post32 op_mov op_fload_post32 op_add_imm op_end_bf;
    op_load_disp_b op_extu_b[0 2];
    op_load_disp_b op_extu_b[0 2] op_cmp_eq_imm op_end_bt;
    op_load_disp_b op_fstore32 op_cmp_pl[4 0] op_pref op_add_imm op_end_bt;
    op_load_disp_b op_load_disp_l;
    op_load_disp_b op_load_disp_l op_cmp_pl op_extu_b[0 4] op_ftrv op_end_bf;
    op_load_disp_b op_mov_imm op_extu_b;
    op_load_disp_b op_mov_imm op_extu_b op_cmp_eq[2 0] op_end_bt;
    op_load_disp_b op_store_disp_b[0 2];
    op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2];
    op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2];
    op_load_disp_b op_store_disp_b[0 2] op_load_disp_l;
    op_load_disp_b op_tst[2 2] op_end_bf;
    op_load_disp_b op_tst[2 2] op_end_bt;
    op_load_disp_l op_add;
    op_load_disp_l op_add[0 2];
    op_load_disp_l op_add[0 2] op_add_imm op_mov[0 2] op_shll op_add[2 0];
    op_load_disp_l op_add[0 2] op_load_l[0 2];
    op_load_disp_l op_add[0 2] op_store_l[0 2] op_load_disp_l op_add[2 0] op_store_disp_l[0 2] op_end_bf;
    op_load_disp_l op_add_imm;
    op_load_disp_l op_add_imm op_add_imm;
    op_load_disp_l op_add_imm op_cmp_hs[2 0] op_end_bf;
    op_load_disp_l op_add_imm op_load_post_l op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0];
    op_load_disp_l op_add_imm[2 0];
    op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2];
    op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_add_imm[4 0];
    op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_add_imm[4 0] op_fstore32[2 0];
    op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_mov_imm op_load_disp_l;
    op_load_disp_l op_add_imm[2 0] op_store_disp_l[0 2] op_mov_imm op_load_disp_l op_cmp_ge[2 0] op_end_bf;
    op_load_disp_l op_and op_mov_imm;
    op_load_disp_l op_and op_mov_imm op_or op_mov_imm;
    op_load_disp_l op_cmp_eq[2 0] op_end_bf;
    op_load_disp_l op_cmp_eq_imm op_end_bt;
    op_load_disp_l op_cmp_gt[0 2] op_end_bf;
    op_load_disp_l op_end_jsr;
    op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_disp_l op_end_jsr;
    op_load_disp_l op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_disp_l op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_disp_l op_load_disp_l op_store_disp_l op_store_disp_l op_store_disp_l[0 6];
    op_load_disp_l op_load_disp_l op_load_disp_l op_store_disp_l op_store_disp_l op_store_disp_l[0 6] op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_disp_l op_or op_mov;
    op_load_disp_l op_load_l;
    op_load_disp_l op_load_l op_cmp_eq[2 0] op_end_bf;
    op_load_disp_l op_load_l op_load_l;
    op_load_disp_l op_load_l op_load_l op_cmp_eq[2 0] op_end_bt;
    op_load_disp_l op_load_l op_mov op_add_imm op_fstore_pre64[2 0] op_exts_w op_fstore_pre64;
    op_load_disp_l op_load_l op_store_l[2 0] op_load_disp_l op_load_l op_store_disp_l[2 0] op_load_disp_l op_load_l;
    op_load_disp_l op_load_l[0 2];
    op_load_disp_l op_load_l[0 2] op_cmp_pz[2 0] op_end_bf;
    op_load_disp_l op_mov;
    op_load_disp_l op_mov op_shll8[2 0] op_cmp_ge op_shlr2[4 0] op_store_w op_add[0 4] op_end_bt;
    op_load_disp_l op_mov_imm;
    op_load_disp_l op_mov_imm op_and op_mov_imm op_and op_shlr16;
    op_load_disp_l op_mov_imm op_fload_idx32;
    op_load_disp_l op_mov_imm op_load_disp_l;
    op_load_disp_l op_mov_imm op_mov_imm;
    op_load_disp_l op_movt op_mov op_cmp_pz op_mov_imm op_and_imm op_end_bt;
    op_load_disp_l op_shll2;
    op_load_disp_l op_shll2 op_fstore_idx32[2 0] op_shlr2[4 0];
    op_load_disp_l op_shll2 op_load_idx_l[0 2];
    op_load_disp_l op_shll2 op_load_idx_l[0 2] op_extu_b[0 2] op_mov_imm op_cmp_eq[0 2] op_end_bt;
    op_load_disp_l op_store_disp_l op_load_l op_store_disp_l op_store_l[0 4] op_load_post_l op_end_rts;
    op_load_disp_l op_store_disp_l[0 2] op_add_imm;
    op_load_disp_l op_store_disp_l[0 2] op_add_imm op_add_imm op_end_bf;
    op_load_disp_l op_store_disp_l[0 2] op_load_disp_l;
    op_load_disp_l op_store_disp_l[0 2] op_load_l op_load_disp_l[0 2];
    op_load_disp_l op_store_disp_l[0 2] op_load_l op_load_disp_l[0 2] op_store_disp_l[0 2] op_end_rts;
    op_load_disp_l op_tst[2 2] op_end_bf;
    op_load_disp_l op_tst[2 2] op_end_bt;
    op_load_disp_l op_tst_imm;
    op_load_disp_w op_extu_w[0 2];
    op_load_disp_w op_mov[0 2];
    op_load_disp_w op_mov[0 2] op_lds_fpul[2 0] op_float_chop op_fmul_chop[2 0];
    op_load_idx_b op_extu_b op_load_post_b op_add;
    op_load_idx_b op_load_b;
    op_load_idx_b op_load_b op_mov op_load_l op_shll2 op_shll2[2 0];
    op_load_idx_b op_load_idx_b op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0];
    op_load_idx_b op_load_idx_b op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0] op_load_post_w op_load_post_w;
    op_load_idx_b op_store_b op_add_imm;
    op_load_idx_b op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0];
    op_load_idx_b op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0] op_load_post_w;
    op_load_idx_b op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0] op_load_post_w op_load_post_b op_extu_b;
    op_load_idx_b op_sts_macl op_extu_b;
    op_load_idx_l op_add[0 2];
    op_load_idx_l op_add_imm;
    op_load_idx_l op_add_imm op_store_disp_l op_load_l;
    op_load_idx_l op_add_imm op_store_disp_l op_load_l op_load_idx_l[0 2] op_add_imm op_store_disp_l op_load_l;
    op_load_idx_l op_add_imm[2 0] op_store_idx_l[0 2];
    op_load_idx_l op_end_jmp;
    op_load_idx_l op_end_jsr;
    op_load_idx_l op_end_rts;
    op_load_idx_l op_mov_imm;
    op_load_idx_l op_shll op_add[2 0];
    op_load_idx_l op_tst[2 2] op_end_bt;
    op_load_l op_add;
    op_load_l op_add op_load_disp_l[0 2];
    op_load_l op_add op_load_disp_l[0 2] op_cmp_eq[0 2] op_end_bt;
    op_load_l op_add_imm;
    op_load_l op_add_imm op_cmp_hs[2 0] op_end_bf;
    op_load_l op_add_imm op_load_disp_l op_cmp_ge;
    op_load_l op_add_imm op_load_disp_l op_cmp_ge op_load_l op_store_l[0 2] op_load_l;
    op_load_l op_add_imm op_mov_imm op_lds_l_pr op_end_jmp;
    op_load_l op_add_imm[2 0];
    op_load_l op_cmp_eq[0 2] op_end_bf;
    op_load_l op_cmp_eq[2 0] op_end_bf;
    op_load_l op_cmp_eq_imm op_end_bf;
    op_load_l op_cmp_ge[0 2] op_end_bf;
    op_load_l op_cmp_hs[0 2] op_end_bf;
    op_load_l op_end_bf;
    op_load_l op_end_braf;
    op_load_l op_end_bt;
    op_load_l op_end_jsr;
    op_load_l op_fipr_chop op_load_disp_l op_tst_imm op_add_imm op_fldi1 op_fdiv_chop[2 0] op_end_bf;
    op_load_l op_fload_post32;
    op_load_l op_load_disp_l[0 2] op_load_l[0 2] op_cmp_pz[2 0] op_end_bf;
    op_load_l op_load_idx_w;
    op_load_l op_load_l;
    op_load_l op_load_l op_cmp_ge[0 2] op_end_bf;
    op_load_l op_load_l[0 2];
    op_load_l op_load_l[0 2] op_add_imm[2 0] op_store_l[0 2] op_load_disp_l op_load_l[0 2] op_cmp_eq[2 0] op_end_bf;
    op_load_l op_load_l[0 2] op_tst[2 2] op_end_bf;
    op_load_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_l op_mov;
    op_load_l op_mov op_shll2[2 0];
    op_load_l op_mov_imm;
    op_load_l op_mov_imm op_add_imm;
    op_load_l op_mov_imm op_fmov32;
    op_load_l op_mov_imm op_mov;
    op_load_l op_mov_imm op_mov op_load_idx_w[0 2];
    op_load_l op_mov_imm op_mov op_load_idx_w[0 2] op_load_l op_cmp_eq[2 0] op_end_bf;
    op_load_l op_mov_imm op_mov_imm op_add;
    op_load_l op_mov_imm op_mov_imm op_add op_fload_idx32 op_fload32[0 4] op_fadd_chop[0 2];
    op_load_l op_or op_mov_imm;
    op_load_l op_or op_mov_imm op_tst[2 0] op_load_disp_l op_end_bf;
    op_load_l op_set_pr op_end_chain;
    op_load_l op_shll;
    op_load_l op_shll op_add op_add op_mov_imm op_mov_imm op_end_jsr;
    op_load_l op_shll2;
    op_load_l op_shll2 op_shll2[2 0];
    op_load_l op_shll2 op_shll2[2 0] op_load_l;
    op_load_l op_shlr2[2 0] op_cmp_hs[0 2] op_end_bf;
    op_load_l op_store_disp_l;
    op_load_l op_store_disp_l op_fload_post32 op_store_disp_l op_fload_post32[0 5] op_fload_post32[0 3];
    op_load_l op_store_disp_l op_fload_post32 op_store_disp_l op_fload_post32[0 5] op_fload_post32[0 3] op_load_post_l[0 3] op_mov_imm;
    op_load_l op_store_disp_l op_store_l[0 4] op_load_post_l op_end_rts;
    op_load_l op_store_l[0 2] op_load_l;
    op_load_l op_store_l[0 2] op_load_l op_add_imm[2 0] op_store_l[0 2] op_load_disp_l op_add[2 0];
    op_load_l op_tst[2 0] op_end_bf;
    op_load_l op_tst[2 0] op_end_bt;
    op_load_l op_tst[2 2] op_end_bf;
    op_load_l op_tst[2 2] op_end_bt;
    op_load_l op_tst_imm;
    op_load_l op_tst_imm op_fload_post32 op_end_bf;
    op_load_l op_tst_imm op_mov op_add_imm op_end_bf;
    op_load_post_b op_add;
    op_load_post_b op_add_imm;
    op_load_post_b op_addc op_sett op_shar[4 0] op_extu_b op_store_idx_b;
    op_load_post_b op_and;
    op_load_post_b op_dt op_store_b op_add_imm op_end_bf;
    op_load_post_b op_end_bt;
    op_load_post_b op_extu_b;
    op_load_post_b op_extu_b op_load_post_b;
    op_load_post_b op_extu_b op_load_post_b op_addc op_sett op_shar[4 0] op_extu_b op_store_disp_b;
    op_load_post_b op_extu_b[0 2];
    op_load_post_b op_extu_b[0 2] op_mov[0 2] op_shlr2 op_mov op_shlr2;
    op_load_post_b op_fmov32 op_mov_imm op_extu_b;
    op_load_post_b op_load_post_b;
    op_load_post_b op_load_post_b op_extu_b op_load_post_b op_extu_b op_load_post_b op_add;
    op_load_post_b op_load_post_b op_load_post_b op_load_post_b;
    op_load_post_b op_load_post_b op_load_post_b op_load_post_b op_mov_imm op_shld[2 0] op_tst[2 0] op_end_bf;
    op_load_post_b op_mov op_add[2 0];
    op_load_post_b op_mov op_add[2 0] op_load_post_b op_add_imm;
    op_load_post_b op_mov op_mov;
    op_load_post_b op_shar;
    op_load_post_b op_shar op_load_post_b op_add;
    op_load_post_b op_store_b[0 2];
    op_load_post_b op_store_b[0 2] op_add_imm;
    op_load_post_b op_store_b[0 2] op_add_imm op_dt op_save_t op_shlr op_end_saved_bf;
    op_load_post_b op_store_b[0 2] op_add_imm op_shar op_cmp_hs op_end_bf;
    op_load_post_b op_store_b[0 2] op_cmp_hi op_end_bf;
    op_load_post_b op_store_disp_b[0 2];
    op_load_post_b op_store_disp_b[0 2] op_cmp_hi op_add_imm op_end_bt;
    op_load_post_b op_store_disp_b[0 2] op_cmp_hi op_end_bf;
    op_load_post_b op_store_pre_b[0 2];
    op_load_post_b op_tst;
    op_load_post_b op_tst op_store_b[0 4] op_add_imm op_add_imm op_end_bf;
    op_load_post_l op_add_imm;
    op_load_post_l op_add_imm op_fschg op_load_l;
    op_load_post_l op_add_imm op_load_l op_mov_imm op_fmov32;
    op_load_post_l op_add_imm op_tst[2 2];
    op_load_post_l op_add_imm op_tst[2 2] op_store_l op_add_imm op_end_bf;
    op_load_post_l op_and[2 0] op_fsts op_or[4 0] op_lds_fpul[2 0] op_add_imm;
    op_load_post_l op_cmp_hs op_end_bf;
    op_load_post_l op_cmp_pl[2 0] op_mov_imm op_save_t op_cmp_pz op_end_saved_bt;
    op_load_post_l op_cmp_pz op_and op_and op_shld op_shld op_add op_add;
    op_load_post_l op_dt;
    op_load_post_l op_dt op_flds;
    op_load_post_l op_dt op_flds op_fldi1 op_fdiv[2 0] op_load_post_l op_fipr op_end_bt;
    op_load_post_l op_dt op_flds op_fldi1 op_fdiv_chop[2 0];
    op_load_post_l op_dt op_flds op_fldi1 op_fdiv_chop[2 0] op_load_post_l op_fipr_chop op_end_bt;
    op_load_post_l op_dt op_store_l op_add_imm op_end_bf;
    op_load_post_l op_end_bf;
    op_load_post_l op_end_chain;
    op_load_post_l op_end_jmp;
    op_load_post_l op_end_rts;
    op_load_post_l op_fipr;
    op_load_post_l op_fipr op_end_bt;
    op_load_post_l op_fipr_chop;
    op_load_post_l op_fipr_chop op_end_bt;
    op_load_post_l op_flds op_dt;
    op_load_post_l op_flds op_dt op_load_post_l op_fipr;
    op_load_post_l op_flds op_dt op_load_post_l op_fipr op_fldi1 op_fdiv[2 0] op_end_bt;
    op_load_post_l op_flds op_fipr op_fldi1 op_fdiv[2 0] op_end_bt;
    op_load_post_l op_fmul op_fstore_pre64 op_fmul op_fstore_pre64[4 0];
    op_load_post_l op_ftrv_chop op_tst;
    op_load_post_l op_load_l op_add;
    op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_end_bt;
    op_load_post_l op_load_post_l op_end_jmp;
    op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_mov_imm op_add_imm;
    op_load_post_l op_mov;
    op_load_post_l op_mov op_end_bt;
    op_load_post_l op_mov op_mov_imm;
    op_load_post_l op_mov op_mov_imm op_store_l op_mov op_end_jsr;
    op_load_post_l op_mov_imm;
    op_load_post_l op_store_disp_l[0 2] op_load_post_l;
    op_load_post_l op_store_l[0 2];
    op_load_post_l op_store_l[0 2] op_add_imm;
    op_load_post_l op_store_l[0 2] op_add_imm op_cmp_hs[2 0] op_add_imm op_end_bf;
    op_load_post_l op_store_l[0 2] op_cmp_hs op_add_imm op_end_bf;
    op_load_post_l op_store_pre_l[0 2];
    op_load_post_l op_store_pre_l[0 2] op_dt op_end_bf;
    op_load_post_l op_tst_imm op_load_post_l op_add[2 0] op_end_bt;
    op_load_post_w op_add;
    op_load_post_w op_add op_load_idx_b[0 2] op_extu_b op_load_post_b op_add;
    op_load_post_w op_add_imm op_cmp_ge[2 0];
    op_load_post_w op_add_imm op_cmp_ge[2 0] op_store_w op_add_imm op_end_bf;
    op_load_post_w op_dt;
    op_load_post_w op_dt op_store_w op_add_imm op_end_bf;
    op_load_post_w op_fschg op_load_w op_add_imm op_cmp_ge op_sub op_end_bt;
    op_load_post_w op_load_post_w;
    op_load_post_w op_mov op_add_imm op_extu_w;
    op_load_w op_add op_mov;
    op_load_w op_add_imm;
    op_load_w op_extu_w[0 2];
    op_load_w op_extu_w[0 2] op_tst[2 0] op_end_bf;
    op_load_w op_fload_post32 op_flds;
    op_load_w op_lds_fpul[2 0] op_float_chop op_fmul_chop[2 0];
    op_load_w op_lds_fpul[2 0] op_float_chop op_fmul_chop[2 0] op_fstore32[0 2] op_load_l op_mov op_shll2[2 0];
    op_load_w op_shll2 op_add[2 0] op_mov;
    op_mov op_add;
    op_mov op_add[0 2];
    op_mov op_add[0 2] op_shll2[2 0] op_add[2 0];
    op_mov op_add[2 0];
    op_mov op_add[2 0] op_mov;
    op_mov op_add_imm;
    op_mov op_add_imm op_add_imm;
    op_mov op_add_imm op_add_imm op_end_chain;
    op_mov op_add_imm op_extu_w;
    op_mov op_add_imm op_fldi0;
    op_mov op_add_imm op_fstore_pre64[2 0] op_exts_w op_fstore_pre64;
    op_mov op_add_imm op_lds_l_pr[2 0];
    op_mov op_add_imm op_load_post_l op_store_l[0 2] op_add_imm;
    op_mov op_add_imm[2 0];
    op_mov op_add_imm[2 0] op_add[2 0];
    op_mov op_add_imm[2 0] op_add[2 0] op_fload_post32 op_fload_idx32 op_add_imm;
    op_mov op_add_imm[2 0] op_add[2 0] op_fload_post32 op_fload_idx32 op_add_imm op_exts_b[0 2] op_fmul_chop[0 6];
    op_mov op_add_imm[2 0] op_exts_b;
    op_mov op_add_imm[2 0] op_exts_b op_shld op_end_chain;
    op_mov op_add_imm[2 0] op_fload_idx32 op_fload32[0 4];
    op_mov op_add_imm[2 0] op_mov;
    op_mov op_add_imm[2 0] op_mov op_shld[2 0] op_or[0 2] op_shll[2 0] op_end_bf;
    op_mov op_add_imm[2 0] op_mov_imm;
    op_mov op_add_imm[2 0] op_or op_store_l[0 2] op_load_l op_tst[0 2] op_fload32 op_end_bt;
    op_mov op_add_imm[2 0] op_pref op_fsts op_end_bf;
    op_mov op_add_imm[2 0] op_pref[2 0] op_end_bf;
    op_mov op_add_imm[2 0] op_store_disp_l[0 2] op_add_imm;
    op_mov op_add_imm[2 0] op_store_disp_l[0 2] op_add_imm op_cmp_ge[2 0] op_end_bf;
    op_mov op_and;
    op_mov op_and op_cmp_ge[2 0] op_and op_end_bt;
    op_mov op_cmp_eq_imm;
    op_mov op_cmp_eq_imm op_end_bf;
    op_mov op_cmp_eq_imm op_end_bt;
    op_mov op_cmp_eq_imm op_load_post_b op_end_bt;
    op_mov op_cmp_ge;
    op_mov op_cmp_gt[2 0] op_end_bf;
    op_mov op_cmp_hi[2 0] op_end_bt;
    op_mov op_end_bf;
    op_mov op_end_bt;
    op_mov op_end_chain;
    op_mov op_end_jsr;
    op_mov op_end_rts;
    op_mov op_fadd_chop;
    op_mov op_fadd_chop op_add_imm[4 0] op_fcmp_gt[4 0] op_fsub_chop[6 0] op_end_bf;
    op_mov op_fldi0;
    op_mov op_fldi0 op_tst_imm op_add_imm op_end_bf;
    op_mov op_fload_idx32 op_add_imm op_fmul[4 0] op_fstore_idx32[0 2];
    op_mov op_fload_post32;
    op_mov op_fload_post32 op_fcmp_gt op_store_pre_l;
    op_mov op_fload_post64;
    op_mov op_fmov32;
    op_mov op_lds_l_pr op_end_chain;
    op_mov op_load_disp_b;
    op_mov op_load_disp_l op_shll2;
    op_mov op_load_disp_l op_shll2 op_mov op_add;
    op_mov op_load_disp_l op_shll2 op_mov_imm op_load_idx_l;
    op_mov op_load_disp_l op_shll2 op_mov_imm op_load_idx_l op_shad op_tst[0 2] op_end_bf;
    op_mov op_load_disp_l op_shll2 op_shll2 op_add op_load_disp_w[0 2];
    op_mov op_load_disp_l[0 2];
    op_mov op_load_idx_b;
    op_mov op_load_idx_l;
    op_mov op_load_l;
    op_mov op_load_l op_set_pr op_end_chain;
    op_mov op_load_l op_shll2 op_shll2[2 0];
    op_mov op_load_l[0 2] op_tst[2 2] op_end_bt;
    op_mov op_load_post_l op_end_rts;
    op_mov op_load_post_l op_load_post_l op_end_rts;
    op_mov op_mov;
    op_mov op_mov op_add_imm;
    op_mov op_mov op_add_imm op_add_imm;
    op_mov op_mov op_end_jsr;
    op_mov op_mov op_mov;
    op_mov op_mov op_mov op_end_jsr;
    op_mov op_mov op_set_pr op_end_chain;
    op_mov op_mov op_shll2;
    op_mov op_mov op_shll2 op_add;
    op_mov op_mov op_store_idx_l op_end_bt;
    op_mov op_mov[0 2] op_shll2;
    op_mov op_mov[0 2] op_shll2 op_load_l op_shll2;
    op_mov op_mov_imm;
    op_mov op_mov_imm op_add_imm;
    op_mov op_mov_imm op_add_imm op_mov[0 2] op_end_jsr;
    op_mov op_mov_imm op_fcmp_gt op_fload32[0 4] op_fmul op_fmul op_end_bf;
    op_mov op_mov_imm op_fstore32 op_load_l;
    op_mov op_mov_imm op_fstore32 op_load_l op_and[2 0] op_cmp_eq[2 0] op_end_bf;
    op_mov op_mov_imm op_load_post_l;
    op_mov op_mov_imm op_load_post_l op_and_imm op_shld op_mov_imm op_and[0 2];
    op_mov op_mov_imm op_mov;
    op_mov op_mov_imm op_mov op_end_jsr;
    op_mov op_mov_imm op_mov_imm;
    op_mov op_neg op_shad[0 2];
    op_mov op_neg op_shad[0 2] op_tst[2 0] op_add_imm op_end_bt;
    op_mov op_or[2 0] op_or[2 0] op_tst_imm op_end_bf;
    op_mov op_save_t;
    op_mov op_save_t op_shar[4 0];
    op_mov op_save_t op_shar[4 0] op_end_saved_bf;
    op_mov op_save_t op_shll op_end_saved_bt;
    op_mov op_set_pr op_end_chain;
    op_mov op_shar[2 0];
    op_mov op_shll op_add[2 0];
    op_mov op_shll[2 0];
    op_mov op_shll[2 0] op_mov op_add[0 2];
    op_mov op_shll[2 0] op_mov op_add[0 2] op_load_disp_l;
    op_mov op_shll[2 0] op_mov op_add[0 2] op_load_disp_l op_shll2 op_shll[2 0] op_add[2 0];
    op_mov op_shll[2 0] op_mov op_add[0 2] op_mov_imm op_shll2;
    op_mov op_shll[2 0] op_mov op_add[0 2] op_shll2[2 0] op_mov_imm op_shll;
    op_mov op_shll[2 0] op_mov op_add[0 2] op_shll2[2 0] op_mov_imm op_shll op_exts_w[0 2];
    op_mov op_shll2;
    op_mov op_shll2 op_add[2 0];
    op_mov op_shll2[2 0];
    op_mov op_shll2[2 0] op_fload_idx32;
    op_mov op_shll2[2 0] op_load_idx_l;
    op_mov op_shll2[2 0] op_load_l op_mov op_shll2[2 0];
    op_mov op_shll2[2 0] op_mov op_mov op_mov;
    op_mov op_shll2[2 0] op_mov_imm op_shll2;
    op_mov op_shll2[2 0] op_mov_imm op_shll2 op_mov op_add[0 2];
    op_mov op_shll2[2 0] op_shll op_add[2 0];
    op_mov op_shll2[2 0] op_shll op_add[2 0] op_add[2 0];
    op_mov op_shll2[2 0] op_shll2[2 0];
    op_mov op_shll2[2 0] op_shll2[2 0] op_mov op_add[0 2] op_shll2[2 0] op_add[2 0];
    op_mov op_shll2[2 0] op_shll2[2 0] op_mov_imm op_shll2 op_shll[2 0];
    op_mov op_shll2[2 0] op_shll2[2 0] op_mov_imm op_shll2 op_shll[2 0] op_mov op_end_jsr;
    op_mov op_shll2[2 0] op_store_l op_shll;
    op_mov op_shll8;
    op_mov op_shlr16[2 0];
    op_mov op_shlr16[2 0] op_shlr8 op_mov op_add_imm[2 0] op_exts_b op_shld op_end_chain;
    op_mov op_shlr16[2 0] op_shlr8[2 0];
    op_mov op_shlr16[2 0] op_shlr8[2 0] op_mov_imm op_cmp_hi[0 2] op_end_bf;
    op_mov op_shlr16[2 0] op_shlr8[2 0] op_store_l[0 2] op_store_disp_l[0 4] op_add_imm;
    op_mov op_shlr2;
    op_mov op_shlr2 op_mov op_shlr2;
    op_mov op_stc_sr;
    op_mov op_stc_sr op_and op_or_imm op_end_ldc_sr;
    op_mov op_store_disp_b[0 2];
    op_mov op_store_disp_l;
    op_mov op_store_disp_w[0 2];
    op_mov op_sub[2 0];
    op_mov op_sub[2 0] op_cmp_ge[2 0] op_end_bf;
    op_mov op_sub[2 0] op_end_rts;
    op_mov op_tst[2 0] op_end_bf;
    op_mov op_tst[2 0] op_end_bt;
    op_mov op_tst[2 2] op_end_bf;
    op_mov op_tst_imm;
    op_mov_imm op_add;
    op_mov_imm op_add op_add_imm[2 0] op_load_l op_cmp_hi[2 0] op_end_bf;
    op_mov_imm op_add op_mov_imm op_end_jsr;
    op_mov_imm op_add op_shll2[2 0];
    op_mov_imm op_add op_shll2[2 0] op_load_l op_add op_load_disp_l[0 2] op_cmp_eq[0 2] op_end_bt;
    op_mov_imm op_add[0 2];
    op_mov_imm op_add[0 2] op_store_l[2 0] op_mov_imm op_end_rts;
    op_mov_imm op_add[2 0];
    op_mov_imm op_add[2 0] op_load_disp_l[0 2] op_tst[2 2] op_end_bt;
    op_mov_imm op_add_imm;
    op_mov_imm op_add_imm op_add;
    op_mov_imm op_add_imm op_cmp_ge[2 0] op_end_bf;
    op_mov_imm op_add_imm op_end_jsr;
    op_mov_imm op_add_imm op_lds_l_pr[2 0];
    op_mov_imm op_add_imm op_lds_l_pr[2 0] op_load_post_l[0 2] op_load_post_l op_end_rts;
    op_mov_imm op_add_imm op_store_l[0 2] op_add_imm;
    op_mov_imm op_and;
    op_mov_imm op_and op_store_l[0 2] op_add_imm;
    op_mov_imm op_and[0 2];
    op_mov_imm op_and[0 2] op_add op_mov_imm op_cmp_ge[0 2] op_end_bf;
    op_mov_imm op_and[0 2] op_mov_imm op_store_l;
    op_mov_imm op_and_imm;
    op_mov_imm op_cmp_eq[0 2] op_end_bf;
    op_mov_imm op_cmp_eq[0 2] op_end_bt;
    op_mov_imm op_cmp_ge[0 2] op_end_bf;
    op_mov_imm op_cmp_ge[0 2] op_end_bt;
    op_mov_imm op_cmp_gt[0 2] op_end_bf;
    op_mov_imm op_cmp_gt[0 2] op_end_bt;
    op_mov_imm op_cmp_hi[0 2] op_end_bf;
    op_mov_imm op_cmp_hs[0 2] op_end_bf;
    op_mov_imm op_cmp_pl op_end_bt;
    op_mov_imm op_div0u;
    op_mov_imm op_end_bf;
    op_mov_imm op_end_bt;
    op_mov_imm op_end_chain;
    op_mov_imm op_end_jsr;
    op_mov_imm op_end_rts;
    op_mov_imm op_exts_w;
    op_mov_imm op_extu_b;
    op_mov_imm op_extu_w;
    op_mov_imm op_fldi0;
    op_mov_imm op_fldi0 op_fcmp_gt[2 0] op_fabs op_end_bf;
    op_mov_imm op_fload32;
    op_mov_imm op_fload32 op_fmul op_add[6 0];
    op_mov_imm op_fload32[0 2];
    op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2];
    op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2] op_mov_imm op_mov_imm;
    op_mov_imm op_fload32[0 2] op_mov_imm op_fload32[0 2] op_mov_imm op_mov_imm op_fmul op_fdiv[2 0];
    op_mov_imm op_fload_idx32;
    op_mov_imm op_fload_idx32 op_mov_imm;
    op_mov_imm op_fload_idx32 op_mov_imm op_fload_idx32;
    op_mov_imm op_fload_idx32 op_mov_imm op_fload_idx32 op_mov_imm;
    op_mov_imm op_fload_idx32 op_mov_imm op_fstore_idx32[0 4] op_load_disp_l;
    op_mov_imm op_fmov32;
    op_mov_imm op_frchg op_fschg;
    op_mov_imm op_fstore32;
    op_mov_imm op_fstore32 op_fstore_idx32;
    op_mov_imm op_fstore32[2 0];
    op_mov_imm op_fstore_idx32 op_mov_imm;
    op_mov_imm op_fstore_pre64 op_dt op_fstore_pre64 op_fschg op_end_bt;
    op_mov_imm op_lds_fpul op_fload32[0 4] op_float op_fmul op_fcmp_gt[2 0] op_end_chain;
    op_mov_imm op_lds_l_pr;
    op_mov_imm op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_end_jmp;
    op_mov_imm op_load_disp_l;
    op_mov_imm op_load_disp_l op_end_jsr;
    op_mov_imm op_load_disp_l op_load_idx_l;
    op_mov_imm op_load_disp_l op_load_l;
    op_mov_imm op_load_disp_l op_load_l op_cmp_eq[0 2] op_end_bt;
    op_mov_imm op_load_disp_l op_load_l op_load_l op_cmp_eq[2 0] op_end_bt;
    op_mov_imm op_load_idx_b;
    op_mov_imm op_load_idx_b op_tst[2 2] op_end_bt;
    op_mov_imm op_load_idx_l;
    op_mov_imm op_load_idx_l op_mov_imm op_load_disp_l;
    op_mov_imm op_load_idx_l op_store_disp_l[0 2] op_load_disp_l;
    op_mov_imm op_load_idx_l op_store_disp_l[0 2] op_load_l op_load_l[0 2];
    op_mov_imm op_load_idx_l op_tst[2 2] op_end_bf;
    op_mov_imm op_load_idx_l op_tst[2 2] op_end_bt;
    op_mov_imm op_load_idx_l op_tst_imm op_end_bt;
    op_mov_imm op_load_idx_w;
    op_mov_imm op_load_l;
    op_mov_imm op_load_l op_add[0 2] op_add[2 0];
    op_mov_imm op_load_l op_add[0 2] op_add[2 0] op_load_b[0 2] op_tst[2 2] op_end_bt;
    op_mov_imm op_load_l op_cmp_ge[2 0] op_end_bt;
    op_mov_imm op_load_l op_end_bt;
    op_mov_imm op_load_l op_end_jsr;
    op_mov_imm op_load_l op_sts_macl;
    op_mov_imm op_load_l op_sts_macl op_add op_add[2 0] op_end_rts;
    op_mov_imm op_load_l op_sts_macl op_add op_exts_w op_add[0 2] op_end_rts;
    op_mov_imm op_load_l[0 2];
    op_mov_imm op_load_l[0 2] op_cmp_eq_imm op_end_bf;
    op_mov_imm op_load_l[0 2] op_end_rts;
    op_mov_imm op_load_l[0 2] op_load_disp_l op_end_jsr;
    op_mov_imm op_load_l[0 2] op_mov_imm op_load_l[0 2];
    op_mov_imm op_load_l[0 2] op_tst[2 2] op_end_bf;
    op_mov_imm op_load_l[0 2] op_tst[2 2] op_end_bt;
    op_mov_imm op_load_l[0 2] op_tst_imm op_end_bt;
    op_mov_imm op_load_post_l;
    op_mov_imm op_load_post_l op_end_jsr;
    op_mov_imm op_mov;
    op_mov_imm op_mov op_add_imm;
    op_mov_imm op_mov op_add_imm[2 0];
    op_mov_imm op_mov op_add_imm[2 0] op_end_jsr;
    op_mov_imm op_mov op_cmp_ge[2 0] op_end_bf;
    op_mov_imm op_mov op_end_jsr;
    op_mov_imm op_mov op_fload_idx32[0 2] op_mov_imm op_fload_idx32 op_mov_imm;
    op_mov_imm op_mov op_load_l;
    op_mov_imm op_mov op_load_l op_cmp_eq_imm op_end_bf;
    op_mov_imm op_mov op_load_l op_set_pr op_end_chain;
    op_mov_imm op_mov op_mov op_end_jsr;
    op_mov_imm op_mov op_mov op_mov op_end_jsr;
    op_mov_imm op_mov op_mov_imm;
    op_mov_imm op_mov op_mov_imm op_add_imm;
    op_mov_imm op_mov op_shad[2 0];
    op_mov_imm op_mov op_shll;
    op_mov_imm op_mov op_shll2[2 0];
    op_mov_imm op_mov op_shll2[2 0] op_add;
    op_mov_imm op_mov[0 2];
    op_mov_imm op_mov[0 2] op_cmp_hs[2 0] op_end_bt;
    op_mov_imm op_mov_imm;
    op_mov_imm op_mov_imm op_add;
    op_mov_imm op_mov_imm op_end_jsr;
    op_mov_imm op_mov_imm op_fload32;
    op_mov_imm op_mov_imm op_fload32 op_add[4 0] op_fload_idx32 op_add_imm;
    op_mov_imm op_mov_imm op_load_idx_b;
    op_mov_imm op_mov_imm op_load_idx_l;
    op_mov_imm op_mov_imm op_load_idx_l op_end_jsr;
    op_mov_imm op_mov_imm op_load_idx_w;
    op_mov_imm op_mov_imm op_load_l;
    op_mov_imm op_mov_imm op_load_l op_mov_imm op_and;
    op_mov_imm op_mov_imm op_load_l op_mov_imm op_and op_load_l;
    op_mov_imm op_mov_imm op_load_l op_mov_imm op_load_idx_l;
    op_mov_imm op_mov_imm op_load_l op_store_l[0 2] op_end_jsr;
    op_mov_imm op_mov_imm op_load_l op_sub[0 2] op_end_rts;
    op_mov_imm op_mov_imm op_load_l op_tst[2 0] op_end_bf;
    op_mov_imm op_mov_imm op_mov;
    op_mov_imm op_mov_imm op_mov_imm;
    op_mov_imm op_mov_imm op_mov_imm op_add;
    op_mov_imm op_mov_imm op_mov_imm op_fstore32 op_load_l;
    op_mov_imm op_mov_imm op_mov_imm op_load_l;
    op_mov_imm op_mov_imm op_mov_imm op_load_l op_load_l op_mov_imm;
    op_mov_imm op_mov_imm op_mov_imm op_load_l[0 2];
    op_mov_imm op_mov_imm op_mov_imm op_load_l[0 2] op_save_reg op_end_indirect;
    op_mov_imm op_mov_imm op_mov_imm op_mov;
    op_mov_imm op_mov_imm op_mov_imm op_mov op_mov op_mov_imm op_mov_imm;
    op_mov_imm op_mov_imm op_mov_imm op_mov_imm;
    op_mov_imm op_mov_imm op_mov_imm op_mov_imm op_and;
    op_mov_imm op_mov_imm op_mul_l;
    op_mov_imm op_mov_imm op_mul_l op_add[0 4] op_sts_macl;
    op_mov_imm op_mov_imm op_mul_l op_add[0 4] op_sts_macl op_add[0 2] op_load_disp_l[0 2] op_end_rts;
    op_mov_imm op_mov_imm op_muls_w;
    op_mov_imm op_mov_imm op_muls_w op_mov op_shll2[2 0] op_mov op_mov op_mov;
    op_mov_imm op_mov_imm op_store_disp_l op_load_l[0 4];
    op_mov_imm op_pref op_tst[0 4] op_end_bt;
    op_mov_imm op_shld[2 0];
    op_mov_imm op_shld[2 0] op_tst[2 0] op_end_bf;
    op_mov_imm op_shll;
    op_mov_imm op_shll16[2 0] op_shll8[2 0];
    op_mov_imm op_shll2;
    op_mov_imm op_shll2 op_add[2 0];
    op_mov_imm op_shll2 op_add[2 0] op_load_disp_l op_end_jsr;
    op_mov_imm op_shll2 op_load_idx_l[0 2];
    op_mov_imm op_shll2 op_shll[2 0];
    op_mov_imm op_shll2 op_store_l;
    op_mov_imm op_shlr;
    op_mov_imm op_shlr2;
    op_mov_imm op_store_disp_l;
    op_mov_imm op_store_disp_l op_load_l[0 4];
    op_mov_imm op_store_disp_l op_load_l[0 4] op_mov_imm op_mov_imm op_store_disp_l op_load_l[0 4];
    op_mov_imm op_store_idx_l;
    op_mov_imm op_store_idx_w;
    op_mov_imm op_store_l;
    op_mov_imm op_store_l[2 0];
    op_mov_imm op_store_l[2 0] op_end_chain;
    op_mov_imm op_store_l[2 0] op_end_jsr;
    op_mov_imm op_store_l[2 0] op_lds_l_pr op_load_post_l[0 2] op_load_post_l op_load_post_l op_load_post_l;
    op_mov_imm op_store_l[2 0] op_set_pr op_end_chain;
    op_mov_imm op_store_pre_l;
    op_mov_imm op_store_pre_l op_load_l op_tst[2 2] op_end_bt;
    op_mov_imm op_store_pre_l op_mov;
    op_mov_imm op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0];
    op_mov_imm op_sub[2 0];
    op_mov_imm op_tst[0 2] op_end_bt;
    op_mov_imm op_tst[2 0] op_end_bt;
    op_movt op_mov;
    op_movt op_mov op_cmp_pz op_mov_imm op_and_imm op_end_bt;
    op_mul_l op_mov_imm;
    op_mul_l op_mov_imm op_sts_macl;
    op_mul_l op_mov_imm op_sts_macl op_shad[2 0] op_add_imm[2 0] op_tst op_or_imm op_end_bt;
    op_mul_l op_sts_macl;
    op_mulu_w op_sts_macl;
    op_mulu_w op_sts_macl op_shlr8[2 0];
    op_neg op_mov;
    op_neg op_shad[0 2];
    op_not op_load_post_l op_and[2 0] op_fsts op_or[4 0] op_lds_fpul[2 0] op_add_imm;
    op_ocb op_add_imm;
    op_ocb op_add_imm op_dt op_end_bf;
    op_ocb op_dt op_add_imm op_end_bf;
    op_ocb op_end_rts;
    op_or op_end_bf;
    op_or op_end_ldc_sr;
    op_or op_fcmp_gt;
    op_or op_fcmp_gt op_fload_post32 op_load_post_l[0 3] op_or[2 0] op_fload_post32 op_end_bf;
    op_or op_fldi1 op_fcmp_gt[2 0] op_mov op_add_imm[2 0] op_pref[2 0] op_end_bf;
    op_or op_fload_post32 op_end_bf;
    op_or op_lds_fpul[2 0] op_add_imm;
    op_or op_mov;
    op_or op_mov_imm;
    op_or op_mov_imm op_shlr8;
    op_or op_or[2 0];
    op_or op_or[2 0] op_or[2 0] op_store_disp_l[0 2];
    op_or op_or[2 0] op_tst_imm op_end_bf;
    op_or op_store_disp_l[0 2];
    op_or op_store_disp_l[0 2] op_load_disp_l;
    op_or op_store_l[0 2];
    op_or op_store_l[0 2] op_end_rts;
    op_or op_store_l[0 2] op_load_l;
    op_or op_store_l[0 2] op_load_l op_tst[0 2] op_fload32 op_end_bt;
    op_or op_tst_imm op_add_imm op_lds_fpul op_end_bf;
    op_or_imm op_end_bt;
    op_or_imm op_end_ldc_sr;
    op_or_imm op_mov;
    op_or_imm op_mov op_shlr16[2 0] op_shlr8[2 0] op_store_l[0 2] op_store_disp_l[0 4] op_add_imm;
    op_pref op_add_imm;
    op_pref op_add_imm op_add_imm;
    op_pref op_add_imm op_add_imm op_rotcr op_mov op_save_t op_shll op_end_saved_bt;
    op_pref op_add_imm op_end_bf;
    op_pref op_add_imm op_end_bt;
    op_pref op_add_imm op_end_chain;
    op_pref op_add_imm op_end_rts;
    op_pref op_add_imm op_flds op_sts_fpul;
    op_pref op_add_imm op_fload_post64;
    op_pref op_add_imm op_fload_post64 op_fmul op_fstore_pre64 op_fadd op_fldi1 op_fmul;
    op_pref op_add_imm op_fload_post64 op_fmul_chop op_fstore_pre64;
    op_pref op_add_imm op_load_post_l op_flds op_fipr op_fldi1 op_fdiv[2 0] op_end_bt;
    op_pref op_add_imm op_load_post_l op_load_post_l;
    op_pref op_add_imm op_load_post_l op_load_post_l op_flds op_fipr_chop;
    op_pref op_add_imm op_mov op_cmp_ge;
    op_pref op_add_imm op_mov op_cmp_ge op_add_imm[4 0] op_store_l[0 2] op_end_bf;
    op_pref op_cmp_pz;
    op_pref op_cmp_pz op_fadd op_fldi0 op_end_bf;
    op_pref op_dt op_end_bt;
    op_pref op_end_bf;
    op_pref op_end_bt;
    op_pref op_end_chain;
    op_pref op_fcmp_gt op_add;
    op_pref op_fload64 op_add_imm op_fldi1;
    op_pref op_fsts op_end_bf;
    op_pref op_mov;
    op_pref op_mov op_add_imm[2 0];
    op_pref op_mov op_fcmp_gt op_flds op_fipr_chop op_add_imm[8 0] op_fsts op_end_bf;
    op_pref op_mov op_mov_imm op_add_imm op_store_l[0 2] op_add_imm;
    op_pref op_mov op_mov_imm op_add_imm op_store_l[0 2] op_add_imm op_mov[0 2] op_end_rts;
    op_pref op_mov_imm op_add_imm;
    op_pref op_mov_imm op_add_imm op_mov[0 2] op_end_jsr;
    op_pref op_not op_load_post_l op_and[2 0] op_fsts op_or[4 0] op_lds_fpul[2 0] op_add_imm;
    op_pref op_shlr8 op_float op_add_imm op_fldi1 op_fdiv[2 0];
    op_pref op_tst op_end_bt;
    op_rotcl op_addc[2 0] op_mov[0 2] op_load_post_l op_load_post_l op_end_rts;
    op_rotcl op_mov[0 2] op_load_post_l op_end_rts;
    op_rotcr op_end_bf;
    op_rotcr op_mov op_save_t op_shll op_end_saved_bt;
    op_save_reg op_end_indirect;
    op_save_reg op_fadd_chop op_end_indirect;
    op_save_reg op_load_idx_l;
    op_save_reg op_load_idx_l op_end_indirect;
    op_save_rel op_end_indirect;
    op_save_t op_cmp_eq_imm;
    op_save_t op_cmp_pz;
    op_save_t op_cmp_pz op_end_saved_bt;
    op_save_t op_fcmp_gt;
    op_save_t op_fcmp_gt op_end_saved_bf;
    op_save_t op_fcmp_gt op_end_saved_bt;
    op_save_t op_rotcl;
    op_save_t op_rotcl op_end_saved_bt;
    op_save_t op_tst_imm;
    op_save_t op_tst_imm op_end_saved_bf;
    op_set_pr op_end_chain;
    op_sett op_shar;
    op_shad op_add_imm[2 0] op_tst op_or_imm op_end_bt;
    op_shad op_load_post_l;
    op_shad op_or[0 2];
    op_shad op_tst[0 2] op_end_bf;
    op_shar op_cmp_hs op_end_bf;
    op_shar op_div1[2 0];
    op_shar op_fldi0 op_dt op_fmul op_end_bt;
    op_shar op_shar[2 0];
    op_shld op_add_imm op_load_disp_l op_tst op_add op_end_bt;
    op_shld op_and[2 0];
    op_shld op_and[2 0] op_add[2 0];
    op_shld op_and[2 0] op_add[2 0] op_ftrv_chop op_fload_post32[0 4] op_fload_post32[0 3] op_fload_post32[0 3] op_fload_post32[0 3];
    op_shld op_and[2 0] op_ftrv_chop op_add[4 0] op_fload_post32[0 2] op_fload_post32[0 3] op_fload_post32[0 3];
    op_shld op_cmp_pl op_mov_imm;
    op_shld op_cmp_pl op_mov_imm op_fschg op_shld[4 0];
    op_shld op_end_chain;
    op_shld op_or[0 2];
    op_shld op_or[0 2] op_shll[2 0] op_end_bf;
    op_shld op_shld;
    op_shld op_sts_macl;
    op_shll op_add[0 2];
    op_shll op_add[2 0];
    op_shll op_add[2 0] op_end_rts;
    op_shll op_add[2 0] op_mov[0 2];
    op_shll op_add[2 0] op_mov[0 2] op_store_disp_l op_load_l op_load_disp_l op_end_jsr;
    op_shll op_end_bf;
    op_shll op_end_saved_bt;
    op_shll op_load_disp_l op_add;
    op_shll op_load_disp_l op_add op_load_b op_mul_l op_load_idx_b[0 4] op_sts_macl op_extu_b;
    op_shll op_load_idx_w[0 2];
    op_shll op_shll op_add[2 0];
    op_shll op_shll op_add[2 0] op_mov_imm op_add op_mov_imm op_end_jsr;
    op_shll16 op_load_idx_l;
    op_shll16 op_load_idx_l op_end_bt;
    op_shll16 op_or[2 0];
    op_shll16 op_shll8;
    op_shll16 op_shll8 op_or op_or[2 0] op_or[2 0] op_store_disp_l[0 2];
    op_shll16 op_shll8[2 0];
    op_shll16 op_store_disp_l[0 2] op_end_bf;
    op_shll2 op_add;
    op_shll2 op_add op_load_disp_w[0 2];
    op_shll2 op_add[2 0];
    op_shll2 op_add[2 0] op_mov;
    op_shll2 op_end_bf;
    op_shll2 op_end_bt;
    op_shll2 op_exts_b op_shll2;
    op_shll2 op_fload_idx32[0 2] op_mov[0 4] op_fmov32 op_fmov32;
    op_shll2 op_lds_l_pr;
    op_shll2 op_lds_l_pr op_shll2 op_shll2[2 0] op_shll[2 0] op_add[2 0] op_end_rts;
    op_shll2 op_load_idx_l[0 2];
    op_shll2 op_mov op_add_imm[2 0];
    op_shll2 op_mov op_add_imm[2 0] op_add[0 2] op_mov_imm op_fload_idx32 op_fload32;
    op_shll2 op_mov_imm op_shll;
    op_shll2 op_shll[2 0];
    op_shll2 op_shll[2 0] op_add[2 0];
    op_shll2 op_shll2[2 0];
    op_shll2 op_shll2[2 0] op_shll[2 0] op_add[2 0];
    op_shll2 op_shll2[2 0] op_shll[2 0] op_add[2 0] op_end_rts;
    op_shll2 op_shll2[2 0] op_store_disp_l[0 2] op_add[4 0];
    op_shll8 op_cmp_ge;
    op_shll8 op_cmp_ge op_shlr2[4 0] op_store_w op_add[0 4] op_end_bt;
    op_shll8 op_fcmp_gt op_shll16[4 0] op_or[2 0];
    op_shll8 op_fload_post32;
    op_shll8 op_fload_post32 op_cmp_eq op_mov op_mov_imm;
    op_shll8 op_or[2 0];
    op_shlr op_end_saved_bf;
    op_shlr op_load_disp_l op_shll2 op_load_idx_l[0 2] op_extu_b[0 2] op_mov_imm op_cmp_eq[0 2] op_end_bt;
    op_shlr op_load_idx_l[0 2] op_shll op_add[2 0];
    op_shlr op_load_idx_l[0 2] op_shll op_add[2 0] op_load_l[0 2] op_end_braf;
    op_shlr op_sub op_tst op_end_bt;
    op_shlr16 op_add_imm;
    op_shlr16 op_fload_post32 op_shlr8;
    op_shlr16 op_fload_post32 op_shlr8 op_fload_post32 op_and_imm op_mov_imm op_shll2;
    op_shlr16 op_shlr8[2 0];
    op_shlr16 op_store_w[0 2] op_add_imm;
    op_shlr2 op_cmp_hs[0 2] op_end_bf;
    op_shlr2 op_extu_b;
    op_shlr2 op_extu_b op_store_disp_b;
    op_shlr2 op_load_post_l op_dt op_store_l op_add_imm op_end_bf;
    op_shlr2 op_shlr2[2 0];
    op_shlr2 op_shlr2[2 0] op_and_imm;
    op_shlr2 op_store_w;
    op_shlr2 op_store_w op_add[0 4] op_end_bt;
    op_shlr8 op_float;
    op_shlr8 op_float op_add_imm op_fldi1 op_fdiv[2 0];
    op_shlr8 op_mov op_add_imm[2 0] op_exts_b op_shld op_end_chain;
    op_stc_sr op_and op_or_imm op_end_ldc_sr;
    op_stc_sr op_mov_imm;
    op_stc_sr op_mov_imm op_and_imm op_shll2 op_and op_shll2 op_or[2 0] op_end_ldc_sr;
    op_stc_sr op_mov_imm op_shlr2 op_shlr2[2 0] op_and_imm;
    op_store_b op_add_imm;
    op_store_b op_add_imm op_add_imm op_end_bf;
    op_store_b op_add_imm op_end_bf;
    op_store_b op_add_imm op_load_l op_cmp_hs[0 2] op_end_bf;
    op_store_b op_add_imm op_load_post_b op_tst op_store_b[0 4] op_add_imm op_add_imm op_end_bf;
    op_store_b op_add_imm op_load_post_w;
    op_store_b op_add_imm op_load_post_w op_add_imm;
    op_store_b op_add_imm op_load_post_w op_add_imm op_load_post_b op_shar op_load_post_b op_add;
    op_store_b op_add_imm op_store_b[2 0];
    op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0] op_cmp_hs[2 0] op_end_bf;
    op_store_b op_add_imm op_store_b[2 0] op_add_imm[4 0] op_store_b[2 0] op_add_imm[4 0] op_cmp_hs[2 0] op_end_bf;
    op_store_b op_end_bf;
    op_store_b op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2];
    op_store_b op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2] op_load_disp_b op_store_disp_b[0 2] op_load_disp_l;
    op_store_b op_sub op_add op_tst op_end_bf;
    op_store_disp_l op_add;
    op_store_disp_l op_add_imm;
    op_store_disp_l op_add_imm op_end_chain;
    op_store_disp_l op_end_bf;
    op_store_disp_l op_end_bt;
    op_store_disp_l op_end_chain;
    op_store_disp_l op_end_rts;
    op_store_disp_l op_fadd op_load_disp_l;
    op_store_disp_l op_fadd op_load_disp_l op_fadd op_fadd op_fadd op_fadd;
    op_store_disp_l op_fcmp_gt op_fdiv_chop op_add_imm op_end_bf;
    op_store_disp_l op_fload_post32 op_fload_post32[0 3];
    op_store_disp_l op_load_disp_l;
    op_store_disp_l op_load_disp_l op_add_imm[2 0];
    op_store_disp_l op_load_disp_l op_load_disp_l;
    op_store_disp_l op_load_disp_l op_load_disp_l op_add[0 2];
    op_store_disp_l op_load_disp_l op_load_l;
    op_store_disp_l op_load_disp_l op_load_l op_store_disp_l[2 0] op_end_rts;
    op_store_disp_l op_load_disp_l op_store_disp_l op_load_disp_l;
    op_store_disp_l op_load_disp_l op_store_disp_l op_load_disp_l op_store_disp_l op_load_disp_l op_store_disp_l op_load_disp_l;
    op_store_disp_l op_load_disp_l op_store_disp_l op_load_l op_store_disp_l op_store_l[0 4] op_load_post_l op_end_rts;
    op_store_disp_l op_load_disp_l op_store_disp_l[0 2] op_load_disp_l;
    op_store_disp_l op_load_disp_l op_store_disp_l[0 2] op_load_disp_l op_store_disp_l[0 2];
    op_store_disp_l op_load_l;
    op_store_disp_l op_load_l op_load_disp_l op_end_jsr;
    op_store_disp_l op_load_l op_load_disp_l[0 2];
    op_store_disp_l op_load_l op_load_disp_l[0 2] op_mov_imm;
    op_store_disp_l op_load_l op_load_disp_l[0 2] op_store_disp_l[0 2] op_load_l op_load_disp_l[0 2] op_mov_imm;
    op_store_disp_l op_load_l op_load_l op_mov_imm;
    op_store_disp_l op_load_l op_load_l op_mov_imm op_tst[0 2] op_load_disp_l op_end_bt;
    op_store_disp_l op_load_l op_load_l[0 2];
    op_store_disp_l op_load_l op_store_disp_l op_store_l[0 4] op_load_post_l op_end_rts;
    op_store_disp_l op_load_l op_tst[2 0] op_load_l op_end_bt;
    op_store_disp_l op_load_post_l;
    op_store_disp_l op_mov;
    op_store_disp_l op_mov op_end_chain;
    op_store_disp_l op_mov_imm;
    op_store_disp_l op_mov_imm op_mov;
    op_store_disp_l op_mov_imm op_mov op_load_post_l op_add_imm op_load_l op_mov_imm op_fmov32;
    op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_disp_l op_load_l;
    op_store_disp_l op_store_disp_l op_load_l op_store_l[2 0] op_load_post_l op_load_post_l op_end_rts;
    op_store_disp_l op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_disp_l op_store_disp_l op_end_bf;
    op_store_disp_l op_store_disp_l op_store_disp_l op_mov_imm;
    op_store_disp_l op_store_disp_l op_store_disp_l op_mov_imm op_load_post_l[0 2] op_store_disp_l[0 2] op_load_post_l;
    op_store_disp_l op_store_disp_l op_store_disp_l op_shll16 op_store_disp_l[0 2] op_end_bf;
    op_store_disp_l op_store_disp_l op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_l;
    op_store_disp_l op_store_l op_load_post_l op_end_rts;
    op_store_disp_w op_add_imm op_load_disp_l;
    op_store_disp_w op_load_disp_l op_add[0 2] op_load_l[0 2];
    op_store_disp_w op_load_disp_l op_add[0 2] op_load_l[0 2] op_store_l[0 2] op_add_imm op_end_bf;
    op_store_disp_w op_load_disp_w;
    op_store_idx_l op_add_imm;
    op_store_idx_l op_add_imm op_load_disp_l op_load_l;
    op_store_idx_l op_add_imm op_load_disp_l op_load_l op_mov_imm op_store_idx_l;
    op_store_idx_l op_add_imm op_load_disp_l op_load_l op_store_idx_l[2 0] op_add_imm op_load_disp_l op_load_l;
    op_store_idx_l op_end_bt;
    op_store_l op_add_imm;
    op_store_l op_add_imm op_end_bf;
    op_store_l op_add_imm op_fcmp_gt op_save_t op_fcmp_gt op_end_saved_bf;
    op_store_l op_add_imm op_load_l op_cmp_hs[0 2] op_end_bf;
    op_store_l op_add_imm op_pref op_add_imm op_end_rts;
    op_store_l op_end_bf;
    op_store_l op_end_bt;
    op_store_l op_end_chain;
    op_store_l op_end_jsr;
    op_store_l op_fload_post64 op_pref op_end_chain;
    op_store_l op_fschg op_pref op_add_imm op_end_rts;
    op_store_l op_load_disp_l;
    op_store_l op_load_disp_l op_add[2 0];
    op_store_l op_load_disp_l op_add[2 0] op_store_disp_l[0 2] op_end_bf;
    op_store_l op_load_disp_l op_load_disp_l;
    op_store_l op_load_disp_l op_load_disp_l op_add[0 2];
    op_store_l op_load_disp_l op_load_disp_l op_store_l[2 0] op_load_disp_l op_load_disp_l;
    op_store_l op_load_disp_l op_load_l;
    op_store_l op_load_disp_l op_load_l op_store_disp_l[2 0] op_load_disp_l op_load_l;
    op_store_l op_load_l;
    op_store_l op_load_l op_load_idx_l;
    op_store_l op_load_post_l op_cmp_hs op_end_bf;
    op_store_l op_load_post_l op_load_post_l op_end_rts;
    op_store_l op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_store_l op_mov;
    op_store_l op_mov op_end_jsr;
    op_store_l op_mov op_pref op_add_imm op_end_chain;
    op_store_l op_mov_imm;
    op_store_l op_mov_imm op_end_rts;
    op_store_l op_or op_mov_imm op_shlr8;
    op_store_l op_or op_mov_imm op_shlr8 op_mov_imm op_and op_store_l[0 2] op_add_imm;
    op_store_l op_shll;
    op_store_l op_stc_sr op_and op_or_imm op_end_ldc_sr;
    op_store_l op_store_disp_l;
    op_store_l op_store_disp_l op_add_imm;
    op_store_l op_store_disp_l op_fcmp_gt op_fdiv_chop op_add_imm op_end_bf;
    op_store_l op_store_l;
    op_store_pre_l op_add op_shll2[2 0];
    op_store_pre_l op_add_imm;
    op_store_pre_l op_cmp_pl;
    op_store_pre_l op_end_bf;
    op_store_pre_l op_end_bt;
    op_store_pre_l op_fsub op_fload_post32 op_fcmp_gt op_fload_post32[0 5] op_fmul op_fsub[2 0] op_end_bf;
    op_store_pre_l op_load_disp_l;
    op_store_pre_l op_load_disp_l op_store_pre_l[0 2] op_load_disp_l op_store_pre_l[0 2] op_load_l op_store_pre_l[0 2];
    op_store_pre_l op_load_disp_l op_store_pre_l[0 2] op_load_l op_store_pre_l[0 2];
    op_store_pre_l op_load_disp_l[0 2];
    op_store_pre_l op_load_disp_l[0 2] op_mov[0 2];
    op_store_pre_l op_load_l;
    op_store_pre_l op_load_l op_load_disp_l op_and op_mov_imm op_or op_mov_imm;
    op_store_pre_l op_load_l op_store_pre_l[0 2];
    op_store_pre_l op_mov;
    op_store_pre_l op_mov op_mov_imm;
    op_store_pre_l op_mov op_mov_imm op_add_imm;
    op_store_pre_l op_mov op_set_pr op_end_chain;
    op_store_pre_l op_mov op_store_pre_l op_mov;
    op_store_pre_l op_mov op_sts_l_pr;
    op_store_pre_l op_mov_imm;
    op_store_pre_l op_mov_imm op_div0s[0 2] op_subc op_subc op_div0s;
    op_store_pre_l op_mov_imm op_fcmp_gt op_fload_post32 op_end_bt;
    op_store_pre_l op_mov_imm op_load_idx_l[0 2] op_add_imm;
    op_store_pre_l op_mov_imm op_load_idx_l[0 2] op_add_imm op_load_idx_l op_end_jmp;
    op_store_pre_l op_mov_imm op_load_idx_l[0 2] op_add_imm op_save_reg op_load_idx_l op_end_indirect;
    op_store_pre_l op_mov_imm op_mov;
    op_store_pre_l op_mov_imm op_mov_imm;
    op_store_pre_l op_mov_imm op_mov_imm op_mov_imm op_mov_imm op_and;
    op_store_pre_l op_mov_imm op_store_pre_l;
    op_store_pre_l op_mov_imm op_store_pre_l op_div0s op_movt op_subc op_subc op_div0s;
    op_store_pre_l op_mov_imm op_store_pre_l op_mov;
    op_store_pre_l op_mov_imm op_store_pre_l op_mov op_div0u;
    op_store_pre_l op_mov_imm op_store_pre_l op_mov_imm;
    op_store_pre_l op_mov_imm op_store_pre_l op_mov_imm op_store_pre_l op_mov_imm op_store_pre_l op_mov;
    op_store_pre_l op_mov_imm op_store_pre_l op_store_pre_l[2 0];
    op_store_pre_l op_store_pre_l[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_mov_imm;
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_mov_imm op_tst op_end_bt;
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_mov_imm;
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_store_pre_l[2 0] op_sts_l_pr[2 0] op_add_imm[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_store_pre_l[2 0] op_sts_l_pr[2 0] op_add_imm[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_sts_l_pr[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_sts_l_pr[2 0] op_add_imm[2 0];
    op_store_pre_l op_store_pre_l[2 0] op_sts_l_pr[2 0] op_add_imm[2 0] op_mov_imm op_mov_imm;
    op_store_pre_l op_sts_l_pr[2 0];
    op_store_pre_l op_sts_l_pr[2 0] op_add_imm[2 0];
    op_store_pre_l op_sts_l_pr[2 0] op_add_imm[2 0] op_mov_imm op_mov;
    op_store_pre_l op_tst;
    op_store_w op_add_imm;
    op_store_w op_add_imm op_end_bf;
    op_store_w op_end_bf;
    op_store_w op_mov op_load_disp_l op_shll2 op_shll2 op_add op_load_disp_w[0 2];
    op_store_w op_mov_imm;
    op_store_w op_mov_imm op_load_idx_w;
    op_store_w op_store_disp_w;
    op_sts_fpscr op_mov_imm op_and[0 2];
    op_sts_fpscr op_mov_imm op_mov;
    op_sts_fpscr op_mov_imm op_mov op_and op_set_pr;
    op_sts_fpul op_end_bf;
    op_sts_fpul op_end_bt;
    op_sts_l_pr op_add_imm[2 0];
    op_sts_l_pr op_add_imm[2 0] op_mov;
    op_sts_l_pr op_add_imm[2 0] op_mov op_mov_imm op_shll2 op_store_l;
    op_sts_l_pr op_add_imm[2 0] op_mov_imm op_end_jsr;
    op_sts_l_pr op_add_imm[2 0] op_mov_imm op_mov;
    op_sts_l_pr op_add_imm[2 0] op_mov_imm op_store_l;
    op_sts_l_pr op_load_l;
    op_sts_l_pr op_load_l op_load_l op_mov_imm;
    op_sts_l_pr op_load_l op_load_l op_mov_imm op_cmp_eq;
    op_sts_l_pr op_load_l op_load_l op_mov_imm op_cmp_eq op_mov_imm op_load_l op_end_bt;
    op_sts_l_pr op_mov_imm op_end_jsr;
    op_sts_l_pr op_mov_imm op_mov op_mov_imm;
    op_sts_l_pr op_mov_imm op_mov op_mov_imm op_mov[0 2] op_end_jsr;
    op_sts_l_pr op_set_pr op_end_chain;
    op_sts_macl op_exts_w[0 2];
    op_sts_macl op_exts_w[0 2] op_add[2 0] op_load_disp_l[0 2] op_tst[2 2] op_end_bt;
    op_sts_macl op_exts_w[0 2] op_add[2 0] op_mov_imm op_store_disp_l op_load_disp_l;
    op_sts_macl op_extu_b;
    op_sub op_add;
    op_sub op_add op_tst op_end_bf;
    op_sub op_end_bt;
    op_sub op_end_rts;
    op_sub op_mov;
    op_sub op_mov op_add op_add op_add_imm op_load_idx_b op_add_imm op_add[0 2];
    op_sub op_mov[0 2] op_add_imm[2 0];
    op_sub op_mov[0 2] op_add_imm[2 0] op_load_post_b[0 2] op_and;
    op_sub op_store_idx_w[0 2];
    op_sub op_store_idx_w[0 2] op_add_imm op_load_disp_l op_end_bf;
    op_sub op_store_w[0 2];
    op_sub op_tst op_end_bt;
    op_subc op_div0s;
    op_subc op_subc op_div0s;
    op_swap_w op_fstore_pre64 op_exts_w op_fstore_pre64 op_cmp_gt op_fstore_pre64[4 0] op_movt;
    op_tst op_add op_end_bt;
    op_tst op_add_imm op_add_imm op_end_bf;
    op_tst op_add_imm op_end_bf;
    op_tst op_add_imm op_end_bt;
    op_tst op_end_bf;
    op_tst op_end_bt;
    op_tst op_fdiv;
    op_tst op_fldi0;
    op_tst op_fload32 op_end_bt;
    op_tst op_fstore_pre64 op_fstore_pre64[2 0];
    op_tst op_fstore_pre64 op_fstore_pre64[2 0] op_end_bt;
    op_tst op_fstore_pre64 op_fstore_pre64[2 0] op_store_l[2 0] op_end_bt;
    op_tst op_load_b op_end_bt;
    op_tst op_load_disp_l;
    op_tst op_load_disp_l op_end_bf;
    op_tst op_load_disp_l op_end_bt;
    op_tst op_load_l op_end_bt;
    op_tst op_mov op_end_bf;
    op_tst op_mov op_end_bt;
    op_tst op_mov_imm op_end_bt;
    op_tst op_not;
    op_tst op_not op_end_bt;
    op_tst op_store_pre_l op_end_bt;
    op_tst op_store_w op_end_bf;
    op_tst_imm op_add;
    op_tst_imm op_add op_end_bt;
    op_tst_imm op_add op_fsts op_end_bt;
    op_tst_imm op_add_imm;
    op_tst_imm op_add_imm op_add_imm op_end_bt;
    op_tst_imm op_add_imm op_end_bf;
    op_tst_imm op_add_imm op_lds_fpul op_end_bf;
    op_tst_imm op_end_bf;
    op_tst_imm op_end_bt;
    op_tst_imm op_end_chain;
    op_tst_imm op_load_post_l;
    op_tst_imm op_load_post_l op_add[2 0] op_end_bt;
    op_tst_imm op_load_post_l op_fldi1 op_end_bf;
    op_tst_imm op_mov;
    op_tst_imm op_mov op_add op_end_bt;
    op_tst_imm op_mov op_add_imm op_end_bf;
    op_tst_imm op_mov op_end_bt;
    op_xor op_rotcr[2 0] op_end_bf;
};

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: u32 = 0x8c02_0000;
    const AT: usize = ARENA_START;

    /// Registers and operands that mostly point at `DATA`, but not always
    /// aligned, so that some accesses fault inside a run.
    fn operand(random: &mut impl FnMut() -> u32) -> u32 {
        match random() % 16 {
            0 => random(),
            1..=6 => random() % 8 * 8,
            _ => DATA + 256 + random() % 32 * 8,
        }
    }

    #[test]
    fn a_link_replaces_nothing_but_the_number_of_its_register() {
        let (d, other) = (0x1234_5678_9abc_def0, 0x0301);
        assert_eq!(relink::<0>(d, other, 2), 0x1234_5678_9abc_def1);
        assert_eq!(relink::<0>(d, other, 3), 0x1234_5678_9abc_def3);
        assert_eq!(relink::<8>(d, other, 4), 0x1234_5678_9abc_d1f0);
        assert_eq!(relink::<8>(d, other, 5), 0x1234_5678_9abc_d3f0);
    }

    #[test]
    fn linked_runs_are_only_found_for_the_registers_that_they_link() {
        let mut checked = 0;
        for sequence in SEQUENCES {
            // A different register in every field, but for those linked.
            let mut ops: Vec<Op> = Vec::new();
            for (i, &(handler, links)) in sequence.ops.iter().enumerate() {
                let own = [2 * i as u64, 2 * i as u64 + 1];
                let [rn, rm] = [0, 1].map(|at| match links[at] {
                    0 => own[at],
                    link => field(ops[i - usize::from(link / 2)].data, link),
                });
                let data = rn | rm << 8;
                ops.push(Op { handler, data });
            }
            assert!(sequence.matches(&ops));
            for (i, (_, links)) in sequence.ops.iter().enumerate() {
                for (at, _) in links.iter().enumerate().filter(|(_, link)| **link != 0) {
                    let mut other = ops.clone();
                    other[i].data ^= 1 << (8 * at);
                    assert!(!sequence.matches(&other));
                    checked += 1;
                }
            }
        }
        assert!(checked > 1000);
    }

    #[test]
    fn every_fused_run_does_what_its_ops_do_one_at_a_time() {
        let mut seed = 1u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as u32
        };
        let mut boards = [Board::default(), Board::default()];
        for board in &mut boards {
            board.refresh_direct_ram();
        }
        let blank = Op {
            handler: op_end_plain,
            data: UNLINKED,
        };
        let mut arena: Box<Arena> = vec![blank; ARENA_CAP].try_into().ok().unwrap();
        let mut opcodes: HashMap<usize, Vec<u64>> = HashMap::new();
        for op in (0xf000..=0xffff).filter(|&op| Cpu::fpu_name(op).is_some()) {
            // Rounding to nearest and toward zero have handlers of their own.
            for rounding in [0, 1] {
                let mut mode = Mode::new(rounding);
                if let Some(Some(op)) = decode(&mut boards[0], op, DATA, 0, &mut mode) {
                    opcodes
                        .entry(op.handler as usize)
                        .or_default()
                        .push(op.data);
                }
            }
        }
        let mut faults = 0;
        for (n, sequence) in SEQUENCES.iter().enumerate() {
            // Runs of accesses rarely get through on random addresses.
            let (mut finished, mut tries) = (0, 0);
            while finished < 20 {
                tries += 1;
                assert!(tries < 50_000, "sequence {n} never runs to its end");
                // Nothing is linked to the end of a block.
                arena[AT..AT + 16].fill(blank);
                for (i, &(handler, links)) in sequence.ops.iter().enumerate() {
                    let [rn, rm, aux] = std::array::from_fn(|_| random() as u8 & 15);
                    let made_up = pack(rn, rm, u16::from(aux), operand(&mut random));
                    // Arithmetic carries its opcode, so that has to be real.
                    let data = opcodes
                        .get(&(handler as usize))
                        .map(|data| data[random() as usize % data.len()]);
                    let mut data = data.unwrap_or(made_up);
                    for (at, link) in [0, 8].into_iter().zip(links) {
                        if link != 0 {
                            let from = arena[AT + i - usize::from(link / 2)].data;
                            data = data & !(15 << at) | field(from, link) << at;
                        }
                    }
                    arena[AT + i] = Op { handler, data };
                }
                assert!(sequence.matches(&arena[AT..]));
                let mut cpu = Cpu::default();
                cpu.set_sr(0x4000_0000 | random() & 1);
                cpu.r = std::array::from_fn(|_| operand(&mut random));
                cpu.fr = std::array::from_fn(|_| (random() as f32 / 1e8 - 16.).to_bits());
                cpu.scratch_target = DATA;
                cpu.scratch_t = random() as u8 & 1;
                let mut run_one = |handler: Handler, board: &mut Board| {
                    arena[AT].handler = handler;
                    let mut cpu = cpu.clone();
                    cpu.scratch_epoch = board.global_code_epoch();
                    let left = next(&mut cpu, board, &arena, AT, 100);
                    let scratch = (cpu.scratch_t, cpu.scratch_target, cpu.scratch_link);
                    (left, scratch, cpu)
                };
                let [plain, together] = &mut boards;
                let expected = run_one(sequence.ops[0].0, plain);
                assert_eq!(run_one(sequence.fused, together), expected, "sequence {n}");
                faults += u32::from(expected.0 == FAULT_SENTINEL);
                finished += u32::from(expected.0 != FAULT_SENTINEL);
            }
        }
        assert!(faults > 100);
        let [plain, together] = &boards;
        assert!(plain.ram() == together.ram());
    }
}
