// Show a picture whose rows are top first, in a frame whose rows are not.

struct Sizes { source: vec2u, shown: vec2u }

@group(0) @binding(0) var<uniform> sizes: Sizes;
@group(0) @binding(1) var pixels: texture_2d<f32>;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    // One triangle that covers the target.
    return vec4f(f32(i & 1u) * 4.0 - 1.0, f32(i >> 1u) * 4.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
    let from_top = vec2u(u32(at.x), sizes.shown.y - 1u - u32(at.y));
    let p = from_top * sizes.source / sizes.shown;
    return vec4f(textureLoad(pixels, p, 0).zyx, 1.0);
}
