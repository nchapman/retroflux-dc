use super::{BURST, Dma};
use crate::snapshot::{invalid, record};

// Length and direction can be reprogrammed between bursts. The running
// destination still advances by exactly the number of bytes transferred.
record!(Dma { start, length, to_ram, enabled, active, addr, done, ticks }
    check |d| d.start & !0x1fff_ffe0 == 0
        && d.length < 0x0200_0000 && d.done <= 0x0200_0000
        && d.addr.checked_sub(d.done).is_some_and(|addr| addr & !0x1fff_ffe0 == 0)
        && if d.active {
            d.enabled && u64::from(d.ticks) <= 200_000_000 * u64::from(BURST) / 1_800_000
        } else { d.ticks == 0 }
        => invalid("GD-ROM DMA registers"));
