# Dreamcast GD-ROM

`src/gdrom.rs` and `src/gdrom/` implement the media reader, drive and G1
transfer engine in Rust, guided by [Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247)
by flyinghead and contributors, derived from Reicast. The upstream `LICENSE`
is GPL v2. Consulted files under `core/`:

- `imgread/{chd.cpp,gdi.cpp,common.cpp,common.h,ImgReader.cpp}`: layout,
  sectors, sessions, TOC and media changes.
- `hw/gdrom/{gdromv3.cpp,gdromv3.h,gdrom_if.h,gdrom_response.cpp}`: reset,
  task file, packet commands, buffering, audio, DMA and state. These and the
  image reader files have no separate license headers. The 0x71 comment
  credits Psy; `gdrom_response.cpp` describes uncertain provenance for some
  captures. Device identification is constructed from protocol fields. No
  opaque reply dump is incorporated.
- `hw/holly/{sb.cpp,sb_mem.cpp,holly_intc.h}` and `hw/sh4/sh4_sched.h`:
  routing, masks, interrupt numbers and timing; no separate license headers.
- Callers: `emulator.cpp` (Copyright 2021 flyinghead) and
  `shell/libretro/libretro.cpp` at the repository root carry Flycast
  GPL-2.0-or-later notices and disclaim warranty. `reios/reios.cpp` credits
  Lars Olsson and redream; `reios/gdrom_hle.cpp` credits pre-nulldc HLE and
  redream. The drive does not implement those BIOS calls.

`retroflux-disc` handles CHD preflight, track records, verified decoding,
read-ahead and Q encoding. It uses `chd` 0.4 by Ronny Chan (BSD-3-Clause),
not Flycast's bundled libchdr. This core selects the reported position,
control/ADR, session layout and byte order. State identity remains BLAKE3
of the first 124 file bytes (including the CHD digest fields), not the
shared sampled fingerprint.

## Board contract

- `Drive::default()` is empty. `Drive::open(path)` returns `io::Result<Drive>`;
  `mount(path)` replaces an existing drive only on success. `reset(hard)`
  retains the mounted medium, clears pending commands/interrupts and resets
  the mode page only on hard reset. `eject()` opens the lid; `insert(path)`
  closes it and starts a 200,000,000-cycle busy interval followed by unit
  attention. These calls replace the drive state, so refresh the IRQ line.
- `Clone` checkpoints the packet and PIO cursor, read-ahead, DMA registers
  and remaining cycles, INTRQ, sense, mode, spin-up and CD-DA transport. Clone
  RAM and the board clock with the drive. Clones share read-only file handles
  and a synchronized hunk cache, not guest-visible cursors. During a field
  the cache reads eight hunks ahead when a worker is available; otherwise
  it decodes on demand. End of field drains speculation. Keep files immutable
  while mounted. This is not a portable byte save-state format.
- `disc_type()` returns Flycast type codes. `tracks()` exposes numbered tracks
  with inclusive `start_fad`, `end_fad`, `ctrl`, `sector_size` and `is_data()`.
  `base_fad()` returns 45150 on GD-ROM and the last session start on CD.
  `toc(high)` gives 408 bytes in drive wire order; `session(0)` reports count
  and lead-out, `session(1..)` first track and start FAD. `read_sector(fad,
  &mut bytes)` reads one frame, **not** an LBA (FAD = LBA + 150). Use 2048
  bytes for user data, 2352 for raw. A raw frame also supports 2340, 2336 and
  2328 byte views. Direct reads report missing frames; packet reads zero-fill
  gaps. I/O and CRC failures on mapped frames set medium-error sense.
- `read(addr, size) -> u32` and `write(addr, size, value)` accept physical
  addresses or their low 16 bits. Route 0x005f7018, 0x005f7080..709c and
  G1 registers 0x005f7404/08/0c/14/18/f4/f8. Sizes are bytes (`usize`);
  commands use byte writes, data uses little-endian halfwords and G1 uses
  longwords. Mirror `command_irq()` to **Holly external bit 0** after MMIO
  and advance. Reading status acknowledges it; alternate status does not.
