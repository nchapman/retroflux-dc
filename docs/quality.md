# Checking retroflux-dc

CHDs use [Dreamcast](../src/system.rs) through [one adapter](../src/frontend.rs)
for native sessions and the libretro export. The SH-4 issues instructions on
the [board](../src/board.rs); every 448 guest cycles the scheduler advances
devices and samples pending interrupts. [Snapshots](../src/system/state.rs)
bind the guest image to its content. Host A1 storage is imported separately.
Only no-content sessions use the moving bar.

The SDK and export step to the next SPG field boundary, including a clock
restart during boot. The US libretro default is composite (PDTRA pins 8–9
high), not VGA. The initial AV rate is 200 MHz / (263 × 12,711); a new
picture can reconfigure the rate and geometry. Enabling display alone does
not generate a first picture. Version 4 checkpoints retain pending SPG and sound
deadlines, rewound TA lists, the narrow VRAM watch and both image buffers. Direct scanout
still exposes guest memory regardless of presentation.

## Machine checks

- `mise run test:parity` builds the sibling export and runs an original CHD.
  Check [controller DMA and cold A1 persistence](maple.md), normalized video,
  PCM, AV mode, RAM, VRAM and byte-identical states across reset and restore.
  Pass `-- /absolute/path/to/disc.chd 420` for the neutral retail comparison.
