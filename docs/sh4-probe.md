# SH-4 differential probe

`tools/sh4-probe/trace.txt` is an ordered, ROM-free reference. Replay the
programs on the production CPU, not a second decoder or a hash of the run.

## Trace protocol

Whitespace-separated ASCII. Values (including ticks, addresses and raw float
bits) are unsigned hex without `0x`. Register indices are **decimal**.

- `@name word ...` starts a fresh case. Zero 4 KiB at `8c000000`, write the
  listed 16-bit words consecutively there, little-endian. No other data to
  load. Reset issue timing, no pending IRQ, awake.
- `= [at=1] pc=... sr=... ...` gives initial visible state **over all zeros** (not
  power-on defaults; in particular omitted `fpscr` is zero). Assign directly:
  `r0..15`, `b0..7` (inactive bank), `f0..15` (FR), `x0..15` (XF) are already
  in active/inactive order. Other keys are `pc sr fpscr fpul pr mach macl gbr
  vbr ssr spc sgr dbr expevt tra intevt tea pteh`. The last five are CCN
  registers at offsets `24`, `20`, `28`, `c` and `0` respectively, not ordinary
  bus traffic. `at=1` enables data translation with an empty TLB and the given
  PTEH. These cases only issue faulting 32-bit data transfers. Instruction
  fetch remains local to the program buffer.
- `! lines ipra ticks=0 pc=after_pc [key=value ...]` replaces the pending
  sources and polls once without executing an instruction. Bits 0 through 5
  of `lines` select IRL9, IRL11, IRL13, TMU0, TMU1 and TMU2 respectively.
  `ipra` is the raw 16-bit INTC priority register. Lines remain asserted until
  the next `!` or case reset, including during `LDC` and `RTE`. Compare the
  same state deltas as for an instruction; no poll is implicit between rows.
- `before_pc opcode [access ...] ticks=N pc=after_pc [key=value ...]` is one
  Flycast `Sh4Interpreter::Step()`. Assert pre-PC and instruction, then compare
  ordered **data** accesses (not fetches), step cost, and full state. Apply
  assignments to the previous expected snapshot; omitted fields must not
  change. Accesses are `r4:addr:value` or `w1:addr:value` etc.; width is bytes
  (1/2/4/8), raw little-endian value before sign extension. Record 64-bit
  transactions as one access, not two words. `ticks` is the cycle counter
  decrease divided by the non-strict interpreter's factor of eight, **not**
  cumulative. Taken delayed branches include the slot; an untaken conditional
  leaves its successor to the next step. Run exactly the rows present (some
  programs contain literals or unreachable words). Stop at first difference
  with case, line, pre-PC, elapsed ticks, and differing access or register.

## Reproduction

From the repository root, with Git, Bash, tar and Clang C++17:

```sh
tools/sh4-probe/run.sh --check
cargo test --locked --lib sh4::differential
# To intentionally update after reviewing a probe change:
tools/sh4-probe/run.sh > tools/sh4-probe/trace.new &&
    mv tools/sh4-probe/trace.{new,txt}
```

The script’s optional last argument is a local Flycast Git repository (default
`.retroflux/upstream`). No downloads. `git archive` extracts `core/` from the
exact commit below into a temporary directory, regardless of local edits or
branch. The script builds the non-strict, no-recompiler interpreter, compares
two separate process runs byte for byte before emitting anything, and removes
the temporary tree including the executable. `--check` additionally compares
with the committed trace. Generated on macOS arm64, Apple Clang 21.0.0;
Linux link flags are provided but not verified. Requires a little-endian host;
other compilers, FP environments and architectures may differ. Inspect the
first changed row rather than automatically accepting a new host's output.

The same `--check` run verifies [five block costs](../tools/sh4-probe/blocks.txt)
with the pinned `Sh4Cycles` counter, reset per row in decoder fetch order.
The Rust test executes the rows through the board. The repeated load/branch
loop distinguishes resetting both issue pairing and memory charges from
carrying them between iterations. This is not a comparison of compiled code.

