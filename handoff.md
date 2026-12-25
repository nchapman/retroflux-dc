# Dreamcast performance handoff

## Goal and constraints

Beat the pinned macOS Flycast build on **both** the full 4,920-frame Crazy Taxi 2 replay and driving (frames 4501–4920), in repeated, alternating measurements. Keep one static Rust machine behind the native SDK and libretro export, drawing on the host GPU. No dynarec, JIT, runtime machine-code generation, title-specific shortcuts, relaxed comparisons or changed pins.

Read `AGENTS.md`, `PLAN.md` and `ROADMAP.md` first. Use pinned Flycast source for behavioral guidance, not copied code. The macOS recording uses `6c97987589022eb883dcdc02c02ed69f1c44d247`; the Linux probe has a different pin. Keep content, recordings, saves, binaries and private configuration out of Git.

## Current state

**Crazy Taxi 2 beats Flycast as recorded, on the full route and driving. Most other games do not yet.** Apple M4 Max, Rust 1.99.0, milliseconds per frame, medians of three alternating replays through one libretro host. "Play" is the later, played part of each recording, and driving in Crazy Taxi 2:

| Game | Flycast, full / play | Rust PGO export | Ratio |
| --- | ---: | ---: | ---: |
| Crazy Taxi 2 | 1.45 / 2.66 | 1.06 / 2.19 | 0.73× / 0.82× |
| Virtua Tennis | 2.39 / 2.75 | 1.90 / 2.32 | 0.80× / 0.84× |
| Power Stone | 1.37 / 1.62 | 1.27 / 1.65 | 0.92× / 1.01× |
| Zombie Revenge | 1.72 / 2.10 | 1.84 / 2.31 | 1.07× / 1.10× |
| Marvel vs. Capcom 2 | 1.53 / 1.70 | 1.69 / 1.80 | 1.10× / 1.06× |
| Street Fighter Alpha 3 | 1.43 / 1.52 | 1.77 / 1.95 | 1.24× / 1.29× |
| Mars Matrix | 1.19 / 1.13 | 1.63 / 1.42 | 1.37× / 1.25× |
| Gunbird 2 | 1.25 / 1.61 | 1.91 / 2.34 | 1.53× / 1.45× |
| Soulcalibur | 1.53 / 1.62 | 2.36 / 2.55 | 1.54× / 1.57× |
| Dynamite Cop | 1.44 / 1.59 | 3.32 / 3.81 | 2.30× / 2.40× |

With threaded rendering Flycast takes 1.02 / 2.10 in Crazy Taxi 2, and is ahead in every other game too. All but Crazy Taxi 2 are diagnostic recordings, not an acceptance suite, and Flycast's own replays of them do not always agree. PGO trains on windows of some of these games.

Machine load moves absolute times by several percent between runs, so compare ratios.

Rendering no longer limits driving: the main thread waits about 0.01 ms per frame for the GPU. About two thirds of its time is SH-4 instruction handlers, and 12% is sound in lighter scenes.

Known differences from Flycast in the diagnostic recordings:

- Power Stone's map diamond is solid in Flycast and see-through here. The game composes it in the PVR's secondary accumulation buffer. Flycast's basic OpenGL renderer, the one used on macOS, ignores the bits that select it (`core/rend/gles/gldraw.cpp`). Its per-pixel renderers honor them (`core/rend/gl4/abuffer.cpp`), as this core does. Leave it.
- Sampled audio of Power Stone, Virtua Tennis and Dynamite Cop mostly matches once shifted by up to four samples. Soulcalibur and Marvel vs. Capcom 2 drift further apart, and Soulcalibur's fight goes differently from about frame 2,100. The cause is not known yet.

**Build the export and the profiled program together**, as `tools/build-pgo.sh` does. Built separately, the crate hash changes, LLVM silently ignores the whole profile, and the export loses 12% while driving.

### The GPU

All drawing is Vulkan, on the device that a Retroflux host lends or on one of the core's own. See "Whose device" in `docs/pvr.md`. On macOS that needs MoltenVK or a Vulkan loader, such as from `brew install molten-vk`. All `unsafe` code is in the `vulkan/` crate; the core itself still denies it.

Moving there from wgpu changed the time per frame by less than the noise. It also changed some pixels by one level out of 255 in Mars Matrix and Soulcalibur, from how the shaders are compiled, so older digests of those do not match. Run `mise run test:vulkan` after changing anything in `vulkan/`.

### Caches are not emulated

