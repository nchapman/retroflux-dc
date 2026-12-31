//! Decoded instructions against `Cpu::execute`, one at a time.
use super::*;

const DATA: u32 = 0x8c02_0000;
const PC: u32 = 0x8c01_0000;
const AT: usize = ARENA_START;

fn generator() -> impl FnMut() -> u32 {
    let mut seed = 1u64;
    move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 32) as u32
    }
}

/// Mostly small numbers and addresses in `DATA`, not all of them aligned.
fn operand(random: &mut impl FnMut() -> u32) -> u32 {
    match random() % 16 {
        0 => random(),
        1..=5 => random() % 64,
        6 => DATA + random() % 512,
        _ => DATA + 256 + random() % 32 * 8,
    }
}

/// Numbers near every edge: zeros, denormals, the limits of the format, NaN,
/// and few enough significant bits that sums and quotients can be exact.
fn float(random: &mut impl FnMut() -> u32) -> u32 {
    let sign = random() & 1 << 31;
    let fraction = match random() % 4 {
        0 => 0,
        1 => 0x7f_ffff,
        2 => random() & 0x70_0000,
        _ => random() & 0x7f_ffff,
    };
    let exponent = match random() % 16 {
        0 => 0,
        1 => 255,
        2 => random() % 4,
        3 => 251 + random() % 4,
        4 => random() & 255,
        5 => 64 + random() % 3,
        _ => 115 + random() % 24,
    };
    sign | exponent << 23 | fraction
}

fn state(random: &mut impl FnMut() -> u32, fpscr: u32) -> Cpu {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: PC,
        r: std::array::from_fn(|_| operand(random)),
        bank: std::array::from_fn(|_| random()),
        fr: std::array::from_fn(|_| float(random)),
        xf: std::array::from_fn(|_| float(random)),
        pr: random(),
        mach: random(),
        macl: random(),
        fpul: random(),
        gbr: DATA + 256 + random() % 8 * 4,
        vbr: random(),
        ssr: random(),
        spc: random(),
        sgr: random(),
        dbr: random(),
        fpscr,
        ..crate::sh4::Registers::default()
    });
    cpu.set_sr(0x4000_0000 | random() & 0x303);
    cpu
}

fn arena() -> Box<Arena> {
    vec![LINK; ARENA_CAP].try_into().ok().unwrap()
}

struct Pair {
    arena: Box<Arena>,
    decoded: Board,
    executed: Board,
}

impl Pair {
    fn new() -> Self {
        let mut boards = [Board::default(), Board::default()];
        for board in &mut boards {
            board.refresh_direct_ram();
            for i in 0..256 {
                let word = (i * 0x0101_0101u32).rotate_left(i % 31) ^ 0x3f80_0000;
                board.write32(DATA + 4 * i, word).unwrap();
            }
        }
        let [decoded, executed] = boards;
        Self {
            arena: arena(),
            decoded,
            executed,
        }
    }

    /// Run `op` both ways. Returns whether it completed.
    fn check(&mut self, op: u16, cpu: &Cpu) -> bool {
        let mut mode = Mode::new(cpu.fpscr & FPSCR_KEY_MASK);
        let Some(decoded) = decode(&mut self.decoded, op, PC, 7, &mut mode) else {
            assert!(!timing::defined(op), "{op:04x} is left out");
            return false;
        };
        self.arena[AT] = decoded.unwrap_or(LINK);
        self.arena[AT + 1] = LINK;
        let mut fast = cpu.clone();
        fast.scratch_epoch = self.decoded.global_code_epoch();
        let left = next(&mut fast, &mut self.decoded, &self.arena, AT, 100);
        // Handlers run with the PC of their block, `execute` past the fetch.
        let mut slow = cpu.clone();
        slow.pc = PC + 2;
        let result = slow.execute(&mut self.executed, op);
        slow.pc = PC;
        let fault = fast.fault.take().map(|(fault, aux, ..)| (fault, aux));
        (fast.scratch_epoch, slow.scratch_epoch) = (0, 0);
        let about = || format!("{op:04x} with FPSCR {:x}: {cpu:x?}", cpu.fpscr);
        match result {
            Ok(_) => assert_eq!((left, fault), (100, None), "{}", about()),
            Err(f) => assert_eq!(
                (left, fault),
                (FAULT_SENTINEL, Some((Some(f), 7))),
                "{}",
                about()
            ),
        }
        assert_eq!(fast, slow, "{}", about());
        assert_eq!(mode.pairs, fast.fpscr & SZ != 0, "{op:04x}");
        result.is_ok()
    }

