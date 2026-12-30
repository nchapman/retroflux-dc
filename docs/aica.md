# Dreamcast AICA sound ASIC

`src/aica.rs` owns the register image, internal DMA, timers, interrupt lines,
reset control and 44,100 Hz stereo mixer. `src/aica/voice.rs` handles 64 slots,
key scans, looping, sample decode, interpolation, modulation and sends;
`envelope.rs` implements amplitude and filter envelopes and resonant filtering;
`dsp.rs` runs the effects program. `retroflux-dsp` supplies final signed PCM
quantization and bounded staging, not guest clocking or register semantics.

## Board contract

- Construct `Aica::default()` and zero the board's 2 MiB wave RAM on power-on.
  Clone both together with the CPU and scheduler for continuation. The chip
  includes pending output, partially consumed timer periods, decoded sample
  endpoints, predictor and filter history, interrupt latch and effects state.
- Use `read(addr: u32, size: usize) -> u32` and
  `write(addr: u32, size: usize, value: u32, wave: &mut [u8])` for SH-4
  accesses (`0x00700000..=0x00707fff`). Use `arm_read` and `arm_write` with
  the same arguments for ARM data accesses above `0x7fffff` in its 24-bit
  space. Address high bits are ignored. Sizes are bytes (1, 2 or 4); aligned
  words transfer one halfword. Use the shared RAM directly for ARM fetches
  and wave data. Writes can fetch voice endpoints or execute internal DMA
  synchronously. These are not Holly G2 DMA transactions.
- `arm_reset()` starts true even though ARMRST reads zero: Flycast resets
  the CPU disabled. On a true-to-false transition initialize the [ARM7](arm7.md).
  A byte write to VREG alone doesn't release it. Pass `fiq()` at instruction
  boundaries. The source priority is lowest pending enabled bit first, with
  sources 7–10 sharing a level. Clearing SCIPD via SCIRE does not unlatch L;
  write M bit 0 to accept and resample. Route `irq()` to Holly external bit 1
  after register writes and ticks; this signal tracks MCIEB & MCIPD directly.
- Flycast schedules a tick every 4,535 SH-4 cycles. Budget 512 ARM cycles
  **before** each tick unless held in reset. `advance(samples: usize, wave)`
  advances timers and audio, not the ARM. Use one sample at a time when CPU
  execution, interrupts or RAM accesses can interleave. Alternatively call
  `sample([left, right], wave)` once with signed 16-bit CD-DA input; `advance`
  uses silence. Each tick clocks the timers and sample event, mixes voices,
  routes external input, runs DSP, mixes returns, then applies mono, master
  volume and DAC mode. Master mute doesn't stop the clocks.
- `Aica::drain_audio(count)` yields up to `count` pairs in left/right order.
  Dropping the iterator discards the rest of that selection, not later pairs.
  Drain every frame; overflow keeps the latest 4,096 pairs.
- The [sound worker](../src/sound/deferred.rs) limits its lead to free queue
  space. On rewind it keeps only the unheard pairs up to the mark, using
  `StereoQueue::truncate` to discard the speculative tail in place. A
  snapshot taken while ahead applies the same rule to a copy. Neither path
  can recover pairs lost to overflow or already heard by the host.

## Evidence and limits

Run the ROM-free device tests and then the live differential from the root:

```sh
cargo test --locked --lib aica::tests
# Defaults to .retroflux/upstream; alternatively pass a Flycast Git repo.
tools/aica-probe/run.sh
```

The [runner](../tools/aica-probe/run.sh) uses `git archive` at the full
[6c97987 pin](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247/core/hw/aica),
not the checkout's working files. It needs Git, tar, Bash and a C++17 compiler
(`CXX`, default clang++). It links the unmodified `aica_mem.cpp`, `sgc_if.cpp`,
`dsp.cpp` and `dsp_interp.cpp` with `LIBRETRO` and `TARGET_NO_REC`. The
[driver](../tools/aica-probe/probe.cpp) supplies wave RAM, silent CD-DA,
DSP enabled, VMU sound disabled and an output callback. Each case starts
in a fresh process twice; `cmp` must match before comparison with Rust.

