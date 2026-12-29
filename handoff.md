# Dreamcast handoff

## Goal and constraints

Beat the pinned macOS Flycast build on **both** the full 4,920-frame Crazy Taxi 2 replay and driving (frames 4501–4920), in repeated, alternating measurements. Keep one Rust machine behind the native SDK and libretro export, drawing on the host GPU. SH-4 code is [recompiled](docs/recompiler.md) by default. The interpreter stays as reference and fallback. No title-specific shortcuts, relaxed comparisons or changed pins.

Read `AGENTS.md`, `PLAN.md` and `ROADMAP.md` first. Use pinned Flycast source for behavioral guidance, not copied code. The macOS recording uses `6c97987589022eb883dcdc02c02ed69f1c44d247`; the Linux probe has a different pin. Keep content, recordings, saves, binaries and private configuration out of Git.

## Current state

**Crazy Taxi 2 beats Flycast even with threaded rendering. Virtua Tennis and Mars Matrix are within a few percent of that during play; the other games are not.** Apple M4 Max, Rust 1.99.0, milliseconds per frame, medians of three alternating replays through one libretro host, all reading pictures back. "Play" is the later, played part of each recording, and driving in Crazy Taxi 2. Measured at `d14e56d`:

| Game | Flycast as recorded, full / play | Flycast threaded | Rust PGO export | vs as recorded | vs threaded |
| --- | ---: | ---: | ---: | ---: | ---: |
| Crazy Taxi 2 | 1.30 / 2.52 | 1.00 / 2.06 | 0.92 / 2.01 | 0.71× / 0.80× | 0.93× / 0.97× |
| Mars Matrix | 1.16 / 1.11 | 0.82 / 0.74 | 1.01 / 0.77 | 0.87× / 0.69× | 1.23× / 1.03× |
| Virtua Tennis | 2.31 / 2.66 | 1.82 / 2.13 | 1.80 / 2.22 | 0.78× / 0.83× | 0.99× / 1.04× |
| Power Stone | 1.31 / 1.56 | 1.02 / 1.22 | 1.14 / 1.48 | 0.87× / 0.95× | 1.11× / 1.21× |
| Zombie Revenge | 1.54 / 1.83 | 1.24 / 1.49 | 1.56 / 2.05 | 1.01× / 1.12× | 1.26× / 1.38× |
| Marvel vs. Capcom 2 | 1.36 / 1.50 | 0.95 / 1.00 | 1.25 / 1.41 | 0.92× / 0.95× | 1.32× / 1.42× |
| Gunbird 2 | 1.19 / 1.53 | 0.88 / 0.88 | 1.25 / 1.57 | 1.05× / 1.03× | 1.42× / 1.78× |
| Street Fighter Alpha 3 | 1.30 / 1.37 | 0.81 / 0.81 | 1.51 / 1.70 | 1.17× / 1.24× | 1.86× / 2.11× |
| Soulcalibur | 1.51 / 1.58 | 0.99 / 0.98 | 2.28 / 2.47 | 1.51× / 1.56× | 2.30× / 2.53× |
| Dynamite Cop | 1.38 / 1.49 | 1.00 / 1.02 | 2.43 / 2.84 | 1.76× / 1.90× | 2.43× / 2.79× |

All but Crazy Taxi 2 are diagnostic recordings, not an acceptance suite, and Flycast's own replays of them do not always agree. PGO trains on windows of Crazy Taxi 2, Dynamite Cop, Soulcalibur, Virtua Tennis and Mars Matrix.

Machine load moves absolute times by several percent between runs, so compare ratios.

What holds a frame up differs by game; `mise run bottlenecks` ranks them. In Dynamite Cop and Soulcalibur about 80% of the main thread is SH-4 instruction handlers. In Mars Matrix, Street Fighter Alpha 3 and Gunbird 2 it spends about a fifth of the time or more waiting for a render that has to finish within the field.

Known differences from Flycast in the diagnostic recordings:

