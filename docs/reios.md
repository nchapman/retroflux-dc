# Retail GD REIOS

`src/sh4/reios.rs` and `src/sh4/reios/` implement the Dreamcast BIOS traps
for a mounted retail GD. They don't require a firmware file. The reset trap
loads the 16 IP sectors from FAD 45150, finds the versioned boot file in the
ISO root, and enters **guest code** at `ac008300`. The game is loaded at
`8c010000`, not jumped to directly. The WinCE flag diverts its first sector to
`8ce01000`. A missing file, malformed directory or oversized program returns
`Fault::Read`; a bus or sector error propagates to the caller.

## Machine interface

- On power-on, use a fresh zeroed board with `Reios::boot_rom()` (2 MiB),
  `Cpu::default()` and `Reios::default()`. The ROM contains the reset opcode,
  the three compatibility words and, if the build had it, Flycast's font.
- Route `085b` to `Reios::trap(cpu, bus)` **after** advancing PC by two.
  This includes the first fetch at `a0000000`. Flycast classifies it as a
  100-cycle control instruction. The caller charges it. Trap dispatch aliases
  P0/P1/P2, returns through PR unless redirected, and leaves an unknown trap
  at the following instruction. A BIOS menu reboot changes PC without
  power-cycling the machine.
- `GdBus` extends the CPU bus with access to the board's packet `Drive`.
  `read_sector` reads one 2048-byte sector at an absolute **FAD**. TOC data
  comes from this same drive in packet order, not BIOS word order. `dma_irq`
  routes multi-DMA completion and acknowledgment to Holly normal bit 14.
- Call `Reios::advance(cycles, bus)` with elapsed SH-4 cycles, including
  sleep. Ordinary DMA starts on EXEC_SERVER and progresses without polling;
  leaving out this call leaves it busy. The next burst is five sectors after
  1,000,000 cycles when more than five remain; otherwise it is the entire
  tail after 4,096 cycles per sector. Overshoot carries into the next burst.
  The board owns both REIOS and the drive; snapshot it with the CPU.
- BIOS and packet CD-DA commands share the drive's transport and unit status.
  Only AICA fetching a sector advances playback (588 stereo frames per sector).
  Pause, stop and seek affect the next fetch, not already buffered samples.
  BIOS play accepts a 32-bit repeat count; packet play takes four bits. Exactly
  15 loops indefinitely. The BIOS and packet data cursors remain separate when
  playback is inactive. State saves the transport once, along with the board's
  partial PCM buffer and cursor. Version 4 retains decoder timing and
  presentation buffers, adds TA rewind and presentation flags, and rejects
  older states.
- System, font, flash, both GD vectors and misc use the CPU bus. Flash is the
  board's NOR, not a second backing store. Boot reads factory data and the
  newest allocated, CRC-valid system settings record. SYSINFO_INIT clears the
  settings portion. The board owns initial formatting, RTC/identity and saves.
- The offline user partition also carries the default browser, dial-up and
  broadband configuration. These are fixed guest records, not host accounts.
  A Mac diagnostic read IDs 0x80–0xea through Flycast `ReadBlock` in ascending
  order after `fixUpDCFlash`. The 107 complete records (64 bytes each) have
  FNV-1a-32 `2758481a`; the Rust retail flash test checks that fingerprint,
  physical order and the allocation bitmap. The diagnostic build matched the
  pinned core on video/audio/AV for 1,704 frames.

## Scope and checks

The GD server supports the single outstanding request, polling, initialization,
reset, drive status, abort, data-type reads, PIO and timed DMA, partial
transfers, callbacks, TOC2, mode, version, status, CD-DA commands and synthesized
subcode. Like the reference, old GETTOC, REQ_SES and unrecognized command codes
complete without output. Reads stay at 2048 bytes. SYSINFO_ICON only reports the
reference size.

