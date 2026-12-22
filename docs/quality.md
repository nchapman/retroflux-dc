# Checking retroflux-dc

The starter machine in `src/machine.rs` generates a moving bar. The SDK
adapter in `src/lib.rs` owns host callbacks; `libretro/` exports it. Replace
the fixture and the no-content benchmark together. Document the CPU, bus,
clock, cartridge, state codec and option owners as you add them.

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

- The [adapter](../src/lib.rs) decodes and validates the one-byte column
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
