# Dreamcast performance handoff

## Goal and constraints

Beat the pinned macOS Flycast build on **both** the full 4,920-frame Crazy Taxi 2 replay and driving (frames 4501–4920), in repeated, alternating measurements. Keep one static Rust machine behind the native SDK and libretro export. No dynarec, JIT, runtime machine-code generation, title-specific shortcuts, relaxed comparisons or changed pins. Keep unsafe SIMD confined to `src/pvr/simd.rs` under the existing safety policy.

Read `AGENTS.md`, `PLAN.md` and `ROADMAP.md` first. Use pinned Flycast source for behavioral guidance, not copied code. The macOS recording uses `6c97987589022eb883dcdc02c02ed69f1c44d247`; the Linux probe has a different pin. Keep content, recordings, saves, binaries and private configuration out of Git.

## Starting point

The last committed emulator change is `bcfa66f`. **The speed target is still open.** Historical measurements on an Apple M4 Max, Rust 1.99.0, in milliseconds per frame (lower is better):

| Build | Full route | Driving |
| --- | ---: | ---: |
| Earlier Rust PGO baseline `2e732bd` | 8.10 | 12.83 |
| Rust PGO `bcfa66f`, median of five runs | 3.281 | 6.777 |
| Pinned Flycast, JIT enabled | 1.52 | 2.88 |

The remaining gap is about **2.16× overall and 2.35× driving**. These are historical results, not a simultaneous comparison. Rebuild and remeasure the control alongside each candidate. The regression oracle is the pre-optimization Rust behavior (`2e6d6f9`), not the timing baseline and not Flycast.

### What worked

- `39191a4`: static direct-threaded SH-4 interpreter with predecoded blocks and chaining, plus SIMD rasterization, tile scheduling and bus fast paths.
- `1a6ff43`: prepare framebuffer writes on the PVR worker, recycle buffers, and commit to live VRAM only at the guest deadline. An independent overlap measurement found 95.6% of worker time hidden across three windows. Faster CPU execution may expose renderer latency, especially in Taxi.
- `bcfa66f`: track code dependencies in four-byte words rather than invalidating the entire block cache on unrelated data writebacks to a shared 32-byte line. Taxi validation cache clears fell from 115 to 1 and compile attempts from 295,902 to 103,377 over 36 fields.

A large SH-4 handler/fusion patch and an AICA DSP predecode patch were **not** merged. Isolated improvements did not translate into reliable end-to-end wins. Favor eliminating repeated work over optimizing a hot symbol in isolation.

## Last experiment: resuming SH-4 execution

`src/system.rs` schedules 448-cycle slices. `src/sh4/threaded.rs` enters a block only when `left > cycles`; an instruction can pair at zero cost. `src/sh4/timing.rs` tracks the pending issue unit, memory charges and the 224-cycle timing reset. The current interpreter falls back to `step_decoded` when timing is non-default, including when a slice cuts through a block.

Temporary counters in the **non-profile** build split the previously aggregated fallback count. Over 36 fields, neither window had any fallbacks for disabled floating point:

| Non-default timing fallback iterations | Taxi | Sonic Adventure |
| --- | ---: | ---: |
| At slice entry before the first normal lookup | 1,216,401 | 5,769,099 |
| After a block exceeded remaining budget | 687,998 | 3,691,172 |
| Other mid-slice transitions | 922,899 | 6,891,391 |

These are iteration counts, not time shares. Resuming only at slice entry cannot eliminate all of them.

Three **uncommitted, detached experiments** based on `bcfa66f` may still exist locally. Inspect with `git -C target/arch-NAME diff`; do not merge them wholesale. They are ignored build-directory artifacts, not part of a fresh clone.

- `target/arch-split`: increases the 64-op block cap to 256 and reserves more arena space. Despite the name, it does not implement checkpoint splitting. Sonic PGO validation improved from 9.764 to 9.252 ms/frame (three-run medians).
- `target/arch-resume`: larger blocks plus a cache key incorporating issue timing and elapsed block cycles. Starts decoding with the saved timing and avoids chaining into non-default entries. Sonic regressed to 10.121 ms/frame. This is a prototype, not a proven general resume mechanism.
- `target/arch-peek`: longer blocks plus a regression test and experimental read-only lookahead. **Correctness risk:** `Board::fetch_ram_word` can fill a guest I-cache line while compiling instructions that have not executed. A one-cycle budget followed by an uncached write to a future line exposed stale instruction bytes with longer blocks. The test `decoding_past_a_slice_deadline_does_not_fetch_future_instruction_lines` failed before the experimental change and passed afterward. All four diagnostic digests matched once, but this variant has not passed the full performance and correctness gates.

The final PGO comparison matched all four window digests and both full replay digests for each of the control, longer-block and timing-keyed builds. Full-route / driving times in ms per frame were noisy:

| Build | Run 1 | Run 2 |
| --- | ---: | ---: |
| `bcfa66f` control | 3.568 / 8.170 | 3.369 / 6.977 |
| Longer blocks | 3.459 / 6.992 | 3.518 / 7.391 |
| Timing-keyed resume | 3.359 / 6.941 | 3.805 / 11.382 |

Neither prototype won both comparisons. No emulator changes from this round were merged.

**Recommended next step:** settle speculative fetch semantics before extending block length. Compare threaded execution to `step_decoded` at varying deadlines, including paired zero-cost issues, delay slots, cache aliases, interrupts, faults and restore. Check that only executed fetches change guest cache state. Then measure whether bounded checkpoints or reusable suffixes reduce both tail and resume work without proliferating timing-specific cache entries. Keep derived metadata out of snapshots. Recheck renderer wait if CPU throughput improves.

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
- Before landing code: run `mise run check`, full workspace tests, `mise run test:hardware`, `mise run build:export`, `mise run test:parity`, benchmarks and review. Use separate Cargo target directories for worktrees. `bcfa66f` passed these checks and all four diagnostic windows and five full regression replays.
- **Flycast acceptance is separate and blocked.** `mise run lab -- --local retroflux.local.toml verify` returned `no project suites match this selection`. See `docs/gl-investigation.md` and `suites/gameplay/README.md`. The previously observed Flycast video difference begins at frame 1778, pixel (33, 72). Do not claim Flycast parity from Rust digest matches. Do not substitute scripted input or change the pinned reference to manufacture a pass.