- Power Stone's map diamond is solid in Flycast and see-through here. The game composes it in the PVR's secondary accumulation buffer. Flycast's basic OpenGL renderer, the one used on macOS, ignores the bits that select it (`core/rend/gles/gldraw.cpp`). Its per-pixel renderers honor them (`core/rend/gl4/abuffer.cpp`), as this core does. Leave it.
- Sampled audio of Power Stone, Virtua Tennis and Dynamite Cop mostly matches once shifted by up to four samples. Soulcalibur and Marvel vs. Capcom 2 drift further apart, for reasons not known yet.
- Soulcalibur's fight goes differently from about frame 2,100. Its randomness follows timing, so it also differs between our own interpreter and recompiler.

**Build the export and the profiled program together**, as `tools/build-pgo.sh` does. Built separately, the crate hash changes, LLVM silently ignores the whole profile, and the export loses 12% while driving.

### The GPU

Drawing is Vulkan, or OpenGL ES 3.1 where there is no Vulkan, on the device that a Retroflux host lends or on one of the core's own. See "Whose device" and "OpenGL ES" in `docs/pvr.md`. macOS has only Vulkan, and needs MoltenVK or a Vulkan loader for it, such as from `brew install molten-vk`. All driver calls are in the `gpu/` crate.

Moving there from wgpu changed the time per frame by less than the noise. It also changed some pixels by one level out of 255 in Mars Matrix and Soulcalibur, from how the shaders are compiled, so older digests of those do not match. Run `mise run test:vulkan` and, on Linux, `mise run test:gles` after changing anything in `gpu/`.

### On a handheld

The goal is 60 fps in play on a board that has only OpenGL ES. Pictures per second at `56d1780`, one run each: 8 seconds in Retroflux with sound, and 600 frames in RetroArch without.

| Game | Retroflux ours | Retroflux Flycast | RetroArch ours | RetroArch Flycast |
| --- | ---: | ---: | ---: | ---: |
| Mars Matrix | 59.9 | 59.6 | 60 | 60 |
| Street Fighter Alpha 3 | 57.5 | 55.2 | 61 | 55 |
| Gunbird 2 | 56.4 | 59.9 | 60+ | 60 |
| Marvel vs. Capcom 2 | 54.8 | 29.4 | 59 | 30 |
| Soulcalibur | 51.1 | not measured | 59 | 41 |
| Zombie Revenge | 49.8 | bad run | 57 | 24 |
| Crazy Taxi 2 | 44.6 | 25.5 | 57 | 24 |
| Virtua Tennis | 42.2 | 20.8 | 50 | 23 |
| Power Stone | 34.6 | 38.2 | 36 | 34 |

Dynamite Cop is left out: its saved state was taken while the game was paused, so it needs a new one. These need the toolkit's EGL fences ([retroflux#51](https://github.com/nchapman/retroflux/pull/51)), which `Cargo.toml` pins.

Open, in order:

1. Power Stone loses to Flycast. The GPU limits it, and the cause is the secondary accumulation buffer: see the GPU review below.
2. Retroflux is slower than RetroArch with this core. Sound is off in RetroArch, which may be part of it.
3. Gunbird 2 is slightly behind Flycast in Retroflux, with sound underruns.
4. What limits Virtua Tennis is not known.

At `de15c67`, still pictures of ten games in play, drawn on the board with OpenGL ES, match those drawn with Vulkan on a Mac except for thin lines at edges.

### GPU review

Four reviews of the GPU pipeline at `95dfcc2` (Vulkan, OpenGL ES on Mali, PowerVR accuracy, threads and unsafe code) found nothing that had to be fixed before landing. They read the code. Only what is marked measured was run, on the board, over 270 frames of play from a saved state in a small test host, so do not compare those times with the table above.

