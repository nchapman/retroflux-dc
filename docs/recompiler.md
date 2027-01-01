# Recompiler plan

Translate SH-4 code to host code with the SDK's
[retroflux-recompiler](https://github.com/nchapman/retroflux/blob/f915a925e1116ab32f582f3c9c6f746bf845243a/crates/retroflux-recompiler/README.md),
which already runs PSX. **Goal: less CPU time than pinned Flycast in every
measured game on the reference handheld board, and full speed there.** The
interpreter stays: it defines what is right, runs what the recompiler declines
and is all there is on hosts that forbid generated code, such as iOS. The
recompiler is the default since 2026-12-28.

## Where it stands

Reference board: Orange Pi Zero 3, four in-order Cortex-A53 at 1.4 GHz, 256 KiB
of L2. A field may take 16.7 ms. No side draws: blank pictures here, the
`norend` renderer in pinned Flycast with one thread. Measured on 2026-12-28, one
round each, ours and Flycast's in that order. A window is 420 to 600 fields of
play, with the 95th percentile in brackets. The rest covers whole recordings
from power-on.

| Ours / Flycast | Window, ms per field | All, ms per field | Fields over 16.7 ms | Over 33 ms | Longest, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Crazy Taxi 2 | 14.7 (16.0) / 22.6 (24.0) | 11.3 / 15.8 | 78 / 1,118 | 14 / 12 | 163 / 184 |
| Dynamite Cop | 12.5 (16.0) / 15.7 (20.3) | 12.2 / 17.2 | 738 / 4,101 | 20 / 20 | 190 / 210 |
| Gunbird 2 | 7.6 (9.3) / 13.8 (15.3) | 7.6 / 14.5 | 37 / 183 | 20 / 11 | 147 / 168 |
| Mars Matrix | 8.5 (9.9) / 12.6 (13.4) | 9.2 / 14.1 | 665 / 925 | 17 / 20 | 211 / 246 |
| Marvel vs. Capcom 2 | 14.2 (15.8) / 18.0 (19.4) | 12.7 / 16.9 | 146 / 4,389 | 12 / 15 | 192 / 215 |
| Power Stone | 10.1 (11.6) / 17.3 (19.2) | 8.5 / 14.5 | 30 / 2,076 | 10 / 11 | 254 / 308 |
| Soulcalibur | 14.2 (15.6) / 22.9 (24.2) | 12.1 / 20.0 | 179 / 1,981 | 17 / 64 | 245 / 313 |
| Street Fighter Alpha 3 | 10.0 (10.7) / 15.5 (16.2) | 10.1 / 15.3 | 130 / 299 | 7 / 10 | 358 / 510 |
| Virtua Tennis | 16.2 (16.8) / 27.7 (28.0) | 14.9 / 24.8 | 1,395 / 5,621 | 27 / 39 | 194 / 227 |
| Zombie Revenge | 11.1 (11.7) / 17.9 (18.8) | 9.5 / 15.9 | 73 / 4,121 | 17 / 13 | 454 / 656 |

- **Faster in every game**, in the window, over all and in the longest field.
  Flycast has fewer fields over 33 ms in three: Crazy Taxi 2, Gunbird 2 and
  Zombie Revenge. What is left there is code that runs for the first time, and
  video memory cleared by the longword in the first seconds.
- Virtua Tennis leaves the least room: its 95th percentile is at the limit.
- Three games were also timed against Flycast with threaded rendering, which
  took 20.0 ms in Crazy Taxi 2, 14.6 in Dynamite Cop and 16.0 in Soulcalibur.
- The interpreter took 41.6 ms in Crazy Taxi 2 and 40.4 in Soulcalibur.
- Soulcalibur feeds the clock into its random numbers. One more cycle now and
  then sends its fight elsewhere, in the interpreter too, so no two emulators do
  quite the same work there. Crazy Taxi 2 is the fairer comparison.

## What has to be right

**What code computes is exact. When things happen is not.** Matching the
interpreter's timing would fix where blocks start, end and stop, and with that
most of what makes generated code fast.

| Loose | |
| --- | --- |
| Deadlines | A block runs to its end. Interrupts arrive between blocks |
| Shape | Blocks follow branches and hold loops, wherever the interpreter stops |
| Devices | They run in longer steps where games cannot tell, and are not synchronized for each access |

| Kept | |
| --- | --- |
| Registers and memory | Rounding included. Loosen arithmetic one operation at a time, for a measured gain |
| Cycle totals | Worked out while translating, so nearly free. A game that is charged too little does more work in each field, and runs slower |
| Order | Device accesses happen in program order, and code that is overwritten is never run |

### How accurate is accurate enough

There are two claims, checked separately, as in our PlayStation core:

1. **The interpreter matches Flycast** on every frame of every acceptance case.
   `mise run verify` checks that, and it is not met yet. It shows that we match
   Flycast, not a real console.
2. **The recompiler matches the interpreter closely enough.** What it computes is
   exact. Its timing may differ, but should be no worse than an interpreter with
   a tiny timing error:
   - Routes that none of the four small timing errors upset pass
     `mise run verify:drift`, or have an explained exception in
     [drift.json](../suites/gameplay/drift.json).
   - Over all routes, about as many pass as with a 1% error in CPU cost, and no
     more get stuck. The task does not check this: compare the scores that
     `tools/drift.py --output` writes.
   - `mise run verify:fast`, which also compares sound, stays within its limits.
   - Players see no crash, hang, broken picture or bad sound that the interpreter
     does not have too.

The recompiler is never excused by a difference between the interpreter and
Flycast, nor held to Flycast directly.

`verify:drift` replays each whole recording, compares each picture with the
interpreter's to find where the game is, and gives each press when the game is
where it was recorded. A route passes if at most 1% of its pictures are off, by
the mean or in the worst of 48 areas, it is never more than 7 frames ahead or
behind, and it gets to the end with no press repeated or given up. These limits
come from the PlayStation core and were set before the first run here.

| Group | Meaning |
| --- | --- |
| Clean | The recompiler passes |
| Suspect | It drifts, and no timing error makes the interpreter drift. Look here first |
| Fragile | A timing error makes the interpreter drift too, so this route cannot tell |
| No evidence | No timing error changes a picture, or the route passes without its presses |

To find where a drift begins, add `--takeover 700,1100` to `tools/drift.py`: the
recompiler then starts from the interpreter's state after each of those frames.

All eight replays of the 40 routes take about 50 minutes. Keep the scores with
`--output`. After a change to the recompiler alone, `--interpreter-scores` takes
the interpreter's from that file, and only the recompiler plays again, in about
five minutes. Any other change needs the full run.

Scores of 31 December 2026:

| | Routes that pass | Stuck | Pictures exact |
| --- | --- | --- | --- |
| Recompiler | 28 | 3 | 80.8% |
| Interpreter, CPU cost 99% | 28 | 3 | 78.9% |
| Interpreter, CPU cost 101% | 27 | 4 | 80.2% |
| Interpreter, rendering 95% | 35 | 1 | 93.9% |
| Interpreter, rendering 105% | 36 | 1 | 93.4% |

`verify:fast` takes about two hours for all 474 windows, or several minutes for
one game with `--case`. 470 are within the limit. Three more, in Quake 3 and KOF,
are listed in [fast-timing.json](../suites/gameplay/fast-timing.json). **It fails
for now** on Tennis 2K2 from frame 601, which is not explained.

**Fix** a difference if we can name its cause and a player would notice, it breaks
a route that no timing error upsets, or the fix is small and makes the code
simpler or more correct. Unless a player would notice, **leave** it if a tiny
timing error upsets the interpreter as much, or if the fix needs a special case,
a tuned constant or measurable speed. Nothing here allows special cases for a
game.

### The checks

These checks take the place of matching digests. Each finds what the others miss.

1. **Random programs** through both engines, with the toolkit's `Lockstep`:
   registers and memory have to match, cycles do not.
2. **Follow mode**, on real games: `mise run follow -- LIST [GAME ...]`, with the
   list that `mise run bottlenecks` takes. After each run of generated code, the
   interpreter executes as many instructions, in memory of its own and with the
   answers that devices gave. Registers, stores and requests to devices have to
   match. Drift cannot fail this, and short runs pin a mistake to a block. It
   counts each instruction as one cycle, so it says nothing about time. Accesses
   take the long way here, because the short one tells nobody. Random programs
   cover that one. All ten recorded games pass. See
   [the checker](../src/sh4/recompiler/follow.rs).
3. **Whole games.** Other timing can carry a game away from its recorded inputs,
   so its digest says nothing. All ten have to run without faults, keep their
   field rate and sound, and look right. This is the weakest check, and the only
   one that finds timing that is too loose. Compare pictures with the
   interpreter's first: in nine of the ten recorded windows every one is the
   same. If a game parts, delay the interpreter by a cycle now and then. If that
   sends it elsewhere too, as with Soulcalibur, it only depends on time.
4. **The interpreter** keeps its exact replay digests, so what the others compare
   with cannot drift. It is not the default, so ask for it: `DC_CPU=interpreter`
   for `profile_replay`, `--candidate-option retroflux_dc_cpu=interpreter` in Lab.

Generated code also has to repeat itself: the same start and inputs give the same
digest, also after loading a state.

## How SH-4 fits the toolkit

- **Context:** FPSCR `PR`, `SZ`, `FR`, `DN`, `RM`, and SR `FD`, `MD`, `RB`.
  Issue pairing starts afresh in each block, so it need not be there.
- **`FRCHG` costs nothing.** `FR` in the context picks which slots a block names,
  where Flycast swaps 32 registers. Swap for real only to interpret or save.
- **Registers:** `T` gets its own slot. R0–R15 and FR0–FR15 go first.
- **Memory:** RAM in all its mirrors is one region and the store queues the
  other. VRAM, on-chip RAM and devices call Rust.
- **Clock:** generated code knows about when each access happens, and hands that
  to timers and status registers. Only what changes the next event stops it.
- **Left to the interpreter:** address translation, `LDTLB`, `SLEEP`, REIOS
  traps, `RTE`, double precision at first, and any fault.
- **Whole programs that translate addresses**, or run without privilege, go to
  the interpreter's decoded blocks, with its exact timing. Each engine forgets
  its code when the other has run, because neither sees all that it stores. Games
  that use translation turn it on once and leave it on.
- Loops that wait are still passed over by `src/sh4/lap.rs`, between runs. Where
  that finds no proof, `src/sh4/standstill.rs` runs the code on the side with the
  clock stopped. If it gets nowhere, up to 100,000 cycles pass at once before it
  runs again. It can be late by about twice that, or 1 ms, for a time of its own.
  Only loose timing allows that, so the interpreter does without.
- **Memory that is no region** still gets a short way: `Machine::simple_load` and
  `simple_store` answer for video, sound and on-chip memory, and for registers
  that only show something. They decline while devices are behind.

## What the board taught

**Profile every thread first.** The render and sound threads held up fields
that looked like the SH-4's fault. **The shared L2 cache decides most of the
rest:** what streams through it on one core slows all others.

| Gained | |
| --- | --- |
| Memory card compared in parts, sound registers copied by block | Both used to push everything else out of L2 |
| Pictures kept beside VRAM until something reads them | 2.2 to 2.8 ms |
| Store queues copied by generated code, to the TA and within RAM | Crazy Taxi 2 sends 2,800 per field within RAM alone |
| Blocks that end with a choice of two check the time once | About 0.1 ms |
| Constants that keep changing are read, not compiled in | Stops the same blocks from being made again and again |
| A larger table of computed targets, 65,536 entries | Fewer lookups in the slow path. More gained nothing |
| Divisions done in one go, plain ones by the host's own | Dynamite Cop: 6 ms, for 13,000 per field |
| Timers read, and the BIOS asked, without stopping for devices | Dynamite Cop: 4 ms |
| Time passes at once in code that only watches the clock | Dynamite Cop: 2.3 ms. A lap there takes 2,374 instructions |
| Short loops that wait for a device passed over, as those that wait for RAM | A quarter of a second at the start of Dynamite Cop. Exact, so the interpreter does it too |
| Accesses to video, sound and on-chip memory answered without a full call | Clearing video memory: 65 to 35 ms per field |
| Registers that suspend sound DMA written without stopping for devices | 55 to 26 ms where Crazy Taxi 2 loads its sound, with 41,000 such writes per field |
| Disc reads and DMA copied by the line, not by the longword | Up to 20 ms in some fields that load. The interpreter gains too |
| Stopping every second sound sample | 0.6 ms. More gained nothing |

| Tried and dropped | |
| --- | --- |
| Joining hot blocks into traces | No gain |
| Prefetching code, huge pages | No gain |
| Testing one mirror of RAM first | Crazy Taxi 2 mixes both, and lost up to 4 ms |
| Catching memory faults, as Flycast does | No gain worth it, and other frontends load the core |
| Generating code on another thread | No gain. Loops run slowly until it is their turn, and some fields took twice as long |

One more instruction per block costs Crazy Taxi 2 about 0.2 ms per field, at
188,000 blocks. Use that to judge an idea before building it. What is left:
`FSCA` in generated code, cheaper writes to `QACR`, and the sound worker, which
is busy for most of a field in Crazy Taxi 2 and is the next limit.

## Steps

Each ends with the checks above and a time on the board.

1. **Yardstick.** Done, except that blank pictures for timing and the task that
   builds here and times there are not in the repository yet.
2. **First blocks.** Done.
3. **Floating point.** Done.
4. **Speed.** Ahead of Flycast in all ten recorded games. Left:
   the slowest fields, above all where much code is new or video memory is
   cleared by the longword.
5. **Sound.** Profile the worker. If the ARM7 dominates, make it the toolkit's
   next guest; if mixing does, fix that instead.
6. **Default.** Done: `retroflux_dc_cpu` is `recompiler` unless set to
   `interpreter`, and states load in either. The random programs pass on emulated
   x86-64. Left: review which optimizations the interpreter still needs.

## Checking

- Compare correctness and drawing on the Mac, with Vulkan. The board is for time
  only. Its GPU has no supported Vulkan driver, so it draws with
  [OpenGL ES](pvr.md#opengl-es).
- Time against Flycast alternately, on the same windows, at least three rounds.
- Count instructions to explain a result, never as the result.
- Digests can differ between ARM and x86-64 in one rare rounding case, described
  in the toolkit's `FloatMode`.

## Source

[Flycast 6c97987](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, GNU GPL v2: `core/hw/sh4/dyna/{decoder,driver,blockmanager,ssa}.cpp`,
`shil_canonical.h` and `core/rec-ARM64/rec_arm64.cpp`. Consulted for behavior and
comparison. Check each file's notice when porting from it.

## Lab fast-mode replay

Use `suite fast-mode` from the pinned Lab. `LOCK` is an existing frozen suite lock
whose recordings and CHDs are available to Lab. The Dreamcast pilot has
[no such lock yet](../suites/gameplay/README.md); this command does not
record anything or establish parity with Flycast. Use a host that permits
native code generation and a supported GPU. Otherwise the recompiler may
fall back to the interpreter, or the renderer may not start.

```sh
# From the guest root. Set LOCK to the lock file.
export CARGO_BUILD_JOBS=2
cargo build --locked --release -p retroflux-dc-libretro
cargo build --locked --release -p retroflux-dc-libretro \
  --features timing-controls --target-dir target/lab
lib=libretroflux_dc_libretro.dylib  # Linux: libretroflux_dc_libretro.so
mise run lab -- suite fast-mode "$LOCK" \
  --exact "target/lab/release/$lib" --exact-option retroflux_dc_cpu=interpreter \
  --candidate "target/release/$lib" --candidate-option retroflux_dc_cpu=recompiler \
  --control retroflux_dc_timing=sh4-cost-95 --control retroflux_dc_timing=sh4-cost-105 \
  --control retroflux_dc_timing=render-95 --control retroflux_dc_timing=render-105 \
  --control retroflux_dc_timing=arm-95 --control retroflux_dc_timing=arm-105 \
  --control retroflux_dc_timing=aica-99 --control retroflux_dc_timing=aica-101 \
  --window 600 --slip 4 --json
```

First repeat with `--candidate-option retroflux_dc_cpu=interpreter` to check
exact against exact across the builds. For speed comparisons add `--baseline`
with a compatible **normal** previous export; do not time against the control
build. Replay an outlier with the report's command (`--case ID --from-frame N`,
one-based). A different path through a game is a lead, not a verdict.

Each `--control` changes one startup setting on a fresh interpreter, not the
candidate. The option, fractions and extra work are absent from normal builds.
The default `exact` uses unmodified clocks. Restoring the same exact state
keeps the selected control, including for a pending render, and starts its
fractional adjustment at zero. Do not use a nudged run as the checkpoint
source. Reset keeps the choice. The no-disc bar has no Dreamcast clocks.

| Value | What changes relative to the board clock |
| --- | --- |
| `sh4-cost-95`, `sh4-cost-105` | Charge 95% or 105% of decoded SH-4 issue cycles, including slots, not sleep. Step retirements without the one-to-one idle-loop and run-ahead optimizations. |
| `render-95`, `render-105` | Progress toward the PowerVR render-done interrupt at 95% or 105% speed. No change to scanout, GPU work or pixels. |
| `arm-95`, `arm-105` | Give ARM7 486 or 538 clocks per AICA tick instead of 512. Keep instruction debt and the IRQ extension rule. |
| `aica-99`, `aica-101` | Run the 4,535-cycle sample timer at 99% or 101% speed, including its timers and ARM dispatch. This changes PCM counts, not the advertised rate. |

SPG field boundaries, board timers, disc and DMA stay on the common time
base. These are test perturbations, not estimates of hardware variation.
The unmodified schedules follow Flycast `6c97987589022eb883dcdc02c02ed69f1c44d247`
(flyinghead and contributors, derived from Reicast, GPL v2): `core/hw/sh4/`
`interpr/sh4_interpreter.cpp` and `sh4_sched.h`, `pvr/Renderer_if.cpp` and
`pvr/spg.cpp`, `arm7/arm7.cpp` and `aica/aica.cpp`. See [SH-4](sh4-timing.md),
[PowerVR](pvr.md) and [ARM7](arm7.md) for notices and reference measurements.

### What the controls probe

- Interrupts can wait for the current generated block. Translation checks
  the 224-cycle threshold after an operation, **not** a hard cap before a
  slot or fused division. Pairing and the first three memory surcharges
  restart at block boundaries. No cumulative drift bound or isolated speed
  figure is known for block shape. The interpreter/recompiler field times
  above are aggregate measurements, not a price per shortcut.
- The recompiler can check sound one sample late (4,535 cycles; 0.6 ms saved
  per field above). It can pass up to 100,000 cycles at once while waiting
  for a timer (roughly twice that late; 2.3 ms saved in Dynamite Cop).
- Fusing 8–32 division steps saves host work, **not guest cycles**. The cost
  test below compares generated code with individual interpreted steps on
  seeded operands in short blocks. It does not bound drift when the two
  engines choose different block boundaries. The other timing shortcuts do
  not yet have randomized per-shortcut cost checks.

```sh
cargo test --locked --lib --features timing-controls system::controls
cargo test --locked --lib fused_divisions_charge_every_step
```
