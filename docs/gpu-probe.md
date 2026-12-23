# Offscreen GPU probe

This is the standalone host-side experiment for [hardware step 1](../PLAN.md#hardware-rendering-dc-first-psx-second).
It uses original Rust and WGSL, no Flycast code or inputs, window, ROM or
frontend. The package forbids unsafe Rust in its own code. Its workspace and
lockfile are separate; the parent build and `mise run check` do not run it.

```sh
cd tools/gpu-probe
cargo fmt --check
cargo clippy --release --locked --all-targets -- -D warnings
cargo test --release --locked -- --include-ignored
cargo run --release --locked
```

The hardware test runs the same lifecycle as the binary. Omit
`-- --include-ignored` for just the CPU packing test. The native build enables
Metal and Vulkan, not a browser or software renderer. The probe requests a
headless adapter and requires wgpu to classify it as integrated or discrete;
an unavailable or unsuitable adapter is an error, not a passing comparison.

## What is checked

- Draw an asymmetric RGB coordinate pattern at depth 0.75 and a right
  triangle at 0.25 using interpolated, tiled coordinates into four distinct
  RGBA texels. A subsequent frame adds a full-screen translucent layer at
  0.5. `Less` must reject it over the triangle and source-over must blend it
  over the pattern. Alpha 85/255 and multiples of three avoid rounding ties.
- A second render pass nearest-samples that color attachment into a separate
  output texture. Only this output is read. This tests render-to-texture use
  across passes, not simultaneous read/write aliasing or guest VRAM feedback.
- Compare every pixel to a CPU integer expectation at pixel centers. The two
  sizes avoid centers on the diagonal and on UV boundaries. Check opacity,
  top-left origin, channel order and row starts without tolerance. Report the
  first differing coordinate. Reuse staging across changed content, copy the
  same image again without drawing, then render and check ten more times.
- Resize 316×238 → 640×480 → 316×238 on the same device. The small surface
  uses a 1,280-byte staging pitch for 1,264 visible bytes; the large one uses
  2,560 for both. Compare the restored small image to the original. Drop all
  GPU objects, create a fresh instance, adapter, device, queue and caches,
  repeat the sequence and compare across contexts.

## Readback boundary

`tools/gpu-probe/src/lib.rs` has no scene or emulator dependency. Bind
`Readback::new(&device, &queue, &output)` to the rendering device and its
single-layer, single-sample `Rgba8Unorm` 2D texture with `COPY_SRC`. Submit the
render first, then call `capture()` on that same queue. It waits for a mapped
copy, removes 256-byte row alignment, packs opaque `0xffRRGGBB` words and
unmaps. The returned `&Frame` borrows reusable CPU storage until the next
capture. Clone only to retain an independent image. Rebuild the readback on
resize, reset, restore or device replacement; keep GPU objects and presentation
caches out of machine state.

For parent integration, `size()` and `pixels()` match the top-down PVR
scanout layout. `rows::<W,H>()` checks both dimensions and borrows the same
words as `&[[u32; W]; H]` for SDK `Pixels::Xrgb8888`. Supply one captured
image through that software presentation path to Lab and libretro, with
`4 * W` bytes per row, never the staging pitch. On a repeat, retain the last
image or use the frontend repeat mechanism. The probe checks both views share
storage; it does **not** link the SDK, change the parent's video mode, run
Lab/libretro, or test their repeat callbacks. Those need integration tests.

## Measured configuration and limits

Release run: Rust 1.99.0, wgpu 31.0.1, pollster 0.4.0, arm64 macOS 27.0.1
(build 26A434), Apple M4 Max, `IntegratedGpu`, Metal backend. System Profiler
reports Metal 4 support. wgpu reports vendor/device IDs 0/0 and empty driver
and driver-info strings. Separately, `kmutil showloaded` reported
`com.apple.AGXG16X` 360.34.5 and `com.apple.iokit.IOGPUFamily` 162.11;
the installed AGXMetalG16X bundle version was 360.34.5. Probe `Cargo.lock`
SHA-256: `899852e10130e77b606f0847a09e8c072b9d2c099d4d64bae14e40fd99f57a3a`.

All 78 captures matched (13 per size visit × 3 visits × 2 contexts), zero
differences. One run's arithmetic means in microseconds, ten measured
composite draws per row, excluding initialization, warm-up and comparison:

| Context | Size | Render | Transfer |
| --- | --- | ---: | ---: |
| 1 | 316×238 | 225.970 | 209.054 |
| 1 | 640×480 | 217.283 | 325.279 |
| 1 | 316×238 | 204.333 | 195.712 |
| 2 | 316×238 | 209.512 | 198.229 |
| 2 | 640×480 | 218.746 | 325.704 |
| 2 | 316×238 | 201.587 | 186.737 |

These are host wall times, not GPU timestamps. Render includes encoding,
submission and a completion wait **before** transfer timing starts. Transfer
includes encoding the copy, submission, mapping, waiting, CPU packing and
unmapping. There is no guest execution. Serialized waits measure synchronous
latency, not pipelined throughput. Vulkan, other drivers, involuntary device
loss, actual save/restore, DC tile lists, translucent sorting, guest-visible
VRAM, zero-copy export and gameplay parity remain untested.
