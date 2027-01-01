# Dreamcast PowerVR2 (CLX2)

`src/pvr.rs` owns the register file, beam, render deadline and YUV converter.
`src/pvr/gpu.rs` draws every render on the host GPU, through Vulkan or OpenGL ES.
The guest can read the picture or use it as a texture, so it can always be
fetched. There is no software renderer: the first frame fails with an error when
there is no usable GPU.
This is not a claim of gameplay parity, and there is no game-specific path.

## Whose device

The core says that it can draw on a Vulkan or OpenGL ES 3.1 device or hand over
XRGB8888 pixels, and the host picks one for as long as a disc is loaded.

- **The host lends its device.** Only the host's thread may use that, and only
  during a frame. So `frontend/display.rs` runs the machine for that frame on a
  thread of its own, `dc-sh4`, while the host's thread draws. The machine is
  back before the frame ends. The finished picture is drawn over the host's
  frame. Until there is one, neither kind of host is shown anything, as in Flycast.
  If the host's driver draws on the CPU but there is a GPU that we can open
  ourselves, that draws, and the host's device only shows the picture. A host
  built for desktop OpenGL does this on boards whose GPU has only OpenGL ES.
- **The host takes pixels.** A thread of ours, `dc-render`, opens a device that
  every machine in the process shares, and closes it after the last one. It tries
  Vulkan, then OpenGL ES; `RETROFLUX_DC_GPU` set to `vulkan` or `gles` tries only
  that. A
  driver that draws on the CPU does not count unless
  `RETROFLUX_DC_SOFTWARE_GPU` is set, as in CI. On macOS this needs MoltenVK.

`gpu/server.rs` is the same for both: machines send work to whichever thread has
the device. If a device of ours is lost it is opened again and the render
repeated. If the host's is lost the frame fails, and the host decides.

All driver calls are in the `gpu/` crate, because they are unsafe. Shaders are
WGSL, which naga checks and turns into SPIR-V or GLSL ES when they are first
needed. After changing that crate, run both:

- `mise run test:vulkan` repeats the drawing tests under the Khronos validation
  layer, and fails if that finds an error or does not load.
- `mise run test:gles` repeats them with OpenGL ES, on Linux.

## OpenGL ES

This is for small boards, whose GPUs have few cores and whose drivers may have no
Vulkan. It takes the same `Frame`, but does the work where such a GPU is good at
it. The driver has to have `GL_EXT_clip_control`.

- **Textures** are decoded on the CPU and are real textures, filtered by the GPU.
  It has its own weights and level selection, so a filtered pixel may differ a
  little from Vulkan's. In ten games up to 0.6% of pixels differed by more than
  24 levels from all of their neighbours there, all at edges and in distant
  textures. ARGB1555 and ARGB4444 are uploaded as RGBA8888: OpenGL ES orders
  their bits differently, and panfrost takes 2.3 ms to convert a 256x256
  texture, against 0.5 ms for the larger one that needs no conversion.
  A texture without mip levels is decoded again only where its memory changed,
  one page's worth at a time. If it has a palette, the GPU gets the palette
  numbers and looks up the colors itself, as Flycast does: Mars Matrix writes to
  a 1024x1024 sheet in every field and draws it with seven palettes, and decoding
  it for each took 90 ms.
  Such textures are filtered from four texels, without the second sample that
  others get at an angle.
- **Programs** are made for what a draw needs, not one for everything. A new one
  takes the driver a few milliseconds the first time.
- **Draws** cost the driver 12 µs each on a 1.4 GHz Cortex-A53, so
  `gpu/src/gles/order.rs` joins those with the same settings, if the later one
  shares no pixel with any draw in between.
- **Shadow volumes** use the stencil buffer where the scene allows.
- **The secondary accumulation buffer** is attached next to the picture, and
  color masks say which of the two a draw changes, so that nothing has to switch
  framebuffers. Shaders read it where they draw. This takes
  `GL_EXT_draw_buffers_indexed` and `GL_EXT_shader_framebuffer_fetch`. A draw that
  both reads and changes the buffer still reads a copy: llvmpipe and panfrost get
  it wrong when a draw blends with what it fetched. Without the extensions there
  are two framebuffers, and every read is from a copy.
