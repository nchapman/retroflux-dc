# Opt-in CLX2 compute replay

`hardware` adds wgpu and pollster. Building it does **not** change the default
renderer. `Dreamcast::enable_hardware()` requests a headless physical adapter
and creates a private device, queue, pipeline and reusable buffers. An explicit
request returns an error if setup fails. `hardware_draws()` counts successful
GPU surface readbacks, not triangles, scanouts or software fallbacks. These
calls delegate to `Pvr`. No window, platform handles or unsafe Rust are needed.

## Where the GPU fits

1. At STARTRENDER the existing [PVR](pvr.md) follows guest TA context links,
   decodes the background, culls and stably orders primitives. Software and
   compute use the same clip and depth policy. `src/pvr/raster/hardware.rs`
   checks the **entire** pass before submitting it and emits packed triangle
   records and ordered index ranges per 32×32 tile. Unsupported jobs run the
   normal software renderer. There is no output comparison or correction in
   production.
2. `src/pvr/raster/tile.wgsl` dispatches 8×8 workgroups. One invocation owns
   a pixel, evaluates top-left edge coverage in either winding, performs ISP
   reciprocal-depth comparisons and writes, interpolates texture coordinates,
   fetches wide-bus RGB565 texels, applies punch-through and blends in list
   order. Sorted translucent geometry uses greater-or-equal without Z writes.
   The full 8 MiB guest VRAM image is uploaded on each textured job: prior RTT
   writes, CPU edits and address wrapping are visible without texture caching.
3. The same submission copies the packed ARGB storage buffer to staging.
   Synchronous mapping yields consecutive words with no image row padding.
   The host resolves scaling and clip as usual. Neither the output buffer nor
   the mapping is guest memory. Only `Pvr::advance` commits the latched surface
   on the original deadline, before the render-complete IRQ. `scanout` still
   reads actual VRAM, including guest pitch, format and later CPU stores. The
   frontend does not present a separate GPU approximation.
4. The pending surface is normal portable guest state. Adapter selection,
   resources, staging and draw count are not serialized. Clone, board reset and
   state load preserve the local preference but drop caches and reset counters;
   the next render can recreate them. Calling `enable_hardware()` again also
   replaces the context. Guest TA parser SOFTRESET does not reset the board.
   A reported device/submission/map failure disables the context and falls back
   to software; explicit enable can retry.

## Exact subset and limits

- One pass, up to 256 surviving triangles including background and 32,768
  tile references. Opaque, punch and translucent lists; flat unmodified byte
  colors, replace, source-alpha/inverse-source-alpha and zero/zero blends.
  Integer source-over rounds by adding 127 before dividing by 255; the odd
  denominator rules out halfway ties. Zero/zero can ignore shade when there
  is no punch test. No secondary accumulation or modifier volumes.
- Integral screen coordinates in −512…2048 keep edge arithmetic exact at
  pixel centers. Constant positive normal Z has the same ordering as its
  unsigned IEEE bits. Texture support is nearest planar RGB565 decal, repeat,
  optional pitch. Textured triangles require power-of-two area and Z (Z in
  1e−20…1e20), UVs on integral texel boundaries within [0,1], and twice the
  area times each texel coordinate ≤ 2²⁴. This keeps the software interpolants
  dyadic and exactly representable; integer division gives the same texel.
- Varying Z, filtered, paletted or twiddled textures, multipass rendering and
  other unsupported states stay in software. This is not a general speedup:
  full uploads and synchronous waits are intentional. No zero-copy, GPU-side
  presentation or claims about untested drivers, device loss or gameplay.

## Reproduce

```sh
cargo test --locked --lib pvr::
cargo test --release --locked --features hardware --lib pvr:: -- --include-ignored --nocapture --test-threads=1
bash src/pvr/probe.sh
```

The four physical-GPU tests in `src/pvr/tests/hardware.rs` are ignored by
ordinary CI, not skipped on adapter failure when explicitly run. They submit
original FIFO packets on separate software and compute machines and assert GPU
counts. Comparisons cover serialized pending pixels and timing, full VRAM
before and after the completion edge, active scanout and repeats. Cases include
all eight depth modes against less/equal/greater, a reversed textured triangle
with on-edge samples, an asymmetric coordinate pattern, padded wide RTT and
narrow display strides, CPU texture edits, two translucent orders, tile clip,
punch rejection, resized targets, unsupported-filter fallback, clone, in-flight
restore, reset and explicit context replacement. A separate adapter-free test
checks preflight precision and index capacity boundaries.

Release run on arm64 macOS 27.0.1 (26A434), Apple M4 Max, Metal `IntegratedGpu`,
AGXG16X and AGXMetalG16X 360.34.5, IOGPUFamily 162.11, Rust 1.99.0,
wgpu 31.0.1, pollster 0.4.0. Root Cargo.lock SHA-256
`13e03041db6256ba498f74551cdfd82c7212aa8ab4bf11cc1b34c8b204af5311`.
32 PVR tests passed including the four Metal tests, zero failures; 27 passed
without the feature. Ten repeated 640×480 readbacks of a completed draw averaged
243.72 µs wall time in one run. Each includes encoding and submitting the copy,
mapping, waiting, CPU unpack and unmap; excludes render, comparison, guest
execution and scanout. This is latency, not pipelined throughput.

The [standalone experiment](gpu-probe.md) informed the host boundary. The
compute rasterizer is original. For source guidance see [PVR notices](pvr.md#source-and-notices):
Flycast `6c97987589022eb883dcdc02c02ed69f1c44d247`, flyinghead and contributors,
derived from Reicast, GPL v2; `core/rend/sorter.cpp` carries the Reicast
GPL-2.0-or-later notice. Also reviewed `core/hw/pvr/{pvr_regs,Renderer_if}.cpp`
and `core/rend/gles/gldraw.cpp` for submission, synchronization and depth/blend
policy. The existing Flycast subsystem probe matched 40 records twice; it
checks the machine contract, **not** the new shader. The shader oracle here is
the Rust software renderer, not Flycast GPU output or frontend replay parity.
