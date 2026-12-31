# SH-4 encoding and issue timing

The test-only `timing::defined` answers whether Flycast installs an opcode
handler, **not** whether an instruction is legal in a particular CPU mode or
delay slot. The pinned table has 213 entries covering 59,051 words (including
`0000` as a NOP and `085b` as the REIOS trap); 6,485 words are unassigned.
This checks encoding coverage independently of the Rust decoder, not operand
selection or execution semantics.

From the repository root with the pinned commit in `.retroflux/upstream`:

```sh
python3 tools/sh4/timing.py          # regenerate
python3 tools/sh4/timing.py --check  # compare against the checked-in table
```

The script uses `git show` at the full revision, not the local working tree.
It expands the masks and combines issue cost, unit and the memory classification
of each exception type. The generated numeric observations deduplicate 64-word
pages: 1,024 page indices, 25 distinct pages, and 19 classes including the
missing descriptor. Unit numbers in order are CO, MT, EX, BR, LS, FE. Normal
builds and tests require neither Flycast nor the generator.

## Charging contract

`Timing::default()` starts a new accounting interval. Retain the state between
instructions and across checkpoints. `charge` models `countCycles` with ratio
one, non-strict rules and MMU off. Control-unit instructions cannot pair;
otherwise different units or two MT operations can share one issue slot.
The second instruction then pays no issue cost. The first three memory-class
operations per interval each add two cycles, even when paired. This class is
not simply a count of bus transactions (for example, it includes LDTLB).

These are normalized issue costs, not elapsed hardware cycles. In particular:

- Flycast's non-strict interpreter multiplies by eight; strict builds use one
  but omit the memory surcharge. Its dynamic decoder uses ratio one and resets
  accounting per block, whereas interpreter resets are CPU resets. Production
  uses decoder ordering (branch before slot) and closes accounting at control
  transfers, status loads and the 224-cycle limit. A delayed conditional
  includes its slot on either path. Version 3 checkpoints retain the partial
  block cost. The Step probe uses interpreter ordering on the same handlers.
  The dynamic compiler's IR-size cutoff isn't modeled.
- Blocks run whole. The CPU passes a deadline where the first block starts
  more than the slice's 448 cycles in; with none left it starts another. When
  a frame ends there, Flycast leaves its code and drops what was issued beyond
  the deadline. It drops the whole next slice if an interrupt is taken, if
  addresses are translated, or if the next block ends by loading SR.
- Flycast charges for a block before it runs it, so code finds the timers as
  they are at the end of the block, not at the last deadline. Other devices
  stay at the deadline. Generated code doesn't model this.
- A timer that underflows is noticed at the first deadline that has something
  to do, and counts what the CPU has issued beyond that deadline as well.
- With addresses translated, the slot of a branch at the end of a page is
  looked up when Flycast compiles the block, not each time it runs. We keep
  those slots until the code or the page's write protection changes.
- On direct RAM outside the boot region, the decoder follows up to five
  same-page BRA/NOP exits, including zero-word slots. Behind a conditional
  branch the taken chain sets the extra issue cost if present, otherwise the
  fallthrough chain does, whichever path execution takes. Behind a call, a
  return or a trap it charges the chain that the block would fall through to,
  without going there. Blocks that end with a status load or at the cycle
  limit do go there. A source probe on the Mac pilot measured 8 cycles for a
  five-word copy loop including its folded exit, versus 7 without it. We
  inspect instructions without MMIO side effects or changes to the TLB, and
  don't fold across pages spanned by a block. Translated code folds too.
- Flycast only folds while the host page that holds the code is write-protected.
  The first write to it after a block has started there ends that for good,
  whatever it writes. Pages are 16 KiB on the Mac that made the recordings, so
  they are here, on any host. Checkpoints keep which pages were written to.
- The interpreter charges on successful return from an instruction handler,
  so a nested delay slot is charged **before** its branch. The decoder charges
  a block that faults in full, and nothing if there is no code to fetch, as when
  Windows CE makes a system call. Exception pipeline drain, cache and external access costs are separate. A missing
  descriptor's zero issue cost is not permission to execute a reserved word.
- Once a guest maps an ordinary page with translation on, as Windows CE does,
  the first three memory operations of a block add five cycles each and blocks
  end with their page. That starts as soon as translation is on if the kernel's
  name is in RAM where Flycast looks for it. For any other guest, mapping only
  store queues, or turning translation on without mapping anything, costs
  nothing.
- Such a guest finds a page as Flycast does: among all that were mapped since
  the last flush, not only those still in the TLB, and without checking its
  protection. Where there is none, Flycast looks in the tables of Windows CE
  itself. That costs 164 cycles and raises nothing if the page is there.
- It looks for the next block before it checks the time, so what a jump raises
  comes before an interrupt. An undefined instruction ends its block, and a
  block costs at least one cycle.
- Two system calls of Windows CE that tell the time cost 100 cycles, as Flycast
  answers them. It also has a stand-in for `UA_QueryD`, looked up by name.
- This does not model data dependencies, latency stalls, other dynamic
  recompiler transformations or device scheduling.

## Source and notices

[Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast; the repository `LICENSE`
contains GNU GPL version 2. `core/hw/sh4/sh4_cycles.cpp` and `sh4_cycles.h`
carry **Copyright 2023 flyinghead**, GPL-2.0-or-later, without warranty.
`sh4_opcode_list.cpp`, `sh4_opcode_list.h`, `sh4_interpreter.h`,
`interpr/sh4_interpreter.cpp`, `dyna/blockmanager.cpp`, `dyna/decoder.cpp` under `core/hw/sh4/` and
`core/reios/reios.h` have no separate license notice. `modules/fastmmu.cpp` and
`modules/wince.h` carry **Copyright 2019 flyinghead**, GPL-2.0-or-later, without warranty. `dyna/ssa.h` and `dyna/ssa.cpp` carry **Copyright 2019 flyinghead**, GPL-2.0-or-later, without warranty. The generated table
contains numeric observations, not upstream handlers or disassembly text.