    fn assert_same_memory(&self) {
        assert!(self.decoded.ram() == self.executed.ram());
    }
}

fn modes() -> impl Iterator<Item = u32> {
    // Rounding, then DN, PR and SZ.
    (0..32).map(|bits| (bits & 3) | (bits >> 2) << 18)
}

#[test]
fn every_instruction_does_in_a_block_what_it_does_alone() {
    let mut random = generator();
    let mut pair = Pair::new();
    let mut completed = 0;
    for op in (0..=u16::MAX).filter(|&op| !is_exit(op)) {
        // LDTLB would replace a translation in one board's TLB only once.
        if op == 0x0038 {
            continue;
        }
        for _ in 0..4 {
            let fpscr = modes().nth(random() as usize % 32).unwrap();
            let cpu = state(&mut random, fpscr);
            completed += u32::from(pair.check(op, &cpu));
        }
    }
    assert!(completed > 150_000, "{completed}");
    pair.assert_same_memory();
}

#[test]
fn arithmetic_matches_in_every_mode_and_at_every_edge() {
    let mut random = generator();
    let mut pair = Pair::new();
    let operations: Vec<u16> = (0xf000..=0xffffu16)
        .filter(|op| Cpu::fpu_name(*op).is_some() && !matches!(op & 15, 6..=12))
        .collect();
    for fpscr in modes() {
        for &op in &operations {
            // Matrices are often mostly zeros, and seldom all ordinary here.
            for sparse in [false, false, true] {
                let mut cpu = state(&mut random, fpscr);
                if sparse {
                    let regs = &mut cpu.regs;
                    for v in regs.xf.iter_mut().chain(&mut regs.fr) {
                        *v =
                            [0, 0x3f80_0000, *v & 0xbfff_ffff | 0x3000_0000][random() as usize % 3];
                    }
                }
                pair.check(op, &cpu);
            }
        }
    }
}

#[test]
fn a_load_can_tell_how_long_its_block_is_and_keeps_its_operands() {
    let plain = Op {
        handler: op_nop_end,
        data: pack(15, 9, 0x8123, 0xfedc_ba98),
    };
    assert_eq!(unpack_cycles(plain.data), None);
    for cycles in 1..300 {
        let mut op = plain;
        stamp(&mut op, cycles);
        let known = (cycles < 256).then_some(cycles as i32);
        assert_eq!(unpack_cycles(op.data), known);
        assert_eq!((unpack_rn(op.data), unpack_rm(op.data)), (15, 9));
        assert_eq!(unpack_aux(op.data), 0x8123);
        assert_eq!(unpack_imm(op.data), 0xfedc_ba98);
    }
}

/// Runs are found by the addresses of their handlers, which only works while
/// each handler has a single one.
#[test]
fn common_runs_and_divisions_are_found_in_decoded_code() {
    let mut board = Board::default();
    // MOV.L @(4,R1),R2; ADD #1,R2; CMP/GE R3,R2; BF; then ROTCL R1 and
    // DIV1 R3,R2 four times, and RTS; NOP.
    let mut code = vec![0x5211, 0x7201, 0x3233, 0x8bfb];
    code.extend([0x4124, 0x3234].repeat(4));
    code.extend([0x000b, 0x0009]);
    for (at, &op) in (0x8c01_0000..).step_by(2).zip(&code) {
        board.write16(at, op).unwrap();
    }
    board.refresh_direct_ram();
    let mut cache = BlockCache::default();
    assert!(cache.compile(0, 0x8c01_0000, 0, &Timing::default(), &mut board));
    assert!(!cache.fused.is_empty(), "no run");
    let runs = cache.fused.len();
    assert!(cache.compile(0, 0x8c01_0008, 0, &Timing::default(), &mut board));
    assert_eq!(cache.fused[runs], 8, "no division");
}

