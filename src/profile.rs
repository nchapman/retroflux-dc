//! Optional per-thread work counts, separate from machine state.

use std::cell::Cell;

thread_local! {
    static STEPS: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
}

pub(crate) fn bar_step(reverse: bool) {
    STEPS.with(|steps| {
        let mut counts = steps.get();
        counts[usize::from(reverse)] += 1;
        steps.set(counts);
    });
}

pub(crate) fn console_frame(cycles: u32, samples: usize) {
    STEPS.with(|steps| {
        let mut counts = steps.get();
        counts[2] += 1;
        counts[3] += u64::from(cycles);
        counts[4] += samples as u64;
        steps.set(counts);
    });
}

/// Drain counts for the current thread, including zeroes for idle buckets.
pub fn take() -> [(&'static str, u64); 5] {
    let [forward, reverse, frames, cycles, samples] = STEPS.replace([0; 5]);
    [
        ("dist.bar.direction.forward", forward),
        ("dist.bar.direction.reverse", reverse),
        ("dc.frames", frames),
        ("dc.sh4.cycles", cycles),
        ("dc.aica.samples", samples),
    ]
}