The fixture has **236 programs, 4,266 steps, 105 explicit interrupt polls,
310 distinct top-level instruction words and 124 completed data accesses**.
It includes carry/overflow, comparisons, shifts, rotates, multiply/divide
sequences, aliased operands, taken and untaken
branches, calls, return, slots, bank switches, system-register stack transfers,
TRAPA, illegal and disabled-FPU faults (also in slots), addressing modes,
read-modify-write, MAC, single/double arithmetic, rounding, conversion, FMAC,
FSCA, vector operations, FPSCR bank and transfer-size switches. The generator
uses edge values and a fixed integer sequence, not a host random engine.

Interrupt cases call Flycast’s `SIIDRebuild`, `InterruptPend` and `UpdateINTC`.
Rust routes a sticky video event through Holly masks and underflows the
selected TMU channels on a production `Board`. The board setup cycles are not
CPU ticks. Neither side receives an expected winning source as input. Cases
exercise IRL levels 6/4/2, all 16 priorities on each timer, competing and tied
sources, changes to IPRA, BL and IMASK, banked and unbanked entry, SR loads,
TRAPA return and pending interrupts on RTE. For equal levels the pinned
controller selects the highest source ID (TMU2 over TMU1 over TMU0 over IRL).

Eight fault cases use Flycast’s `mmu_ReadMem` and `mmu_WriteMem` and the Rust
board MMU for misaligned longwords and missing P3 translations. They check
TEA, VPN replacement with ASID preservation, EXPEVT, vector, saved PC and
register writeback, both directly and in a BSR slot. Failed transfers are
not completed accesses. Reaching physical memory in these Flycast cases aborts.

`probe.cpp` supplies local RAM, CCN/INTC register storage and link shims;
unsupported scheduler, HLE and memory-handler setup hooks abort. Flycast
initializes opcode and sine tables, hard-resets each CPU, dispatches and
charges instructions, executes slots, swaps banks, changes host rounding
modes and enters exceptions.
The generator overrides initial registers after reset. There is no firmware,
ROM, recording, imported program or Rust-produced expectation. This checks
selected instruction behavior, **not** exhaustive decoding, real hardware,
privilege enforcement, NaN/denormal portability, saturated MAC, cache behavior,
successful TLB translations, peripheral deadlines, sleep, scheduler timing,
checkpoint continuation or gameplay parity. See [timing](sh4-timing.md) for
issue-cost scope. The trace alone does not establish candidate agreement.

## Caches

The operand and instruction caches are **not emulated**, as in the pinned
Flycast, which leaves `STRICT_MODE` undefined. Memory is coherent whatever CCR
says: an access reaches RAM or the device at once, and `MOVCA.L` stores. A
program that relies on stale lines behaves differently from hardware. Two
details differ from Flycast. `OCBI`, `OCBP` and `OCBWB` still check their
address, as hardware does, where Flycast ignores them. The cache arrays read
zero and ignore writes, where Flycast keeps what was written to them.
On-chip RAM mode, its index mode and the store queues are emulated.

States keep the space where lines were saved. Loading one from a version that
emulated caches writes its dirty operand lines to RAM or VRAM, and drops those
of device registers.

## Source and notices

[Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast. Repository `LICENSE` is
GNU GPL v2. Under `core/hw/sh4/`, the compiled `interpr/sh4_interpreter.cpp`,
`interpr/sh4_opcodes.cpp`, `interpr/sh4_fpu.cpp`, `sh4_opcode_list.cpp`,
`sh4_core_regs.cpp`, `sh4_interrupts.cpp`, `sh4_rom.cpp`, `modules/mmu.cpp`
and included `fsca-table.h` have no separate license notice. `modules/fastmmu.cpp`
and `modules/wince.h` are Copyright 2019 flyinghead (GPL-2.0-or-later).
`sh4_cycles.cpp` and `sh4_cycles.h` are Copyright 2023 flyinghead,
`sh4_cache.h` Copyright 2020 flyinghead, GPL-2.0-or-later, without warranty.
Included `core/serialize.h` is Copyright 2021 flyinghead (GPL-2.0-or-later); `core/log/Log.h` Copyright
2009 Dolphin Emulator Project (GPLv2+); Nowide `cstdlib.hpp` Copyright 2012
Artyom Beilis (Tonkikh), Boost Software License 1.0. No upstream sources,
tables or binaries are vendored here. The fixture contains original program
words and their numeric observations.
