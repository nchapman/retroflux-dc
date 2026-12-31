//! ROM-free SDK and whole-board CPU throughput, not hardware conformance.
mod cpu;

use native_retroflux_dc::{Core, Dreamcast};
use retroflux_sdk::{Content, CoreError};
use retroflux_test_host::bench::{self, Inputs, Report};
use std::time::Instant;

// Sample mid AICA tick, leaving time for the SH-4 to publish the result.
const OFFSET: u32 = 2000;
const STEPS: u32 = 200;

fn main() -> Result<(), CoreError> {
    if std::env::args_os().len() != 1 {
        return Err(
            "the synthetic benchmarks accept no content; use profile_replay for CHD captures"
                .into(),
        );
    }
    let inputs = Inputs::Synthetic {
        warmup: 30,
        frames: 600,
    };
    bench::run::<Core>("bar", Content::None, inputs)?.print()?;
    sh4(STEPS)?.print()?;
    arm7(STEPS)?.print()
}

fn sh4(steps: u32) -> Result<Report, CoreError> {
    const CYCLES: u32 = 60_000;
    probe(
        "dc/sh4",
        &cpu::program(&cpu::MEMORY),
        steps,
        CYCLES,
        |step| {
            // One VRAM increment per six cycles, three more for the
            // initial load. The lap that passes the end is completed.
            (OFFSET + step * CYCLES - 3) / 6 + 1
        },
    )
}

fn arm7(steps: u32) -> Result<Report, CoreError> {
    const SAMPLES: u32 = 100;
    probe("dc/arm7", &arm_program(), steps, SAMPLES * 4535, |step| {
        // At 512 clocks/sample the dispatcher runs whole 30-clock blocks
        // until credit is negative (including one block at zero credit).
        let n = u64::from(step * SAMPLES) * 512 / 30 + 1;
        (n * (n + 1) / 2) as u32
    })
}

fn probe(
    name: &str,
    bytes: &[u8],
    steps: u32,
    cycles: u32,
    expected: impl Fn(u32) -> u32,
) -> Result<Report, CoreError> {
    const WARMUP: u32 = 10;
    let total = WARMUP + steps;
    let mut dc = Dreamcast::from_program(bytes)?;
    dc.run_cycles(OFFSET)?;
    let mut times = Vec::with_capacity(steps as usize);
    let mut observations = Vec::with_capacity(total as usize);
    for step in 1..=total {
        let start = Instant::now();
        dc.run_cycles(cycles)?;
        let elapsed = start.elapsed();
        if step > WARMUP {
            times.push(elapsed.as_nanos());
        }
        observations.push((dc.ticks(), dc.pc(), cpu::store(&dc)));
        dc.drain_audio().for_each(drop);
    }

    let mut witness = Dreamcast::from_program(bytes)?;
    witness.run_cycles(OFFSET)?;
    let mut hash = blake3::Hasher::new();
    hash.update(name.as_bytes());
    for (step, observed) in (1..=total).zip(observations) {
        witness.run_cycles(cycles / 2)?;
        witness.run_cycles(cycles - cycles / 2)?;
        let value = cpu::store(&witness);
        assert_eq!(value, expected(step), "{name} step {step}");
        assert_eq!(observed, (witness.ticks(), witness.pc(), value));
        hash.update(&witness.ticks().to_le_bytes());
        hash.update(&witness.pc().to_le_bytes());
        hash.update(&value.to_le_bytes());
        witness.drain_audio().for_each(drop);
    }
    cpu::check(&dc, &witness);
    bench::summarize(name, &mut times, hash.finalize())
}

// Original guest, following src/system/tests.rs (counting_sound, Loop::Wait).
fn arm_program() -> Vec<u8> {
    let mut bytes = cpu::program(&[
        0xc70a, 0x6106, // MOVA table,R0; MOV.L @R0+,R1 (wave RAM)
        0x6206, 0x1120, 0x6206, 0x1121, // copy ARM instructions with MOV.L
        0x6206, 0x1122, 0x6206, 0x1123, // remaining two words
        0x6106, 0xe200, 0x2120, // release ARMRST with a zero byte
        0x6906, 0x6a06, 0xec00, // R9 = mailbox, R10 = VRAM, R12 = last sum
        0x6d92, 0x3dc0, 0x89fc, // wait: MOV.L @R9,R13; CMP/EQ R12,R13; BT wait
        0x6cd3, 0xaffa, 0x2ad2, // remember sum; BRA wait; publish in slot
    ]);
    let table: [u32; 8] = [
        0xa080_0000,
        0xe280_0001, // ADD R0,R0,#1
        0xe082_2000, // ADD R2,R2,R0
        0xe581_2100, // STR R2,[R1,#256] (R1 resets to zero)
        0xeaff_fffb, // B 0
        0xa070_2c00,
        0xa080_0100,
        0xa400_0000,
    ];
    bytes.extend(table.into_iter().flat_map(u32::to_le_bytes));
    bytes
}

#[test]
fn guest_stores_follow_the_cpu_loops() {
    for (bytes, expected) in [
        (cpu::program(&cpu::MEMORY), [1089, 1845, 2601]),
        (arm_program(), [171, 630, 1378]),
    ] {
        let mut dc = Dreamcast::from_program(&bytes).unwrap();
        dc.run_cycles(OFFSET).unwrap();
        let mut values = vec![];
        for _ in 0..3 {
            dc.run_cycles(4535).unwrap();
            values.push(cpu::store(&dc));
        }
        assert_eq!(values, expected);
    }
}

#[test]
fn reports_cover_only_measured_steps() {
    for (report, name) in [(sh4(3).unwrap(), "dc/sh4"), (arm7(3).unwrap(), "dc/arm7")] {
        assert_eq!(report.name, name);
        assert_eq!(report.frames, 3);
    }
}
