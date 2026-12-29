// Put a picture where the CPU can read it, in rows. The device keeps it in a
// layout of its own, and drivers have the CPU take that apart.

@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> rows: array<vec4u>;

// The width is a multiple of 32.
@compute @workgroup_size(4, 16)
fn main(@builtin(global_invocation_id) id: vec3u) {
    var four: vec4u;
    for (var i = 0u; i < 4u; i++) {
        four[i] = pack4x8unorm(textureLoad(picture, vec2u(id.x * 4u + i, id.y), 0).zyxw);
    }
    rows[id.y * textureDimensions(picture).x / 4u + id.x] = four;
}