Power Stone, measured: each frame switches framebuffers 8 times and copies the whole secondary buffer 4 times (`Painter::enter` and `copy_secondary` in `gpu/src/gles/painter.rs`). Ignoring the buffer selection, which draws a wrong picture, took the mean from 24.2 to 14.3 ms, so 10 ms is the most there is to gain. Try one framebuffer with both colors attached, and choose with color masks per attachment. The copies are still needed then.

Small fixes, not made yet:

1. `create_pass` in `gpu/src/vulkan/painter.rs`: the external dependency's source access leaves out reads, so a pass that loads and writes what the last one read is not fully covered. Add `reads`. `test:vulkan` fails only on errors, so look for a write-after-read warning in its log.
2. `Console` in `src/frontend.rs` drops `dc` before `lender`. If a panic in `end_field` left `awake` set, `Queue::drop` would wait for a thread that no longer serves. No way to get there is known. Declare `lender` first.
3. `begin_field` in `src/pvr/overlap.rs` keeps the GPU awake after a wait, but `nudge` does nothing with OpenGL ES. The serving thread still wakes about every millisecond. Cost not measured.
4. `Fence::wait` in `gpu/src/gles/rows.rs` ignores a timeout of 5 s, so whatever is in memory is taken for the picture. Mark it lost instead.

To try for speed, none measured:

- OpenGL ES: show a picture from its texture when it was drawn in the same frame, not from the rows copied to a buffer.
- OpenGL ES: index triangles. Strips are sent as three whole vertices per triangle.
- OpenGL ES: Flycast filters with `LINEAR_MIPMAP_NEAREST`; this uses trilinear with anisotropy 2.
- OpenGL ES: shadows on translucent polygons are looked up per pixel. In play, Crazy Taxi 2 has about 80 such draws a frame.
- Vulkan: keep a pipeline cache per device. Pipelines are made at first use, in the middle of a frame, and again for every new painter.

Differences from Flycast, left alone unless a game shows them: modifier volumes with cull mode 2 or 3 cull the opposite faces (`drawn` in `src/pvr/gpu/scene.rs`), and a sprite header in a modifier volume list becomes a volume here, where Flycast drops it (`src/pvr/ta.rs`).

Ruled out, measured: Power Stone's shadows, as that scene has none, and the scaling of finished pictures. Of nine games only Soulcalibur scales, and leaving it out changed neither time nor picture. Dynamite Cop was paused, so it is not covered.

### Caches are not emulated

As in Flycast, memory is coherent. See the Caches section of `docs/sh4-probe.md`. Video and audio of the full replay did not change; only saved RAM did. Older states still load: their dirty lines go to memory first.

### What worked

- Drawing on the GPU, then uploading only changed 4 KiB VRAM pages that a scene's textures can read. See `docs/pvr.md`.
- Running the CPU past deadlines while devices only count down, and waiting for a render only when something touches its picture.
- Running common sequences of up to eight ops without a jump between them, as one function each. Check that with `nm` and a sample: over half used to be stubs that jumped to shared parts, which hid what longer runs gain. Runs are found by handler address, so take those of ops in `code!` only through `alone`.
- Dropping SH-4 cache emulation, and choosing the 1,200 most useful fused runs from traces of ten games.
- Passing over loops that wait or count, including those that poll the BIOS disc server until a timer runs out. In four of the ten games these are 42 to 68% of all SH-4 cycles.
- Keeping the GPU from powering down while the CPU waits for a late render, and staging uploads in reused memory.
- Finding what makes the CPU stop or leave the fast path, by counting reasons in an instrumented copy: timer reads, BIOS polls that change nothing, `LDS Rn,FPSCR` in a delay slot, and denormal numbers in unused vector lanes.
- Leaving a handler's rare path by a tail call. A plain call makes the handler save registers every time, which cost more than the rare path saved.
- Running sound hardware on a worker, and decompressing the next disc hunk ahead of time.

### What did not

Fat LTO gained under 1%. An AICA DSP predecode patch gave no reliable gain.

Folding laps of up to 4,000 instructions, or ones that read a timer several times, cost far more to look for than it saved: Dynamite Cop took twice as long. So did looking for loops more often.

