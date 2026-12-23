# Maple: one Dreamcast controller, A1 VMU and A2 vibration pack

`src/maple.rs` and `src/maple/` are an original Rust implementation guided by
[Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
by flyinghead and contributors, derived from Reicast. The upstream `LICENSE`
is GNU GPL v2. No separate license headers appear in `core/hw/maple/`'s
`maple_if`, `maple_devs`, `maple_helper` and `maple_cfg` C++ sources and
headers, or the consulted `core/hw/{holly/sb.cpp,pvr/spg.cpp,sh4/sh4_sched.h}`.
`core/input/gamepad.h` carries a Reicast GPL-2.0-or-later notice;
`shell/libretro/libretro.cpp` and `core/emulator.cpp` carry Flycast
GPL-2.0-or-later notices (the latter Copyright 2021 flyinghead). These
notices disclaim warranty. Device identity strings are guest-visible protocol
fields. The fresh flash is constructed from filesystem geometry and observed
initial values, not an embedded copy of Flycast's compressed image.

## Integration contract

- `Maple::default()` connects A (bit 5), A1 (bit 0) and A2 (bit 1). The descriptor
  selects the physical bus, not the top bits in the Maple recipient. Main
  replies advertise both slots (source `0x23`). `Clone` preserves all device state,
  including pending replies; checkpoint board RAM and the deadline with it.
- `retro_set_controller_port_device` selects the standard pad, expansion
  defaults select the VMU and Puru Puru Pack, and `UpdateInputState` supplies axis and trigger
  values before `MapleConfigMap::GetInput` quantizes them. Supply post-frontend
  values with `set_input(pressed, x, y, left, right)` before submission.
  Pressed bits: B, A, Start, Up, Down, Left, Right at 1–7; Y, X at 9–10.
  The signed 16-bit stick is positive down. Unsigned 16-bit triggers run
  from zero to full scale. Deadzones and digital trigger fallback belong to
  the frontend. Quantization, circular limiting and opposing D-pad cancellation
  happen in the device.
- A2 implements identification, condition and auto-stop readback, motor
  specifications, reset/kill acknowledgements and vibration commands. Checkpoint
  v5 includes the remaining motor cycles and rejects older layouts. The SDK
  sends strong-motor changes at field boundaries. Unlike upstream wall time,
  guest time drives expiry and decay so pauses and restore are deterministic.
  A reference trace at field 1,703 showed a 12-byte vibration command followed
  by an 8-byte pad poll. With framing, 26 bytes each way take 77,016 cycles
  rather than 49,881 for the pad alone. The earlier interrupt without A2
  delayed the guest's sound key-off writes by 29 scheduler slices.
- Holly owns the registers, scheduling and interrupts. With MDEN set, call
  `start_dma(&ram, mdstar, mmsel == 0)` on MDST bit 0 or vblank-out hardware
  trigger (before SCANINT2). For MDTSEL=1 and MSYS bit 12, gate subsequent
  triggers until MSHTCL bit 0 or an enabled software-mode vblank. Reset MMSEL
  to 1, MSYS to `0x3a980000`, MDAPRO to `0x7f00`, MDTSEL/MDEN/MDST and the
  trigger latch to zero. MDAPRO writes require upper half `0x6155` and mask
  `0x7f7f`; the normal non-STRICT Flycast path does not enforce the range.
- `start_dma` samples input and executes device commands immediately. `None`
  means discard replies and clear MDST without completion. Otherwise replace
  the deadline with the returned SH-4 delay (possibly zero). Requests run at
  250,000 bytes/s and replies at 92,500 bytes/s, with three framing bytes
  each, total delay capped at one second. Repeated starts accumulate replies.
  At the deadline, if enabled call `finish_dma(&mut ram)`; true signals
  MAPLE_OVERRUN. Then clear MDST and raise MAPLE_DMA. If disabled, call
  `abort_dma()` and clear MDST without IRQ. On board reset discard the
  deadline and call `abort_dma()`; don't replace persistent storage. Invalid
  tables stop safely; scanning and staged reply bytes are each limited to
  one 16 MiB RAM image. Short requests needing missing data return retry.
- `vmu()` exposes the 131,072-byte save for persistence. `load_vmu(bytes)`
  rejects wrong lengths without mutation; all-zero images are formatted.
  Use `Clone`, not a save import, for exact in-session restoration. File I/O
  and flush policy belong to the host. `lcd()` returns 48×32 row-major
  luminance (black = 0); LCD block **reads** intentionally return the first
  192 flash bytes, matching the pinned implementation. `beep()` yields alarm
  width/duty for audio. `set_clock([year_lo, year_hi, month, day, hour,
  minute, second, 0])` supplies deterministic board time instead of Flycast's
  host local time. Until supplied it is 2000-01-01 midnight. Valid guest
  clock writes are acknowledged but ignored, as upstream.

## Verification boundary

Run `cargo test --locked --lib maple::` for device tests and
`mise run test:parity` for a guest program driving MDSTAR, MDEN and MDST
through both frontends. It reads block 7 before writing phase 2, checks
the DMA acknowledgement and battery bytes, and verifies the original read
on reset and a cold boot with only the host save imported. The same program
publishes active-low controller replies to guest VRAM.

Before A2 was connected, a temporary ROM-free comparison compiled the pinned controller and VMU
command handlers, `RawDma`, console input conversion, `maple_DoDma` and
`maple_schd` with in-memory RAM, captured scheduling requests and stubbed
host I/O. Two reference runs were identical. Rust matched all 67,589
single-frame delays and 528-byte reply windows, the initial and final
flash, and the final LCD. The workload covered all 65,536 quantized stick
pairs with varying button/trigger masks, all 256 command bytes on both
devices with a dummy function, four phase writes and a read and media
query per block, LCD media/write/read, clock write and alarm set. Initial
flash CRC32: `7efc7372`. The standalone Rust tests also cover mixed chains,
swapping, missing devices, abort and clone continuation. This is not a
whole-board IRQ test, frontend persistence check or gameplay parity result.
MDAPRO strict mode, hotplug, other peripherals and external MapleLink are
outside this fixed configuration.
