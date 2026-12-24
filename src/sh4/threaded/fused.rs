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
    op_fcmp_gt op_fdiv op_fipr op_fldi0 op_fldi1 op_flds op_fload32 op_fload64 op_fload_idx32
    op_fload_post32 op_fload_post64 op_float op_fmac op_fmac_chop op_fmov32 op_fmov64 op_fmul
    op_frchg op_fsca op_fschg op_fsqrt op_fstore32 op_fstore64 op_fstore_idx32 op_fstore_pre32
    op_fstore_pre64 op_fsts op_fsub op_ftrc op_ftrv op_lds_fpul op_lds_l_pr op_load_b
    op_load_disp_l op_load_idx_b op_load_idx_l op_load_l op_load_post_b op_load_post_l
    op_load_post_w op_mov op_mov_imm op_movt op_mul_l op_or op_or_imm op_pref op_rotcl op_save_t
    op_set_pr op_sett op_shad op_shar op_shld op_shll op_shll2 op_shll8 op_shlr op_shlr16
    op_shlr2 op_shlr8 op_store_b op_store_disp_b op_store_disp_l op_store_disp_w op_store_idx_b
    op_store_idx_w op_store_l op_store_pre_l op_store_w op_sts_fpul op_sts_l_pr op_sts_macl
    op_sub op_tst op_tst_imm;
    op_end_bf op_end_bt op_end_chain op_end_jsr op_end_rts op_end_saved_bt
}

