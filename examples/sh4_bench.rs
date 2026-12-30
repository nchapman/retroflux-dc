//! ROM-free throughput of the production SH-4, board and scheduler.
mod cpu;

use native_retroflux_dc::Dreamcast;
use std::time::Instant;

const BUDGET: u32 = 10_000_000;

fn run(name: &str, words: &[u16]) -> Result<(), String> {
    let program = cpu::program(words);
    let mut dc = Dreamcast::from_program(&program)?;
    dc.run_cycles(100_000)?;
    let start = Instant::now();
    dc.run_cycles(BUDGET)?;
    let elapsed = start.elapsed();
    let mut witness = Dreamcast::from_program(&program)?;
    for _ in 0..101 {
        witness.run_cycles(100_000)?;
    }
    cpu::check(&dc, &witness);
    let value = cpu::store(&dc);
    assert_ne!(value, 0);
    println!(
        "{name}: {BUDGET} guest cycles in {elapsed:?}, pc={:08x}, store={value:08x}",
        dc.pc()
    );
    Ok(())
}

fn main() -> Result<(), String> {
    // All loops publish their running result to VRAM in the branch slot.
    let integer = [
        0xd103, 0xe203, 0x7201, 0x4224, 0x322c, 0x7203, 0xaffa, 0x2122, 0, 0xa400,
    ];
    run("integer", &integer)?;
    run("memory", &cpu::MEMORY)
}
