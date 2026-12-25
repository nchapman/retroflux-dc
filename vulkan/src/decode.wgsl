
// Decode textures into rows of raw texels, a word each.

struct Item {
    tsp: u32,
    tcw: u32,
    stride: u32,
    lod: u32,
    first: u32, // texel of the level
    at: u32,    // where the level goes
}

@group(0) @binding(0) var<storage, read> ram: array<u32>;
@group(0) @binding(1) var<storage, read> items: array<Item>;
@group(0) @binding(2) var<storage, read_write> texels: array<u32>;

// No Vulkan device has a smaller limit.
const LANES = 128u;
const PER_ITEM = 1024u;

@compute @workgroup_size(LANES)
fn decode(@builtin(workgroup_id) group: vec3u, @builtin(local_invocation_index) lane: u32) {
    let item = items[group.x];
    let t = level(item.tsp, item.tcw, item.stride, item.lod);
    let end = min(item.first + PER_ITEM, t.size.x * t.size.y);
    for (var i = item.first + lane; i < end; i += LANES) {
        texels[item.at + i] = raw(t, vec2u(i % t.size.x, i / t.size.x));
    }
}