// Chosen by repeatedly merging the pair of adjacent ops, or runs, executed
// most often in captured profiling windows. Any choice executes the same.
// Runs stop at four ops: longer ones are whole loops of particular programs,
// and gained at most 2%. Stopping at pairs costs 4 to 8%.
// Tables of 200 and 300 runs cost 5 to 10%, and 800 gained nothing.
#[rustfmt::skip]
static SEQUENCES: &[Sequence] = sequences! {
    op_add op_add;
    op_add op_add op_end_bf;
    op_add op_add_imm;
    op_add op_add_imm op_load_l;
    op_add op_end_bf;
    op_add op_end_bt;
    op_add op_extu_b;
    op_add op_extu_b op_load_idx_b;
    op_add op_load_disp_l;
    op_add op_load_idx_b;
    op_add op_load_l;
    op_add op_load_post_b op_shar op_load_post_b;
    op_add op_load_post_w op_load_idx_b;
    op_add op_mov;
    op_add op_mov_imm;
    op_add op_mov_imm op_cmp_ge op_end_bf;
    op_add op_shll2;
    op_add op_store_disp_l;
    op_add op_store_disp_l op_load_post_l op_load_l;
    op_add op_store_disp_l op_store_disp_l;
    op_add_imm op_add_imm;
    op_add_imm op_add_imm op_tst op_end_bf;
    op_add_imm op_cmp_ge;
    op_add_imm op_cmp_ge op_end_bt;
    op_add_imm op_end_bf;
    op_add_imm op_exts_w;
    op_add_imm op_exts_w op_cmp_ge;
    op_add_imm op_exts_w op_cmp_ge op_store_w;
    op_add_imm op_fcmp_gt;
    op_add_imm op_fcmp_gt op_flds op_fipr;
    op_add_imm op_fldi0;
    op_add_imm op_fldi0 op_add_imm op_fload_post64;
    op_add_imm op_fload_post64;
    op_add_imm op_fload_post64 op_end_bf;
    op_add_imm op_float;
    op_add_imm op_float op_lds_fpul;
    op_add_imm op_fmul;
    op_add_imm op_fstore_pre64;
    op_add_imm op_lds_fpul;
    op_add_imm op_lds_l_pr;
    op_add_imm op_load_disp_l;
    op_add_imm op_mov_imm;
    op_add_imm op_pref op_add_imm;
    op_add_imm op_set_pr op_end_chain;
    op_add_imm op_shar;
    op_add_imm op_shll;
    op_add_imm op_store_l;
    op_add_imm op_sub;
    op_add_imm op_tst;
    op_addc op_sett;
    op_addc op_sett op_shar;
    op_addc op_sett op_shar op_extu_b;
    op_addc op_store_idx_b;
    op_addc op_store_idx_b op_shar;
    op_addc op_store_idx_b op_shar op_store_idx_b;
    op_and op_fsts;
    op_and op_mov_imm;
    op_and_imm op_mov_imm op_shll2;
    op_cmp_eq op_end_bf;
    op_cmp_eq op_end_bt;
    op_cmp_eq_imm op_end_bf;
    op_cmp_eq_imm op_end_bt;
    op_cmp_ge op_add op_end_bf;
    op_cmp_ge op_add_imm op_end_bf;
    op_cmp_ge op_end_bf;
    op_cmp_ge op_end_bt;
    op_cmp_ge op_float;
    op_cmp_ge op_float op_fmov32 op_fmul;
    op_cmp_gt op_end_bf;
    op_cmp_hi op_end_bf;
    op_cmp_hi op_end_rts;
    op_cmp_hs op_end_bf;
    op_cmp_pl op_end_bt;
    op_cmp_pl op_mov_imm;
    op_cmp_pz op_end_bf;
    op_cmp_pz op_end_bt;
    op_dt op_add op_add;
    op_dt op_add op_end_bf;
    op_dt op_pref op_add_imm;
    op_dt op_store_b op_add_imm;
    op_dt op_store_b op_add_imm op_end_bf;
    op_dt op_store_disp_b;
    op_dt op_store_disp_b op_add_imm op_end_bf;
    op_extu_b op_add;
    op_extu_b op_end_bf;
    op_extu_b op_load_post_b;
    op_extu_b op_load_post_b op_add;
    op_extu_b op_load_post_b op_add op_load_idx_b;
    op_extu_b op_load_post_b op_add op_load_post_w;
    op_extu_b op_load_post_b op_extu_b op_load_post_b;
    op_extu_b op_mov_imm;
    op_extu_b op_mov_imm op_cmp_eq op_end_bt;
    op_extu_b op_mul_l op_mov_imm op_sts_macl;
    op_fadd op_fadd;
    op_fadd op_fadd op_fadd op_fadd;
    op_fadd op_fadd op_ftrc op_sts_fpul;
    op_fadd op_fldi0;
    op_fadd op_fldi0 op_dt;
    op_fadd op_fldi1;
    op_fadd op_fldi1 op_fmul;
    op_fadd op_fmul;
    op_fadd op_fmul op_fadd op_fmul;
    op_fadd op_fschg;
    op_fadd op_fschg op_fstore32;
    op_fadd op_fstore_idx32;
    op_fadd op_load_disp_l;
    op_fcmp_gt op_add_imm op_end_bf;
    op_fcmp_gt op_end_bf;
    op_fcmp_gt op_end_bt;
    op_fcmp_gt op_fload_post32 op_fmul;
    op_fipr op_end_bt;
    op_fipr op_fmov32;
    op_fipr op_fmov32 op_end_bf;
    op_fipr op_fmov32 op_fsqrt;
    op_fipr op_fmov32 op_fsqrt op_end_rts;
    op_fipr op_tst_imm op_load_post_l;
    op_fldi0 op_dt;
    op_fldi0 op_fadd op_fldi1;
    op_fldi0 op_fcmp_gt;
    op_fldi0 op_fcmp_gt op_fload64;
    op_fldi0 op_fipr;
    op_fldi0 op_fipr op_pref op_add_imm;
    op_fldi0 op_fldi0;
    op_fldi0 op_fldi0 op_fldi0;
    op_fldi0 op_fsub;
    op_fldi1 op_end_bf;
    op_fldi1 op_fdiv;
    op_fldi1 op_fdiv op_fsts;
    op_fldi1 op_fdiv op_fsts op_fcmp_gt;
    op_fldi1 op_fdiv op_load_post_l;
    op_fldi1 op_fload_post32 op_fload_post32;
    op_flds op_fipr;
    op_flds op_fipr op_fldi1 op_fdiv;
    op_flds op_fmov32 op_fsts;
    op_flds op_sts_fpul;
    op_fload32 op_fload32;
    op_fload32 op_fload32 op_fsub;
    op_fload32 op_fmul;
    op_fload32 op_fmul op_fmul;
    op_fload64 op_add_imm;
    op_fload64 op_fsub op_fload_post64;
    op_fload_idx32 op_mov;
    op_fload_idx32 op_mov_imm;
    op_fload_idx32 op_mov_imm op_fmul op_fstore_idx32;
    op_fload_post32 op_end_bf;
    op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32;
    op_fload_post32 op_fload_post32 op_fload_post32 op_fldi0;
    op_fload_post32 op_fload_post32 op_fload_post32 op_fload_post32;
    op_fload_post32 op_fmul;
    op_fload_post64 op_add_imm;
    op_fload_post64 op_add_imm op_fstore_pre64;
    op_fload_post64 op_fload_post64;
    op_fload_post64 op_fload_post64 op_add_imm op_end_bf;
    op_fload_post64 op_fload_post64 op_fload_post64 op_fload_post64;
    op_fload_post64 op_fmul op_fstore_pre64;
    op_fload_post64 op_mov;
    op_fload_post64 op_mov_imm;
    op_fload_post64 op_pref op_end_chain;
    op_fmac op_fmov32;
    op_fmac op_shll2 op_fload_idx32 op_mov;
    op_fmac_chop op_fmov32;
    op_fmov32 op_fdiv;
    op_fmov32 op_fdiv op_end_bt;
    op_fmov32 op_fmov32;
    op_fmov32 op_fmov32 op_fmac op_fmov32;
    op_fmov32 op_fmul;
    op_fmov32 op_fmul op_fmov32 op_sts_fpul;
    op_fmov32 op_fsts;
    op_fmov32 op_sts_fpul;
    op_fmov64 op_fmov64;
    op_fmov64 op_fmov64 op_fadd op_fadd;
    op_fmov64 op_fmov64 op_fmov64 op_fmov64;
    op_fmul op_fstore_idx32;
    op_fmul op_fstore_pre64;
    op_fmul op_fstore_pre64 op_fmul op_fstore_pre64;
    op_frchg op_end_rts;
    op_frchg op_fschg;
    op_fschg op_add_imm;
    op_fschg op_end_rts;
    op_fschg op_pref op_add_imm;
    op_fschg op_shld;
    op_fstore32 op_add_imm;
    op_fstore32 op_end_rts;
    op_fstore32 op_fload32;
    op_fstore32 op_fload32 op_fcmp_gt op_end_bf;
    op_fstore64 op_add_imm;
    op_fstore64 op_add_imm op_fstore64;
    op_fstore64 op_add_imm op_fstore64 op_add_imm;
    op_fstore_idx32 op_dt;
    op_fstore_idx32 op_dt op_fstore_idx32;
    op_fstore_idx32 op_dt op_fstore_idx32 op_fschg;
    op_fstore_idx32 op_shlr2;
    op_fstore_idx32 op_shlr2 op_end_chain;
    op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre32 op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre32 op_fstore_pre32 op_fstore_pre32 op_end_rts;
    op_fstore_pre32 op_fstore_pre32 op_fstore_pre32 op_fstore_pre32;
    op_fstore_pre64 op_add_imm op_fstore_pre64;
    op_fstore_pre64 op_exts_w;
    op_fstore_pre64 op_exts_w op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fstore_pre64 op_add_imm;
    op_fstore_pre64 op_fstore_pre64 op_fstore_pre64 op_fstore_pre64;
    op_fstore_pre64 op_fsub op_pref op_add_imm;
    op_fsts op_end_bf;
    op_fsts op_mov op_save_t;
    op_fsts op_mov op_save_t op_shar;
    op_fsub op_end_bf;
    op_fsub op_fload32 op_fload32 op_fsub;
    op_fsub op_fload_post32;
    op_fsub op_fload_post64;
    op_fsub op_fload_post64 op_fadd;
    op_fsub op_fstore_idx32;
    op_fsub op_fstore_idx32 op_fsub op_fstore_idx32;
    op_fsub op_fsub;
    op_fsub op_pref op_add_imm;
    op_ftrc op_fmov32 op_sts_fpul;
    op_ftrc op_fmov32 op_sts_fpul op_shlr16;
    op_ftrc op_sts_fpul;
    op_ftrc op_sts_fpul op_sub;
    op_ftrc op_sts_fpul op_sub op_store_idx_w;
    op_ftrc op_sts_fpul op_sub op_store_w;
    op_ftrv op_add_imm;
    op_ftrv op_fldi0 op_dt;
    op_ftrv op_fldi0 op_dt op_load_post_l;
    op_ftrv op_fload_post32;
    op_ftrv op_fload_post32 op_fldi0;
    op_ftrv op_fload_post64 op_fload_post64;
    op_ftrv op_fschg;
    op_ftrv op_fstore_pre64;
    op_ftrv op_fstore_pre64 op_fload_post64;
    op_ftrv op_fstore_pre64 op_fload_post64 op_fstore_pre64;
    op_ftrv op_fstore_pre64 op_fstore_pre64 op_add_imm;
    op_ftrv op_fstore_pre64 op_store_l op_mov;
    op_lds_fpul op_add_imm;
    op_lds_fpul op_float;
    op_lds_fpul op_float op_load_disp_l op_shll2;
    op_lds_fpul op_fsca;
    op_lds_fpul op_mov op_shll;
    op_load_b op_extu_b;
    op_load_disp_l op_add;
    op_load_disp_l op_add op_add_imm;
    op_load_disp_l op_add_imm;
    op_load_disp_l op_add_imm op_store_disp_l;
    op_load_disp_l op_cmp_eq op_end_bf;
    op_load_disp_l op_load_disp_l;
    op_load_disp_l op_load_l;
    op_load_disp_l op_load_l op_mov op_add_imm;
    op_load_disp_l op_mov;
    op_load_disp_l op_mov op_shll8 op_cmp_ge;
    op_load_disp_l op_mov_imm;
    op_load_disp_l op_shll;
    op_load_disp_l op_shll2;
    op_load_disp_l op_shll2 op_load_idx_l;
    op_load_disp_l op_tst op_end_bf;
    op_load_idx_b op_store_b op_add_imm;
    op_load_idx_l op_and;
    op_load_l op_add_imm;
    op_load_l op_add_imm op_cmp_hs op_end_bf;
    op_load_l op_cmp_eq op_end_bf;
    op_load_l op_load_disp_l;
    op_load_l op_load_l;
    op_load_l op_mov;
    op_load_l op_mov_imm;
    op_load_l op_mov_imm op_load_l;
    op_load_l op_shll2;
    op_load_l op_tst_imm;
    op_load_l op_tst_imm op_fload_post32 op_end_bf;
    op_load_post_b op_add op_load_post_w op_load_idx_b;
    op_load_post_b op_extu_b;
    op_load_post_b op_extu_b op_extu_b;
    op_load_post_b op_extu_b op_extu_b op_sett;
    op_load_post_b op_extu_b op_load_post_b;
    op_load_post_b op_extu_b op_load_post_w;
    op_load_post_b op_fmov32;
    op_load_post_b op_fmov32 op_mov_imm op_extu_b;
    op_load_post_b op_load_post_b;
    op_load_post_b op_load_post_b op_add_imm;
    op_load_post_b op_load_post_b op_extu_b op_load_post_b;
    op_load_post_b op_shar;
    op_load_post_b op_shar op_load_post_b;
    op_load_post_l op_add_imm;
    op_load_post_l op_dt;
    op_load_post_l op_dt op_flds;
    op_load_post_l op_end_chain;
    op_load_post_l op_end_rts;
    op_load_post_l op_load_l;
    op_load_post_l op_load_post_l;
    op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l op_end_rts;
    op_load_post_l op_load_post_l op_load_post_l op_load_post_l;
    op_load_post_l op_tst_imm op_load_post_l;
    op_load_post_w op_load_idx_b;
    op_load_post_w op_load_post_w;
    op_mov op_add_imm;
    op_mov op_add_imm op_add_imm;
    op_mov op_add_imm op_add_imm op_end_chain;
    op_mov op_add_imm op_exts_b;
    op_mov op_add_imm op_mov;
    op_mov op_add_imm op_pref;
    op_mov op_end_bf;
    op_mov op_end_bt;
    op_mov op_end_jsr;
    op_mov op_fload_post32;
    op_mov op_load_disp_l op_shll2;
    op_mov op_load_l op_shll2;
    op_mov op_mov;
    op_mov op_mov op_add_imm;
    op_mov op_mov_imm;
    op_mov op_save_t;
    op_mov op_set_pr op_end_chain;
    op_mov op_shll;
    op_mov op_shll op_add;
    op_mov op_shll op_add op_add_imm;
    op_mov op_shll op_mov;
    op_mov op_shll2;
    op_mov op_shlr16 op_shlr8;
    op_mov op_store_disp_w;
    op_mov op_store_l;
    op_mov op_tst_imm;
    op_mov_imm op_add;
    op_mov_imm op_add_imm;
    op_mov_imm op_add_imm op_cmp_ge op_end_bf;
    op_mov_imm op_and;
    op_mov_imm op_and_imm;
    op_mov_imm op_cmp_ge op_end_bt;
    op_mov_imm op_cmp_hi op_end_bf;
    op_mov_imm op_end_bt;
    op_mov_imm op_end_jsr;
    op_mov_imm op_extu_b;
    op_mov_imm op_fadd;
    op_mov_imm op_fload32;
    op_mov_imm op_fload_idx32;
    op_mov_imm op_fload_idx32 op_mov_imm;
    op_mov_imm op_fload_post64 op_fload_post64;
    op_mov_imm op_fmov32;
    op_mov_imm op_fmov32 op_ftrc;
    op_mov_imm op_fstore_idx32;
    op_mov_imm op_load_disp_l;
    op_mov_imm op_load_disp_l op_load_l;
    op_mov_imm op_load_idx_l;
    op_mov_imm op_load_idx_l op_shad;
    op_mov_imm op_load_l;
    op_mov_imm op_load_l op_load_disp_l;
    op_mov_imm op_load_l op_load_disp_l op_end_jsr;
    op_mov_imm op_load_l op_load_l;
    op_mov_imm op_load_l op_load_l op_end_jsr;
    op_mov_imm op_load_l op_mov_imm;
    op_mov_imm op_load_l op_tst op_end_bf;
    op_mov_imm op_mov;
    op_mov_imm op_mov op_add_imm;
    op_mov_imm op_mov op_mov op_end_jsr;
    op_mov_imm op_mov_imm;
    op_mov_imm op_mov_imm op_end_jsr;
    op_mov_imm op_mov_imm op_load_l;
    op_mov_imm op_shll;
    op_mov_imm op_shll op_mov_imm op_mov_imm;
    op_mov_imm op_shll2;
    op_mov_imm op_store_l;
    op_mov_imm op_sts_macl;
    op_movt op_end_chain;
    op_mul_l op_load_disp_l;
    op_mul_l op_load_idx_b;
    op_mul_l op_load_idx_b op_sts_macl;
    op_mul_l op_mov_imm op_sts_macl;
    op_or_imm op_end_bt;
    op_pref op_add_imm;
    op_pref op_add_imm op_end_chain;
    op_pref op_add_imm op_load_post_l op_load_post_l;
    op_pref op_end_chain;
    op_rotcl op_div1;
    op_rotcl op_div1 op_rotcl op_div1;
    op_save_t op_cmp_pz;
    op_save_t op_cmp_pz op_end_saved_bt;
    op_save_t op_rotcl;
    op_set_pr op_end_chain;
    op_shad op_add_imm op_tst;
    op_shad op_mov op_shll2;
    op_shar op_add op_load_idx_b;
    op_shar op_store_b op_add_imm;
    op_shld op_add_imm op_load_disp_l;
    op_shld op_end_chain;
    op_shld op_or;
    op_shld op_or op_shll op_end_bf;
    op_shll op_end_bf;
    op_shll op_end_bt;
    op_shll op_load_disp_l op_add;
    op_shll op_load_disp_l op_add op_load_b;
    op_shll2 op_add op_load_disp_l;
    op_shll2 op_add op_load_disp_l op_end_jsr;
    op_shll2 op_end_bf;
    op_shll2 op_fload_idx32 op_mov;
    op_shll2 op_load_idx_l;
    op_shll2 op_shll;
    op_shll2 op_shll op_add;
    op_shll8 op_cmp_ge;
    op_shlr op_load_disp_l op_shll2 op_load_idx_l;
    op_shlr16 op_shlr8;
    op_shlr16 op_store_w op_add_imm;
    op_shlr16 op_store_w op_add_imm op_fload_idx32;
    op_shlr2 op_shlr2;
    op_store_b op_add_imm;
    op_store_b op_add_imm op_load_post_w;
    op_store_b op_add_imm op_load_post_w op_add_imm;
    op_store_b op_load_post_b;
    op_store_b op_load_post_b op_extu_b op_load_post_b;
    op_store_disp_b op_extu_b op_add;
    op_store_disp_b op_extu_b op_add op_addc;
    op_store_disp_b op_load_b op_extu_b;
    op_store_disp_b op_load_b op_extu_b op_load_b;
    op_store_disp_b op_load_post_b op_extu_b op_load_post_b;
    op_store_disp_l op_end_bf;
    op_store_disp_l op_fadd op_load_disp_l;
    op_store_disp_l op_load_disp_l;
    op_store_disp_l op_load_l;
    op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_disp_l op_store_disp_l;
    op_store_disp_l op_store_disp_l op_store_disp_l op_store_disp_l;
    op_store_idx_b op_addc op_sett op_shar;
    op_store_idx_b op_load_b;
    op_store_idx_b op_load_post_b;
    op_store_l op_end_bf;
    op_store_l op_end_bt;
    op_store_l op_mov;
    op_store_pre_l op_mov;
    op_store_pre_l op_mov_imm;
    op_store_pre_l op_store_pre_l;
    op_store_pre_l op_store_pre_l op_store_pre_l;
    op_store_pre_l op_store_pre_l op_store_pre_l op_store_pre_l;
    op_store_w op_add_imm;
    op_sts_fpul op_cmp_gt;
    op_sts_fpul op_cmp_gt op_shll2 op_end_bf;
    op_sts_l_pr op_add_imm;
    op_sts_l_pr op_add_imm op_mov_imm op_mov;
    op_sub op_mov;
    op_sub op_store_idx_w;
    op_sub op_store_idx_w op_add_imm op_load_disp_l;
    op_tst op_add op_end_bt;
    op_tst op_end_bf;
    op_tst op_end_bt;
    op_tst op_fstore_pre64 op_fstore_pre64;
    op_tst op_mov op_end_bt;
    op_tst_imm op_add;
    op_tst_imm op_add op_fsts;
    op_tst_imm op_add op_fsts op_end_bt;
    op_tst_imm op_end_bf;
    op_tst_imm op_end_bt;
    op_tst_imm op_load_post_l;
    op_tst_imm op_mov op_end_bt;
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
            board.refresh_direct_ram();
        }
        let blank = Op {
            handler: op_end_plain,
            data: UNLINKED,
        };
        let mut arena: Box<Arena> = vec![blank; ARENA_CAP].try_into().ok().unwrap();
        let mut opcodes: HashMap<usize, Vec<u64>> = HashMap::new();
        for op in (0xf000..=0xffff).filter(|&op| Cpu::fpu_name(op).is_some()) {
            let mut mode = Mode::new(0);
            if let Some(Some(op)) = decode(&mut boards[0], op, DATA, 0, &mut mode) {
                opcodes
                    .entry(op.handler as usize)
                    .or_default()
                    .push(op.data);
            }
        }
        let mut faults = 0;
        for (n, &(run, fused)) in SEQUENCES.iter().enumerate() {
            // Runs of accesses rarely get through on random addresses.
            let (mut finished, mut tries) = (0, 0);
            while finished < 20 {
                tries += 1;
                assert!(tries < 50_000, "sequence {n} never runs to its end");
                // Nothing is linked to the end of a block.
                arena[AT..AT + 16].fill(blank);
                for (op, &handler) in arena[AT..].iter_mut().zip(run) {
                    let [rn, rm, aux] = std::array::from_fn(|_| random() as u8 & 15);
                    let made_up = pack(rn, rm, u16::from(aux), operand(&mut random));
                    // Arithmetic carries its opcode, so that has to be real.
                    let data = opcodes
                        .get(&(handler as usize))
                        .map(|data| data[random() as usize % data.len()]);
                    *op = Op {
                        handler,
                        data: data.unwrap_or(made_up),
                    };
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
        let [plain, together] = &boards;
        assert!(plain.ram() == together.ram());
    }
}