- `advance(cycles: u32, ram: &mut [u8]) -> bool` consumes SH-4 cycles; true
  means latch **Holly normal bit 14**. Pass physical main RAM. Call
  `advance(0, ram)` immediately after writing GDST for synchronous sub-448
  cycle transfers. DMA bursts are at most 10,240 bytes, 1.8 MB/s while more
  than a burst remains, then 25 MB/s. A zero length encodes 32 MiB. Separate
  G1 transfers can consume one packet; only draining the packet ends BSY.
- `cdda_sector(&mut [i16; 1176])` supplies 588 interleaved stereo frames
  per call (75 calls/s at 44.1 kHz). The AICA caller owns the in-sector
  sample index and any buffered samples; snapshot these with the board.

## Scope and verification

CHD supports CHGD/CHGT and CHTR/CHT2 track metadata, stored and virtual
pregaps, hidden padding, four-frame alignment, audio byte order and the
Flycast MIL-CD session heuristic. Stored subcode and postgaps are ignored;
Q information is synthesized. Parent CHDs, binary CHCD, CDI and CUE files
are not supported. Standalone 2048-byte ISO and GDI (2048/2352, local
relative track files) are supported. Cooked-to-raw reads zero-pad instead
of reconstructing ECC.

The shared reader accepts standalone CD/GD CHDs v3–5. It checks map
extents and aliases at mount rather than waiting for a bad sector read.
CRC and later I/O failures still affect only the requested hunk. Shared
limits include 99 tracks, 256 metadata entries, 4 KiB per track record,
2 GB logical bytes, 4 GiB files and 64 alias hops. Compared with the old
local parser it requires whole 2448-byte frames, 2448-byte v5 units,
well-formed track fields and hunks up to 1 MiB (formerly 16 MiB).

The `profile` counter `dc.media.hunks_decoded` counts demand cache fills.
With `timeline`, `wait.disc` records worker receive time on the host.
The shared worker does not expose individual decode spans, so the legacy
`disc.decode` series is unavailable (reported as zero).

ATA packet, identify, diagnostics, set features, abort and soft reset are
handled. SPI includes test, status/mode/error, TOC/session, both reads,
play/seek and subcode. Like the non-strict reference, seeks are immediate,
OPEN/SCAN and 0x70 complete without mechanical effects. 0x71 changes unit
status only, **without** the captured payload. Invalid ranges produce sense
or clipped replies rather than out-of-bounds reads. Only device-to-main-RAM
DMA is supported; disabled, unaligned-length and reverse starts are ignored.
An oversized request stops at packet exhaustion without a DMA completion
edge. No fast-load override, game-specific handling or BIOS boot is included.

Run `cargo test --locked --lib gdrom::` for synthetic CHD v4 DEFLATE and
CRC, v5 layout and hunk boundaries, GDI, command, CD-DA, reset, swap,
checkpoint, PIO and DMA tests. `pinned_register_and_pio_trace` compares 18
observations to `src/gdrom/trace.txt`. The original C++ probe drives the
pinned handlers and image conversion with synthetic tracks and substitutes
only logging, interrupt sinks and the absent swap schedule. Each line is
an optional wrapping `h = h*33 + word` over drained PIO data, then INTRQ,
alternate status, error, reason, sector number, count low/high and status.
This is not a DMA, codec, firmware or gameplay differential.

For a sequential read measurement run
`cargo test --release --locked --lib gdrom::tests::stream_chd -- --ignored --nocapture`.
This reads all 98,304 sectors of a synthetic v4 disc five times, with
DEFLATE, checksum verification and field read-ahead. It measures the
mounted reader, not opening, drive timing or gameplay.

Reproduce the reference twice on macOS from the project root (on Linux
use `-Wl,--gc-sections` in place of `-Wl,-dead_strip`):

```sh
set -eu
root=$PWD
cd .retroflux/upstream
test "$(git rev-parse HEAD)" = 6c97987589022eb883dcdc02c02ed69f1c44d247
cd core
clang++ -std=c++17 -O1 -ffunction-sections -fdata-sections -Wl,-dead_strip \
  -DTARGET_NO_REC -I. -Ideps -Ideps/glm -Ideps/nowide/include \
  "$root/src/gdrom/reference.cpp" hw/gdrom/gdromv3.cpp \
  hw/gdrom/gdrom_response.cpp imgread/common.cpp imgread/ImgReader.cpp \
  -o "$root/target/gdrom-reference"
for run in 1 2; do
  "$root/target/gdrom-reference" | cmp - "$root/src/gdrom/trace.txt"
done
```