The seven `timed_voice` cases cover PCM16, PCM8, ADPCM, streaming ADPCM and
noise with filter bypass, PCM16 with Q=8, and filtered ADPCM through a DSP
program with direct send off. The first 128 wave bytes are
`((57*i+89) ^ (i>>4)) & 255`, the rest zero. Slot 0 keys on before tick 0
and releases before tick 512. After each `AICA_Sample`, the record contains
four little-endian 16-bit words: signed PCM left then right (reversing
`WriteSample` arguments), `0x2810` (envelope/state/read-to-clear loop flag)
then `0x2814` (position). No masks or tolerances are applied.

The [differential test](../src/aica/tests/differential.rs) matched all
**7 × 768 = 5,376** ordered observations. It also saves the production
`snapshot::Field` after tick 122, before draining audio or reading status,
loads into a fresh AICA with copied wave RAM and checks every remaining
observation including the queued pair (**4,522** across all cases). The
live run reports the first mismatching case, zero-based tick and word values;
the previous PCM16 release leak at tick 607 has a separate regression test.
Temporary traces are discarded. Ordinary Cargo tests check the same full
streams against [per-case BLAKE3 digests](../tools/aica-probe/digests.txt)
and compare restored playback sample by sample without needing Flycast.

A standalone optimized arm64 run with 64 looping slots, the four sample
formats, filters, modulation and active effects took 54–55 ms per second of
guest sound after warm-up. This excludes CPUs, board and frontend.

This is not boot, gameplay, libretro, Flycast state-format or scheduler
parity. Timer and internal DMA tests are local, not differential. Internal DMA
wraps safely at the RAM boundary and ignores nested execute requests. The DSP
is enabled (normal libretro option); delay RAM uses packed words even for
NOFL, and pending delay reads persist across samples as in the ARM64 backend,
not the interpreter's per-call scratch buffer. AFSEL still reports amplitude,
not filter level. MIDI reports empty FIFOs; no MIDI transport, VMU speaker,
RTC, G2 DMA, CPU race workaround, independent soft-reset sequence or disc
reader is implemented here. Extreme pitch end-of-stream behavior and unusual
byte writes to timer/interrupt control need further reference comparisons.

## Sources and notices

Original Rust behavior port guided by [Flycast
6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
by flyinghead and contributors, derived from Reicast. The tree's `LICENSE`
is GNU GPL v2. No upstream code or waveform assets are embedded here.

- `core/hw/aica/{aica,aica_mem,aica_if}` sources and headers, `dsp.h`,
  `sgc_if.h`, `core/hw/arm7/{arm7,arm_mem}.cpp` and
  `core/audio/audiostream.cpp` have no separate file license headers.
- `core/hw/aica/sgc_if.cpp` is Reicast GPL-2.0-or-later and credits Neill
  Corlett's Highly_Theoretical for some PLFO and FEG code. `dsp.cpp` credits
  skmp (nullDC, later Reicast). `dsp_interp.cpp` carries the Audio Overload
  SDK notice: Copyright (c) 2007–2009 R. Belmont and Richard Bannister, and
  others. All rights reserved. Linked locally for the probe only. `dsp_arm64.cpp`
  is Copyright 2019 flyinghead, GPL-2.0-or-later.
- `core/cfg/option.{h,cpp}` and `shell/libretro/{option.cpp,option_lr.h}` are Copyright
  2021 flyinghead, GPL-2.0-or-later. `shell/libretro/{libretro.cpp,
  libretro_core_options.h,audiostream.cpp}` carry Flycast GPL-2.0-or-later
  notices. The GPL notices disclaim warranty. See also [PLAN.md](../PLAN.md).
