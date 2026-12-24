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
    #[inline(always)]
    fn go(cpu: &mut Cpu, board: &mut Board, arena: &Arena, ip: usize, cycles: i32) -> i32 {
        let d = arena[ip & ARENA_MASK].data;
        C::run::<N>(cpu, board, arena, ip + 1, cycles, d)
    }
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
            $first::run::<follow!($($rest)+)>,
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
    op_add op_add_imm op_addc op_cmp_eq op_cmp_eq_imm op_cmp_ge op_cmp_hi op_cmp_hs op_cmp_pl
    op_cmp_pz op_div1 op_dt op_extu_b op_fadd op_fadd_dn op_fcmp_gt_dn op_fdiv_dn op_fipr_dn
    op_fldi0 op_fldi1 op_flds op_fload32 op_fload64 op_fload_idx32 op_fload_post32
    op_fload_post64 op_float_s op_fmac_dn op_fmov32 op_fmov64 op_fmul_dn op_fschg op_fsqrt_dn
    op_fstore32 op_fstore64 op_fstore_idx32 op_fstore_pre32 op_fstore_pre64 op_fsts op_fsub
    op_fsub_dn op_ftrc op_ftrv op_ftrv_dn op_icache_touch op_lds_fpul op_load_b op_load_disp_l
    op_load_idx_b op_load_idx_l op_load_l op_load_pc_l op_load_pc_w op_load_post_b
    op_load_post_l op_load_post_w op_mov op_mov_imm op_mul_l op_neg op_or op_or_imm op_pref
    op_rotcl op_save_pr op_save_reg op_save_t op_set_pr op_sett op_shad op_shar op_shld op_shll
    op_shll2 op_shlr16 op_shlr2 op_shlr8 op_store_b op_store_disp_b op_store_disp_l
    op_store_idx_b op_store_idx_w op_store_l op_store_pre_l op_store_w op_sts_fpul op_sts_l_pr
    op_sts_macl op_sub op_tst op_tst_imm;
    op_end_bf op_end_bt op_end_chain op_end_indirect op_end_saved_bf op_end_saved_bt
}