- **Pictures stay on the GPU.** A pass writes the rows to a buffer that stays
  mapped (`GL_EXT_buffer_storage`), and the screen is drawn from there. Memory
  that the GPU shares can be uncached for the CPU: a Mali-G31 board takes 11 ms to
  copy one picture out of it. So scaling, packing and cropping are left as
  `Later` and `Pixels` for whoever looks first. That may be another thread, after
  waiting for the picture's fence. A picture outlives its device: `destroy` saves
  those that something still refers to. Without the extension every picture is
  copied at once.

## Board contract

- `Pvr::default()` is hard reset. `Clone` includes in-flight FIFO fragments,
  contexts, YUV data, timing and any pending surface. VRAM belongs to the board:
  pair the device with the same **8 MiB, wide-bus byte order** image on restore.
- `read(addr) -> u32` and `write(addr, value, &mut vram)` take aligned 32-bit
  accesses, either byte offsets or addresses under `0x005f8000`. Command ports
  are not ordinary storage. Changing line timing restarts the divider. A write
  to SOFTRESET with bit 0 set resets the submission parser, not display setup.
- `ta(addr, bytes, &mut vram) -> u32` takes little-endian byte streams. Address
  bit 23 distinguishes polygons from 384-byte planar YUV420 macroblocks. The
  board routes direct VRAM stores separately, including the LMMODE selection.
  DMA and store queues can split even a two-block TA parameter. The result is a
  Holly **normal interrupt mask**, not an interrupt number: YUV bit 6, opaque,
  opaque modifier, translucent and translucent modifier bits 7 through 10,
  punch-through bit 21. The board latches and acknowledges interrupts.
- `advance(sh4_cycles, &mut vram) -> u32` uses the 200 MHz SH-4 timebase. The
  line timer divides by the selected 13.5 or 27 MHz clock and halves the
  integer period for interlace. The result ORs render completion bits 0–2,
  VBlank-in/out bits 3/4 and HBlank bit 5. The board forwards bit 4 to Maple.
  Call often enough for each required edge: several fields in one call will
  update parity and status but coalesce repeated edges of the same kind.
- `scanout(&vram) -> Scanout` samples **current guest memory**. `width`,
  `height` (both `usize`) and the pixels describe tightly packed,
  top-down `0xffRRGGBB` at native active dimensions. Reading does not advance
  guest time. Blanking or disabling the display produces border color. A pair
  of alternating field addresses with matching stride is woven; otherwise the
  field bit selects the address. RGB555/565 use FB_CONCAT, not the texture
  unpacker's bit replication. RGB888 packed padding is converted to whole
  pixels and each row is fetched on aligned longwords.
- `Dreamcast::displayed_frame()` instead returns the last presentation. The
  default libretro path takes a full-color TA image **before** guest packing
  and scaling. A matching display address presents it immediately; otherwise
  the image waits for a matching FB_R_SOF1/2 write. RTT does not change the
  pending display address. Direct narrow-bus writes trigger a framebuffer
  read at vblank when enabled and no render intervened. Both paths apply the
  video start offset and border at 480-line resolution and 100% stretch.
  A successful swap marks the field for delivery. In non-threaded libretro,
  video_cb reads the final contents of the shared target, including a later
  render in that same field. Checkpoints retain both visible and waiting
  pixels, not GPU handles.

`SPG_STATUS` reports the last scheduled callback. Reprogramming HBlank
replaces the outstanding interval rather than carrying elapsed fractional
cycles into the next deadline. A diagnostic source build at the pinned
Mac revision matched the buildbot's first 150 pilot observations on video,
audio and AV. Its scheduler requested a new interval at tick 460,435,136
and reached field 138 at 463,771,840. These are observations, not constants
in the runtime.

