# Motherboard differential probe

Run from the repository root:

```sh
# Replay the checked-in observations through the Rust Board (no C++ needed).
mise exec -- cargo test --locked --lib board::differential
# Independently rebuild the reference and compare two processes and the fixture.
tools/board-probe/run.sh --check
```

The optional final script argument is a local Flycast Git repository (default
`.retroflux/upstream`). Bash, Git, tar and Clang C++17 are required. No network,
ROM, firmware, disc, game input or prebuilt reference is used. `git archive`
extracts only the pinned `core/` tree to temporary storage, ignoring working
copy changes. The build uses the non-strict interpreter, no recompiler. Tested
on little-endian macOS arm64, Apple Clang 21.0.0; Linux flags are unverified.
Without `--check` the script writes the trace to stdout only after both
processes agree. For an intentional workload change, redirect to a **new**
file, inspect the diff, then replace `tools/board-probe/trace.txt` and update
counts. Never regenerate expectations from the candidate.

## What runs

`tools/board-probe/probe.cpp` supplies register storage and original workloads.
It registers G2 before TMU as in `mem_Init`, calls the actual register banks
and `sb_ReadMem`/`sb_WriteMem`, and maps zeroed RAM, wide VRAM and wave RAM
buffers with Flycast's `addrspace`. Manual transfers use upstream address-space
reads and writes, block transfers use `WriteMemBlock_nommu_dma`. No substitute
timer, IRQ arbiter, transfer loop or completion calculation produces the
expectations. Unused TA, narrow PVR write and emulator reset hooks abort.

For the two AICA RTC cases the driver calls `aica::resetRtc(true)` and uses
`readRtcReg`/`writeRtcReg` as in `sb_mem.cpp`. It selects Flycast's fixed
`GGPOEnable` epoch without loading settings or starting netplay. The workload
sets both halves before observing the clock; it does not compare initial host
time. Flycast's `DreamcastSecond` callback runs on the SH-4 scheduler, not a
probe clock. The separate on-chip SH-4 RTC uses `RTCRegisters`.

The **898-line fixture** contains **26 independent cases, 398 writes, 357
reads and 892,971 IRQ observations**: 68 immediate, 47 individual slices and
892,856 more slices in two compressed runs. It covers:

- AICA RTC write gating, byte/halfword/word accesses, low-half carry and
  full 32-bit wrap across consecutive second deadlines. All 16 SH-4 RTC
  slots, reset values, masks, read-only counter and lack of clock or alarm
  activity in the sampled interval.
- RTC, TMU and INTC low-byte register aliases and ignored accesses between
  four-byte slots.
- Three TMU channels, all five internal prescalers, live divisor/count
  changes, stopping/resuming, zero reload, overshoot, sticky underflow,
  interrupt masking, priority changes and tied sources.
- Manual DMAC widths (byte through 32-byte blocks), increment, decrement,
  fixed endpoints, forward overlap, programming order, completion, interrupt
  ties and pending state after CHCR writes.
- Channel 2 direct texture upload, invalid source, reverse PVR DMA, Holly
  mask changes and selective write-one-to-clear acknowledgements.
- Immediate reverse and deferred forward G2 sound transfers, data visibility
  before IRQ, repeated start-register reads, exact slice deadlines and
  arbitration between TMU, DMAC and Holly. In `three_way_tie`, pending level-6
  DMTE1 is superseded by TMU0 when both timer and G2 mature. Clearing TMU0
  exposes DMTE1 again, then clearing DMTE1 exposes Holly. `pending_remap`
  reprioritizes latched TMU2, DMTE3 and sound DMA while changing Holly masks
  across levels 6, 4 and 2, then acknowledges sources independently.

These are **ordered observations at the board interface**, not a trace of
internal memory beats or proof of callback order within one slice. They do not
exercise instruction dispatch, MMU/cache paths, full address decoding, actual
AICA synthesis, rendering, unrelated scheduled devices, save states, real
hardware or gameplay. The probe uses native-width on-chip accesses; it
never tests unsupported TMU clocks, RTC host initialization, or sub-slice
interrupt timing. In particular the isolated scheduler can defer a deadline
exactly on a boundary if no other device caused an earlier scheduler tick.

## Trace protocol and diagnosis

Whitespace-separated ASCII; numeric fields are unsigned hexadecimal. The Rust
replay uses `Board::default`, `Bus` reads/writes, `Board::advance_slice` and
`Bus::interrupt`. It fails on the first differing observation **per case**,
reporting the one-based trace line and cumulative decimal SH-4 cycles, then
resumes only at a fresh reset. No expected failures or tolerances.

- `@name` resets the participating devices, scheduler, memory and CPU context.
  The probe CPU is privileged, unblocked, with SR.IMASK zero; there is no guest PC.
