# Dreamcast performance handoff

## Goal and constraints

Beat the pinned macOS Flycast build on **both** the full 4,920-frame Crazy Taxi 2 replay and driving (frames 4501–4920), in repeated, alternating measurements. Keep one static Rust machine behind the native SDK and libretro export, drawing on the host GPU. No dynarec, JIT, runtime machine-code generation, title-specific shortcuts, relaxed comparisons or changed pins.

Read `AGENTS.md`, `PLAN.md` and `ROADMAP.md` first. Use pinned Flycast source for behavioral guidance, not copied code. The macOS recording uses `6c97987589022eb883dcdc02c02ed69f1c44d247`; the Linux probe has a different pin. Keep content, recordings, saves, binaries and private configuration out of Git.

## Current state

**The speed target is still open.** Apple M4 Max, Rust 1.99.0, milliseconds per frame, medians of five alternating replays through one libretro host:

| Core | Full route | Driving | Against Flycast |
| --- | ---: | ---: | ---: |
| Pinned Flycast, JIT, as recorded | 1.337 | 2.575 | 1.00× / 1.00× |
| Pinned Flycast, JIT, threaded rendering | 1.020 | 2.133 | 0.76× / 0.83× |
| Rust PGO export | 1.805 | 3.429 | 1.35× / 1.33× |
| Rust PGO export, **experiment** without cache emulation | 1.657 | 2.691 | 1.24× / 1.04× |

Rendering no longer limits driving: the main thread waits about 0.01 ms per frame for the GPU. About two thirds of its time is SH-4 instruction handlers, and 12% is sound in lighter scenes.

**Build the export and the profiled program together**, as `tools/build-pgo.sh` does. Built separately, the crate hash changes, LLVM silently ignores the whole profile, and the export loses 12% while driving.

### Open decision: cache emulation

We emulate the SH-4 operand and instruction caches on every access. Flycast does not. The last table row bounds what that costs. The experiment reads and writes RAM directly; it is not in the tree. It changed the replay digest and **stopped Sonic Adventure's window with an illegal instruction at `ac000010`**, so the real change needs work, a new regression digest and approval.

### What worked

- Drawing on the GPU, then uploading only changed 4 KiB VRAM pages that a scene's textures can read. See `docs/pvr.md`.
- Running the CPU past deadlines while devices only count down, and waiting for a render only when something touches its picture.
- Running common sequences of up to four ops without a jump between them. Longer sequences gained at most 2%; stopping at pairs cost 4 to 8%.
- Keeping remembered operand lines when unrelated control registers change. Store queue setup had been clearing them about 485 times a frame.
- Running sound hardware on a worker, and decompressing the next disc hunk ahead of time.

### What did not

Fat LTO gained under 1%. A persistent render thread would save at most 0.5%. An AICA DSP predecode patch gave no reliable gain.

Folding ARM7 idle loops is not worth building: a review found nothing to fold in Taxi gameplay.

**Next steps**, from three expert reviews:

1. The cache decision above. The Sonic failure came from restoring a state whose dirty operand lines never reached RAM. Write them back on load. Timings of the experiment from saved windows are invalid for the same reason; full replays are not.
2. Predecode the AICA DSP, then the ARM7. The sound worker falls behind, so about 27% of sound ticks run on the main thread.
3. Restore into a reusable spare machine. A save takes about 15 ms and a restore 25 ms, too slow for run-ahead.
4. Take render-to-texture off the stepping thread, and keep targets of several sizes.
5. Test more titles, with random delays injected into the worker threads. One title hid several drawing errors.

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

- Local held-out windows under `target/speed/`: `route-95.bin`, `route-2501.bin`, `taxi-val.bin`, `sonic-val.bin`. The first three use Taxi. Compare `cases[0].digest` between two builds on one machine; the older `*-pivot1.json` digests include software-drawn pictures. Train PGO only on `taxi.bin` and `sonic.bin`, using the Rust toolchain's `llvm-profdata`, not an older system LLVM. Local helpers `target/paired/train.sh` and `target/paired-perf.sh` are scratch scripts; inspect before reuse and use fresh output names to avoid overwrites.
- Full replay expected Rust digest on an Apple M4 Max: `acd430a82297fb7911009194d170902f32e28e860e7c8822f7af4cb4c4304c6b`. It includes GPU-drawn pictures, so another GPU or driver may differ. It replaced `47758a70…0d37` when table fog and other drawing errors were fixed, and `602a8d24…79d4` before the software renderer was removed. `examples/profile_replay.rs` hashes normalized video, audio, AV and configuration events plus final serialized state, RAM, battery and RTC. Preserve exact snapshot wire format. Average `trials[0]` for the route and `[4500:4920]` for driving; report medians across alternating runs without concurrent builds.
- Before landing code: run `mise run check`, full workspace tests, `mise run build:export`, `mise run test:parity`, benchmarks and review. Use separate Cargo target directories for worktrees.
- **Flycast acceptance is separate and blocked.** `mise run lab -- --local retroflux.local.toml verify` returned `no project suites match this selection`. See `docs/gl-investigation.md` and `suites/gameplay/README.md`. Do not claim Flycast parity from Rust digest matches. Do not substitute scripted input or change the pinned reference to manufacture a pass.