Games such as Ikaruga and Tech Romancer write messages with the BIOS font.
`build.rs` embeds Flycast's replacement from `fonts/biosfont.bin.zip` in a
checkout of the pinned revision at `.retroflux/upstream`, and refuses any other
contents. The font is not in this repository. A build without the checkout
warns, and that text is blank, so it cannot match the reference. After adding
the checkout to a tree that was already built, touch `build.rs`.

This is not a BIOS menu, ELF, MIL-CD or arcade loader. It assumes NTSC and a
mounted GD, not lid changes or packet-drive sense errors. BIOS mode settings
remain independent of packet mode settings. The board's NOR command interface
protects the factory sector even from HLE writes,
unlike Flycast's direct flash array access. Misc init issues a GDSTARD write;
a board that treats `005f74f4` as read-only needs an internal latch update.
REIOS reads no external firmware, fonts, game data or host clock at run time.

Run `cargo test --lib sh4::reios`. Tests exercise retail board traps, mixed
packet/BIOS transport commands, AICA PCM and mid-sector restore. They also use
an original synthetic image, including an SH-4 bootstrap and a two-sector
root. A local ROM-free comparison also ran the pinned `gdrom_hle.cpp` twice
with a memory bus, scheduled callbacks and sectors filled with the low FAD
byte. Both runs agreed. Observations checked in the Rust tests (decimal):

| Command | Observed sequence from FAD 300, request 2 |
| --- | --- |
| 16, PIO 2 | busy, 4096 bytes, wrong ID idle, owner complete then idle; sector bytes 44, 45 |
| 17, DMA 6 | delay 1000000, busy at 10240 bytes, delay 4096, complete at 12288 bytes; last sector byte 49 |
| 39, multi 2 | PIO 2049 pending until server, callback argument 42, 2047 left, oversized DMA rejected, DMA 2047 raises IRQ 14, acknowledgment clears it and calls with 77, completion reports 2048 |

These observations cover the server, not full BIOS or gameplay parity.

## Sources and notices

Source-guided Rust implementation from [Flycast
6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
flyinghead and contributors, derived from Reicast. See [PLAN.md](../PLAN.md)
and the upstream [GPL v2 license](https://github.com/flyinghead/flycast/blob/6c97987589022eb883dcdc02c02ed69f1c44d247/LICENSE).
Paths below are relative to `core/`:

- `reios/reios.{cpp,h}` credits Lars Olsson's BIOS decompilation and redream
  (inolen); `reios/gdrom_hle.{cpp,h}` credits pre-nullDC HLE and redream.
- `imgread/isofs.{cpp,h}` © 2022 flyinghead, GPL-2.0-or-later. ISO fields
  are parsed from bytes; no packed declarations or code from `iso9660.h`
  are included. That header separately credits Rocky Bernstein (2003–2008,
  2012–2013), Herbert Valerio Riedel (2000), Yggdrasil Computing (1993) and
  references Eric Youngdale (1993); GPL-3.0-or-later.
- `hw/flashrom/flashrom.{cpp,h}` and `nvmem.cpp` (© 2023 flyinghead) for partition, record and
  reset behavior (Flycast GPL-2.0-or-later notices); `emulator.cpp`,
  `hw/sh4/sh4_opcode_list.cpp`, `hw/sh4/sh4_sched.h`, `hw/gdrom/gdromv3.cpp`,
  `imgread/common.{cpp,h}` and `imgread/ImgReader.cpp` for callers, timing,
  track and subchannel semantics.
- `fonts/biosfont.bin.zip`, embedded in builds that have it. According to
  `fonts/biosfont.cpp`, it is made of `12x24rk.pcf` (Copyright 1989 by Sony
  Corp., attribution license), `jiskan24.pcf` (public domain) and
  `neep-iso8859-1-12x24.pcf` (Copyright Jim Knoble, GPL-2.0-or-later). The
  original license texts have not been reviewed.
- `hw/aica/sgc_if.cpp` (Reicast, GPL-2.0-or-later) for the CD-DA sector
  refill cadence. It credits Neill Corlett's Highly_Theoretical library for
  unrelated PLFO and FEG code.