For SPG and AICA the scheduler tests for a **negative** countdown before
dispatch, then services deadlines up to and including the current tick.
This matters when the SPG period divides a slice boundary exactly: a traced
Mac source build reached field 521 at 1,741,603,584 rather than 1,741,603,136.
It matched the pinned binary for 532 fields on video, PCM and AV. The Rust
board models these ties between scan timing, render wakeups and sampling;
it does not yet combine every peripheral into a single event queue.

A second LIST_INIT on an existing TA context rewinds its write cursor.
As in `ta_ctx.h` ClearPartial/End, a render before new data arrives still
uses the prior stream. The first new submission replaces that stream.

Flycast widens some colors to 8 bits a channel itself, by repeating their bits:
those of planar textures, and of palettes that it looks up in its shader. Drawing
a frame again with Apple's GL and Flycast's shaders gave its exact picture for
three games with planar ARGB1555 textures, and only with repeated bits. RGB565
and the palettes follow its source, `TexCache.cpp` and `texconv.h`.

One kind of planar texture stays packed: a 565 one that was rendered to, which
Flycast keeps as the OpenGL texture that it drew to and finds again by address
and size. We do the same while `retroflux_dc_screen_copy` is off, by remembering
the last 64. Its texels still come from VRAM, so a CPU write to one shows here,
where Flycast would keep the picture. OpenGL ES leaves this out.

Other textures stay packed, as in the pinned Mac renderer's `gltex.cpp` GL2 path,
where each channel is divided by its own maximum. A GL 4.1 probe with an RGB565
texel (24,19,0) sampled into RGBA32F returned (0.774194,0.301587,0), and
RGBA4444 red endpoints 13 and 14 at their midpoint gave 0.9f32. The TexConvFP32
probe below checks bit replication instead, a distinct conversion.

## Submission to feedback

`ta.rs` latches the list from the first header, handles end markers only at
parameter boundaries and assembles triangles with alternating strip winding.
Headers and vertices cover packed, float, intensity, 16/32-bit UV, two-volume,
sprite and modifier formats. Sprite vertex four is reconstructed on the plane
of the first three, with the multiply-adds that Flycast's compiler fuses, since
filtering shows the difference. LIST_INIT and LIST_CONT mark object pointer blocks (OPBs)
with their context address on the narrow bus. STARTRENDER follows region
pointers, not simply the most recent FIFO, for up to ten linked passes. The
background comes from PARAM_BASE and the ISP tag, not the video border color.

During `run_field`, one display render can overlap SH-4 execution. STARTRENDER
latches registers, the parsed passes and the VRAM pages that changed since the
last render. The thread with the device draws and packs the picture; only the
stepping thread may swap it or write live VRAM. Once the guest's render time is
up the machine waits for the picture only when something touches the picture's
memory, starts another render, changes the display address, or ends the field.
The render timer still controls VRAM visibility. No worker state crosses a
checkpoint. Texture targets and explicit cycle stepping stay synchronous.

### Drawing

`gpu/scene.rs` turns the triangle lists into one vertex buffer and as few draws
as possible. Each triangle carries a flat index to its material, so a draw ends
only where blending, depth or another fixed-function state changes: typically
about three draws per frame. Triangles are culled by direction, but like Flycast
not by size: by the device on Vulkan, and for OpenGL ES here, with corners
snapped to 1/256 of a pixel as the device has them. For Vulkan, each corner of a
strip is one vertex that all of its triangles index, wherever sorting puts them.
Flycast shares them too, and on a Mac the derivatives that pick a texture's
samples depend on which vertices neighbors share, and on how much there is to
interpolate. So polygons with one set of parameters pass on no more than
Flycast's do. The scene applies minimum-Z sorting, keeps opaque and punch-through before translucent
geometry, and draws a two-volume polygon once per side when the sides blend
differently.

