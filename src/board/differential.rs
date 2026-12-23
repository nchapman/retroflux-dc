//! Replay ordered, ROM-free Flycast observations. See docs/board-probe.md.
use super::{Board, Bus, Fault};

const TRACE: &str = include_str!("../../tools/board-probe/trace.txt");
const SLICE: u32 = 448;

fn observe(board: &mut Board, op: &str, addr: u32, value: u32) -> Result<Option<String>, Fault> {
    let actual = match op {
        "w1" => return board.write8(addr, value.try_into().unwrap()).map(|()| None),
        "w2" => {
            return board
                .write16(addr, value.try_into().unwrap())
                .map(|()| None);
        }
        "w4" => return board.write32(addr, value).map(|()| None),
        "r1" => u32::from(board.read8(addr)?),
        "r2" => u32::from(board.read16(addr)?),
        "r4" => board.read32(addr)?,
        "irq" | "slice" => {
            if op == "slice" {
                board.advance_slice(SLICE);
            }
            let expected = (addr != 0).then(|| (addr.try_into().unwrap(), value));
            let irq = board.interrupt();
            return Ok((irq != expected).then(|| format!("IRQ {irq:x?}, expected {expected:x?}")));
        }
        _ => panic!("unknown probe operation: {op}"),
    };
    Ok((actual != value).then(|| format!("read {actual:08x}, expected {value:08x}")))
}

#[test]
fn flycast_board_trace() {
    assert_eq!(TRACE.lines().count(), 898, "incomplete board trace");
    let mut cases = 0;
    let mut differences = Vec::new();
    let mut rows = TRACE.lines().enumerate().peekable();
    while let Some((_, header)) = rows.next() {
        let name = header.strip_prefix('@').expect("expected board case");
        cases += 1;
        let mut board = Board::default();
        let mut cycles = 0;
        let mut failed = false;
        while let Some((index, row)) = rows.next_if(|(_, line)| !line.starts_with('@')) {
            // After divergence, continue from the next independent hard reset.
            if failed {
                continue;
            }
            let mut fields = row.split_ascii_whitespace();
            let op = fields.next().unwrap();
            let mut number = || u32::from_str_radix(fields.next().unwrap(), 16).unwrap();
            let first = number();
            let second = number();
            assert!(fields.next().is_none(), "trailing data: {row}");
            // The RTC runs for seconds. Replay every quiet slice, including
            // IRQ selection, rather than advancing across possible deadlines.
            let (count, op, first) = if op == "quiet" {
                assert!(first > 0 && second == 0);
                (first, "slice", 0)
            } else {
                (1, op, first)
            };
            let difference = (0..count).find_map(|_| {
                if op == "slice" {
                    cycles += SLICE;
                }
                observe(&mut board, op, first, second)
                    .unwrap_or_else(|fault| Some(format!("bus fault {fault:?}")))
            });
            if let Some(detail) = difference {
                differences.push(format!(
                    "{name} line {} tick {cycles} [{row}]: {detail}",
                    index + 1
                ));
                failed = true;
            }
        }
    }
    assert_eq!(cases, 26, "missing board case");
    assert!(
        differences.is_empty(),
        "{} of {cases} Flycast board cases differed:\n{}",
        differences.len(),
        differences.join("\n")
    );
}
