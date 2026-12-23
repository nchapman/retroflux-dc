//! ROM-free throughput of the production SH-4, board and scheduler.
use native_retroflux_dc::Dreamcast;
use std::time::Instant;

const BUDGET: u32 = 10_000_000;

fn run(name: &str, words: &[u16]) -> Result<(), String> {
    let program: Vec<_> = words.iter().flat_map(|op| op.to_le_bytes()).collect();
    let mut dc = Dreamcast::from_program(&program)?;
    dc.run_cycles(100_000)?;
    let start = Instant::now();
    dc.run_cycles(BUDGET)?;
    let elapsed = start.elapsed();
    let mut witness = Dreamcast::from_program(&program)?;
    for _ in 0..101 {
        witness.run_cycles(100_000)?;
    }
    assert_eq!(dc.ticks(), witness.ticks());
    assert_eq!(dc.pc(), witness.pc());
    assert_eq!(dc.ram(), witness.ram());
    assert_eq!(dc.vram(), witness.vram());
    let value = u32::from_le_bytes(dc.vram()[..4].try_into().unwrap());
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
    // Set CCR.ICE through guest MMIO, then execute the identical loop in P1.
    let mut cached = vec![0xd306, 0xe401, 0x4418, 0x2342];
    cached.extend(integer);
    cached.extend([0x001c, 0xff00]);
    run("integer-icache", &cached)?;
    run(
        "memory",
        &[0xd102, 0x6212, 0x7201, 0xaffc, 0x2122, 0x0009, 0, 0xa400],
    )
}
