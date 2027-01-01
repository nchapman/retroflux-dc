// PowerVR2 shading that does not depend on how a device gets its textures.
// Whoever includes this has a `fog_pair` and a `gouraud`.

struct Globals {
    size: vec2f,
    tiles: u32,        // per row, for volume bins
    alpha_ref: u32,
    fog_color: vec4f,
    fog_offset: vec4f,
    clamp_min: vec4f,
    clamp_max: vec4f,
    fog_density: f32,
    shadow_scale: f32,
    palette_format: u32,
    stride: u32,
    clip: vec4f,       // left, top, right and bottom, for what has none itself
}
// Edge planes hold the same coefficients for both triangles that share an
// edge, so a pixel is always inside exactly one of them.
struct Volume { edge: array<vec4f, 3>, depth: vec4f }


@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(3) var<storage, read> volumes: array<Volume>;
@group(0) @binding(4) var<storage, read> bins: array<u32>;

const NO_BINS = 0xffffffffu;
const INCLUDE = 0xfffffffeu;
const EXCLUDE = 0xffffffffu;
// A power of two keeps every reciprocal depth, and their order, exact.
const DEPTH_SCALE = 1.0 / 17179869184.0;

struct In {
    @location(0) pos: vec3f,
    @location(1) uv0: vec2f,
    @location(2) uv1: vec2f,
    @location(3) color0: vec4f,
    @location(4) offset0: vec4f,
    @location(5) color1: vec4f,
    @location(6) offset1: vec4f,
    @location(7) material: u32,
}
// Attributes are multiplied by reciprocal depth and vary linearly on screen.
struct Varying {
    // Later passes compare for equal depth, possibly in another pipeline.
    @invariant @builtin(position) pos: vec4f,
    @location(0) uv: vec4f,
    @location(1) color0: vec4f,
    @location(2) offset0: vec4f,
    @location(3) color1: vec4f,
    @location(4) offset1: vec4f,
    @location(5) z: f32,
    @location(6) @interpolate(flat) material: u32,
}

@vertex
fn vertex(v: In) -> Varying {
    let z = v.pos.z;
    // Flat colors are the same at every vertex, and stay exact unscaled.
    let k = select(1.0, z, gouraud(v.material));
    let ndc = v.pos.xy * 2.0 / g.size - 1.0;
    // Beyond 1 it would be clipped, but nothing is too near to be seen.
    return Varying(
        vec4f(ndc.x, -ndc.y, min(z * DEPTH_SCALE, 1.0), 1.0),
        vec4f(v.uv0, v.uv1) * z,
        v.color0 * k, v.offset0 * k, v.color1 * k, v.offset1 * k,
        z, v.material);
}

// `z` is already 1/W, which shrinks with distance along with the table index.
fn fog(z: f32) -> f32 {
    let arg = clamp(g.fog_density * z, 1.0, 255.9999);
    // Not every device checks indices, and depths this large can overflow.
    let exponent = min((bitcast<u32>(arg) >> 23u) - 127u, 7u);
    let m = arg * 16.0 / f32(1u << exponent) - 16.0;
    let pair = fog_pair(16u * exponent + min(u32(m), 15u));
    return mix(f32(pair >> 8u & 255u), f32(pair & 255u), fract(m)) / 255.0;
}

fn in_shadow(list: u32, pos: vec2f, z: f32) -> bool {
    if list == NO_BINS { return false; }
    let tile = vec2u(pos) / 32u;
    let cell = list + tile.y * g.tiles + tile.x;
    var parity = false;
    var shadow = false;
    for (var i = bins[cell]; i < bins[cell + 1u]; i++) {
        let n = bins[i];
        if n >= INCLUDE {
            if n == INCLUDE { shadow |= parity; } else { shadow &= !parity; }
            parity = false;
            continue;
        }
        let v = volumes[n];
        let p = vec3f(pos, 1.0);
        let inside = vec3<bool>(
            (dot(v.edge[0].xyz, p) >= 0.0) == (v.edge[0].w > 0.0),
            (dot(v.edge[1].xyz, p) >= 0.0) == (v.edge[1].w > 0.0),
            (dot(v.edge[2].xyz, p) >= 0.0) == (v.edge[2].w > 0.0));
        if all(inside) && dot(v.depth.xyz, p) > z {
            parity = v.depth.w > 0.0 || !parity;
        }
    }
    // Faces of a volume that never closed count for nothing.
    return shadow;
}

