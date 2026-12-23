# Dreamcast PowerVR2 (CLX2)

`src/pvr.rs` owns the register file, beam, render deadline and YUV converter.
The TA and software renderer in `src/pvr/` run without a graphics context. This
is a guest VRAM implementation, not a host GPU backend or a claim of gameplay
parity. There is no frame generator or game-specific path.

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
  `height` (both `usize`) and `pixels: Vec<u32>` describe tightly packed,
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

Packed textures follow the pinned Mac renderer's `gltex.cpp` GL2 upload
path. A GL 4.1 probe with an RGB565 texel (24,19,0) sampled into RGBA32F
returned (0.774194,0.301587,0). At alpha 127/255 over (255,197,0), the
RGBA8 result was (226,137,0); expanding to (198,77,0) before blending gave
(227,137,0). The standalone TexConvFP32 probe below still checks bit
replication, a distinct conversion from sampling packed GL textures.

To check linear filtering, use a 2×1 black-to-white ramp with `GL_LINEAR`,
sample at `(0.5 + i/256)/2` horizontally and read back RGBA32F. At i=1,
RGB565 gave (16/4092, 16/4095, 16/4092), while RGBA4444 gave 1/255.
At i=128, RGB565 green gave 2048/4095. RGBA4444 red endpoints 13 and 14
at that midpoint gave 0.9f32, which converted to 229 in RGBA8, not 230.
A 32×32 RGB565 ramp with texel channels `(13x+23y) mod 32`,
`(9x+17y) mod 64`, `(7x+11y) mod 32` separated tap precision from
output precision. At texel position (16.515625, 16.625), horizontal
slope 1.5, the individual offsets ±0.1875 yielded red 720 and 621 in
12-bit units. The pair returned 670 rather than 670.5. Round only after
combining the samples. Interpolate in native channel units: for example,
blue 7 → 6 at 224/256 is exactly 808.5 in sampler units and returns
809/4092. Normalizing the endpoints first gave 808.49994 before rounding.
These measurements constrain the sampler model, not every rounding step
of a general two-dimensional filter or the precision of the blend unit.

## Submission to feedback

`ta.rs` latches the list from the first header, handles end markers only at
parameter boundaries and assembles triangles with alternating strip winding.
Headers and vertices cover packed, float, intensity, 16/32-bit UV, two-volume,
sprite and modifier formats. Sprite vertex four is reconstructed on the plane
of the first three. LIST_INIT and LIST_CONT mark object pointer blocks (OPBs)
with their context address on the narrow bus. STARTRENDER follows region
pointers, not simply the most recent FIFO, for up to ten linked passes. The
background comes from PARAM_BASE and the ISP tag, not the video border color.

During `run_field`, the software renderer can overlap one display render
with SH-4 execution. STARTRENDER snapshots registers, VRAM and the parsed
passes. A worker computes the full-color picture and resolved surface;
only the stepping thread may swap the picture or write live VRAM. It joins
before another STARTRENDER, display address changes, render completion,
line zero or returning from the field (including faults). The render timer
still controls VRAM visibility. No worker state crosses a checkpoint.
Texture targets, hardware rendering and explicit cycle stepping stay synchronous.

`raster.rs` bins a row of 32×32 tiles at once. It applies user clip, winding,
top-left sample coverage, reciprocal depth and perspective interpolation. It
orders opaque and punch-through before translucent geometry, with stable
minimum-Z triangle sorting when enabled. Shadow receivers evaluate modifier
triangles for intensity or a second material. The fragment path includes
texture combine and offset, bump, alpha rejection, fog LUT/vertex fog, clamp,
blend factors and secondary accumulation. `texture.rs` reads the wide bus for
planar/stride, rectangular Morton and VQ textures including palettes, YUV422,
mips and wrapping, mirroring, clamping and bilinear filtering.

Precision checks cover the Mac GL path in `rend/gles/{gles,gldraw}.cpp`:

