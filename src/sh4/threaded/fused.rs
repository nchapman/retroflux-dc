//! Handlers for common runs of ops, composed from the single handlers when
//! Rust compiles this file. An indirect jump per op is what costs most: the
//! host often mispredicts it, and then waits for instructions.
use super::*;
use std::collections::HashMap;
use std::marker::PhantomData;

/// One op's code, named by a type so that sequences can be composed.
trait Code {
    const PLAIN: Handler;
    fn run<N: Follow>(
        cpu: &mut Cpu,
        board: &mut Board,
        arena: &Arena,
        ip: usize,
        cycles: i32,
        d: u64,
    ) -> i32;
}

struct Then<C, N>(PhantomData<(C, N)>);

impl<C: Code, N: Follow> Follow for Then<C, N> {
    const OPS: usize = 1 + N::OPS;
    #[inline(always)]
    fn go(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32 {
        // `start` has checked the whole run.
        let d = arena[ip].data;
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
    if ip > ARENA_CAP - N::OPS {
        unreachable!("runs are found within the arena");
    }
    C::run::<N>(cpu, board, arena, ip, cycles, d)
}

macro_rules! code {
    ($($op:ident)*; $($end:ident)*) => {
        $(code!(@ $op, $op::<N>, $op::<Dispatch>);)*
        // The end of a block always jumps, whatever it is composed with.
        $(code!(@ $end, $end, $end);)*
    };
    (@ $op:ident, $run:expr, $plain:expr) => {
        #[allow(non_camel_case_types, reason = "types name the handlers they stand for")]
        enum $op {}
        impl Code for $op {
            const PLAIN: Handler = $plain;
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
    ($op:ident $($rest:ident)*) => { Then<$op, follow!($($rest)*)> };
}

macro_rules! sequences {
    ($($first:ident $($rest:ident)+;)*) => {
        &[$((
            &[$first::PLAIN, $($rest::PLAIN),+],
            start::<$first, follow!($($rest)+)>,
        )),*]
    };
}

type Sequence = (&'static [Handler], Handler);

/// Fused code by its first op, longest first.
pub(super) struct Sequences(HashMap<usize, Vec<Sequence>>);

impl Default for Sequences {
    fn default() -> Self {
        let mut first: HashMap<usize, Vec<Sequence>> = HashMap::new();
        for &sequence in SEQUENCES {
            first
                .entry(sequence.0[0] as usize)
                .or_default()
                .push(sequence);
        }
        for list in first.values_mut() {
            list.sort_by_key(|(ops, _)| std::cmp::Reverse(ops.len()));
        }
        Self(first)
    }
}

impl Sequences {
    pub(super) fn find(&self, ops: &[Op]) -> Option<(usize, Handler)> {
        let list = self.0.get(&(ops.first()?.handler as usize))?;
        let (run, handler) = list.iter().find(|(run, _)| {
            run.len() <= ops.len()
                && run
                    .iter()
                    .zip(ops)
                    .all(|(&code, op)| std::ptr::fn_addr_eq(code, op.handler))
        })?;
        Some((run.len(), *handler))
    }
}

code! {
    op_add op_add_imm op_addc op_and op_and_imm op_cmp_eq op_cmp_eq_imm op_cmp_ge op_cmp_gt
    op_cmp_hi op_cmp_hs op_cmp_pl op_cmp_pz op_div1 op_dt op_exts_b op_exts_w op_extu_b op_fadd
    op_fadd_dn op_fallback_any op_fallback_fpu op_fcmp_gt_dn op_fdiv_dn op_fipr_dn op_fldi0
    op_fldi1 op_flds op_fload32 op_fload64 op_fload_idx32 op_fload_post32 op_fload_post64
    op_float_s op_fmac_dn op_fmov32 op_fmov64 op_fmul_dn op_fneg op_frchg op_fschg op_fsqrt_dn
    op_fstore32 op_fstore64 op_fstore_idx32 op_fstore_pre32 op_fstore_pre64 op_fsts op_fsub
    op_fsub_dn op_ftrc op_ftrc_dn op_ftrv op_ftrv_dn op_icache_touch op_lds_fpul op_lds_l_pr
    op_load_b op_load_disp_b op_load_disp_l op_load_disp_w op_load_idx_b op_load_idx_l
    op_load_idx_w op_load_l op_load_pc_l op_load_pc_w op_load_post_b op_load_post_l
    op_load_post_w op_load_w op_mov op_mov_imm op_movt op_mul_l op_neg op_not op_or op_or_imm
    op_pref op_rotcl op_rotcr op_rotl op_save_pr op_save_reg op_save_rel op_save_t op_set_pr
    op_sett op_shad op_shar op_shld op_shll op_shll16 op_shll2 op_shll8 op_shlr op_shlr16
    op_shlr2 op_shlr8 op_store_b op_store_disp_b op_store_disp_l op_store_disp_w op_store_idx_b
    op_store_idx_l op_store_idx_w op_store_l op_store_pre_l op_store_w op_sts_fpul op_sts_l_pr
    op_sts_macl op_sub op_swap_b op_swap_w op_tst op_tst_imm op_xor;
    op_end_bf op_end_bt op_end_chain op_end_indirect op_end_plain op_end_saved_bf
    op_end_saved_bt
}

// Chosen by repeatedly merging the pair of adjacent ops, or runs, executed
// most often in captured profiling windows. Any choice executes the same.
// Runs stop at four ops: longer ones are whole loops of particular programs,
// and gained at most 2%. Stopping at pairs costs 4 to 8%.
#[rustfmt::skip]
static SEQUENCES: &[Sequence] = sequences! {
    op_add op_add;
    op_add op_add op_add;
    op_add op_add op_set_pr op_end_chain;
    op_add op_add_imm;
    op_add op_end_bt;
    op_add op_end_indirect;
    op_add op_end_saved_bt;
    op_add op_extu_b;
    op_add op_load_disp_l;
    op_add op_load_idx_b;
    op_add op_save_t op_add_imm op_end_saved_bf;
    op_add op_store_disp_l;
    op_add op_store_disp_l op_load_post_l op_load_l;
    op_add op_store_disp_l op_store_disp_l;
    op_add_imm op_add;
    op_add_imm op_add_imm;
    op_add_imm op_add_imm op_tst op_end_bf;
    op_add_imm op_cmp_ge;
    op_add_imm op_cmp_ge op_end_bf;
    op_add_imm op_end_indirect;
    op_add_imm op_fload_idx32;
    op_add_imm op_fload_post32;
    op_add_imm op_fload_post64;
    op_add_imm op_float_s;
    op_add_imm op_fmul_dn;
    op_add_imm op_fschg;
    op_add_imm op_fstore_pre64;
    op_add_imm op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_add_imm op_ftrv;
    op_add_imm op_icache_touch;
    op_add_imm op_icache_touch op_add;
    op_add_imm op_icache_touch op_shar;
    op_add_imm op_lds_l_pr;
    op_add_imm op_load_pc_l;
    op_add_imm op_load_post_b;
    op_add_imm op_load_post_b op_extu_b;
    op_add_imm op_load_post_b op_extu_b op_extu_b;
    op_add_imm op_load_post_b op_load_post_b;
    op_add_imm op_load_post_b op_shar op_load_post_b;
    op_add_imm op_save_t;
    op_add_imm op_shar;
    op_add_imm op_shar op_dt;
    op_add_imm op_shar op_dt op_store_b;
    op_add_imm op_shar op_store_b op_add_imm;
    op_add_imm op_shll;
    op_add_imm op_store_l;
    op_add_imm op_store_l op_fload64;
    op_add_imm op_sub;
    op_add_imm op_tst;
    op_addc op_sett op_shar op_extu_b;
    op_addc op_store_idx_b;
    op_addc op_store_idx_b op_shar;
    op_addc op_store_idx_b op_shar op_store_idx_b;
    op_and op_fsts;
    op_and op_load_pc_l;
    op_and op_or_imm;
    op_and op_or_imm op_end_plain;
    op_and_imm op_mov_imm;
    op_and_imm op_mov_imm op_shll2;
    op_and_imm op_save_t;
    op_and_imm op_shld;
    op_and_imm op_shll2;
    op_cmp_eq op_end_bf;
    op_cmp_eq op_end_bt;
    op_cmp_eq op_icache_touch op_end_bt;
    op_cmp_eq op_mov op_mov_imm;
    op_cmp_eq op_mov op_mov_imm op_fmul_dn;
    op_cmp_eq_imm op_end_bf;
    op_cmp_eq_imm op_end_bt;
    op_cmp_ge op_end_bf;
    op_cmp_ge op_end_bt;
    op_cmp_ge op_float_s;
    op_cmp_ge op_save_t op_add op_end_saved_bf;
    op_cmp_ge op_save_t op_add_imm op_end_saved_bf;
    op_cmp_ge op_save_t op_store_l op_end_saved_bf;
    op_cmp_gt op_end_bf;
    op_cmp_gt op_fstore_pre64;
    op_cmp_gt op_fstore_pre64 op_movt;
    op_cmp_gt op_fstore_pre64 op_movt op_fstore_pre64;
    op_cmp_hi op_end_bf;
    op_cmp_hi op_end_indirect;
    op_cmp_hs op_end_bf;
    op_cmp_hs op_save_t op_add_imm op_end_saved_bf;
    op_cmp_pl op_end_bf;
    op_cmp_pl op_end_bt;
    op_cmp_pl op_save_t op_mov op_end_saved_bf;
    op_cmp_pz op_end_bf;
    op_cmp_pz op_end_bt;
    op_cmp_pz op_end_saved_bt;
    op_cmp_pz op_mov_imm op_save_t;
    op_cmp_pz op_mov_imm op_save_t op_and_imm;
    op_div1 op_rotcl;
    op_div1 op_rotcl op_div1 op_rotcl;
    op_dt op_add op_add op_add;
    op_dt op_flds;
    op_dt op_load_post_l;
    op_dt op_load_post_w op_load_idx_b;
    op_dt op_save_t op_add_imm op_end_saved_bf;
    op_dt op_store_disp_l;
    op_exts_w op_fstore_pre64;
    op_extu_b op_add;
    op_extu_b op_add op_addc;
    op_extu_b op_add op_addc op_add;
    op_extu_b op_load_post_b;
    op_extu_b op_load_post_b op_add;
    op_extu_b op_load_post_b op_addc;
    op_extu_b op_load_post_b op_icache_touch op_add;
    op_extu_b op_mov_imm;
    op_extu_b op_mul_l op_mov_imm op_sts_macl;
    op_fadd op_fadd;
    op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fschg;
    op_fadd_dn op_fldi1;
    op_fadd_dn op_fldi1 op_add_imm;
    op_fadd_dn op_fldi1 op_add_imm op_fldi0;
    op_fadd_dn op_fldi1 op_fmul_dn op_fload_post64;
    op_fadd_dn op_fmul_dn;
    op_fadd_dn op_fstore32;
    op_fadd_dn op_ftrc_dn op_sts_fpul;
    op_fallback_any op_load_pc_w;
    op_fallback_fpu op_fmov32;
    op_fallback_fpu op_fmov32 op_fallback_fpu op_fmov32;
    op_fcmp_gt_dn op_end_bf;
    op_fcmp_gt_dn op_end_bt;
    op_fcmp_gt_dn op_fipr_dn op_fmov32;
    op_fcmp_gt_dn op_flds op_fipr_dn;
    op_fcmp_gt_dn op_fload_post32;
    op_fdiv_dn op_end_saved_bt;
    op_fipr_dn op_end_saved_bt;
    op_fipr_dn op_fmov32;
    op_fipr_dn op_fmov32 op_fsqrt_dn;
    op_fipr_dn op_fmov32 op_save_pr op_end_indirect;
    op_fipr_dn op_pref op_add_imm;
    op_fldi0 op_fcmp_gt_dn;
    op_fldi0 op_fcmp_gt_dn op_fload64 op_add_imm;
    op_fldi0 op_fldi0;
    op_fldi0 op_fldi0 op_fldi0;
    op_fldi0 op_fsub_dn;
    op_fldi1 op_end_saved_bf;
    op_fldi1 op_fcmp_gt_dn;
    op_fldi1 op_fdiv_dn;
    op_fldi1 op_fdiv_dn op_fsts;
    op_fldi1 op_fload_post32 op_fload_post32;
    op_fldi1 op_fmov64 op_fmov64;
    op_flds op_fipr_dn;
    op_flds op_fmov32;
    op_flds op_fmov32 op_fsts;
    op_flds op_sts_fpul;
    op_fload32 op_add_imm;
    op_fload32 op_fcmp_gt_dn op_end_bf;
    op_fload32 op_fload32;
    op_fload32 op_fload32 op_fsub_dn;
    op_fload32 op_fmov32;
    op_fload32 op_fmul_dn;
    op_fload32 op_fmul_dn op_fneg;
    op_fload32 op_fmul_dn op_fneg op_fmul_dn;
    op_fload32 op_fmul_dn op_fstore_idx32;
    op_fload32 op_mov_imm;
    op_fload64 op_add;
    op_fload64 op_add op_fload64 op_add;
    op_fload64 op_add_imm;
    op_fload64 op_add_imm op_fldi1;
    op_fload64 op_end_bf;
    op_fload64 op_fmul_dn op_fstore_pre64;
    op_fload_idx32 op_fadd_dn;
    op_fload_idx32 op_fcmp_gt_dn op_end_bf;
    op_fload_idx32 op_fmul_dn;
    op_fload_idx32 op_fmul_dn op_load_post_l;
    op_fload_idx32 op_fsub_dn;
    op_fload_idx32 op_load_pc_l;
    op_fload_idx32 op_mov op_fmov32 op_fmov32;
    op_fload_idx32 op_mov_imm;
    op_fload_idx32 op_mov_imm op_fload32;
    op_fload_idx32 op_mov_imm op_fload_idx32 op_mov_imm;
    op_fload_idx32 op_mov_imm op_fmul_dn;
    op_fload_post32 op_end_chain;
    op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32 op_fload_post32;
    op_fload_post32 op_fmac_dn;
    op_fload_post32 op_fmul_dn;
    op_fload_post64 op_end_bf;
    op_fload_post64 op_fload_post64;
    op_fload_post64 op_fload_post64 op_fload_post64 op_fload_post64;
    op_fload_post64 op_icache_touch op_fload_post64;
    op_fload_post64 op_mov_imm;
    op_fload_post64 op_mov_imm op_fload_post64;
    op_float_s op_load_disp_l op_shll2;
    op_float_s op_load_disp_l op_shll2 op_fstore_idx32;
    op_fmac_dn op_fmac_dn;
    op_fmac_dn op_fmov32;
    op_fmov32 op_fdiv_dn;
    op_fmov32 op_fmov32;
    op_fmov32 op_fmul_dn;
    op_fmov32 op_fmul_dn op_fmov32 op_fmul_dn;
    op_fmov32 op_ftrc_dn;
    op_fmov32 op_ftrc_dn op_fmov32 op_fmul_dn;
    op_fmov32 op_save_t op_fdiv_dn op_end_saved_bt;
    op_fmov32 op_sts_fpul;
    op_fmov64 op_fmov64;
    op_fmov64 op_fmov64 op_end_chain;
    op_fmov64 op_fmov64 op_fschg;
    op_fmul_dn op_fload_post64;
    op_fmul_dn op_fmul_dn;
    op_fmul_dn op_fstore_pre64;
    op_frchg op_fschg;
    op_fschg op_end_indirect;
    op_fschg op_icache_touch;
    op_fschg op_shld;
    op_fschg op_shld op_pref;
    op_fschg op_shld op_pref op_not;
    op_fstore32 op_add_imm;
    op_fstore32 op_fload32 op_fcmp_gt_dn op_end_bf;
    op_fstore32 op_save_pr op_end_indirect;
    op_fstore64 op_add;
    op_fstore64 op_add_imm;
    op_fstore64 op_add_imm op_fstore64;
    op_fstore64 op_add_imm op_fstore64 op_add_imm;
    op_fstore64 op_fstore_pre64 op_add;
    op_fstore_idx32 op_end_chain;
    op_fstore_idx32 op_fstore_idx32;
    op_fstore_idx32 op_fstore_idx32 op_dt;
    op_fstore_idx32 op_fstore_idx32 op_dt op_fstore_idx32;
    op_fstore_idx32 op_fsub;
    op_fstore_idx32 op_fsub op_fstore_idx32 op_fsub;
    op_fstore_idx32 op_mov_imm;
    op_fstore_idx32 op_mov_imm op_fload_idx32;
    op_fstore_idx32 op_mov_imm op_fstore_idx32 op_mov_imm;
    op_fstore_idx32 op_pref;
    op_fstore_idx32 op_pref op_load_pc_l op_add_imm;
    op_fstore_idx32 op_pref op_mov_imm op_fload_idx32;
    op_fstore_pre32 op_end_saved_bt;
    op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre32 op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre32 op_fstore_pre32 op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre32 op_fstore_pre32 op_icache_touch;
    op_fstore_pre32 op_fsub_dn op_fload_post32;
    op_fstore_pre32 op_save_pr op_end_indirect;
    op_fstore_pre64 op_add;
    op_fstore_pre64 op_fload_post64;
    op_fstore_pre64 op_fload_post64 op_fstore_pre64 op_fload_post64;
    op_fstore_pre64 op_fschg;
    op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64 op_add_imm;
    op_fstore_pre64 op_fstore_pre64 op_fschg;
    op_fstore_pre64 op_fstore_pre64 op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64 op_icache_touch op_add_imm;
    op_fstore_pre64 op_fsub_dn;
    op_fstore_pre64 op_fsub_dn op_icache_touch;
    op_fstore_pre64 op_ftrv_dn op_fstore_pre64;
    op_fstore_pre64 op_icache_touch;
    op_fstore_pre64 op_icache_touch op_exts_w op_fstore_pre64;
    op_fstore_pre64 op_icache_touch op_fload_post64;
    op_fsts op_add_imm op_fload_post64;
    op_fsts op_add_imm op_fload_post64 op_fstore_pre64;
    op_fsts op_mov op_save_t;
    op_fsts op_mov op_save_t op_shar;
    op_fsub op_fload64;
    op_fsub op_fload64 op_fsub;
    op_fsub op_fload64 op_fsub op_fload_post64;
    op_fsub op_icache_touch op_fload_post64;
    op_fsub op_icache_touch op_fload_post64 op_fadd;
    op_fsub_dn op_add_imm;
    op_fsub_dn op_end_saved_bf;
    op_fsub_dn op_fload32 op_fload32 op_fsub_dn;
    op_fsub_dn op_fload_post32;
    op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_sub;
    op_ftrc_dn op_fldi0;
    op_ftrc_dn op_sts_fpul;
    op_ftrv op_fload_post64 op_fload_post64;
    op_ftrv_dn op_add_imm;
    op_ftrv_dn op_fldi0;
    op_ftrv_dn op_fload_post32;
    op_ftrv_dn op_fschg;
    op_ftrv_dn op_fschg op_fmov64 op_fmov64;
    op_ftrv_dn op_fstore_pre64;
    op_icache_touch op_add;
    op_icache_touch op_add op_end_bt;
    op_icache_touch op_add op_load_idx_b;
    op_icache_touch op_add op_load_idx_b op_dt;
    op_icache_touch op_add_imm;
    op_icache_touch op_add_imm op_add_imm;
    op_icache_touch op_add_imm op_add_imm op_add_imm;
    op_icache_touch op_add_imm op_cmp_ge op_end_bt;
    op_icache_touch op_add_imm op_end_chain;
    op_icache_touch op_add_imm op_icache_touch op_sub;
    op_icache_touch op_add_imm op_lds_l_pr;
    op_icache_touch op_add_imm op_load_disp_l;
    op_icache_touch op_add_imm op_mov_imm;
    op_icache_touch op_add_imm op_pref op_add_imm;
    op_icache_touch op_add_imm op_set_pr op_end_chain;
    op_icache_touch op_add_imm op_store_l;
    op_icache_touch op_cmp_eq_imm op_end_bt;
    op_icache_touch op_cmp_ge;
    op_icache_touch op_cmp_ge op_end_bt;
    op_icache_touch op_cmp_hs op_end_bf;
    op_icache_touch op_cmp_pl;
    op_icache_touch op_cmp_pl op_mov_imm;
    op_icache_touch op_cmp_pl op_mov_imm op_end_bf;
    op_icache_touch op_cmp_pz op_end_bf;
    op_icache_touch op_cmp_pz op_end_bt;
    op_icache_touch op_dt;
    op_icache_touch op_end_bf;
    op_icache_touch op_end_bt;
    op_icache_touch op_end_chain;
    op_icache_touch op_extu_b;
    op_icache_touch op_extu_b op_load_post_b op_add;
    op_icache_touch op_fadd_dn;
    op_icache_touch op_fadd_dn op_fldi0;
    op_icache_touch op_fadd_dn op_fmul_dn;
    op_icache_touch op_fadd_dn op_ftrc_dn op_fldi0;
    op_icache_touch op_fadd_dn op_tst;
    op_icache_touch op_fadd_dn op_tst op_fldi0;
    op_icache_touch op_fallback_any;
    op_icache_touch op_fcmp_gt_dn;
    op_icache_touch op_fcmp_gt_dn op_end_bf;
    op_icache_touch op_fcmp_gt_dn op_fload_post32 op_fmul_dn;
    op_icache_touch op_fdiv_dn;
    op_icache_touch op_fipr_dn;
    op_icache_touch op_fldi0;
    op_icache_touch op_fldi0 op_fcmp_gt_dn;
    op_icache_touch op_fldi0 op_fldi0;
    op_icache_touch op_fldi1;
    op_icache_touch op_fldi1 op_fdiv_dn;
    op_icache_touch op_flds op_sts_fpul;
    op_icache_touch op_fload32;
    op_icache_touch op_fload_post32;
    op_icache_touch op_fload_post32 op_fldi0;
    op_icache_touch op_fload_post32 op_fload_post32;
    op_icache_touch op_fload_post32 op_fload_post32 op_fload_post32;
    op_icache_touch op_fload_post32 op_load_pc_l op_add_imm;
    op_icache_touch op_fload_post32 op_load_post_l;
    op_icache_touch op_fload_post64;
    op_icache_touch op_fload_post64 op_end_bf;
    op_icache_touch op_fload_post64 op_fload_post64;
    op_icache_touch op_fload_post64 op_mov op_fldi0;
    op_icache_touch op_fload_post64 op_pref op_end_chain;
    op_icache_touch op_fmov32;
    op_icache_touch op_fmov32 op_fcmp_gt_dn op_end_bf;
    op_icache_touch op_fmov32 op_fmul_dn;
    op_icache_touch op_fmov32 op_sts_fpul;
    op_icache_touch op_fmul_dn;
    op_icache_touch op_fmul_dn op_fstore_pre64;
    op_icache_touch op_fschg;
    op_icache_touch op_fschg op_add_imm;
    op_icache_touch op_fstore32 op_add_imm;
    op_icache_touch op_fsub_dn;
    op_icache_touch op_fsub_dn op_store_pre_l op_mov_imm;
    op_icache_touch op_icache_touch op_save_pr op_end_indirect;
    op_icache_touch op_icache_touch op_set_pr op_end_chain;
    op_icache_touch op_lds_fpul;
    op_icache_touch op_lds_fpul op_fallback_fpu;
    op_icache_touch op_lds_l_pr;
    op_icache_touch op_load_b;
    op_icache_touch op_load_b op_tst op_end_bf;
    op_icache_touch op_load_disp_b;
    op_icache_touch op_load_disp_l;
    op_icache_touch op_load_disp_l op_add;
    op_icache_touch op_load_disp_l op_add op_add_imm;
    op_icache_touch op_load_disp_l op_add_imm;
    op_icache_touch op_load_disp_l op_add_imm op_add_imm;
    op_icache_touch op_load_disp_l op_cmp_eq op_end_bf;
    op_icache_touch op_load_disp_l op_cmp_ge op_end_bt;
    op_icache_touch op_load_disp_l op_load_disp_l;
    op_icache_touch op_load_disp_l op_load_disp_l op_or;
    op_icache_touch op_load_disp_l op_load_disp_l op_xor;
    op_icache_touch op_load_disp_l op_load_l;
    op_icache_touch op_load_disp_l op_shll;
    op_icache_touch op_load_disp_l op_shll2;
    op_icache_touch op_load_disp_l op_tst op_end_bf;
    op_icache_touch op_load_disp_l op_tst op_end_bt;
    op_icache_touch op_load_idx_l;
    op_icache_touch op_load_l;
    op_icache_touch op_load_l op_add_imm;
    op_icache_touch op_load_l op_cmp_ge op_end_bf;
    op_icache_touch op_load_l op_icache_touch;
    op_icache_touch op_load_l op_load_l;
    op_icache_touch op_load_l op_tst_imm;
    op_icache_touch op_load_pc_l;
    op_icache_touch op_load_pc_l op_cmp_pl op_end_bt;
    op_icache_touch op_load_pc_l op_frchg op_fschg;
    op_icache_touch op_load_pc_l op_icache_touch op_load_pc_l;
    op_icache_touch op_load_pc_l op_load_l;
    op_icache_touch op_load_pc_l op_load_pc_l;
    op_icache_touch op_load_pc_l op_load_pc_l op_load_l;
    op_icache_touch op_load_pc_l op_mov;
    op_icache_touch op_load_pc_l op_mov_imm;
    op_icache_touch op_load_pc_l op_save_reg op_end_indirect;
    op_icache_touch op_load_pc_w;
    op_icache_touch op_load_pc_w op_add;
    op_icache_touch op_load_pc_w op_load_idx_l;
    op_icache_touch op_load_pc_w op_load_pc_l;
    op_icache_touch op_load_pc_w op_load_pc_l op_load_idx_w;
    op_icache_touch op_load_pc_w op_load_pc_w;
    op_icache_touch op_load_post_b;
    op_icache_touch op_load_post_b op_add;
    op_icache_touch op_load_post_b op_load_post_b;
    op_icache_touch op_load_post_l;
    op_icache_touch op_load_post_l op_add_imm op_fschg;
    op_icache_touch op_load_post_l op_end_chain;
    op_icache_touch op_load_post_w;
    op_icache_touch op_load_post_w op_add_imm op_shll;
    op_icache_touch op_load_post_w op_fschg;
    op_icache_touch op_load_post_w op_fschg op_load_w;
    op_icache_touch op_mov;
    op_icache_touch op_mov op_add_imm;
    op_icache_touch op_mov op_add_imm op_add_imm;
    op_icache_touch op_mov op_and;
    op_icache_touch op_mov op_fload_post32;
    op_icache_touch op_mov op_fload_post32 op_shlr16;
    op_icache_touch op_mov op_load_l op_shll2;
    op_icache_touch op_mov op_load_pc_l;
    op_icache_touch op_mov op_load_post_b;
    op_icache_touch op_mov op_mov;
    op_icache_touch op_mov op_mov op_add_imm;
    op_icache_touch op_mov op_mov_imm;
    op_icache_touch op_mov op_mov_imm op_load_post_l;
    op_icache_touch op_mov op_set_pr op_end_chain;
    op_icache_touch op_mov op_shll;
    op_icache_touch op_mov op_shlr16 op_shlr8;
    op_icache_touch op_mov op_tst_imm;
    op_icache_touch op_mov op_tst_imm op_load_disp_b;
    op_icache_touch op_mov_imm;
    op_icache_touch op_mov_imm op_end_chain;
    op_icache_touch op_mov_imm op_fload32 op_mov_imm;
    op_icache_touch op_mov_imm op_fload_idx32 op_mov_imm;
    op_icache_touch op_mov_imm op_fload_post64 op_fload_post64;
    op_icache_touch op_mov_imm op_load_idx_l;
    op_icache_touch op_mov_imm op_load_pc_l;
    op_icache_touch op_mov_imm op_mov;
    op_icache_touch op_mov_imm op_mov_imm;
    op_icache_touch op_mov_imm op_mov_imm op_end_chain;
    op_icache_touch op_mov_imm op_shll op_mov_imm;
    op_icache_touch op_mov_imm op_store_l;
    op_icache_touch op_movt;
    op_icache_touch op_movt op_load_disp_l op_mov;
    op_icache_touch op_neg;
    op_icache_touch op_neg op_lds_fpul;
    op_icache_touch op_or;
    op_icache_touch op_or_imm op_end_bt;
    op_icache_touch op_pref;
    op_icache_touch op_rotcr;
    op_icache_touch op_rotcr op_rotcr;
    op_icache_touch op_save_pr;
    op_icache_touch op_save_pr op_cmp_hi op_end_indirect;
    op_icache_touch op_save_pr op_end_indirect;
    op_icache_touch op_save_pr op_load_post_l op_end_indirect;
    op_icache_touch op_save_reg op_end_indirect;
    op_icache_touch op_save_reg op_mov op_end_indirect;
    op_icache_touch op_save_reg op_mov_imm op_end_indirect;
    op_icache_touch op_save_t;
    op_icache_touch op_save_t op_add_imm op_end_saved_bf;
    op_icache_touch op_save_t op_fsub_dn op_end_saved_bf;
    op_icache_touch op_save_t op_mov op_end_saved_bt;
    op_icache_touch op_save_t op_rotcl;
    op_icache_touch op_save_t op_rotcl op_end_saved_bt;
    op_icache_touch op_set_pr op_end_chain;
    op_icache_touch op_sett op_extu_b op_load_post_b;
    op_icache_touch op_sett op_shar op_extu_b;
    op_icache_touch op_shar op_load_post_b;
    op_icache_touch op_shld;
    op_icache_touch op_shld op_add;
    op_icache_touch op_shld op_add_imm;
    op_icache_touch op_shll;
    op_icache_touch op_shll op_end_bf;
    op_icache_touch op_shll op_end_bt;
    op_icache_touch op_shll op_icache_touch op_end_bf;
    op_icache_touch op_shll op_load_disp_l op_add;
    op_icache_touch op_shll2;
    op_icache_touch op_shll8;
    op_icache_touch op_shlr;
    op_icache_touch op_shlr2;
    op_icache_touch op_shlr2 op_load_pc_l;
    op_icache_touch op_shlr8;
    op_icache_touch op_store_b;
    op_icache_touch op_store_b op_load_pc_w op_add;
    op_icache_touch op_store_disp_l;
    op_icache_touch op_store_disp_l op_store_disp_l;
    op_icache_touch op_store_l;
    op_icache_touch op_store_l op_add_imm;
    op_icache_touch op_store_pre_l;
    op_icache_touch op_store_pre_l op_fsub_dn op_fload_post32;
    op_icache_touch op_store_pre_l op_mov;
    op_icache_touch op_store_pre_l op_mov op_mov_imm;
    op_icache_touch op_store_pre_l op_mov op_store_pre_l;
    op_icache_touch op_store_pre_l op_mov_imm;
    op_icache_touch op_store_pre_l op_store_pre_l;
    op_icache_touch op_store_w;
    op_icache_touch op_sts_l_pr op_add_imm;
    op_icache_touch op_sub;
    op_icache_touch op_sub op_mov op_load_post_l;
    op_icache_touch op_tst;
    op_icache_touch op_tst op_end_bf;
    op_icache_touch op_tst op_end_bt;
    op_icache_touch op_tst op_mov;
    op_icache_touch op_tst op_mov op_end_bf;
    op_icache_touch op_tst op_save_t;
    op_icache_touch op_tst op_save_t op_store_w;
    op_icache_touch op_tst_imm;
    op_icache_touch op_tst_imm op_add;
    op_icache_touch op_tst_imm op_add_imm op_save_t;
    op_icache_touch op_tst_imm op_end_bf;
    op_icache_touch op_tst_imm op_end_chain;
    op_icache_touch op_tst_imm op_icache_touch op_add;
    op_icache_touch op_tst_imm op_mov;
    op_icache_touch op_tst_imm op_mov op_end_bt;
    op_lds_fpul op_add_imm;
    op_lds_fpul op_cmp_ge op_float_s;
    op_lds_fpul op_float_s;
    op_lds_fpul op_fsts;
    op_lds_fpul op_mov_imm;
    op_lds_fpul op_mov_imm op_fadd_dn;
    op_load_b op_addc;
    op_load_b op_extu_b;
    op_load_b op_extu_b op_cmp_eq_imm op_end_bf;
    op_load_b op_load_disp_l op_shll;
    op_load_disp_b op_store_disp_b;
    op_load_disp_l op_add;
    op_load_disp_l op_add_imm;
    op_load_disp_l op_end_chain;
    op_load_disp_l op_end_indirect;
    op_load_disp_l op_end_saved_bf;
    op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_disp_l op_add_imm op_shll;
    op_load_disp_l op_load_disp_l op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_l;
    op_load_disp_l op_load_l op_cmp_eq op_end_bt;
    op_load_disp_l op_load_l op_mov op_add_imm;
    op_load_disp_l op_mov;
    op_load_disp_l op_mov_imm;
    op_load_disp_l op_mov_imm op_shll8;
    op_load_disp_l op_shll;
    op_load_disp_l op_shll2;
    op_load_disp_l op_shll2 op_load_idx_l;
    op_load_disp_l op_tst;
    op_load_disp_l op_xor;
    op_load_idx_b op_extu_b op_add;
    op_load_idx_b op_extu_b op_add op_store_b;
    op_load_idx_b op_load_idx_b;
    op_load_idx_b op_load_idx_b op_icache_touch;
    op_load_idx_b op_store_b op_add_imm;
    op_load_idx_l op_and;
    op_load_idx_l op_end_saved_bt;
    op_load_l op_add;
    op_load_l op_add op_add;
    op_load_l op_add op_icache_touch;
    op_load_l op_cmp_hi op_end_bf;
    op_load_l op_end_indirect;
    op_load_l op_load_disp_l;
    op_load_l op_mov_imm;
    op_load_l op_shll2;
    op_load_l op_shll2 op_load_pc_l;
    op_load_l op_store_disp_l;
    op_load_l op_tst op_end_bt;
    op_load_pc_l op_add;
    op_load_pc_l op_add_imm;
    op_load_pc_l op_extu_b;
    op_load_pc_l op_load_l;
    op_load_pc_l op_load_l op_cmp_ge op_end_bf;
    op_load_pc_l op_load_l op_load_pc_l;
    op_load_pc_l op_load_pc_l;
    op_load_pc_l op_save_t;
    op_load_pc_l op_save_t op_cmp_pz op_end_saved_bt;
    op_load_pc_l op_shll2;
    op_load_pc_l op_shll2 op_add;
    op_load_pc_w op_add;
    op_load_pc_w op_load_l;
    op_load_post_b op_extu_b;
    op_load_post_b op_extu_b op_load_post_b;
    op_load_post_b op_extu_b op_load_post_b op_addc;
    op_load_post_b op_fmov32;
    op_load_post_b op_fmov32 op_load_pc_l op_extu_b;
    op_load_post_b op_load_post_b;
    op_load_post_b op_shar op_load_post_b;
    op_load_post_l op_end_indirect;
    op_load_post_l op_end_saved_bt;
    op_load_post_l op_icache_touch op_save_t;
    op_load_post_l op_load_l;
    op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_flds op_fipr_dn;
    op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_save_pr op_load_post_l op_end_indirect;
    op_load_post_l op_save_t;
    op_load_post_l op_save_t op_fipr_dn op_end_saved_bt;
    op_load_post_l op_save_t op_store_disp_l op_end_saved_bf;
    op_load_post_w op_add op_load_idx_b;
    op_load_post_w op_add_imm op_shar;
    op_load_post_w op_icache_touch op_add op_load_idx_b;
    op_load_post_w op_load_idx_b;
    op_load_post_w op_load_post_w;
    op_mov op_add;
    op_mov op_add_imm;
    op_mov op_add_imm op_add;
    op_mov op_add_imm op_exts_b;
    op_mov op_add_imm op_icache_touch op_save_t;
    op_mov op_end_indirect;
    op_mov op_end_saved_bf;
    op_mov op_end_saved_bt;
    op_mov op_fldi0;
    op_mov op_fload_post32;
    op_mov op_fload_post64;
    op_mov op_fload_post64 op_fadd_dn op_fldi1;
    op_mov op_fmov32 op_fmov32;
    op_mov op_icache_touch;
    op_mov op_icache_touch op_fstore_pre64;
    op_mov op_icache_touch op_fstore_pre64 op_dt;
    op_mov op_load_disp_w;
    op_mov op_load_l;
    op_mov op_load_l op_add_imm;
    op_mov op_load_pc_l;
    op_mov op_load_pc_w;
    op_mov op_load_post_l;
    op_mov op_mov;
    op_mov op_mov op_add_imm;
    op_mov op_mov op_set_pr op_end_chain;
    op_mov op_mov_imm;
    op_mov op_save_reg op_mov op_end_indirect;
    op_mov op_save_t;
    op_mov op_save_t op_shll;
    op_mov op_save_t op_shll op_end_saved_bt;
    op_mov op_set_pr op_end_chain;
    op_mov op_shld;
    op_mov op_shld op_or;
    op_mov op_shll;
    op_mov op_shll op_add;
    op_mov op_shll op_add_imm op_float_s;
    op_mov op_shll2;
    op_mov op_shll2 op_store_disp_l op_add;
    op_mov op_store_l;
    op_mov op_store_pre_l;
    op_mov_imm op_and;
    op_mov_imm op_cmp_ge op_end_bf;
    op_mov_imm op_end_indirect;
    op_mov_imm op_end_saved_bt;
    op_mov_imm op_fload_idx32;
    op_mov_imm op_fload_idx32 op_mov_imm;
    op_mov_imm op_load_disp_l;
    op_mov_imm op_load_disp_l op_load_disp_l;
    op_mov_imm op_load_idx_l;
    op_mov_imm op_load_l;
    op_mov_imm op_load_l op_mov;
    op_mov_imm op_save_t;
    op_mov_imm op_store_l;
    op_mov_imm op_sts_macl;
    op_movt op_end_chain;
    op_movt op_mov;
    op_mul_l op_load_disp_l;
    op_mul_l op_load_disp_l op_sts_macl;
    op_mul_l op_load_pc_l;
    op_mul_l op_mov_imm op_sts_macl;
    op_or_imm op_end_bt;
    op_pref op_add_imm;
    op_pref op_add_imm op_end_chain;
    op_pref op_add_imm op_fload_post64;
    op_pref op_end_chain;
    op_pref op_fload64 op_add_imm op_fldi1;
    op_pref op_mov;
    op_pref op_save_pr op_add_imm op_end_indirect;
    op_pref op_save_t op_add_imm op_end_saved_bf;
    op_pref op_save_t op_fsts;
    op_pref op_save_t op_fsts op_end_saved_bf;
    op_rotcr op_end_bf;
    op_rotl op_cmp_ge;
    op_rotl op_cmp_ge op_and_imm op_save_t;
    op_save_pr op_add_imm op_end_indirect;
    op_save_pr op_end_indirect;
    op_save_pr op_frchg;
    op_save_pr op_frchg op_end_indirect;
    op_save_pr op_fschg op_end_indirect;
    op_save_pr op_load_post_l op_end_indirect;
    op_save_pr op_store_disp_l op_end_indirect;
    op_save_pr op_store_l op_end_indirect;
    op_save_reg op_add op_end_indirect;
    op_save_reg op_add_imm op_end_indirect;
    op_save_reg op_end_indirect;
    op_save_reg op_load_disp_l op_end_indirect;
    op_save_reg op_load_l op_end_indirect;
    op_save_reg op_load_post_l op_end_indirect;
    op_save_reg op_mov op_end_indirect;
    op_save_reg op_mov_imm op_end_indirect;
    op_save_rel op_load_l op_end_indirect;
    op_save_t op_add;
    op_save_t op_add op_end_saved_bf;
    op_save_t op_add op_end_saved_bt;
    op_save_t op_add_imm;
    op_save_t op_add_imm op_end_saved_bf;
    op_save_t op_add_imm op_end_saved_bt;
    op_save_t op_extu_b;
    op_save_t op_extu_b op_end_saved_bf;
    op_save_t op_fdiv_dn op_end_saved_bt;
    op_save_t op_fload_post32;
    op_save_t op_fload_post32 op_end_saved_bf;
    op_save_t op_fmov32;
    op_save_t op_fmov32 op_end_saved_bf;
    op_save_t op_fmul_dn;
    op_save_t op_fmul_dn op_end_saved_bf;
    op_save_t op_fsts;
    op_save_t op_fsts op_end_saved_bt;
    op_save_t op_fsub_dn op_end_saved_bf;
    op_save_t op_mov op_end_saved_bf;
    op_save_t op_mov_imm op_end_saved_bt;
    op_save_t op_store_disp_l op_end_saved_bf;
    op_save_t op_store_disp_l op_end_saved_bt;
    op_save_t op_store_l;
    op_save_t op_store_l op_end_saved_bf;
    op_save_t op_store_l op_end_saved_bt;
    op_save_t op_tst_imm;
    op_set_pr op_end_chain;
    op_sett op_extu_b op_load_post_b;
    op_sett op_shar;
    op_sett op_shar op_extu_b;
    op_sett op_shar op_extu_b op_store_disp_b;
    op_sett op_shar op_icache_touch op_extu_b;
    op_shad op_add_imm op_tst;
    op_shad op_mov op_shll2;
    op_shad op_tst op_end_bt;
    op_shar op_load_post_b;
    op_shar op_store_l;
    op_shld op_end_bf;
    op_shld op_end_chain;
    op_shld op_swap_b;
    op_shld op_swap_b op_swap_w;
    op_shld op_swap_b op_swap_w op_swap_b;
    op_shll op_add;
    op_shll op_icache_touch op_mov op_add_imm;
    op_shll op_mov_imm;
    op_shll op_mul_l;
    op_shll16 op_or;
    op_shll16 op_or op_fsub_dn;
    op_shll16 op_save_t;
    op_shll2 op_add;
    op_shll2 op_add op_load_disp_l;
    op_shll2 op_load_idx_l;
    op_shll2 op_shll;
    op_shll2 op_shll op_add;
    op_shll2 op_shll op_add op_load_pc_w;
    op_shll2 op_shll op_shll;
    op_shll2 op_shll2;
    op_shll8 op_icache_touch op_cmp_ge;
    op_shll8 op_icache_touch op_cmp_ge op_shlr2;
    op_shll8 op_or;
    op_shlr op_dt;
    op_shlr op_dt op_or;
    op_shlr op_load_idx_l;
    op_shlr op_load_idx_l op_shll op_add;
    op_shlr16 op_add_imm;
    op_shlr16 op_add_imm op_exts_w;
    op_shlr16 op_add_imm op_exts_w op_cmp_ge;
    op_shlr16 op_shlr8;
    op_shlr16 op_store_w;
    op_shlr16 op_store_w op_add_imm op_fload_idx32;
    op_shlr2 op_shlr2;
    op_store_b op_add_imm;
    op_store_b op_add_imm op_load_post_w;
    op_store_disp_b op_save_t op_add_imm op_end_saved_bf;
    op_store_disp_l op_add;
    op_store_disp_l op_add_imm;
    op_store_disp_l op_end_indirect;
    op_store_disp_l op_end_saved_bf;
    op_store_disp_l op_end_saved_bt;
    op_store_disp_l op_fadd;
    op_store_disp_l op_fadd op_load_disp_l;
    op_store_disp_l op_load_disp_l;
    op_store_disp_l op_load_disp_l op_add_imm;
    op_store_disp_l op_load_l;
    op_store_disp_l op_load_pc_l;
    op_store_disp_l op_load_post_l;
    op_store_disp_l op_save_reg op_mov op_end_indirect;
    op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_disp_l op_load_disp_l;
    op_store_disp_l op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_l;
    op_store_disp_w op_mov;
    op_store_disp_w op_mov op_store_disp_w op_mov;
    op_store_idx_l op_add_imm;
    op_store_idx_l op_end_bt;
    op_store_idx_w op_dt;
    op_store_idx_w op_ftrc op_sts_fpul op_sub;
    op_store_l op_end_indirect;
    op_store_l op_load_disp_l;
    op_store_l op_load_l;
    op_store_l op_mov;
    op_store_l op_mov_imm;
    op_store_pre_l op_mov_imm;
    op_store_pre_l op_mov_imm op_store_pre_l;
    op_store_pre_l op_store_pre_l;
    op_store_pre_l op_store_pre_l op_store_pre_l op_store_pre_l;
    op_sts_fpul op_cmp_gt;
    op_sts_fpul op_cmp_gt op_shll2;
    op_sts_fpul op_cmp_gt op_shll2 op_end_bf;
    op_sts_l_pr op_add_imm;
    op_sts_l_pr op_add_imm op_load_pc_l;
    op_sts_l_pr op_add_imm op_load_pc_w;
    op_sts_l_pr op_load_pc_l;
    op_sts_macl op_add;
    op_sub op_store_idx_w;
    op_sub op_store_idx_w op_add_imm op_save_t;
    op_tst op_end_bf;
    op_tst op_end_bt;
    op_tst op_fstore_pre64 op_fstore_pre64;
    op_tst op_icache_touch op_end_bt;
    op_tst op_load_post_w;
    op_tst op_load_post_w op_end_bf;
    op_tst op_save_t;
    op_tst op_save_t op_mov op_end_saved_bt;
    op_tst_imm op_end_bf;
    op_tst_imm op_end_bt;
    op_tst_imm op_icache_touch op_add_imm;
    op_tst_imm op_icache_touch op_add_imm op_end_bf;
    op_tst_imm op_load_post_l op_save_t;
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
            // Both caches on.
            board.write32(0xff00_001c, 0x105).unwrap();
        }
        let blank = Op {
            handler: op_end_plain,
            data: 0,
        };
        let mut arena: Box<Arena> = vec![blank; ARENA_CAP].try_into().ok().unwrap();
        let is = |a: Handler, b: Handler| std::ptr::fn_addr_eq(a, b);
        let mut faults = 0;
        for (n, &(run, fused)) in SEQUENCES.iter().enumerate() {
            // Runs of accesses rarely get through on random addresses.
            let (mut finished, mut tries) = (0, 0);
            while finished < 20 {
                tries += 1;
                assert!(tries < 50_000, "sequence {n} never runs to its end");
                // Zeros after a block's end mean that no block follows it.
                arena[AT..AT + 16].fill(blank);
                for (op, &handler) in arena[AT..].iter_mut().zip(run) {
                    let imm = if is(handler, op_fallback_any::<Dispatch>) {
                        0x300c | random() & 0xff0 // ADD Rm,Rn
                    } else if is(handler, op_fallback_fpu::<Dispatch>) {
                        0xf000 | random() & 0xff0 // FADD FRm,FRn
                    } else {
                        operand(&mut random)
                    };
                    // Pairs start at an even register, vectors at a multiple of four.
                    let vector = [
                        op_ftrv::<Dispatch> as Handler,
                        op_ftrv_dn::<Dispatch>,
                        op_fipr_dn::<Dispatch>,
                    ]
                    .iter()
                    .any(|&v| is(handler, v));
                    let pair = if vector { 12 } else { 14 };
                    let [rn, rm, aux] = [pair, pair, 15].map(|mask| random() as u8 & mask);
                    op.handler = handler;
                    op.data = pack(rn, rm, u16::from(aux), imm);
                }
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
                let expected = run_one(run[0], plain);
                assert_eq!(run_one(fused, together), expected, "sequence {n}");
                faults += u32::from(expected.0 == FAULT_SENTINEL);
                finished += u32::from(expected.0 != FAULT_SENTINEL);
            }
        }
        assert!(faults > 100);
        // Through the cache first, then whatever was written back.
        for addr in (DATA..DATA + 1024).step_by(4) {
            let [plain, together] = boards.each_mut().map(|b| b.read32(addr));
            assert_eq!(together, plain, "{addr:08x}");
        }
        let [plain, together] = &boards;
        assert!(plain.ram() == together.ram());
    }
}
