# Recompiler plan

Translate SH-4 code to host code with the SDK's
[retroflux-recompiler](https://github.com/nchapman/retroflux/blob/a0f9300516675027adb9739909030ae8d0065ad3/crates/retroflux-recompiler/README.md),
which already runs PSX. **Goal: less CPU time than pinned Flycast in every
measured game on the reference handheld board, and full speed there.** The
interpreter stays: it defines what is right, runs what the recompiler declines
and is all there is on hosts that forbid generated code, such as iOS. Simplify
its optimizations only once the recompiler is the default.

## Where it stands

Reference board: Orange Pi Zero 3, four in-order Cortex-A53 at 1.4 GHz, 256 KiB
of L2. A field may take 16.7 ms. No side draws: blank pictures here, the
`norend` renderer in pinned Flycast. Measured on 2026-12-28, with the 95th
percentile in brackets. The last row is one round, right before or after one of
Flycast with one thread, which took as long as the row for that.

| Milliseconds per field | Soulcalibur | Crazy Taxi 2 | Dynamite Cop |
| --- | ---: | ---: | ---: |
| Interpreter, before any of this (one run) | 40.4 (47.0) | 41.6 (44.7) | |
| Flycast, one thread | 22.9 (24.3) | 22.8 (24.3) | 15.8 (20.3) |
| Flycast, threaded rendering | 16.0 (19.4) | 20.0 (23.1) | 14.6 (18.1) |
| `4f5bcb4`, before the toolkit was tuned | 21.4 (23.2) | 22.6 (25.4) | 29.6 (40.3) |
| **Now** | **14.4 (16.0)** | **15.0 (16.5)** | **12.5 (16.3)** |

- The threaded times of the first two games and the row for `4f5bcb4` are from
  earlier rounds that day.
- These windows leave out the start of a game, where most stutters are. **Whole
  recordings from power-on are still behind in two of three games**, against
  Flycast with one thread:

  | Fields over 33 ms (longest) | Fields | Now | Flycast |
  | --- | ---: | ---: | ---: |
  | Dynamite Cop | 6,600 | 25 (188) | 20 (210) |
  | Crazy Taxi 2 | 4,900 | 15 to 23 (168) | 12 (184) |
  | Soulcalibur | 3,000 | 12 (252) | 64 (313) |

  The mean is 11.5 to 12.3 ms there, against 15.8 to 20.0 ms. What is left is
  code that runs for the first time, and stores to video memory one by one.
- Soulcalibur feeds the clock into its random numbers. One more cycle now and
  then sends its fight elsewhere, in the interpreter too, so no two emulators do
  quite the same work there. Crazy Taxi 2 is the fairer comparison.
- The other seven recorded games have not been timed against Flycast on the
  board. Dynamite Cop shows that they can be quite different.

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
   cover that one. See
   [the checker](../src/sh4/recompiler/follow.rs).
3. **Whole games.** Other timing can carry a game away from its recorded inputs,
   so its digest says nothing. All ten have to run without faults, keep their
   field rate and sound, and look right. This is the weakest check, and the only
   one that finds timing that is too loose. Compare pictures with the
   interpreter's first: in nine of the ten recorded windows every one is the
   same. If a game parts, delay the interpreter by a cycle now and then. If that
   sends it elsewhere too, as with Soulcalibur, it only depends on time.
4. **The interpreter** keeps its exact replay digests, so what the others compare
   with cannot drift.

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
| Accesses to video, sound and on-chip memory answered without a full call | Clearing video memory: 65 to 37 ms per field |
| Stopping every second sound sample | 0.6 ms. More gained nothing |

| Tried and dropped | |
| --- | --- |
| Joining hot blocks into traces | No gain |
| Prefetching code, huge pages | No gain |
| Testing one mirror of RAM first | Crazy Taxi 2 mixes both, and lost up to 4 ms |
| Catching memory faults, as Flycast does | No gain worth it, and other frontends load the core |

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
4. **Speed.** Ahead of Flycast in all three timed games, also with its
   threaded rendering. Left: the slowest fields, above all where much code is
   new, and whatever the other seven show.
5. **Sound.** Profile the worker. If the ARM7 dominates, make it the toolkit's
   next guest; if mixing does, fix that instead.
6. **Default.** The `retroflux_dc_cpu` option chooses the CPU, and states load in
   either. Left: time the other seven recorded games, then change the default
   from `interpreter`. The random programs pass on emulated x86-64. Then review what the
   interpreter still needs.

## Checking

- Compare correctness and drawing on the Mac, with Vulkan. The board is for CPU
  time only: its GPU has no supported Vulkan driver, and this core draws with
  nothing else. **Playing on such a board needs a GLES renderer**, which is not
  part of this plan.
- Time against Flycast alternately, on the same windows, at least three rounds.
- Count instructions to explain a result, never as the result.
- Digests can differ between ARM and x86-64 in one rare rounding case, described
  in the toolkit's `FloatMode`.

## Source

[Flycast 6c97987](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, GNU GPL v2: `core/hw/sh4/dyna/{decoder,driver,blockmanager,ssa}.cpp`,
`shil_canonical.h` and `core/rec-ARM64/rec_arm64.cpp`. Consulted for behavior and
comparison. Check each file's notice when porting from it.
