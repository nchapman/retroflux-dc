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
  with the existing Crazy Taxi 2 `drive-05` trial. After [viewport and
  sampler rounding](pvr.md), video matched through 1,776 from power-on.
  With separate area and length estimates, the first video difference at
  1,777 was (12, 65), #e9e7dd versus #e9e6dd. The targeted replay counted
  32 differing pixels on that frame, down from 111 at `03b988d`. The
  power-on comparison for that change ran through 1,777, not 4,920.
  After [SH-4 branch timing](sh4-timing.md)
  was corrected, PCM and AV matched through 4,920, including the former
  divergence at frame 2,038, sample 538 left.
  This diagnostic is not frozen acceptance. See [the GL investigation](gl-investigation.md) for the
  independent reference stability problem.
- `mise run test:hardware` requires a physical adapter. In addition to
  [compute tests](pvr-hardware.md), a guest uploads an asymmetric texture,
  submits a strip via store queue 0 and enters sleep. The direct machine must
  count one GPU draw. Native software and the compute-configured export must
  agree on repeated images, VRAM and states through reset and restore.
  Software remains the default; builds with `hardware` expose startup option
  `retroflux_dc_renderer=compute`.
- `cargo run --release --locked --example boot -- "$DISC" 421` checks reset,
  IP and program entry, fresh restore and 421 intervals **after** entry.
  Add `--features hardware` before `--` to compare VRAM and scanout with a
  second software machine at every interval. Both local discs matched in
  this window but recorded **zero compute draws**; those workloads exercised
  fallback, not GPU equivalence.
- `mise run bench:sh4` times integer and memory guest loops separately.
  `integer-icache` runs the same integer loop after setting CCR.ICE. Compare
  the same harness in both builds: the uncached timing alone misses the
  direct-mapped instruction cache path used by retail code.
  The bar benchmarks below measure host overhead, not Dreamcast throughput.
- See [SH-4](sh4-probe.md), [board](board-probe.md), [drive](gdrom.md),
  [ARM7 and AICA](sound-probe.md), [voices](aica.md) and [PowerVR](pvr.md)
  for device-level reproduction. [Gameplay](../suites/gameplay/README.md)
  remains blocked before freezing; there is no acceptance lock digest.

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

## Comparing throughput

From the root of a trusted Git checkout with a committed lockfile:

```sh
mise run bench:native
mise run bench:compare -- HEAD --pairs 4 --json
```

This executes both revisions. Use Python 3, Git and tar on an idle machine.
The [driver](../tools/bench_compare.py) builds the same current
[probe](../examples/bench.rs) against the selected commit and worktree
in separate release directories. It alternates order and reports the median
paired change (negative is faster). Each process warms up for 30 steps and
times 600 more with counting sinks. A fresh, untimed pass digests AV
configuration, frames, audio, final machine state and persistent memory.
Case order, step counts and digests must agree across trials. Check p95,
p99 and the slowest 60-step window as well as throughput. Profile a slow
window before optimizing; compare the optimized path with a simple stepper
at boundary cases. A matching digest is not a hardware correctness test.

## Profiling without release overhead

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
- The no-content probe rejects cartridge inputs. When the core can load a
  cartridge, add `--workload` to the probe with the [bounded reader](https://github.com/nchapman/retroflux/blob/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032/docs/native-workloads.md).
  Supply a bounded ZIP resolver matching Lab. Use `bench:suite` on frozen,
  verified routes for gameplay timing. Never commit workload JSON.