// Chosen by repeatedly merging the pair of adjacent ops, or runs, executed
// most often in captured profiling windows. Any choice executes the same.
#[rustfmt::skip]
static SEQUENCES: &[Sequence] = sequences! {
    op_add op_add;
    op_add op_add_imm;
    op_add op_extu_b;
    op_add op_load_idx_b;
    op_add_imm op_add_imm;
    op_add_imm op_cmp_ge op_end_bf;
    op_add_imm op_end_indirect;
    op_add_imm op_fstore_pre64;
    op_add_imm op_fstore_pre64 op_ftrv_dn op_fstore_pre64 op_store_l op_mov;
    op_add_imm op_ftrv;
    op_add_imm op_load_post_b;
    op_add_imm op_load_post_b op_shar op_load_post_b;
    op_add_imm op_load_post_b op_shar op_load_post_b op_add op_extu_b;
    op_add_imm op_save_t;
    op_add_imm op_shar;
    op_add_imm op_shar op_store_b op_add_imm;
    op_add_imm op_tst;
    op_addc op_sett op_shar op_extu_b;
    op_addc op_sett op_shar op_extu_b op_store_idx_b;
    op_cmp_eq op_end_bf;
    op_cmp_eq op_end_bt;
    op_cmp_eq op_icache_touch op_end_bt;
    op_cmp_eq_imm op_end_bf;
    op_cmp_eq_imm op_end_bt;
    op_cmp_ge op_end_bf;
    op_cmp_ge op_end_bt;
    op_cmp_ge op_save_t op_add_imm op_end_saved_bf;
    op_cmp_hi op_end_bf;
    op_cmp_hs op_end_bf;
    op_cmp_pz op_end_bt;
    op_div1 op_rotcl;
    op_div1 op_rotcl op_div1 op_rotcl;
    op_dt op_flds;
    op_dt op_flds op_icache_touch op_fldi1 op_fdiv_dn;
    op_dt op_fstore_pre64 op_fsub_dn;
    op_extu_b op_add;
    op_extu_b op_add op_addc;
    op_extu_b op_add op_addc op_add;
    op_extu_b op_load_post_b;
    op_extu_b op_load_post_b op_add;
    op_extu_b op_load_post_b op_addc;
    op_extu_b op_load_post_b op_extu_b op_load_post_b op_add;
    op_extu_b op_load_post_b op_extu_b op_load_post_b op_addc;
    op_extu_b op_load_post_b op_icache_touch op_add op_load_idx_b op_dt;
    op_extu_b op_mov_imm;
    op_extu_b op_mul_l op_mov_imm op_sts_macl;
    op_fadd op_fadd;
    op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd op_fsub;
    op_fadd op_fadd op_fadd op_fschg;
    op_fadd op_fadd op_fadd op_fschg op_fstore32;
    op_fadd op_fadd op_fadd op_fschg op_fstore32 op_fadd;
    op_fadd_dn op_fldi1;
    op_fadd_dn op_fldi1 op_fmul_dn op_fload_post64;
    op_fadd_dn op_fldi1 op_fmul_dn op_fload_post64 op_icache_touch op_add_imm;
    op_fcmp_gt_dn op_end_bf;
    op_fdiv_dn op_end_saved_bt;
    op_fipr_dn op_end_saved_bt;
    op_fipr_dn op_fmov32;
    op_fipr_dn op_fmov32 op_fsqrt_dn;
    op_fipr_dn op_fmov32 op_fsqrt_dn op_save_pr op_end_indirect;
    op_fldi0 op_fcmp_gt_dn;
    op_fldi0 op_fcmp_gt_dn op_fload64 op_add_imm;
    op_fldi0 op_fcmp_gt_dn op_fload64 op_add_imm op_fload_post64 op_end_bf;
    op_fldi0 op_fsub_dn;
    op_fldi1 op_fdiv_dn;
    op_fldi1 op_save_t op_fdiv_dn op_end_saved_bt;
    op_flds op_fipr_dn;
    op_fload32 op_fload32;
    op_fload32 op_fload32 op_fsub_dn;
    op_fload32 op_fmul_dn;
    op_fload32 op_mov_imm;
    op_fload64 op_add_imm;
    op_fload_idx32 op_mov_imm;
    op_fload_post32 op_fload_post32;
    op_fload_post32 op_fmul_dn;
    op_fload_post64 op_end_bf;
    op_fload_post64 op_fload_post64;
    op_fload_post64 op_fload_post64 op_fload_post64 op_fload_post64;
    op_float_s op_load_disp_l op_shll2;
    op_float_s op_load_disp_l op_shll2 op_fstore_idx32;
    op_float_s op_load_disp_l op_shll2 op_fstore_idx32 op_shlr2;
    op_float_s op_load_disp_l op_shll2 op_fstore_idx32 op_shlr2 op_end_chain;
    op_fmac_dn op_fmov32;
    op_fmov32 op_fmov32;
    op_fmov32 op_fmul_dn;
    op_fmov64 op_fmov64;
    op_fmul_dn op_fload_post64;
    op_fmul_dn op_fstore_pre64;
    op_fstore64 op_add_imm;
    op_fstore_idx32 op_fstore_idx32;
    op_fstore_idx32 op_fstore_idx32 op_dt;
    op_fstore_idx32 op_fstore_idx32 op_dt op_fstore_idx32;
    op_fstore_idx32 op_fstore_idx32 op_dt op_fstore_idx32 op_fschg;
    op_fstore_idx32 op_fsub;
    op_fstore_idx32 op_fsub op_fstore_idx32 op_fsub;
    op_fstore_idx32 op_mov_imm;
    op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre64 op_fload_post64;
    op_fstore_pre64 op_fload_post64 op_fstore_pre64 op_fload_post64;
    op_fstore_pre64 op_fload_post64 op_fstore_pre64 op_fload_post64 op_add_imm op_ftrv;
    op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64 op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fsub_dn;
    op_fstore_pre64 op_fsub_dn op_icache_touch;
    op_fstore_pre64 op_ftrv_dn op_fstore_pre64;
    op_fstore_pre64 op_ftrv_dn op_fstore_pre64 op_store_l op_mov;
    op_fsub op_fload64;
    op_fsub op_fload64 op_fsub;
    op_fsub op_fload64 op_fsub op_fload_post64;
    op_fsub op_icache_touch op_fload_post64;
    op_fsub op_icache_touch op_fload_post64 op_fadd;
    op_fsub_dn op_fload32 op_fload32 op_fsub_dn;
    op_fsub_dn op_fload32 op_fload32 op_fsub_dn op_fldi0 op_fsub_dn;
    op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_ftrc op_sts_fpul op_sub;
    op_ftrc op_sts_fpul op_sub;
    op_ftrv op_fload_post64 op_fload_post64;
    op_ftrv op_fload_post64 op_fload_post64 op_fmov64 op_fmov64;
    op_ftrv_dn op_fstore_pre64;
    op_icache_touch op_add;
    op_icache_touch op_add op_end_bt;
    op_icache_touch op_add op_load_idx_b;
    op_icache_touch op_add op_load_idx_b op_dt;
    op_icache_touch op_add op_mov_imm op_cmp_ge op_end_bf;
    op_icache_touch op_add_imm;
    op_icache_touch op_add_imm op_end_chain;
    op_icache_touch op_cmp_ge op_end_bt;
    op_icache_touch op_cmp_pl;
    op_icache_touch op_end_bf;
    op_icache_touch op_end_bt;
    op_icache_touch op_extu_b op_load_post_b op_add;
    op_icache_touch op_fadd_dn;
    op_icache_touch op_fadd_dn op_fldi0;
    op_icache_touch op_fadd_dn op_fldi0 op_dt op_fstore_pre64 op_fsub_dn;
    op_icache_touch op_fcmp_gt_dn;
    op_icache_touch op_fldi0;
    op_icache_touch op_fldi1 op_fdiv_dn;
    op_icache_touch op_fload_post32;
    op_icache_touch op_fload_post32 op_fload_post32;
    op_icache_touch op_fload_post32 op_fload_post32 op_fload_post32 op_fload_post32;
    op_icache_touch op_fload_post64;
    op_icache_touch op_fload_post64 op_end_bf;
    op_icache_touch op_fmov32;
    op_icache_touch op_fstore_idx32 op_fsub op_fstore_idx32 op_fsub;
    op_icache_touch op_ftrv op_fload_post64 op_fload_post64 op_fmov64 op_fmov64;
    op_icache_touch op_lds_fpul;
    op_icache_touch op_load_disp_l;
    op_icache_touch op_load_disp_l op_add op_add_imm;
    op_icache_touch op_load_disp_l op_add_imm;
    op_icache_touch op_load_disp_l op_cmp_eq op_end_bf;
    op_icache_touch op_load_l;
    op_icache_touch op_load_l op_add_imm;
    op_icache_touch op_load_pc_l;
    op_icache_touch op_load_pc_l op_load_l;
    op_icache_touch op_load_pc_l op_mov;
    op_icache_touch op_load_pc_w;
    op_icache_touch op_load_post_b;
    op_icache_touch op_load_post_b op_add;
    op_icache_touch op_load_post_b op_add op_load_post_w op_load_idx_b;
    op_icache_touch op_load_post_b op_load_post_b;
    op_icache_touch op_load_post_l;
    op_icache_touch op_mov;
    op_icache_touch op_mov op_add_imm;
    op_icache_touch op_mov op_add_imm op_add_imm;
    op_icache_touch op_mov op_add_imm op_mov op_shld op_or;
    op_icache_touch op_mov op_shlr16 op_shlr8;
    op_icache_touch op_mov op_shlr16 op_shlr8 op_mov_imm;
    op_icache_touch op_mov_imm;
    op_icache_touch op_mov_imm op_add_imm op_cmp_ge op_end_bf;
    op_icache_touch op_neg;
    op_icache_touch op_or_imm op_end_bt;
    op_icache_touch op_save_pr op_end_indirect;
    op_icache_touch op_save_t;
    op_icache_touch op_save_t op_add_imm op_end_saved_bf;
    op_icache_touch op_save_t op_mov op_end_saved_bt;
    op_icache_touch op_sett op_shar op_extu_b;
    op_icache_touch op_sett op_shar op_extu_b op_store_b;
    op_icache_touch op_sett op_shar op_extu_b op_store_disp_b;
    op_icache_touch op_shld;
    op_icache_touch op_shld op_add_imm;
    op_icache_touch op_shll;
    op_icache_touch op_shll op_load_disp_l op_add;
    op_icache_touch op_shll op_load_disp_l op_add op_load_b;
    op_icache_touch op_shll op_load_disp_l op_add op_load_b op_mul_l;
    op_icache_touch op_store_idx_w op_ftrc op_sts_fpul op_sub;
    op_icache_touch op_store_pre_l;
    op_icache_touch op_store_w;
    op_icache_touch op_store_w op_ftrc op_sts_fpul op_sub;
    op_icache_touch op_tst;
    op_icache_touch op_tst op_icache_touch op_save_t op_mov op_end_saved_bt;
    op_icache_touch op_tst_imm;
    op_icache_touch op_tst_imm op_add;
    op_icache_touch op_tst_imm op_add op_save_t op_fsts op_end_saved_bt;
    op_icache_touch op_tst_imm op_icache_touch op_add;
    op_load_b op_addc;
    op_load_b op_extu_b;
    op_load_disp_l op_add;
    op_load_disp_l op_end_indirect;
    op_load_disp_l op_end_saved_bf;
    op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_l;
    op_load_disp_l op_shll2;
    op_load_disp_l op_tst;
    op_load_disp_l op_tst op_icache_touch op_add op_end_bt;
    op_load_idx_b op_extu_b op_add;
    op_load_idx_b op_extu_b op_add op_store_b;
    op_load_idx_b op_extu_b op_add op_store_b op_add_imm op_load_post_w;
    op_load_idx_b op_extu_b op_add op_store_b op_icache_touch op_add_imm;
    op_load_idx_b op_store_b op_add_imm op_store_b op_add_imm op_load_post_w;
    op_load_idx_b op_sts_macl;
    op_load_idx_b op_sts_macl op_extu_b op_mul_l op_mov_imm op_sts_macl;
    op_load_l op_end_indirect;
    op_load_pc_l op_load_l;
    op_load_pc_l op_shll2 op_add;
    op_load_post_b op_addc op_sett op_shar op_extu_b op_store_idx_b;
    op_load_post_b op_extu_b;
    op_load_post_b op_extu_b op_load_post_b op_addc;
    op_load_post_b op_extu_b op_load_post_w;
    op_load_post_b op_extu_b op_load_post_w op_add op_load_idx_b;
    op_load_post_b op_extu_b op_load_post_w op_icache_touch op_add op_load_idx_b;
    op_load_post_b op_shar op_load_post_b;
    op_load_post_b op_shar op_load_post_b op_dt;
    op_load_post_b op_shar op_load_post_b op_dt op_store_disp_b;
    op_load_post_l op_end_indirect;
    op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_save_t;
    op_load_post_l op_save_t op_fipr_dn op_end_saved_bt;
    op_load_post_w op_load_idx_b;
    op_mov op_add;
    op_mov op_add_imm;
    op_mov op_end_indirect;
    op_mov op_end_saved_bt;
    op_mov op_save_t;
    op_mov op_shld;
    op_mov op_shld op_or;
    op_mov op_shll;
    op_mov op_shll op_add;
    op_mov op_shll2;
    op_mov_imm op_cmp_ge op_end_bf;
    op_mov_imm op_end_indirect;
    op_mov_imm op_load_idx_l;
    op_mov_imm op_load_l;
    op_mov_imm op_sts_macl;
    op_mul_l op_mov_imm op_sts_macl;
    op_or_imm op_end_bt;
    op_pref op_add_imm;
    op_pref op_add_imm op_fload_post64;
    op_pref op_add_imm op_fload_post64 op_fmul_dn op_fstore_pre64;
    op_pref op_add_imm op_load_post_l op_load_post_l;
    op_pref op_add_imm op_load_post_l op_load_post_l op_flds op_fipr_dn;
    op_pref op_icache_touch op_add_imm op_end_chain;
    op_save_pr op_end_indirect;
    op_save_pr op_load_post_l op_end_indirect;
    op_save_reg op_load_disp_l op_end_indirect;
    op_save_reg op_mov op_end_indirect;
    op_save_t op_add;
    op_save_t op_add op_end_saved_bf;
    op_save_t op_add_imm;
    op_save_t op_add_imm op_end_saved_bf;
    op_save_t op_extu_b;
    op_save_t op_extu_b op_end_saved_bf;
    op_save_t op_fdiv_dn op_end_saved_bt;
    op_save_t op_fsts;
    op_save_t op_fsts op_end_saved_bt;
    op_set_pr op_end_chain;
    op_sett op_extu_b op_load_post_b op_extu_b op_load_post_b op_addc;
    op_sett op_shar;
    op_sett op_shar op_extu_b;
    op_sett op_shar op_extu_b op_store_disp_b;
    op_sett op_shar op_extu_b op_store_disp_b op_load_b op_extu_b;
    op_shad op_add_imm op_tst;
    op_shad op_add_imm op_tst op_icache_touch op_or_imm op_end_bt;
    op_shar op_load_post_b;
    op_shll op_add;
    op_shll op_end_bf;
    op_shll2 op_add;
    op_shlr16 op_shlr8;
    op_store_b op_add_imm;
    op_store_b op_add_imm op_load_post_w;
    op_store_b op_add_imm op_store_b op_add_imm op_load_post_w;
    op_store_disp_l op_fadd;
    op_store_disp_l op_fadd op_load_disp_l;
    op_store_disp_l op_load_disp_l;
    op_store_disp_l op_store_disp_l;
    op_store_idx_w op_ftrc op_sts_fpul op_sub;
    op_store_idx_w op_ftrc op_sts_fpul op_sub op_store_idx_w;
    op_store_idx_w op_ftrc op_sts_fpul op_sub op_store_idx_w op_dt;
    op_store_l op_mov;
    op_store_pre_l op_store_pre_l;
    op_store_pre_l op_store_pre_l op_store_pre_l op_store_pre_l;
    op_sts_l_pr op_add_imm;
    op_sub op_store_idx_w;
    op_sub op_store_idx_w op_add_imm op_save_t;
    op_sub op_store_idx_w op_add_imm op_save_t op_load_disp_l op_end_saved_bf;
    op_tst op_end_bf;
    op_tst op_end_bt;
};
