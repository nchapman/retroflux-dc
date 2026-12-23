// Flycast arm7_rec.cpp decodeArmOp. Cost is charged even for a failed
// predicate unless the backend dispatches to the interpreter.
pub(super) fn issue(op: u32, interpreted: u32) -> (u32, bool) {
    let cond = op >> 28;
    let rd_pc = op >> 12 & 15 == 15;
    let load = op & (1 << 20) != 0;
    let bit25 = op & (1 << 25) != 0;
    if cond == 15 {
        return (interpreted, false);
    }
    match op >> 25 & 7 {
        0 | 1 => {
            if op & 0x0280_0090 == 0x90 {
                return (interpreted, false);
            }
            if (8..12).contains(&(op >> 21 & 15)) {
                return (6 + u32::from(op & 0x0fb0_fff0 == 0x0120_f000), false);
            }
            let shift = u32::from(!bit25 && op & 16 != 0);
            if !rd_pc {
                (6 + shift, false)
            } else if op & 0x0ff0_0ff0 == 0x01a0_0000 {
                (9, true)
            } else if cond != 14 || load {
                (interpreted, true)
            } else {
                (7 + shift, true)
            }
        }
        2 | 3 => {
            let end = load && rd_pc;
            let write_pc = op >> 16 & 15 == 15 && (op & (1 << 24) == 0 || op & (1 << 21) != 0);
            if write_pc || (end && cond != 14) || (bit25 && op & 15 == 15) {
                (interpreted, end || write_pc)
            } else {
                (9 + u32::from(load) + u32::from(end), end)
            }
        }
        4 => {
            let end = load && op & 0x8000 != 0;
            if op & (1 << 22) == 0 && (op as u16).count_ones() == 1 {
                // The compiler rewrites a single transfer as LDR/STR and adds
                // four clocks beyond the resulting memory instruction.
                let rd = (op as u16).trailing_zeros();
                let single = (op & 0xf19f_0000) | 0x0400_0004 | (rd << 12);
                let (cost, branch) = issue(single, interpreted);
                (cost + 4, branch)
            } else {
                (interpreted, end)
            }
        }
        5 => (9, true),
        _ => (interpreted, op >> 24 & 15 == 15),
    }
}