`gpu/src/pvr.wgsl` shades for Vulkan and `gpu/src/gles/draw.wgsl` for OpenGL ES.
Vulkan writes Flycast's logarithmic depth from the fragment shader, because its
rounding decides which of two surfaces that nearly touch is in front. OpenGL ES
keeps reciprocal W scaled by a power of two, which allows early rejection. Texture
coordinates and Gouraud colors are multiplied by it and divided per pixel; flat
colors are left alone, as in Flycast. A texture modulates a color before that
division. Flycast's source has it the other way around, but the order shows in
the last bit, and only this one gave its exact pictures on a Mac.

`gpu/src/textures.rs` decodes textures on the CPU for both, and each keeps them
as real textures that the GPU filters. With Vulkan, `gpu/src/vulkan/textures.rs`
uploads them ahead of the pass and leaves ARGB1555, RGB565 and ARGB4444 packed
where the device can filter that. A draw also ends where the next one needs
other textures. Palettes that Flycast looks up in its shader are looked up in
ours, so changing one costs no upload.

With Vulkan, shadow volumes are tested per fragment against a list of volume triangles for
each 32×32 tile. A volume closes with the last triangle of a header whose
instruction is inside or outside; faces of one that never closes count for
nothing.

`vram.rs` tracks changes in 4 KiB pages. A render uploads only the changed
pages that its textures can read, and the rest stay marked until something
does. A renderer that last drew for another machine starts a new copy. No native handle enters a checkpoint, and restore starts a new copy.

### Accuracy

Pictures are not bit-exact with Flycast, and depend on the host GPU in the last
bits. Over 984 sampled frames of the Crazy Taxi 2 recording on an Apple M4 Max,
97.8% of pixels matched the pinned Mac Flycast exactly, 377 frames matched
completely and 0.04% of pixels differed by more than 16 levels. The former
software renderer differed by that much on 0.23%. The largest remaining
differences are in filtered distant foliage. One title cannot show everything:
table fog was inverted until a review caught it.

Two known choices follow Flycast's GL renderer and may differ from hardware.
Shadow darkens a pixel after fog, not before, and translucent triangles are
sorted whole, by their farthest vertex, not per pixel. One departs from it: a
user clip that excludes its rectangle applies to shadow volumes as it does to
polygons, where Flycast leaves such volumes unclipped.

The recordings set `reicast_anisotropic_filtering=4`, which is 2x: Flycast's
libretro options hold the position in the list of choices, not the number. We
ask for the same on every Vulkan device. A host can decline, and a software
driver goes without, so slanted textures are blurrier there and differ from
the reference.

`retroflux_dc_screen_copy` decides whether a rendered screen also goes to VRAM.
It does by default, as on the console. Flycast only does that with framebuffer
emulation, which the reference recordings leave off, so comparisons with them
turn it off here as well. Games that show a buffer that they rendered to
without writing it first, such as Ikaruga, look different. Rendered textures
always go to VRAM.

With that option off, 565 textures are also dithered as in the reference
recordings. Flycast draws them to a 565 OpenGL target, which Apple's driver
dithers whatever the guest's own bit says. Measured with GL 4.1 on an M4 Max: it
blends in half floats, rounding both colors, both factors, the source's product
and the sum to nearest, but not the destination's product by itself. Then it
adds an ordered pattern and rounds down once per pass. Half of the pattern's
values are a little less than their sixteenth, which shows where a sum would
exactly reach the next step.
MoltenVK's own blending into RGBA16F rounds differently, so the shader blends,
reading a copy of what is behind each group of triangles that share no pixel.
The pattern is added on the CPU. That takes Vulkan with a blendable RGBA16F
format, so OpenGL ES leaves it out. Draws that involve the secondary buffer
still blend on the device. Tennis 2K2 at frame 293 and Virtua Tennis at frame
309, once 119,132 and 9,638 pixels off, are exact.

`framebuffer.rs` intersects region bounds with the framebuffer clip, scales
display writes, packs guest formats and distinguishes the narrow framebuffer
bus from bit-24 wide render-to-texture (RTT). A render samples memory as of
STARTRENDER and keeps a private target. A matched render takes
`min(450000 + 100 * submitted_bytes, 1500000)` cycles; a missing context
schedules a 4096-cycle completion without a write. The pending target becomes
visible at completion before its interrupt is returned. A later render reads
those bytes, so feedback also observes CPU modifications.