- Evaluate UVs relative to the first vertex. A constant U=1 must stay on
  column zero under nearest repeat. Summing three rounded barycentric weights
  instead can yield 0.99999994 and select the opposite edge.
- For triangle coverage, a Mac GL 4.1 probe drew a white triangle on
  black in a 640×480 RGBA8 target. The vertical left edge at X=5.501
  included pixel (5,5); X=5.503 excluded it. A horizontal edge showed the
  same threshold. The observed edge transition is consistent with rounding
  to 1/256 pixel, despite `GL_SUBPIXEL_BITS` reporting only four bits.
  A separate RGBA32F readback on an eight-pixel strip with U=0..8
  measured U=1 at X=6.5 for left edges 5.499 through 5.501, then
  U=0.99609375 for left edges 5.502 through 5.505. Use the same snapped
  positions for coverage, depth, color and texture interpolation.
- For a varying nearest coordinate, a Mac GL 4.1 `textureProj` probe used
  eight repeating columns numbered 0–7, Z=1.923077f32, U=0..1 over eight
  pixels and GL_NEAREST. Starting at X=4.5 and 36.5 both returned 7,0..6;
  X=19.5 returned 0..7. Float readback of the projected varying showed a
  32-pixel period. The constant-depth model rounds the projected tile origin
  to f32 and truncates the local plane evaluation toward zero. This models
  the measured seam behavior, not a guarantee of all GPU rounding modes.
- The Mac pilot bound linear RGB565 textures with 2× anisotropy. A
  32×32 synthetic texture with black center and full red neighbors, read
  back in RGBA32F, gave red 0, 0.0782, 0.1874 and 0.5 as the horizontal
  footprint grew from 1 to 1.25, 1.5 and 2 texels per pixel. With both
  screen derivatives parallel to U and each 1.5 texels long, the implicit
  sampler reached 0.5 rather than 0.1874. The linear path
  estimates the major axis from the two derivatives and their diagonals,
  then averages two packed bilinear samples. Diagonal scale (11/16)
  and the capped tap scale are approximations,
  not a claim of exact GPU behavior. Sweeping the short component of a
  single (3, y) gradient from 0 through 1.5 to 3 yielded effective major
  lengths near 3, 3.27 and 4.25. Two linear segments approximate the
  measured length within each octant. Sweeping the angle below two texels
  gave normalized coefficients (1, 12/64) and (49/64, 42/64).
- Varying the ramp center in 1/65536-texel increments resolves subtexel
  changes in tap spacing. Slopes 1.125, 1.5, 1.75, 2.125 and 4.25 yielded
  offsets 8.71875, 48.375, 84.4375, 129.625 and 129.625 in 1/256 texel
  units. Below saturation the model uses quarter-interval linear estimates
  of log2 and exp2. A sweep from one to two texels in 1/4096 steps
  distinguishes separate quarter-interval origins and slopes for exp2
  from shared endpoints. Round the resulting aspect increment to 12
  fractional bits before reducing it to the tap scale. Above saturation the
  measured reciprocal transitions follow 64 logarithmic steps per octave.
  These are approximations, especially when both axes minify.
- The projection in `rend/transform_matrix.cpp` maps the viewport to NDC.
  Keep the f32 intermediate before converting back to window coordinates
  and snapping. In a 640-wide viewport the float immediately below
  31.951171875 maps back to the halfway point, rounding to 31.953125
  instead of 31.94921875. The model uses the TA surface dimensions.
