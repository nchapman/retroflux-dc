# Dreamcast performance handoff

## Goal and constraints

Beat the pinned macOS Flycast build on **both** the full 4,920-frame Crazy Taxi 2 replay and driving (frames 4501–4920), in repeated, alternating measurements. Keep one static Rust machine behind the native SDK and libretro export. No dynarec, JIT, runtime machine-code generation, title-specific shortcuts, relaxed comparisons or changed pins. Keep unsafe SIMD confined to `src/pvr/simd.rs` under the existing safety policy.

Read `AGENTS.md`, `PLAN.md` and `ROADMAP.md` first. Use pinned Flycast source for behavioral guidance, not copied code. The macOS recording uses `6c97987589022eb883dcdc02c02ed69f1c44d247`; the Linux probe has a different pin. Keep content, recordings, saves, binaries and private configuration out of Git.

## Current state

**The speed target is still open.** Apple M4 Max, Rust 1.99.0, milliseconds per frame (lower is better):

| Build | Full route | Driving |
| --- | ---: | ---: |
| Rust PGO `bcfa66f` | 3.384 | 7.089 |
| Rust PGO `401557b` | 2.948 | 5.617 |
| Pinned Flycast, JIT enabled (historical) | 1.52 | 2.88 |

The Rust rows are medians of five alternating full replays with matching digests, taken while unrelated processes loaded the machine. That is 13% faster overall and 21% faster driving. The remaining gap is about **1.9× on both**. Flycast was not remeasured alongside. The regression oracle is the pre-optimization Rust behavior (`2e6d6f9`), not the timing baseline and not Flycast.

### What worked

- `39191a4`: static direct-threaded SH-4 interpreter with predecoded blocks and chaining, plus SIMD rasterization, tile scheduling and bus fast paths.
- `1a6ff43`: prepare framebuffer writes on the PVR worker, recycle buffers, and commit to live VRAM only at the guest deadline. An independent overlap measurement found 95.6% of worker time hidden across three windows. Faster CPU execution may expose renderer latency, especially in Taxi.
- `bcfa66f`: track code dependencies in four-byte words rather than invalidating the entire block cache on unrelated data writebacks to a shared 32-byte line. Taxi validation cache clears fell from 115 to 1 and compile attempts from 295,902 to 103,377 over 36 fields.
- `2bb4bd8`, `1fe337a`: stop and resume threaded blocks at any instruction, key blocks on their entry issue state, and look up indirect targets without leaving threaded code. This settles the fallback problem the earlier split, resume and peek prototypes explored. Decoding no longer fills guest I-cache lines.
- `2c2b0d5`, `a11f7c4`: resolve opaque visibility before shading, rasterize volumes per tile, solve row coverage, and decode sampler state once per draw. The Taxi validation window had been shading 793k opaque pixels per frame for 307k visible.
- `71bd012`, `18e0183`, `025eaae`: run the sound hardware on a worker that lags behind the SH-4 and is settled whenever the guest could observe it.
- `401557b`: correctness fixes from review, covering code changed mid-slice, fault PCs after slot reuse, and sound state outside a field.

### What did not

A large SH-4 handler/fusion patch and an AICA DSP predecode patch were **not** merged. Isolated improvements did not translate into reliable end-to-end wins. Favor eliminating repeated work over optimizing a hot symbol in isolation.

Rejecting a whole block because its last delay slot cannot be decoded, without remembering the failure, cost 17–20% through repeated compiles. Copying only dirty VRAM pages was not attempted: about ten write paths would need tracking to save roughly 0.12 ms per frame.

## Where the time goes

Driving is now limited by the SH-4 thread; render wait there is about 0.1 ms per frame. Over the full route, main-thread samples taken before the last SH-4 changes gave roughly 35–47% instruction handlers, 19% sound work and waits, 13% render wait and 4% VRAM copy. Resample before choosing work.

**Recommended next steps:** cheapen the operand-cache tag check in load and store handlers; reduce sound settles, about 11 per frame and mostly ISTNRM reads; then vectorize the depth pass and bilinear taps. Closing 1.9× needs a large cut in SH-4 dispatch work, not only these.

## Reproduction and gates

Use Retroflux Lab first. With authorized local inputs and a **new** output directory for each run:

```sh
mise run lab -- suite list
mise run profile -- "$TAXI_CHD" "$TAXI_RFR" "$FULL_OUT"
mise run profile -- --window "$TAXI_CHD" target/speed/taxi-val.bin "$TAXI_OUT"
mise run profile -- --window "$SONIC_CHD" target/speed/sonic-val.bin "$SONIC_OUT"
```

`tools/profile-replay.sh` times the normal release build, then collects counters in a separate `--features profile` build that **bypasses the threaded interpreter**. Use temporary non-profile instrumentation or main-thread-only samples for production dispatch questions. Do not mistake worker CPU samples for wall-clock stalls.

- Local held-out windows under `target/speed/`: `route-95.bin`, `route-2501.bin`, `taxi-val.bin`, `sonic-val.bin`. The first three use Taxi. Compare `cases[0].digest` against the corresponding `{route-95,route-2501,taxi,sonic}-pivot1.json` files. Train PGO only on `taxi.bin` and `sonic.bin`, using the Rust toolchain's `llvm-profdata`, not an older system LLVM. Local helpers `target/paired/train.sh` and `target/paired-perf.sh` are scratch scripts; inspect before reuse and use fresh output names to avoid overwrites.
- Full replay expected Rust digest: `602a8d248f79c40803c9f2277f189f8dce81ed3fb13e244c535166c9756d79d4`. `examples/profile_replay.rs` hashes normalized video, audio, AV and configuration events plus final serialized state, RAM, battery and RTC. Preserve exact snapshot wire format. Average `trials[0]` for the route and `[4500:4920]` for driving; report medians across alternating runs without concurrent builds.
- Before landing code: run `mise run check`, full workspace tests, `mise run test:hardware`, `mise run build:export`, `mise run test:parity`, benchmarks and review. Use separate Cargo target directories for worktrees. `401557b` passed the first five and five full regression replays; the benchmark tasks were not run.
- **Flycast acceptance is separate and blocked.** `mise run lab -- --local retroflux.local.toml verify` returned `no project suites match this selection`. See `docs/gl-investigation.md` and `suites/gameplay/README.md`. The previously observed Flycast video difference begins at frame 1778, pixel (33, 72). Do not claim Flycast parity from Rust digest matches. Do not substitute scripted input or change the pinned reference to manufacture a pass.