## Verification

```sh
bash src/pvr/probe.sh
cargo test --locked --lib pvr::
```

The first command exports only the pinned upstream `core` tree to a temporary
directory, builds a C++17 harness and requires two identical runs matching
`src/pvr/trace.txt`. There is no ROM or installed reference core dependency.
The second includes `flycast_trace`, which compares the Rust production paths
against those same 40 records: reset and masks, timed SPG edges and status,
seven framebuffer pack/read combinations (first VRAM word plus scanout
checksum), split YUV conversion, twelve rectangular texture conversions and
all five list-end interrupts. Pixel and byte checksums use wrapping
`acc = 31 * acc + value` in stream order. The harness stubs external delivery,
scheduling and presentation; **no reference GPU draw** runs in this check.
The comparison exposed packed RGB888 row alignment and RGB555/565 low-bit
expansion differences. The tests also exercise render timing, cloned and
restored mid-transfer state, geometry, clipping, depth, modifiers, sorting,
scaling, palette/stride/mips and RTT followed by textured draw and scanout.
They draw on the GPU, so they need an adapter; Mesa's software drivers are enough.

## Remaining limits

- Coverage, derivatives and blending are the host GPU's, not the ISP's.
  Quad-based LOD, two-tap filter weights, ordered dithering and modifier
  inclusion / exclusion are approximations. Translucent polygons sort by
  triangle, not per pixel. The display scaler caps generated rows at 512.
  Scanout does not model analog overscan, beam-synchronous tearing, lightgun
  triggers or frontend presentation/repeats.
- Context markers are Flycast-style links, not a complete hardware ISP
  parameter/OPB memory dump. Malformed streams, overflow error IRQs, full
  FIFO/back-pressure timing, concurrent STARTRENDERs and bus contention are
  not modeled. A second start replaces the pending job. The input limit is
  8 MiB per context. Region arrays without an end flag fall back to the global
  clip. The unsupported 512-byte YUV form is ignored; the alternate YUV
  texture mode has no distinct conversion. No NAOMI/ELAN support.
- The dedicated probe is subsystem evidence, not a frozen gameplay replay,
  native/export comparison, hardware-transfer benchmark or acceptance result.

## Source and notices

Source-guided behavioral port, not a transcription. Reference: [Flycast
6c97987589022eb883dcdc02c02ed69f1c44d247](https://github.com/flyinghead/flycast/tree/6c97987589022eb883dcdc02c02ed69f1c44d247),
by flyinghead and contributors, derived from Reicast. The project distributes
[GNU GPL version 2](https://github.com/flyinghead/flycast/blob/6c97987589022eb883dcdc02c02ed69f1c44d247/LICENSE).
The following file notices specify GPL-2.0-or-later, without warranty:

- `core/hw/pvr/pvr.cpp` and `pvr.h`: Copyright 2021 flyinghead;
  `ta_util.cpp`: Copyright 2022 flyinghead.
- `core/rend/transform_matrix.h`: Copyright 2019 flyinghead;
  `transform_matrix.cpp`: Copyright 2026 flyinghead.
- `core/rend/TexCache.{cpp,h}` and `texconv.{cpp,h}` carry Flycast GPL
  notices; `sorter.{cpp,h}` carry Reicast GPL notices.

Also consulted `core/hw/pvr/{pvr_regs,pvr_mem,spg,ta,ta_ctx,ta_vtx,Renderer_if}`,
`ta_structs.h`, `ta_const_df.h`, `core/hw/holly/holly_intc.h` and
`core/rend/transform_matrix.cpp` and `core/rend/gles/{gldraw,gles,postprocess}.cpp`
for the machine contract and rendering rules.
No additional copyright headers were found there. The probe includes source
from the local pin at build time; no upstream source archive, executable,
firmware or game content is shipped here.