// The user clip rectangle, in tiles, removes this pixel, or the one for all
// does. Like Flycast, this has the former replace the latter if it keeps what
// is inside, and ignores it if it covers everything.
fn clipped(pcw: u32, corners: u32, pos: vec2f) -> bool {
    let outside = any(pos < g.clip.xy) || any(pos >= g.clip.zw);
    let mode = pcw >> 16u & 3u;
    if mode < 2u { return outside; }
    let tile = vec2u(pos) / 32u;
    let clip = vec4u(corners, corners >> 8u, corners >> 16u, corners >> 24u) & vec4u(255u);
    if all(clip.xy == vec2u()) && all(vec2f(clip.zw + 1u) * 32.0 >= g.size) { return outside; }
    let inside = all(tile >= clip.xy) && all(tile <= clip.zw);
    if mode == 2u { return !inside; }
    return inside || outside;
}

// Whether the alpha test drops a punch through pixel of this shaded alpha.
// An alpha halfway to the reference depends on the last bit. Apple's compiler
// has Flycast's shader divide the texel by the depth, not the product, so do
// that where nothing but the texel changes the alpha.
fn punched_out(pcw: u32, tsp: u32, tcw: u32, base: f32, texel: f32, scale: f32, shaded: f32) -> bool {
    let modulated = (pcw & 8u) != 0u && (tsp >> 6u & 3u) == 3u && (tcw >> 27u & 7u) != 4u;
    // Its own alpha and the texel's, without a clamp or fog in place of a color.
    let plain = (tsp >> 19u & 7u) == 2u && (tsp >> 22u & 3u) != 3u;
    // Kept whole: split up, the compiler no longer rounds it the same way.
    if modulated && plain {
        return floor(base * (texel / scale) * 255.0 + 0.5) < f32(g.alpha_ref);
    }
    return floor(shaded * 255.0 + 0.5) < f32(g.alpha_ref);
}

// Combine a base and offset color with what the texture has there, if any. The
// base is still multiplied by `scale`. Flycast's shader divides it first, but
// Apple's compiler has the texture modulate it before that, which rounds
// differently.
fn shade(pcw: u32, tsp: u32, tcw: u32, punch: bool, base: vec4f, offset: vec4f, texel: vec4f, z: f32, scale: f32) -> vec4f {
    var scaled = base;
    var over = scale;
    var t = texel;
    if (tsp & (1u << 20u)) == 0u { scaled.a = over; }
    let fogging = tsp >> 22u & 3u;
    if fogging == 3u {
        scaled = vec4f(g.fog_color.rgb, fog(z));
        over = 1.0;
    }
    var c = scaled / over;
    let textured = (pcw & 8u) != 0u;
    let bump = (tcw >> 27u & 7u) == 4u;
    let offsets = (pcw & 4u) != 0u && !bump;
    if textured {
        if bump {
            let s = 1.5707964 * (16.0 * t.a + t.r) / 17.0;
            let r = 6.2831855 * ((16.0 * t.g + t.b) / 17.0 - offset.b);
            t = vec4f(1.0, 1.0, 1.0, clamp(offset.a + offset.r * sin(s) + offset.g * cos(s) * cos(r), 0.0, 1.0));
        } else if (tsp & (1u << 19u)) != 0u {
            t.a = 1.0;
        }
        switch tsp >> 6u & 3u {
            case 0u: { c = t; }
            case 1u: { c = vec4f(scaled.rgb * t.rgb / over, t.a); }
            case 2u: { c = vec4f(mix(c.rgb, t.rgb, t.a), c.a); }
            default: { c = scaled * t / over; }
        }
        if offsets { c = vec4f(c.rgb + offset.rgb, c.a); }
    }
    if (tsp & (1u << 21u)) != 0u { c = min(max(c, g.clamp_min), g.clamp_max); }
    if fogging == 0u { c = vec4f(mix(c.rgb, g.fog_color.rgb, fog(z)), c.a); }
    if fogging == 1u && offsets { c = vec4f(mix(c.rgb, g.fog_offset.rgb, offset.a), c.a); }
    if textured && (tcw >> 31u) != 0u && (tsp & 0x4000u) != 0u && !punch {
        // The two passes of guest trilinear filtering.
        let k = f32(tsp >> 8u & 3u) * 0.25;
        c *= select(k, 1.0 - k, (tsp & 0x2000u) == 0u);
    }
    return c;
}
