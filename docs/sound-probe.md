# ARM7-driven AICA differential

From the project root:

```sh
cargo test --locked --lib sound::tests            # includes the frozen trace digest
tools/sound-probe/run.sh                        # live; optional argument: Flycast Git repo
```

The [runner](../tools/sound-probe/run.sh) needs Bash, Git, tar, Cargo and
C++17 (`CXX`, default `clang++`) on a little-endian Darwin or Linux host.
It archives the full pin from `.retroflux/upstream` by default, not the
working files. Two fresh reference processes must produce byte-identical
traces before the [Rust test](../src/sound/tests/differential.rs) compares
each row in order. No ROM, firmware, recorded inputs or audio files are used.

## Workload

Both sides load the same original [ARM words](../tools/sound-probe/driver.hex)
at zero in 2 MiB wave RAM. The first token of each line is a hex word; the
rest is commentary. PCM bytes at `0x800 + i` start at `(73*i + 19) mod 256`
for `0 <= i < 64`. Production `Sound::advance` receives 4,535 SH-4 clocks per
tick with silent external input. The reference calls `arm::run(1)` as in
Flycast's `AicaUpdate`: a 512-clock budget with carried debt, then timers,
sample generation and interrupt updates. On Darwin arm64 the script runs
both the interpreter and the native ARM7 recompiler. Other hosts run the
interpreter probe. The Rust tests check both digests offline. Ticks are
zero-based.

- The host releases reset before tick 2. The ARM sets master volume, starts
  a looping PCM16 slot, enables timer A on both CPUs and enables the ARM-to-main
  notification. Its foreground loop publishes progress in RAM.
- Before ticks `t mod 16 = 1`, the host writes pitch, pan/send and a packed
  sample pair to `0x400..0x40b`. Timer A counts from 248 at half rate. Its
  first overflow at tick 17 asserts FIQ and the main IRQ. In the next slice
  the handler at `0x1c` reports L and a banked service count, programs pitch
  and pan, reads pitch back, and replaces samples 6 and 7 in the running loop.
  It clears the sound-side pending bit, reloads the timer, accepts via M,
  signals the main CPU and returns to the interrupted loop.
- The host clears the main timer and notification bits separately before
  ticks `t mod 16 = 3` and `5`. The main IRQ stays high across the first clear
  when the notification is still pending. There are 23 completed services.

Each tick requires exactly one stereo pair. The trace uses decimal integers,
single spaces and LF, in this order:

1. Tick, signed left, signed right (Flycast `WriteSample` takes right first),
   ARM clock debt, latched FIQ, main IRQ.
2. Full 16-bit register reads: timer A, SCIPD, MCIPD, pitch, direct send,
   envelope/state/loop flag (`0x2810`, read once), position (`0x2814`).
3. Little-endian RAM words: progress, L, service count, pitch echo
   (`0x40c..0x41b`), live sample pair (`0x80c`).

The test forks before draining tick 49, with both interrupts pending and
five clocks of interpreter debt or 14 clocks of block debt. It advances the fork another 4,534 clocks, serializes `Sound`
with the production state codec and loads a fresh instance. It checks the
queued pair and all other observations, then supplies just one clock for tick
50 and continues at full ticks. All 335 rows including the checkpoint must
match the uninterrupted path. This tests Rust continuation, not Flycast state
interchange.

## Result and scope

On Darwin arm64 each mode matched 384/384 rows. Reference BLAKE3:

- Interpreter: `bbf1862ab461f766e87c2759e80fb03763b68bbc0cfd44e79ff5a47ea3ff54e2`.
- ARM64 block dispatch: `c49606571d9b278b63acc1b69ffb25f4b95b1c3833e72299e250ae4e0eda0337`.
  At tick 2 the interpreter had published 13 increments and owed zero cycles;
  block dispatch published 14 and owed 24 cycles.

The offline test checks the same digest. Rerun the live command to locate the
first difference (left row Rust, right row Flycast). No sample alignment,
masking or tolerance is applied.

The [adapter](../tools/sound-probe/probe.cpp) links unmodified Flycast
`core/hw/arm7/{arm7,arm_mem}.cpp` and
`core/hw/aica/{aica,aica_if,aica_mem,sgc_if,dsp,dsp_interp}.cpp` with
`LIBRETRO` and either `TARGET_NO_REC` or the arm64 backend
(`arm7_rec.cpp`, `arm7_rec_arm64.cpp`, interpreter DSP). It initializes RAM, registers, mixer, timers
and ARM directly, supplies silent CD-DA, DSP enabled and VMU sound disabled,
and reflects SPU IRQ callbacks into Holly's external status bit. This is not
a check of SH-4 execution, G2 DMA, whole-board scheduling,
frontend delivery or gameplay. See [AICA](aica.md) for separate voice tests.

Reference: [Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast, GNU GPL v2. The probe
and guest driver are original. See the file-specific notices in
[ARM7](arm7.md#source-and-notices) (including VisualBoyAdvance `arm-new.h`)
and [AICA](aica.md#sources-and-notices) (including Reicast, Highly_Theoretical,
nullDC and the Audio Overload SDK). The reference is built locally only.
