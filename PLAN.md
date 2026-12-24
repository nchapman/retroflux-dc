# Dreamcast port plan

Target one US retail Dreamcast, one pad, a fresh A1 VMU and one CHD from
power-on. No NAOMI, Atomiswave, multiplayer, external BIOS or enhanced
resolution in the first comparison.

## Port broadly, verify deeply

**The unit of delivery is a working subsystem.** Use the pinned Flycast
source to define its scope, including behavior that the first game or probe
never exercises. Follow the [milestones](ROADMAP.md) toward a working
power-on path. Integrate early: the first SH-4 framebuffer store should
exercise the real bus, but it doesn't define the processor's instruction set.

Within each milestone:

1. Read the upstream implementation and its callers. Identify state ownership,
   reset values, timing, side effects and interactions with other devices.
   Record the revision, attribution, license and file-specific notices.
2. Write focused, failing Rust tests for families of behavior. Implement the
   full path, refactor and continue across the subsystem. For DMA, for example,
   test programming, transfer order, completion and interrupt delivery together
   rather than stopping when the first destination byte changes.
3. Run small original programs or timed device workloads against pinned
   Flycast and the production Rust machine. Check that the reference repeats
   before using its results as expectations. Compare ordered observations,
   not just a final hash. Capture the first differing PC, address and tick
   where applicable. Turn discrepancies into regression tests.
4. Verify integration, reset and restore. Report what ran, what matched,
   what differed and what remains untested. Measure representative release
   workloads using the [quality guide](docs/quality.md). Keep probe tooling
   proportional to the question; don't wait for an exhaustive harness.

Use one idiomatic Rust machine behind the native SDK and libretro export.
Use `retroflux-cpu` for checked SH-4 and ARM7 decoding and arithmetic, and
`retroflux-dsp` for matching fixed-point operations and bounded audio staging.
Keep instruction effects, device clocks, AICA quantization and state in the
core. Define event ordering and deadline overshoot in guest time, independent
of host time and presentation. Reuse hot-path storage and keep diagnostics
out of normal builds. Test fast paths at the first event that stops them.

[Gameplay replay](suites/gameplay/README.md) is a whole-machine acceptance
check, not a prerequisite for development. Defer new recordings while the
Mac pilot is blocked. Continue independent checks without relaxing exact
comparisons or treating subsystem matches as gameplay parity.

## Source and behavior

The macOS recording reference is the [Flycast 6c97987 source](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247)
corresponding to the Apple Silicon buildbot core. Its libretro implementation,
option definitions in English and machine code sources match the earlier
Linux probe revision. Keep their binary hashes and renderer results separate.

For the Linux probe, read [Flycast at fbe185a](https://github.com/flyinghead/flycast/tree/fbe185a064750d94dea8d6a81657a1a89b49d1a9)
by flyinghead and contributors (derived from Reicast). Its
[license](https://github.com/flyinghead/flycast/blob/fbe185a064750d94dea8d6a81657a1a89b49d1a9/LICENSE)
is GPL v2; `core/emulator.cpp` and `shell/libretro/libretro.cpp` specify
GPL-2.0-or-later. Check each component's notices as it enters scope.
Implement behavior in Rust, not a transcription of upstream code.

- Trace `retro_load_game` and `core/emulator.cpp` through REIOS boot and GD-ROM
  reads. Start with an original SH-4 probe, bus and RAM, scheduler, then
  transfer to a loaded program. Keep a reproducible trace of the first
  differing PC, address and scheduler tick.
- Follow `retro_set_controller_port_device`, expansion settings and Maple
  polling. Keep VMU bytes in emulated state, not in host rendering resources.
- Trace PVR tile submission to scanout, and ARM7/AICA output to the audio
  batch. Count guest time separately from presented images: `retro_run`
  can report a repeat. Compare fresh boots before using checkpoints.

## Hardware rendering: DC first, PSX second

The [Linux frontend](https://github.com/nchapman/retroflux/blob/b6e28c7e5c8a34e2c0f70a4aa0071c7bad9da032/docs/architecture.md#hardware-transfer-and-effects)
can host hardware cores. The SDK export currently sends software frames.
These are different tasks. Dreamcast now [draws on the GPU](docs/pvr.md) and
reads each picture back for the SDK, Lab and libretro; its software renderer is
gone. Steps 1 and 2 describe what that has to keep proving:

1. Render an original textured triangle and an asymmetric color pattern
   offscreen. Read back the same frame for the SDK, Lab and libretro; test
   origin, stride, color, repeated frames, resize and context recreation.
   Measure transfer time separately from guest execution. No native handles
   in serialized state. Recreate caches on reset and restore.
2. Implement one Dreamcast tile list, depth test, translucent ordering and
   render-to-texture feedback. Compare guest-visible VRAM reads as well as
   output. Validate exact results on a pinned driver before zero-copy work.
3. Try the same surface, synchronization and readback boundaries on PSX
   behind an opt-in backend. Compare against the existing software path
   with frozen PSX inputs, especially mask bits, blending, dithering and
   CPU VRAM transfers. Keep PSX raster rules and DC tile logic separate.
   Extract only interfaces demonstrated by both. Do not replace the PSX
   software baseline or repin a mismatch.
