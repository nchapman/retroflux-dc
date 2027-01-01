# Dreamcast work counters

Use a separate `--features profile` build to explain **work**, not host
cost. Time the same route in an uninstrumented release build. Check the
replay digest and frame range before combining the passes. Never enable
`profile` in a normal export. See [the ROM-free capture example](quality.md#profiling-without-release-overhead)
for a two-pass capture and Lab report. The example exercises the bar, not
the console. To exercise the actual SDK boot path with an original CHD:

```sh
cargo test --locked --features profile --test headless profile_sdk_frame
```

## Finding the bottleneck

Work counters describe a different machine: they turn off the recompiler, the
block interpreter and the sound worker. To see where the time goes, start here.

1. **Which thread holds the frame up?** `--features timeline` keeps the machine
   as it ships and records when each thread works and when the host thread
   waits. Time saved on a worker the host thread doesn't wait for gains nothing.
2. **Which code on that thread?** Sample the release export with the system's
   profiler (`sample` on macOS, `perf` on Linux).
3. **Why is there so much of it?** The work counters below.

After each fix rank again, because the bottleneck moves.

```sh
mise run bottlenecks -- private/list.tsv             # every game
mise run bottlenecks -- private/list.tsv drive boot   # some of them
```

Each line of the list has a name, a CHD, a [window file](#short-diagnostic-windows)
and optionally the milliseconds per frame to beat, separated by tabs. Measure
the target over the same frames of the same recording. Keep the list in the
ignored `private/` directory or outside the checkout. The end of the output shows what each game could gain at most:

- `instant render`, `sound` and `disc`: the time spent waiting for that worker,
  or for the GPU when the host thread draws to a texture itself.
- `host work twice as fast`: what is left of the gain once the host thread
  reaches its renders sooner and has to wait for them. Far below 50% means that
  renders need work too.

Take speed claims from an ordinary build. The clock calls cost little, but not
nothing. The same build of `profile_replay` writes Lab captures with each part
as a `time.*` series in nanoseconds per frame. [The spans](../src/timeline.rs)
may nest within a thread; each part excludes those within it. Don't put a span
around anything that happens thousands of times per frame.

## Recorded gameplay

The [Dreamcast task](../tools/profile-replay.sh) uses a path-backed disc and
can restore prepared windows. It produces Lab captures directly, rather than
consuming the frozen workload used by `profile capture`.

Run on an otherwise idle host using a trusted disc and existing recording.
Choose a **new** directory under the ignored `target/` tree. Start with a
clean working tree for a revision suitable for sharing.

```sh
mise run profile -- "$DISC" "$RFR" target/drive-profile
mise run lab -- profile explain --input target/drive-profile/capture.json \
    --case ntsc/replay --first 4501 --frames 420 --counter dc.pvr.triangles
```

Open `index.html` locally. The example checks the disc identity, controller
layout, input checksum and length, then makes three fresh power-on passes:

1. An uninstrumented native release measures SDK steps with counting sinks.
2. That build replays untimed with Lab's normalized output capture.
3. A separate profile build collects work counters during the same untimed
   verification. A mismatch discards the combined result.

The SDK's `bench::replay_digest` supports CHD paths but always starts at
power-on. To verify restored windows and full replays the same way, the
`retroflux.dc.profile.v1` digest covers initial AV,
every presentation (including skipped steps), PCM, current AV and configuration
count, then serialized state, system RAM, battery and RTC. It is **not** the
SDK benchmark digest. Compare only like captures. The named route covers
the whole recording from frame one; the example supports 1–100,000 frames,
subject to Lab's JSON size limits. Identity and timing series must match
before merging. One trial is exploratory, not a paired performance verdict.

Repeatable Rust output is a useful regression baseline even when an external
renderer is unstable. It cannot establish reference parity. Keep frozen-suite
verification separate. For old/new export diagnosis run Lab `diff` with the
two release libraries, the same `--replay-input`, the complete `--frames`
count and `--first-per-channel`. Do not use the candidate as the acceptance
reference.

## Short diagnostic windows

Pay the lead-in once. Scan consecutive windows from a one-based frame,
then save the state, A1 storage and inputs for the slowest by total time.
Use one window for a known range. Counts are 1–4096 frames per window,
ending by frame 100,000 or the end of the recording, whichever comes first.

```sh
mise run profile -- --prepare "$DISC" "$RFR" 4501 36 11 target/drive.bin
mise run profile -- --prepare "$SECOND_DISC" --neutral 401 36 40 target/boot.bin
# Repeat after each change, using the same files but fresh result directories.
mise run profile -- --window "$DISC" target/drive.bin target/drive-a
mise run profile -- --window "$SECOND_DISC" target/boot.bin target/boot-a
```

Treat the binary like a private save plus recording. Use only trusted local
files. The three passes start from fresh sessions restored at the same
boundary. The diagnostic route uses the BLAKE3 of the window file for
`recording_checksum`, not the original RFR checksum. Check this, the frame
range, content ID and output digest before interpreting any time change.
Selection can pick host noise; confirm with alternating AB/BA pairs.

Neutral input measures unattended startup, **not** gameplay. Restoring
a machine does not replay the frontend's AV history or earlier disc I/O.
Never compare these digests with power-on captures. Always recheck the
complete replay before accepting an optimization.

## The play profile of releases

Releases are built around `libretro/pgo.txt.gz`, a record of which code runs
while the frozen suites play. It holds function names and counts, no game data.
Ordinary builds ignore it. See the SDK's
[guide](https://github.com/nchapman/retroflux-sdk/blob/d8d51d9d1b6ef8e4c197e51a0093dd13b701de80/docs/pgo.md).

```sh
rustup component add llvm-tools          # once
mise run pgo:check                       # does it still match the source?
mise run pgo:record                      # replace it; needs the local suites
RETROFLUX_PGO=1 mise run build:export    # build as a release does
```

Run the check before tagging, and record again when it fails or after large
changes to hot code: the compiler silently ignores the profile for a function
whose branches changed. CI runs the check too, but only reports a stale
profile. A release stops on one.

Recording plays every route on the recompiler and on the interpreter, and
compares nothing. All 80 replays took 53 minutes on an M4 Max, three at a
time. If one fails, nothing is stored and all have to run again. To try the
recorder, name a game: `mise run pgo:record -- --case gunbird-2 --jobs 2`.
This **replaces** the profile with one of that game alone, so don't commit it.

The profile was recorded on an ARM64 Mac. It doesn't cover the OpenGL ES
renderer, because Macs draw with Vulkan, nor code that the recompiler
generates. The SDK uses it for every target without a profile of its own.
There is none for x86-64 yet, and the gain there has not been measured.

On an Orange Pi with a Mali-G31 and OpenGL ES, pictures per second in
Retroflux, means of two alternating 8-second runs from saved states:

| Game | Ordinary | With the profile | Change |
| --- | ---: | ---: | ---: |
| Marvel vs. Capcom 2 | 52.3 | 56.3 | +7.6% |
| Virtua Tennis | 41.7 | 44.3 | +6.2% |
| Soulcalibur | 51.8 | 54.7 | +5.7% |
| Crazy Taxi 2 | 44.7 | 47.0 | +5.2% |
| Power Stone | 51.6 | 51.9 | +0.6% |

On the Mac, both builds gave the same pictures, sound and AV changes over all
40 routes in both CPU modes. That was not checked on other platforms.

The recorder adds `-vp-static-alloc=false` to the SDK's flags. Without it LLVM
runs out of room for the interpreter's call targets and prints a warning for
each one it can't count: gigabytes of text, which made replays time out. See
[retroflux-sdk#11](https://github.com/nchapman/retroflux-sdk/issues/11).

## Train on chosen windows

For experiments, this builds a private native release from windows you pick.
It is separate from the profile above.

Use Lab's hotspot reports to select representative training windows. Reserve
**different** windows for timing. Install `llvm-tools-preview` for the pinned
Rust toolchain, then train locally with one or more disc/window pairs:

```sh
mise run build:pgo -- target/trained "$DISC" target/drive.bin "$SECOND_DISC" target/boot.bin
```

The task requires a new directory. It trains LLVM on native SDK replay, not
on the bar or a reference core. It discards instrumented times and rebuilds
the replay example and workspace with `-Cprofile-use`. Both passes use one
codegen unit per crate for cross-module optimization. This trades longer
builds for faster replay without targeting a specific CPU. The final binaries
have neither LLVM instrumentation nor the `profile` feature enabled, and
run without the training files. The final line
prints the release directory (`BIN` below). Keep this whole tree private.
The ordinary release and acceptance pins are unchanged.

For an optimized held-out capture, use the ordinary counter build to verify
the optimized timing pass. Use a fresh output directory for each trial:

```sh
export DC_TOOLCHAIN="$(rustc --version)" DC_REVISION="$(git rev-parse HEAD)-pgo"
export DC_CPU=interpreter # as in the counter build
mkdir target/held-out
"$BIN/examples/profile_replay" --window "$DISC" "$HELD_OUT" >target/held-out/timing.json
cargo run --locked --release --example profile_replay --features profile -- \
    --window "$DISC" "$HELD_OUT" target/held-out/timing.json >target/held-out/capture.json
mise run lab -- profile report --input target/held-out/capture.json \
    --output target/held-out/report.json --html target/held-out/index.html
```

Use a clean checkout, record the training inputs' checksums and hash the
actual release library. Compare alternating pairs against the ordinary
release with identical held-out inputs. Recheck the complete recording with
Lab `diff`, passing the optimized library explicitly as `--candidate`.

## Capture boundary

On the stepping thread, call `native_retroflux_dc::profile::take()` once to
discard setup, verification and pre-roll. Then drain once after **each**
measured SDK step. Append every `(name, count)` to its series, including
zeros. `take()` returns a fixed array, resets only that thread and never
alters a checkpoint. Two machines on one thread share the interval. Worker
threads must return their work to the stepping thread before it drains.

Lab reads **capture JSON**, not report JSON. For example, to inspect which
frames moved data from the drive in a console capture:

```sh
mise run lab -- profile breakdown --input target/capture.json --counter dist.dma.bytes.gdrom
```

Keep captures private. Use one nonnegative safe integer per measured frame;
omit unavailable series rather than fabricating zeros. A `dist.` group
partitions events by its final name component. Don't add independent groups
together or interpret a share of events as a share of frame time.

## What counts

[The registry](../src/profile.rs) defines names and order. The first two
rows, `dist.bar.direction.{forward,reverse}`, count one direction per
no-content step. Console steps don't enter either bucket.

- `dc.frames`, `dc.sh4.cycles` and `dc.aica.samples` are recorded by the
  SDK adapter after a field and audio submission, even without a new image.
  Cycles include overshoot and sleep; samples are stereo pairs. Direct
  `Dreamcast` execution records device work but not these three rows.
- `dc.system.slices` counts 448-cycle scheduler advances. `dc.sh4.sleep_cycles`
  counts cycles skipped while asleep. `dc.reios.traps` counts BIOS dispatches,
  `dc.tmu.underflows` sampled timer underflows. `dc.mmu.utlb_lookups` includes
  failed searches and instruction refills; `dc.mmu.itlb_fills` counts successful
  fills only.
- `dc.sh4.instructions` counts execution dispatches, including delay slots but
  excluding folded branch trampolines and skipped poll iterations.
  `dist.sh4.dispatch.*` partitions those instructions by decoder. Both
  `dist.sh4.fp_op.*` and `dist.sh4.fp_mode.*` partition FPU dispatches,
  not successful retirements. Mode uses FPSCR precision and rounding at
  dispatch, not FMOV width. Memory includes indexed and updating FMOVs;
  move means register-to-register FMOV. Probe instructions are excluded.
  `dc.sh4.poll_probes` counts slice-local loop checks, `probe_instructions`
  counts speculative dispatches, and `poll_turns` and `poll_cycles` count
  whole iterations and guest cycles skipped before a device deadline.
  This includes loops that count in registers or plain RAM, poll the BIOS disc
  server or wait for a timer. Their speculative transfers and final direct
  writes are not board bus attempts.
  These cycles remain in `dc.sh4.cycles`. `dc.bus.{reads,writes}` counts board
  data access attempts, including faults and BIOS accesses. A doubleword is
  one access. Instruction fetches and direct DMA copies are excluded.
- `dc.arm7.blocks` counts sound CPU block dispatches and `dc.arm7.cycles`
  charges executed work including overshoot, not the nominal budget.
  `dc.aica.mixes` counts generated stereo pairs before buffering. `voice_steps`
  counts active slots rendered, `adpcm_decodes` individual predictor updates
  including lookahead, and `dsp_steps` complete passes with a populated program.
- `dc.maple.descriptors` counts parsed headers including control entries.
  `commands` counts frames sent to the responder; `timeouts` is the subset
  with no device. Submission and reply publication can fall in different frames.
- `dc.gdrom.ata_commands` and `packets` count distinct protocol layers;
  `pio_words` counts 16-bit data reads in the PIO phase. `cdda_sectors` counts
  active playback sectors including silence substituted on read errors.
  `dc.media.sectors_read` counts successful sector deliveries across BIOS,
  packets and audio, including read-ahead. `dc.media.hunks_decoded` counts
  successful CHD cache fills, not hits or physical disk reads.
- `dist.dma.bytes.*` counts transferred payload bytes by engine: `manual`
  (SH-4), `channel2` (texture or TA), `sort` (linked TA packets), `pvr`,
  `sound` (G2), `aica_internal` (including clears), `gdrom` (drive DMA to
  RAM) and `maple_reply` (published replies including timeout words).
  Count bytes when copied, not at interrupt delivery. Exclude rejected bytes,
  descriptors, Maple requests, PIO and BIOS copies. Each transfer counts once,
  not once per endpoint.
- `dc.pvr.triangles`, `dc.pvr.draws` and `dc.pvr.volumes` describe what a
  render gives the GPU: triangles after culling and sorting, draw calls, and
  shadow volume triangles. They say nothing about pixels or GPU time.

## Adding hooks

Register one variant and stable name in `src/profile.rs`. Gate the hook,
including any extra arithmetic or storage, at the actual work site:

```rust
#[cfg(feature = "profile")]
crate::profile::add(crate::profile::Counter::CpuInstructions, 1);
```

`add` takes a `u64` amount. Prefer an existing batch length where it measures
completed work exactly. Do not infer work from a requested transfer length
when it can abort partway through.