- `mise run test:parity -- "$DISC" --replay "$RFR"` compares the two Rust
  adapters with an existing recording. This does **not** compare Flycast.
  At `9e34ebd` the `drive-05` inputs matched across both adapters through
  4,920 frames (1,080 active inputs, 4,492 audible frames and 2,911 image
  changes). Paired step p50/p95/p99 were 166.80/403.53/420.31 ms under
  concurrent load. These times include **both** machines, not a standalone
  frame rate or a controlled performance baseline.
  To locate the first difference on each channel with the trusted Mac Lab,
  run `mise run build:export` then
  `RETROFLUX_LAB="$LAB" tools/pilot-diff.sh "$CORE" "$TRIAL" "$DISC" 4920`
  with the existing Crazy Taxi 2 `drive-05` trial. After
  [SH-4 branch timing](sh4-timing.md) was corrected, PCM matched through 4,920,
  including the former divergence at frame 2,038, sample 538 left. Video is
  drawn on the GPU and [close to the reference, not exact](pvr.md#accuracy).
  This diagnostic is not frozen acceptance. See [the GL investigation](gl-investigation.md) for the
  independent reference stability problem.
- `cargo run --release --locked --example boot -- "$DISC" 421` checks reset,
  IP and program entry, fresh restore and 421 intervals **after** entry.
- `mise run bench:sh4` times integer and memory guest loops separately.
  Compare the same harness in both builds.
  Only the `bar` case below measures host overhead rather than Dreamcast throughput.
- See [SH-4](sh4-probe.md), [board](board-probe.md), [drive](gdrom.md),
  [ARM7 and AICA](sound-probe.md), [voices](aica.md) and [PowerVR](pvr.md)
  for device-level reproduction. For frozen macOS acceptance, run
  `mise run verify` with the [shared-dc inputs](../suites/gameplay/README.md).
  The earlier Crazy Taxi 2 pilot remains blocked before freezing.

## Public checks

Start with `mise run check`. The two lint reviews, `mise run lint:strict`
and `mise run lint:complexity`, are advisory. Inspect panic paths and large
functions in context. Explain surprising timing constants with a regression
test. For a fast path, compare against simple execution both inside its safe
window and at the first event that must stop it.

- `mise run coverage` reports native library and integration tests with
  default features. CI installs `cargo-llvm-cov` 0.9.1 and
  `mise exec -- rustup component add llvm-tools-preview`. Inline tests
  contribute to the total. Look for missed branches in image validation,
  restore and device scheduling, not a target percentage.
- `mise run audit` needs `cargo-deny` (tested with 0.22.3) and current
  RustSec data. It checks advisories, licenses, duplicate versions and
  sources, including development dependencies. Inspect warnings and review
  [the policy](../deny.toml) on lockfile changes. The license check excludes
  unpublished packages, including this workspace and the pinned SDK. Review
  those manually and resolve distribution rights separately.

## Releases

Pushing a `vX.Y.Z` tag that matches the workspace version builds and publishes
packages for Linux x86-64 and ARM64, macOS ARM64, Windows x86-64 and Android
ARM64. `exclude_targets` in `retroflux.toml` leaves out 32-bit ARM. To rehearse
an existing tag without publishing, start the Release workflow by hand.

Run `mise run pgo:check` before tagging. Releases are built with
[the play profile](profiling.md#the-play-profile-of-releases), and a stale one
stops them.

## Comparing throughput

From the root of a trusted Git checkout with a committed lockfile:

```sh
mise run bench:native
mise run bench:compare -- HEAD --pairs 4 --json
```

This executes both revisions. Use Python 3, Git and tar on an idle machine.
The task runs `sh tools/lab.sh bench-compare` with the pinned Lab. It builds
the current [probe](../examples/bench.rs) against both the selected commit
and the worktree in separate release directories. It alternates order and
reports the median paired change (negative is faster).

- `bar` keeps the SDK fixture: 30 warmup steps, 600 timed with counting sinks.
  A fresh pass digests AV configuration, frames, audio, final machine state
  and persistent memory.
- `dc/sh4` runs the [memory loop](../examples/cpu/mod.rs) from `bench:sh4`.
  Each step budgets 60,000 SH-4 cycles for 10,000 VRAM increments.
- `dc/arm7` runs 100 sound ticks per step (453,500 SH-4 cycles). The SH-4
  installs four ARM words in wave RAM, releases ARMRST, polls the running
  sum at offset `0x100` and publishes it in VRAM. The ARM7DI adds successive
  integers modulo 2³². Two adds, a store and a branch cost 6+6+9+9 clocks.

Both CPU cases use `Dreamcast::from_program` and time only `run_cycles`:
**whole-board interpreter** costs, including scheduling, audio generation and
any SH-4 polling, not isolated instructions or displayed frames. After 2,000
initial cycles and 10 warmup steps, each times 200 steps. A fresh machine
splits each step in two, checks the expected result and the timed observations,
and hashes the case name and ordered ticks, SH-4 PCs and VRAM results including
warmup. Final RAM and VRAM must also match.

Original programs; timing and reset references: Flycast
`6c97987589022eb883dcdc02c02ed69f1c44d247`, flyinghead and contributors
(GPL v2), `core/hw/sh4/interpr/sh4_interpreter.cpp`, `aica/{aica,aica_if}.cpp`
and `arm7/{arm7,arm7_rec,arm7_rec_arm64}.cpp` under `core/hw/`. See the
[SH-4](sh4-probe.md#source-and-notices) and [ARM7](arm7.md#source-and-notices)
notices and [sound timing comparison](sound-probe.md).

Case order, step counts and digests must agree across trials. Check p95,
p99 and the slowest 60-step window as well as throughput. Profile a slow
window before optimizing; compare the optimized path with a simple stepper
at boundary cases. A matching digest is not a hardware correctness test.

## Profiling without release overhead

For a recorded CHD route, use [the gameplay profile task](profiling.md).
The [synthetic profile example](../examples/profile.rs) uses separate
release builds to time steps and count work. Generate a capture with no ROM:

```sh
mise run lock
umask 077
mkdir -p target
cargo run --release --locked --example profile > target/timing.json
cargo run --release --locked --example profile --features profile -- target/timing.json > target/capture.json
```

Render the capture with the pinned Lab:

```sh
mise run lab -- profile report --input target/capture.json --output target/report.json --html target/profile.html
```

Open the HTML locally. This single synthetic trial demonstrates the format,
not a performance claim. For a real core, keep a small set of counters at
actual CPU, video, audio and scheduling events. Count zeroes and drain once
per host step; keep the hooks and storage behind `#[cfg(feature = "profile")]`.
Normal exports must not enable `profile`. Use frozen routes for performance
comparisons, keep captures private, and treat work counts as leads, not time.

## Extending the fixture

- The [adapter](../src/frontend.rs) decodes and validates the one-byte column
  before committing it. Pin exact bytes, reject invalid values, and replay
  after a checkpoint as in [the headless tests](../tests/headless.rs).
  Keep host-owned battery data out of snapshots.
- `mise run test` also enables `diagnostics`. The display watch records
  one real store per step. For a CPU, observe at the bus, resolve physical
  aliases at access time, and leave unknown instruction PCs absent. Keep
  `retroflux-trace` optional; never ship a diagnostic build as the export.
- The bar benchmark accepts no content. For a CHD, pass `Load::path` to
  `bench::run` or use the [replay profiler](profiling.md) for restored windows
  and per-frame counters. Use `bench:suite` on frozen, verified routes for
  gameplay timing. Never commit workload JSON.
