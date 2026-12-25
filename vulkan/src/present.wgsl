// Show a picture whose rows are 0xffRRGGBB words, top first.

struct Sizes { source: vec2u, shown: vec2u }

@group(0) @binding(0) var<storage, read> pixels: array<u32>;
var<immediate> sizes: Sizes;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    // One triangle that covers the target.
    return vec4f(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
    let p = vec2u(at.xy) * sizes.source / sizes.shown;
    return vec4f(unpack4x8unorm(pixels[p.y * sizes.source.x + p.x]).zyx, 1.0);
}
