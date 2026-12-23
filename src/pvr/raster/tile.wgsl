// Each invocation owns one pixel. No atomics, sampling derivatives, floating
// point contraction or reliance on inter-workgroup ordering.
struct Triangle {
    a: vec4i, b: vec4i, c: vec4i, // x, y, u, v (integer texel units)
    z: u32, color: u32, control: u32, blend: u32,
    base: u32, width: u32, height: u32, pitch: u32,
}
@group(0) @binding(0) var<storage, read> triangles: array<Triangle>;
@group(0) @binding(1) var<storage, read> bins: array<u32>;
@group(0) @binding(2) var<storage, read> ram: array<u32>;
@group(0) @binding(3) var<storage, read_write> pixels: array<u32>;

fn edge(a: vec2i, b: vec2i, p: vec2i) -> i32 {
    let d = b - a;
    let q = p - 2*a;
    return d.x*q.y - d.y*q.x;
}
fn inside(a: vec2i, b: vec2i, e: i32) -> bool {
    return e > 0 || (e == 0 && (a.y > b.y || (a.y == b.y && a.x < b.x)));
}
fn depth(mode: u32, z: u32, old: u32) -> bool {
    // ISP modes form a bit mask for less, equal and greater. Positive normal
    // reciprocal depths have the same ordering as their unsigned bit patterns.
    let bit = select(select(4u, 1u, z < old), 2u, z == old);
    return (mode & bit) != 0u;
}
fn rgb565(t: Triangle, uv: vec2u) -> u32 {
    let i = (t.base + (uv.y % t.height)*t.pitch + uv.x % t.width) & 0x3fffffu;
    let c = (ram[i / 2u] >> (16u * (i & 1u))) & 65535u;
    let r = c >> 11u;
    let g = (c >> 5u) & 63u;
    let b = c & 31u;
    // Quantize normalized channels only at the RGBA8 target.
    return 0xff000000u | (((r * 255u + 15u) / 31u) << 16u) |
        (((g * 255u + 31u) / 63u) << 8u) | ((b * 255u + 15u) / 31u);
}
fn blend(src: u32, dst: u32, mode: u32) -> u32 {
    if mode == 0u { return 0u; }
    if mode == 8u { return src; }
    // Source alpha / inverse source alpha. Denominator 255 has no half ties.
    let shifts = vec4u(0,8,16,24);
    let s = (vec4u(src) >> shifts) & vec4u(255);
    let d = (vec4u(dst) >> shifts) & vec4u(255);
    let c = (s*s.w + d*(255u-s.w) + vec4u(127)) / 255u;
    return c.x | (c.y << 8u) | (c.z << 16u) | (c.w << 24u);
}
@compute @workgroup_size(8,8)
fn main(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let width = groups.x * 8u;
    let tile = (id.y / 32u) * (width / 32u) + id.x / 32u;
    let p = vec2i(id.xy)*2 + vec2i(1);
    var color = 0u;
    var z = 0u;
    for (var i = bins[tile]; i < bins[tile+1u]; i++) {
        let t = triangles[bins[i]];
        if !depth(t.control, t.z, z) { continue; }
        let a = t.a;
        let reverse = edge(a.xy, t.b.xy, 2*t.c.xy) < 0;
        let b = select(t.b, t.c, reverse);
        let c = select(t.c, t.b, reverse);
        let u = edge(b.xy,c.xy,p);
        let v = edge(c.xy,a.xy,p);
        let w = edge(a.xy,b.xy,p);
        if !inside(b.xy,c.xy,u) || !inside(c.xy,a.xy,v) || !inside(a.xy,b.xy,w) { continue; }
        var src = t.color;
        if (t.control & 16u) != 0u {
            let uv = (u*a.zw + v*b.zw + w*c.zw) / (u+v+w);
            src = rgb565(t, vec2u(uv));
        }
        if (t.control & 32u) != 0u {
            if (src >> 24u) < (t.control >> 8u) { continue; }
            src |= 0xff000000u;
        }
        color = blend(src, color, t.blend);
        if (t.control & 8u) != 0u { z = t.z; }
    }
    pixels[id.y * width + id.x] = color;
}
