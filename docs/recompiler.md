# Recompiler plan

Translate SH-4 code to host code with the SDK's
[retroflux-recompiler](https://github.com/nchapman/retroflux/blob/fdbf4c22a83eec4de72bd4db8473d4e0dc9d0449/crates/retroflux-recompiler/README.md),
which already runs PSX. **Goal: less CPU time than pinned Flycast in every
measured game on the reference handheld board, and full speed there.** The
interpreter stays: it defines what is right, runs what the recompiler declines
and is all there is on hosts that forbid generated code, such as iOS. Simplify
its optimizations only once the recompiler is the default.

## Where we start

Reference board: Orange Pi Zero 3, four in-order Cortex-A53 at 1.4 GHz, 256 KiB
of L2. Interpreter at `5a3ff4f`, plain release build, one run of each recorded
window, with blank pictures in place of the GPU. A field may take 16.7 ms.

| Milliseconds per field | M4 Max | Board | Board, 95th percentile |
| --- | ---: | ---: | ---: |
| Crazy Taxi 2 | 2.0 | 41.6 | 44.7 |
| Dynamite Cop | 2.5 | 43.9 | 57.8 |
| Soulcalibur | 2.4 | 40.4 | 47.0 |

Digests match between the two machines. By thread, on the board:

| Mean milliseconds per field | Crazy Taxi 2 | Soulcalibur |
| --- | ---: | ---: |
| SH-4 and devices | 37.2 | 36.9 |
| Rest of the main thread | about 4 | about 4 |
| Sound worker | **19.1** | 14.1 |

- The SH-4 has to get **three times as fast** to leave room for the rest.
- Sound has a core of its own, but does not fit there in Crazy Taxi 2. The
  SH-4 alone cannot reach full speed.
- There is no Flycast figure for the board yet.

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
   counts each instruction as one cycle, so it says nothing about time. See
   [the checker](../src/sh4/recompiler/follow.rs).
3. **Whole games.** Other timing can carry a game away from its recorded inputs,
   so its digest says nothing. All ten have to run without faults, keep their
   field rate and sound, and look right next to Flycast at chosen points. This
   is the weakest check, and the only one that finds timing that is too loose.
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
- Loops that wait are still passed over by `src/sh4/lap.rs`, between runs.

## Where to beat Flycast

Read from Flycast 6c97987, `core/rec-ARM64/rec_arm64.cpp`, and the toolkit's
ARM64 back end. Each is a hypothesis until measured on the board.

| | Flycast | Toolkit today | Plan |
| --- | --- | --- | --- |
| RAM load | 3 instructions; catches faults | About 8 for the SH-4's RAM mask | A cheaper test, then one test for several accesses near the same base |
| RAM store | The same, with protected pages | 3 more, to look for code | Share that too |
| `FMOV` pairs | One 64-bit access | Two of 32 bits | One 64-bit access |
| `FTRV`, `FIPR` | Calls C++ | `FIPR` inline; `FTRV` is four of those | Vector instructions with the same rounding |
| Registers | Written back after each block | The same | Keep them across the back edge of a loop, then along hot paths |

Memory is where we start **behind**. Catching faults stays ruled out, because
other frontends load the core.

## Steps

Each ends with the checks above and a time on the board.

1. **Yardstick.** Land a blank-picture mode for timing and a task that builds
   here and times there. Build pinned Flycast for the board with its `norend`
   renderer, so both sides skip drawing. Move the SDK pin to the toolkit's
   revision by itself and check that digests hold.
2. **First blocks.** Integer, branch and memory instructions through `Guest`,
   the rest interpreted. Random programs with slots, faults, self-modifying code
   and mode changes, and follow mode, come with them.
3. **Floating point.** Single precision, contexts, 64-bit moves, `FTRV`, store
   queue writes and `PREF`. The toolkit parts go to the SDK with their own tests
   on every host.
4. **Speed.** Rank what is left on the board, then take the table above in the
   order that the ranking gives.
5. **Sound.** Profile the worker. If the ARM7 dominates, make it the toolkit's
   next guest; if mixing does, fix that instead.
6. **Default.** Option to choose the CPU, states that load in either mode, all
   ten recorded games, x86-64. Then review what the interpreter still needs.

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