As in Flycast, memory is coherent. See the Caches section of `docs/sh4-probe.md`. Video and audio of the full replay did not change; only saved RAM did. Older states still load: their dirty lines go to memory first.

### What worked

- Drawing on the GPU, then uploading only changed 4 KiB VRAM pages that a scene's textures can read. See `docs/pvr.md`.
- Running the CPU past deadlines while devices only count down, and waiting for a render only when something touches its picture.
- Running common sequences of up to eight ops without a jump between them, as one function each. Check that with `nm` and a sample: over half used to be stubs that jumped to shared parts, which hid what longer runs gain. Runs are found by handler address, so take those of ops in `code!` only through `alone`.
- Dropping SH-4 cache emulation, and choosing the 1,200 most useful fused runs from traces of ten games.
- Passing over loops that wait or count, including those that poll the BIOS disc server until a timer runs out. In four of the ten games these are 42 to 68% of all SH-4 cycles.
- Keeping the GPU from powering down while the CPU waits for a late render, and staging uploads in reused memory.
- Running sound hardware on a worker, and decompressing the next disc hunk ahead of time.

### What did not

Fat LTO gained under 1%. An AICA DSP predecode patch gave no reliable gain.

Folding ARM7 idle loops is not worth building: a review found nothing to fold in Taxi gameplay.

**Next steps**, from three expert reviews:

1. Predecode the AICA DSP, then the ARM7. The sound worker falls behind, so about 27% of sound ticks run on the main thread.
2. Restore into a reusable spare machine. A save takes about 15 ms and a restore 25 ms, too slow for run-ahead.
3. Take render-to-texture off the stepping thread, and keep targets of several sizes.
4. Test more titles, with random delays injected into the worker threads. One title hid several drawing errors.

A static interpreter may beat Flycast as recorded. The reviewers do not expect it to beat threaded Flycast.

## Reproduction and gates

Use Retroflux Lab first. With authorized local inputs and a **new** output directory for each run:

```sh
mise run lab -- suite list
mise run profile -- "$TAXI_CHD" "$TAXI_RFR" "$FULL_OUT"
mise run profile -- --window "$TAXI_CHD" target/speed/taxi-val.bin "$TAXI_OUT"
mise run profile -- --window "$SONIC_CHD" target/speed/sonic-val.bin "$SONIC_OUT"
```

`tools/profile-replay.sh` times the normal release build, then collects counters in a separate `--features profile` build that **bypasses the threaded interpreter**. Use temporary non-profile instrumentation or main-thread-only samples for production dispatch questions. Do not mistake worker CPU samples for wall-clock stalls.

- Local held-out windows under `target/speed/`: `route-95.bin`, `route-2501.bin`, `taxi-val.bin`, `sonic-val.bin`. The first three use Taxi. Compare `cases[0].digest` between two builds on one machine; the older `*-pivot1.json` digests include software-drawn pictures. Train PGO on `taxi.bin` and `sonic.bin` plus the `dynamite-cop`, `soulcalibur`, `virtua-tennis` and `mars-matrix` windows, never on a held-out window, using the Rust toolchain's `llvm-profdata`, not an older system LLVM. Local helpers `target/paired/train.sh` and `target/paired-perf.sh` are scratch scripts; inspect before reuse and use fresh output names to avoid overwrites.
- Full replay expected Rust digest on an Apple M4 Max: `667465d6cbd6f529cfa58e3651c6aae15db9f57ea02bd814c15a0bfc33ff7b46`. It includes GPU-drawn pictures, so another GPU or driver may differ. It replaced `acd430a8…4c6b` when cache emulation was removed, `47758a70…0d37` when table fog and other drawing errors were fixed, and `602a8d24…79d4` before the software renderer was removed. `examples/profile_replay.rs` hashes normalized video, audio, AV and configuration events plus final serialized state, RAM, battery and RTC. Preserve exact snapshot wire format. Average `trials[0]` for the route and `[4500:4920]` for driving; report medians across alternating runs without concurrent builds.
- Before landing code: run `mise run check`, full workspace tests, `mise run build:export`, `mise run test:parity`, benchmarks and review. Use separate Cargo target directories for worktrees.
- **Flycast acceptance is separate and blocked.** `mise run lab -- --local retroflux.local.toml verify` returned `no project suites match this selection`. See `docs/gl-investigation.md` and `suites/gameplay/README.md`. Do not claim Flycast parity from Rust digest matches. Do not substitute scripted input or change the pinned reference to manufacture a pass.