#[test]
fn divisions_end_as_their_steps_do() {
    let mut random = generator();
    let mut board = Board::default();
    let mut arena = arena();
    let mut at_once = 0;
    // Divisors and remainders near zero, each other and the sign bit.
    let mut edge = |near: u32| {
        let base = [
            0,
            1 << 31,
            near,
            near.wrapping_neg(),
            random(),
            random() >> 20,
        ];
        base[random() as usize % 6]
            .wrapping_add(random() % 5)
            .wrapping_sub(2)
    };
    for i in 0..400_000u32 {
        let count = 2 + i % 31;
        let mut cpu = Cpu::default();
        let bits = edge(0);
        cpu.set_sr(0x4000_0000 | bits & 1 | ((i / 31) & 3) << 8);
        cpu.r[3] = edge(0);
        cpu.r[2] = edge(cpu.r[3]);
        // As DIV0U or a sign extension would leave it, for a real division.
        if i % 3 == 0 {
            cpu.r[2] = 0u32.wrapping_sub(cpu.sr >> 8 & 1);
        }
        cpu.r[1] = edge(cpu.r[3]);
        for pair in arena[AT..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .take(count as usize)
        {
            pair[0].handler = alone::<fused::op_rotcl>;
            pair[0].data = pack(1, 2, 0, 0);
            pair[1].handler = alone::<fused::op_div1>;
            pair[1].data = pack(2, 3, 0, 0);
        }
        let end = AT + 2 * count as usize;
        arena[end] = LINK;
        assert_eq!(division_steps(&arena[AT..=end]), count as usize);
        arena[AT].data |= pack(0, 0, 0, count);
        let mut run = |handler: Handler| {
            arena[AT].handler = handler;
            let mut cpu = cpu.clone();
            let left = next(&mut cpu, &mut board, &arena, AT, 100);
            (left, cpu)
        };
        let stepped = run(alone::<fused::op_rotcl>);
        assert_eq!(run(op_divide), stepped, "{count} steps of {cpu:x?}");
        let state = Division {
            low: cpu.r[1],
            high: cpu.r[2],
            q: cpu.sr & 0x100 != 0,
            t: cpu.sr & 1 != 0,
        };
        at_once += u32::from(state.steps(cpu.r[3], cpu.sr & 0x200 != 0, count).is_some());
    }
    assert!((100_000..350_000).contains(&at_once), "{at_once}");
}

#[test]
fn branches_know_what_their_slots_may_change() {
    let mut random = generator();
    let mut board = Board::default();
    board.refresh_direct_ram();
    for op in (0..=u16::MAX).filter(|&op| !is_exit(op) && op != 0x0038) {
        let writes = Writes::of(op);
        for _ in 0..4 {
            let before = state(&mut random, 0);
            let mut after = before.clone();
            if after.execute(&mut board, op).is_err() {
                continue;
            }
            assert!(writes.t || (before.sr ^ after.sr) & 1 == 0, "{op:04x}: T");
            assert!(writes.pr || before.pr == after.pr, "{op:04x}: PR");
            for n in 0..16 {
                let claimed = writes.registers >> n & 1 != 0;
                assert!(claimed || before.r[n] == after.r[n], "{op:04x}: R{n}");
            }
        }
    }
}

#[test]
fn vectors_with_denormal_lanes_match() {
    // Games leave small integers in lanes that they do not use.
    const MINUS: u32 = 0x8000_0001;
    let ordinary = [0x3f80_0000, 0xc049_0fdb, 0x3dcc_cccd, 0x4316_0000];
    let mut random = generator();
    let mut pair = Pair::new();
    for dn in [0, 1 << 18] {
        for chop in [0, 1] {
            // Minus zero stays that only if every term is, so all lanes of
            // one operand or one lane of it. Then results that are too small
            // to be ordinary, and infinite.
            for (lanes, other) in [
                ([MINUS; 4], [0x3f80_0000; 4]),
                ([MINUS, 0, 0, 0], ordinary),
                ([0x7f, 0x3f75_2358, 0, 0], ordinary),
                ([0x3f80_0000, 0x4040_0000, MINUS, 0x7f], ordinary),
                ([0x7f, 0x0080_0000, 0, 0], [0x3f00_0000; 4]),
                ([MINUS, 0x7f7f_ffff, 0x7f7f_ffff, 0], [0x4000_0000; 4]),
            ] {
                for (first, second) in [(lanes, other), (other, lanes)] {
                    let mut cpu = state(&mut random, dn | chop);
                    let vectors = cpu.fr.as_chunks_mut().0;
                    (vectors[1], vectors[2]) = (first, second);
                    pair.check(0xf6ed, &cpu); // FIPR FV8,FV4
                    cpu.xf.as_chunks_mut().0.fill(second);
                    pair.check(0xf5fd, &cpu); // FTRV XMTRX,FV4
                }
            }
        }
    }
}

#[test]
fn integers_become_floats_as_they_do_alone() {
    let mut random = generator();
    let mut pair = Pair::new();
    for rounding in [0, 1] {
        let mut cpu = state(&mut random, rounding);
        for around in [0, 1 << 24, 1 << 25, i32::MIN, i32::MAX] {
            for near in -3..=3 {
                for v in [around.wrapping_add(near), around.wrapping_neg() ^ near] {
                    cpu.fpul = v as u32;
                    pair.check(0xf12d, &cpu);
                }
            }
        }
    }
}

#[test]
fn shortcuts_past_denormal_numbers_hold_at_their_limits() {
    // Both sides of 2^-126, 2^-101, 2^-100, 1, 2^25 and 2^26, with zero,
    // the smallest denormals and the largest numbers. With 2^103, these give
    // sums between the largest number and 2^128.
    let mut edges = vec![0, 1, 2, 3, 0x40_0000, 0x7f7f_ffff, 0x7f80_0000, 0x7fc0_0000];
    for power in [1, 26, 27, 127, 152, 153, 230] {
        let bits = power << 23;
        edges.extend([bits - 1, bits, bits + 1]);
    }
    let edges: Vec<u32> = edges.iter().flat_map(|&v| [v, v | 1 << 31]).collect();
    let mut random = generator();
    let mut pair = Pair::new();
    for dn in [0, 1 << 18] {
        for chop in [0, 1] {
            let mut cpu = state(&mut random, dn | chop);
            for (i, &a) in edges.iter().enumerate() {
                for &b in &edges {
                    (cpu.fr[1], cpu.fr[2]) = (a, b);
                    pair.check(0xf16d, &cpu); // FSQRT
                    pair.check(0xf17d, &cpu); // FSRRA
                    // FADD, FSUB, FMUL, FDIV, FCMP/EQ and FCMP/GT.
                    for op in [0xf120, 0xf121, 0xf122, 0xf123, 0xf124, 0xf125] {
                        pair.check(op, &cpu);
                    }
                    for shift in [0, 5, 19] {
                        cpu.fr[0] = edges[(i + shift) % edges.len()];
                        pair.check(0xf12e, &cpu);
                    }
                }
            }
        }
    }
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

/// Two blocks that share a slot. Each runs `body`, then jumps to the other
/// through R1 or R2.
fn sharing_a_slot(body: &[u16]) -> (Cpu, Board) {
    let timing = Timing::default();
    let slot = slot_index(PC, 0, &timing);
    let other = (PC + 64..PC + 0x10_0000)
        .step_by(2)
        .find(|&pc| slot_index(pc, 0, &timing) == slot)
        .expect("more addresses than slots");
    let mut board = Board::default();
    board.refresh_direct_ram();
    for (pc, jump) in [(PC, 0x412b), (other, 0x422b)] {
        for (i, &word) in body.iter().chain(&[jump, 9]).enumerate() {
            board.write16(pc + 2 * i as u32, word).unwrap();
        }
    }
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: PC,
        ..crate::sh4::Registers::default()
    });
    (cpu.r[1], cpu.r[2]) = (other, PC);
    (cpu, board)
}

