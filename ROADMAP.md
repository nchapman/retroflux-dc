# Dreamcast milestones

**Next: close whole-machine compatibility gaps.** The [shared machine](src/system.rs)
boots retail CHDs through REIOS. The bar and tone remain a no-content fixture
only. See [verification](docs/quality.md) for repeatable checks and the
[port plan](PLAN.md) for scope. Device comparisons and SDK/export agreement
are not gameplay acceptance.

## 1. SH-4 and initial machine integration

Build the production interpreter with `retroflux-cpu`. Cover the instruction
set: integer operations, addressing, control flow and delay slots, system and
banked registers, privilege, floating point and FPSCR modes. Include reset,
exceptions, interrupt entry, timing and processor state restore.

Connect instruction fetch and data accesses to RAM, VRAM and the scheduler
early. Run an original program that writes the framebuffer. **Keep going
past that first write.** Check all 65,536 instruction words against independent
encoding expectations, including reserved words. Exercise operand boundaries,
mode changes, faults and ordered bus effects against pinned Flycast. Verify
continuation across a checkpoint and benchmark representative instruction loops.
A working demo or a complete decoder alone does not finish this milestone.

## Subsequent subsystem deliveries

Integrate each subsystem as it becomes usable. Independent work can overlap;
bring up the power-on path early and use real boot failures to guide tests
without shrinking the scope to one game's needs.

2. **Motherboard.** Complete the memory map, translation, store queues,
   on-chip peripherals, Holly, DMA, interrupts, timers and RTC. Run programs
   that cross device deadlines and verify transfer completion and IRQ order.
3. **Boot and storage.** Implement CHD and disc layout, GD-ROM commands,
   sector reads, transfers and DMA, flash and REIOS. Boot an authorized US
   disc from power-on through program entry and into execution.
4. **Maple and persistence.** Implement bus and DMA transactions, pad commands,
   analog controls and triggers, A1 VMU storage and LCD. Verify input polling,
   reset, restore and persistent writes across fresh sessions.
5. **ARM7 and AICA.** Integrate the sound CPU, shared memory, timers and IRQs,
   PCM and ADPCM voices, pitch, envelopes, loops, modulation, mixing and effects.
   Compare timed sound programs through exact stereo samples and sample counts,
   including mid-stream restore.
6. **PowerVR2 and hardware rendering.** Connect video timing, framebuffer
   scanout, tile submission, geometry, textures, depth, blending, translucency,
   modifier volumes and render-to-texture. Verify guest VRAM and presented
   images separately. Follow the [hardware rendering plan](PLAN.md) before
   trying a second backend or sharing interfaces with PSX.
7. **Whole-machine compatibility.** Demonstrate first image, audio and
   player control together. Expand to representative titles, profile complete
   workloads and verify native/export parity and lifecycle behavior. Run all
   frozen acceptance cases from power-on on every agreed channel.

## Performance direction

SH-4 code is compiled to host code at run time, as the
[recompiler plan](docs/recompiler.md) describes. The threaded interpreter
stays as the reference and the fallback. Profile complete
workloads and measure changes against repeatable replay and CPU benchmarks.
Compare with the PSX interpreter experiments before choosing an interpreter
optimization.

Once the machine is working, read the Retroflux profiler documentation and
review the PSX integration. Add `profile`-only hooks across CPU execution,
memory, scheduling, graphics, audio and I/O. Use replay profiles to prioritize
fixes. Verify output and measure speed on uninstrumented builds; profile
counters are not production timings.

## Gameplay acceptance

Run `mise run verify` on macOS for the [shared-dc gameplay routes](suites/gameplay/README.md).
The earlier Crazy Taxi 2 pilot below is separate.

The [Mac pilot](suites/gameplay/README.md) reached acceleration, but a fresh
preview diverged at frame 4,604. Replaying identical GL commands without guest
execution also produced transient pixel differences. The precise cause is
unresolved. Preserve the pilot; don't extend or freeze it until reference
replay is stable. That trial has no frozen acceptance lock.
This does not block the subsystem milestones.