The wait for the GPU is near its floor. On an M4 Max an almost empty submission takes 0.1 ms and a picture 0.36 ms. Leaving out the copy to the CPU or changing MoltenVK's settings gained about 1%.

Folding ARM7 idle loops is not worth building: a review found nothing to fold in Taxi gameplay.

**Next steps**:

1. Shorten the slowest fields under the [recompiler](docs/recompiler.md), then profile the sound worker. Times above are the interpreter's; it has to be asked for now.
2. Restore into a reusable spare machine. A save takes about 15 ms and a restore 25 ms, too slow for run-ahead.
3. Take render-to-texture off the stepping thread, and keep targets of several sizes.
4. Test more titles, with random delays injected into the worker threads. One title hid several drawing errors.

The threaded interpreter beats Flycast as recorded in most of these games. Three expert reviews did not expect it to beat threaded Flycast; so far it does in one.

## Reproduction and gates

Use Retroflux Lab first. With authorized local inputs and a **new** output directory for each run:

```sh
mise run lab -- suite list
mise run profile -- "$TAXI_CHD" "$TAXI_RFR" "$FULL_OUT"
mise run profile -- --window "$TAXI_CHD" target/speed/taxi-val.bin "$TAXI_OUT"
mise run profile -- --window "$SONIC_CHD" target/speed/sonic-val.bin "$SONIC_OUT"
```

`tools/profile-replay.sh` times the normal release build, then collects counters in a separate `--features profile` build that **bypasses the threaded interpreter**. Use temporary non-profile instrumentation or main-thread-only samples for production dispatch questions. Do not mistake worker CPU samples for wall-clock stalls.

- Local held-out windows under `target/speed/`: `route-95.bin`, `route-2501.bin`, `taxi-val.bin`, `sonic-val.bin`. The first three use Taxi. Compare `cases[0].digest` between two builds on one machine, and build `--example profile_replay` anew each time, since building the workspace alone leaves the old program in place; the older `*-pivot1.json` digests include software-drawn pictures. Train PGO on `taxi.bin` and `sonic.bin` plus the `dynamite-cop`, `soulcalibur`, `virtua-tennis` and `mars-matrix` windows, never on a held-out window, using the Rust toolchain's `llvm-profdata`, not an older system LLVM. Local helpers `target/paired/train.sh` and `target/paired-perf.sh` are scratch scripts; inspect before reuse and use fresh output names to avoid overwrites.
- Full replay expected Rust digest on an Apple M4 Max, with `DC_CPU=interpreter`: `667465d6cbd6f529cfa58e3651c6aae15db9f57ea02bd814c15a0bfc33ff7b46`. It includes GPU-drawn pictures, so another GPU or driver may differ. It replaced `acd430a8…4c6b` when cache emulation was removed, `47758a70…0d37` when table fog and other drawing errors were fixed, and `602a8d24…79d4` before the software renderer was removed. `examples/profile_replay.rs` hashes normalized video, audio, AV and configuration events plus final serialized state, RAM, battery and RTC. Preserve exact snapshot wire format. Average `trials[0]` for the route and `[4500:4920]` for driving; report medians across alternating runs without concurrent builds.
- Checked on ten discs at `de15c67`: `mise run follow` finds no difference between generated code and the interpreter, and `export_parity` finds none between the SDK and the export in video, audio, RAM, reset, states and battery saves.
- Before landing code: run `mise run check`, full workspace tests, `mise run build:export`, `mise run test:parity`, benchmarks and review. Use separate Cargo target directories for worktrees.
- **Flycast acceptance is separate and blocked.** `mise run lab -- --local retroflux.local.toml verify` returned `no project suites match this selection`. See `docs/gl-investigation.md` and `suites/gameplay/README.md`. Do not claim Flycast parity from Rust digest matches. Do not substitute scripted input or change the pinned reference to manufacture a pass.