- `wN address value` writes, `rN address value` compares a read. Width `N`
  is in bytes. Reads may have side effects. No time passes between bus commands.
- `irq level event` samples `UpdateINTC()` now. `slice level event` first
  advances one 448-cycle interpreter timeslice via `UpdateSystem_INTC()`,
  which also performs interrupt selection. `0 0` means no delivery. The event
  is the actual CCN.INTEVT on entry. The driver restores CPU context while
  retaining the updated scheduler countdown and device state, and measures
  level by raising SR.IMASK until `SRdecode()` suppresses delivery. This avoids
  inventing an interrupt handler or acknowledging sources on observation.
- `quiet count 0` encodes `count` consecutive `slice 0 0` observations. The
  driver aborts if `UpdateSystem_INTC()` delivers any IRQ. Rust likewise
  advances and checks each slice separately, reporting the first bad tick.

Reference details useful when reducing a failure:

| Case | Reference observation | Upstream reason |
| --- | --- | --- |
| `rtc_rollover` | `0003ffff` becomes `00040000`, then `ffffffff` becomes zero | Changing the low half just before the second deadline does not restart the scheduled callback. |
| `rtc_spacing`, `timer_spacing`, `intc_spacing` | `ffc80005` reads zero; `ffd80104` aliases TSTR | `RegisterBank` rejects non-slot addresses and masks offsets to eight bits. |
| `timer_zero_reload` | Level 15 event `400` when UNIE is set on a stopped timer with UNF set | `UpdateTMUCounts` updates pending and mask independently of TSTR. |
| `fixed_block` | `0c000124` repeats `40302010` | `WriteCHCR` expands a block into eight longwords; fixed addressing applies per longword. |
| `enable_last` | `0c000104` remains zero | DMAOR is a masked storage register; writing it does not invoke `WriteCHCR`. |
| `dma_ack` | Level 9 event `640` survives CHCR=0, then clears on CHCR=1 | The pending and mask updates in `WriteCHCR` are conditional on TE clear, DE and DME set. |
| `sound_pending_read` | ADST reads `1`, then `0` with the sound IRQ pending | `Read_SB_ADST` uses a read-side latch. |
| `sound_slice_boundary` | No IRQ at 896 cycles; level 6 event `320` at 1,344 | `UpdateSystem_INTC` ticks the scheduler on a **negative**, not zero, countdown. |

## Offline modem discovery

Outside the ROM-free trace, an instrumented Mac build read one byte each
at `00600000` and `00600004` during a 1,704-frame pilot and matched the
pinned build throughout. The Dreamcast route in `hw/holly/sb_mem.cpp` and
`ModemReadMem_A0_006` in `hw/modem/modem.cpp` expose US country code 2 and
Rockwell 33.6k type `0x10` in alternating longword slots below `00600400`.
`us_modem_identification_repeats_only_in_the_read_only_id_window` checks
width, mirrors, writes and bounds. Calling the pinned handler at each byte
offset 0–7 returned 2 at all four offsets in the first slot and 16 at all
four in the second, including aligned halfword and longword reads. It ignores
the low two address bits and access size.

The data registers from `00600400` on are in `src/board/modem.rs`: reset, the
two self-tests of 50 ms each, DSP memory, settings, interrupts, module
downloads, dial tone and dialing. Windows CE games look for the modem as they
start, and carry on at another time if it does not answer. Nobody answers a
call: the handshake, V.8 bis, V.42 and data transfer are left out. The modem
source is based on nullDC nullExtDev, Copyright 2018 skmp, flyinghead,
Reicast GPL-2.0-or-later, without warranty.

## Source and notices

[Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast. Repository license: GNU
GPL v2. The compiled files under `core/hw/` have no separate license notice:
`sh4/interpr/sh4_interpreter.cpp`, `sh4/sh4_{core_regs,interrupts,sched,mem}.cpp`,
`sh4/modules/{dmac,intc,rtc,tmu}.cpp`, `mem/addrspace.cpp`,
`holly/{sb,holly_intc}.cpp`, `aica/aica_if.cpp` and `pvr/pvr_sb_regs.cpp`.
Included `core/emulator.h` and `hw/sh4/sh4_cache.h` are Copyright 2020,
`serialize.h` and `cfg/option.h` 2021, `hw/hwreg.h` and `hw/sh4/sh4_cycles.h`
2023 flyinghead, GPL-2.0-or-later, without warranty. `log/Log.h` is Copyright 2009 Dolphin
Emulator Project (GPLv2+); Nowide `cstdlib.hpp` Copyright 2012 Artyom Beilis
(Tonkikh), Boost Software License 1.0; GLM Copyright 2005– G-Truc Creation
(MIT option). No upstream sources, binaries or tables are included here.
