// Show a picture whose rows are 0x..RRGGBB words, top first, in a frame whose
// rows are not. It may have been cut off and moved, which leaves a border.

// The frame has another size than the picture. Mobile GPUs take longer over the
// divisions than over everything else.
override STRETCHED: bool = true;

struct Sizes { source: vec2u, shown: vec2u, offset: vec2i, border: u32, clip: vec4u }

@group(0) @binding(0) var<uniform> sizes: Sizes;
@group(0) @binding(1) var<storage, read> pixels: array<u32>;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    // One triangle that covers the target.
    return vec4f(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
    var from_top = vec2u(u32(at.x), sizes.shown.y - 1u - u32(at.y));
    if STRETCHED { from_top = from_top * sizes.source / sizes.shown; }
    // What is left of the picture or above it becomes a large number.
    let p = vec2u(vec2i(from_top) - sizes.offset);
    var color = sizes.border;
    if all(p < sizes.source) && all(p >= sizes.clip.xy) && all(p < sizes.clip.zw) {
        color = pixels[p.y * sizes.source.x + p.x];
    }
    return vec4f(unpack4x8unorm(color).zyx, 1.0);
}
