# AICA ARM7DI interpreter

`src/arm7.rs` owns the register banks, exception state, fetch pointer and
checked `retroflux_cpu` decoders. `arm7/alu.rs` uses `Word` for carry,
borrow and signed overflow. `arm7/transfer.rs` handles address generation,
writeback and access order. The CPU is cloneable; shared RAM, interrupt
latches, reset control and elapsed clocks belong to the board, not the CPU.

## Integration contract

- On release from reset start with `Arm7::default()` (SVC, FIQ masked,
  PC zero). Don't call `step` while held in reset. An illegal mode stops
  instruction issue until reset; idle steps still advance the clock.
- Pass the **level** of the latched AICA FIQ at each instruction boundary.
  Entry precedes fetch, so the first handler instruction executes in that
  step. The CPU never acknowledges the device on entry. The AICA interrupt
  controller owns the L/M registers. No separate IRQ input or bus abort is
  exposed on this path.
- The bus is little-endian. Fetch always aliases the 2 MiB wave RAM. For
  data the board decodes the low 24 bits, mirrors RAM below `0x800000` and
  routes the upper half to AICA registers. The CPU aligns RAM word accesses
  and rotates unaligned loads; do not rotate again. Register words expose
  one 16-bit register. `LDRSH` uses one word transaction there, two bytes in RAM.
- At 22,579,200 Hz, budget 512 clocks per 44,100 Hz sound sample. Run whole
  blocks until credit is **negative**, carry overshoot to the next sample,
  then advance timers and audio. Production follows the Mac arm64 dispatcher
  without generating host code. Sample FIQ at block entry. A possible PC
  write ends a block even if predicated off; otherwise split at 32 words.
  The recompiler charges static costs even on failed conditions (including
  branches); fallback instructions use their actual interpreter cost.
  A one-register LDM/STM without PSR transfer costs four clocks beyond its
  equivalent single transfer. ARMRST release clears the block clock debt.
  Interrupt writes can extend the budget once per tick. See the
  [live two-mode comparison](sound-probe.md).

The following costs describe **interpreter** steps and fallbacks, not
nominal ARM bus cycles. Every instruction costs six clocks including a failed
condition, SWP, PSR transfers and undefined traps. Add:

| Operation | Extra clocks |
| --- | ---: |
| Register-specified shift | 1 |
| Data processing restoring CPSR through PC | 1 |
| B, BL, SWI | 3 |
| Single store / load / word load to PC | 3 / 4 / 6 |
| Block transfer of n registers | 2 + 2n + 1 if loading PC |
| Multiply, including long forms | 2–5 by significant bytes of Rs, +1 for accumulate |

## Reference behavior and checks

This is an ARM-state interpreter, not ARM7TDMI. BX, unsigned halfword
transfers and coprocessor instructions trap. Flycast does execute signed
byte/halfword loads and long multiplies. Special block transfers address
user registers or restore CPSR when loading PC. SWI and undefined entry
save the already advanced fetch pointer plus four in LR. When entered from
an exception mode they take live flags from the outgoing SPSR, but save the
old CPSR in the destination SPSR. FIQ instead preserves live flags and
saves the interrupted fetch pointer plus four.

`src/arm7/tests.rs` exercises the production step path with original words.
An isolated comparison used the pinned `arm7.cpp` built with `TARGET_NO_REC`,
512 bytes of test RAM and `runInterpreter(1)` with cycle debt cleared before
each instruction. Two reference runs repeated; 34,232 ordered observations
matched on cycles, next PC, CPSR and R0–R14. Inputs included seeded ALU and
shift combinations, single/block addressing modes, multiplier widths, FIQ,
SWI and undefined entry. Regression cases cover a zero-count register ROR
(first difference at PC `0x154`, word `e1f75c74`), unaligned plain LDM targets
and privileged SWI flags. This is not a check of the dynamic recompiler,
MMIO ordering, audio output or whole-machine restore.

## Source and notices

Behavioral reference: [Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast, [GNU GPL v2](https://github.com/flyinghead/flycast/blob/6c97987589022eb883dcdc02c02ed69f1c44d247/LICENSE).
The Rust implementation is original, not a transcription.

- `core/hw/arm7/arm7.cpp`, `arm7.h`, `arm_mem.cpp`, `arm_mem.h`,
  `core/hw/aica/aica.cpp`, `aica_if.cpp` and `core/build.h`: interpreter,
  reset, memory, interrupt, scheduling and clock context; no separate
  copyright or license headers identified.
- `core/hw/arm7/arm-new.h`: VisualBoyAdvance — Nintendo Gameboy/GameboyAdvance
  (TM) emulator. Copyright (C) 1999-2003 Forgotten. Copyright (C) 2004
  Forgotten and the VBA development team. GNU GPL version 2 or later.
- `core/hw/arm7/arm7_rec.cpp`, `arm7_rec.h` and `arm7_rec_arm64.cpp`:
  Copyright 2020 flyinghead. GNU GPL version 2 or later. Consulted for
  comparison with interpreter fallback and timing, not used as a backend.

The GPL components are distributed without warranty, including implied
warranties of merchantability or fitness for a particular purpose.