- On a 32×32 RGBA4444 chain with red increasing by 3/15 per level, Mac
  GL implicit texture projection returned effective levels 0.320 for
  gradients (1.25,0)/(0,1.25) and (2.5,0)/(0,0), and 1.0 for (2,0)/(0,2).
  The pilot used GL_LINEAR_MIPMAP_LINEAR with 2× anisotropy and zero
  bias. Alternating black and white levels revealed blend weights of
  82/256, 80/256 and 82/256 at horizontal slopes 1.25, 1.75 and 2 with
  vertical slope fixed at 1.25. Estimate the log of the texel area and
  the log of the major length separately before subtracting to obtain
  the minor extent. Clamp it to at least half the major length and use
  the unrounded aspect for tap separation. Moving only the fourth quad
  corner vertically by ±0.125 texel at slopes 1.75 and 1.25 changed the
  level weight from 80/256 to 98/256 and 62/256 respectively, as for a
  ±0.0625 change in the vertical slope. Use half the absolute cross product
  of the diagonals for the area. A capped horizontal sweep from 2 to 4
  in 1/2048 steps matched all 4,096 weights when truncating the input
  mantissa to 12 bits and using 13 fractional bits for the log table.
  A second sweep with both axes varying distinguishes truncation of
  each diagonal component before multiplication from truncation of
  only the resulting area. Apply the bias from
  `rend/TexCache.cpp` before interpolating two adjacent levels. As in
  `rend/gles/gldraw.cpp`, punch-through and nearest filtering do not
  blend mip levels.
- The Mac GL fragment-depth shader can group blended strip triangles
  into one derivative quad. A 5×5 square at (0.1, 0.1) sampled a black
  RGB565 column surrounded by white. With U constant on the first triangle
  and advanced by nine texels at the last vertex, pixel (2, 2) returned
  0.503910 red with source-alpha blending. Replacement blending, duplicate
  vertices with distinct indices, or separate draws returned zero. Moving
  U by 5–12 texels reproduced the ramp from the projected diagonal.
  Independent corners distinguish it from the sum of two edge gradients:
  with the first three positions fixed at the black center and the fourth
  shifted two texels, the sampler returned 33/256 to 8-bit precision.
  Moving only the fourth corner did not change an axis-dominated sample.
  Model this for fully covered quads spanning adjacent strip triangles in
  both submission and tile draw order. Prepending an independent right
  triangle with 1.5-pixel legs at (4, 1) suppressed sharing even at (2, 2);
  at (7, 1) it did not. Track occupied samples per tile within compatible
  draws (see `hw/pvr/ta_ctx.h` and `ta_util.cpp`) and start a new group
  on overlap. This is not a general model of GPU
  primitive grouping. Checkpoint v6 stores the strip connection on each
  triangle and the parser's continuation flag between vertices. Earlier
  checkpoint layouts are rejected; persistent A1 storage is unchanged.
- The GL3 vertex shader projects Gouraud colors by reciprocal W. The fragment
  shader divides by that depth and modulates with the texture. Diagnostic
  shader readback showed the compiled product one float step above the raw
  sample for white at Z=0.1 and the midpoint between 12/15 and 13/15. Keeping
  the projected color through multiplication reproduces 213 instead of 212
  in RGBA8. For varying depth, evaluate the four projected base channels
  and depth on tile planes before division. Flat colors and replacement
  texels are not projected.

`framebuffer.rs` intersects region bounds with the framebuffer clip, scales
display writes, packs guest formats and distinguishes the narrow framebuffer
bus from bit-24 wide render-to-texture (RTT). Rasterization samples memory at
STARTRENDER, then keeps a private latched target. A matched render takes
`min(450000 + 100 * submitted_bytes, 1500000)` cycles; a missing context
schedules a 4096-cycle completion without a write. The pending target becomes
visible at completion before its interrupt is returned. A later render reads
those bytes directly, so feedback also observes CPU modifications and does
not depend on a host texture cache.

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

## Remaining limits

- A software coverage and shading model, not bit-exact ISP precision, GPU
  derivatives, stencil behavior or a pinned hardware renderer. Quad-based
  LOD, two-pass filter weighting, ordered dithering and modifier inclusion /
  exclusion are approximations. Complex overlapping or nested volumes and
  per-pixel translucent ordering need image comparisons. The display scaler
  caps generated rows at 512. Scanout does not model analog overscan, beam-
  synchronous tearing, lightgun triggers or frontend presentation/repeats.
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