#[test]
fn rounding_modes_do_not_share_a_slot() {
    let timing = Timing::default();
    assert_ne!(slot_index(PC, 0, &timing), slot_index(PC, 1, &timing));
}

#[test]
#[cfg(not(feature = "profile"))]
fn blocks_that_share_a_slot_are_not_decoded_again_until_they_change() {
    let (mut cpu, mut board) = sharing_a_slot(&[]);
    let mut blocks = BlockCache::default();
    // One block at a time, so that each goes through its slot.
    for _ in 0..10 {
        blocks.run(&mut cpu, &mut board, 1).unwrap();
    }
    assert_eq!((cpu.pc, blocks.decoded.len()), (PC, 2));
    // The other block has the slot. MOV #5,R3; BRA self; NOP
    for (i, word) in [0xe305, 0xaffe, 9].into_iter().enumerate() {
        board.write16(PC + 2 * i as u32, word).unwrap();
    }
    blocks.run(&mut cpu, &mut board, 8).unwrap();
    assert_eq!(cpu.r[3], 5);
}

#[test]
fn blocks_that_share_a_slot_stop_and_resume_as_single_steps_do() {
    // ADD #1,R3 six times
    let (cpu, board) = sharing_a_slot(&[0x7301; 6]);
    for budget in 1..24 {
        let (mut fast, mut fast_board) = (cpu.clone(), board.clone());
        let (mut slow, mut slow_board) = (cpu.clone(), board.clone());
        fast_board.refresh_direct_ram();
        let mut blocks = BlockCache::default();
        for _ in 0..40 {
            let mut expected = 0;
            while expected < budget || slow.in_block() > 0 {
                expected += slow.step_decoded(&mut slow_board).unwrap();
            }
            let actual = blocks.run(&mut fast, &mut fast_board, budget).unwrap();
            assert_eq!(
                (actual, fast.pc, fast.r),
                (expected, slow.pc, slow.r),
                "budget {budget}"
            );
        }
    }
}
