// PowerVR2 shading. Triangles arrive in draw order with a flat index to their
// material, so a draw only breaks where fixed-function state changes.
// It also breaks where other textures are bound.

struct Material {
    pcw: u32,
    tsp0: u32, tcw0: u32,
    tsp1: u32, tcw1: u32,
    clip: u32,
    bins: u32,
    // List, which side of a shadow to draw, and what only matters to who binds
    // the textures.
    flags: u32,
}
@group(2) @binding(0) var texture0: texture_2d<f32>;
@group(2) @binding(1) var texture1: texture_2d<f32>;
@group(2) @binding(2) var sampler0: sampler;
@group(2) @binding(3) var sampler1: sampler;
@group(0) @binding(1) var<storage, read> tables: array<u32>;
@group(0) @binding(2) var<storage, read> materials: array<Material>;
@group(1) @binding(0) var accumulation: texture_2d<f32>;

// Fixed per pipeline, so that a plain opaque draw does no more than it has to.
override REJECTS: bool = false;
override SHADOWED: bool = false;
override TWO_VOLUME: bool = false;
override SECONDARY: bool = false;
// How to blend with what `accumulation` then holds, as in the top byte of the
// TSP word, or one of these.
override BLEND: u32 = 256u;
const BY_DEVICE = 256u;
const ONLY_ROUND = 257u;

const PALETTE = 128u;

fn gouraud(material: u32) -> bool { return (materials[material].pcw & 2u) != 0u; }

fn fog_pair(i: u32) -> u32 { return tables[i]; }

// The color of a palette number that was sampled. Flycast widens these to 8 bits
// a channel by repeating their own.
fn color(tcw: u32, number: f32) -> vec4f {
    let bank = tcw >> 17u & select(0x300u, 0x3f0u, (tcw >> 27u & 7u) == 5u);
    let c = tables[PALETTE + ((bank + u32(number * 255.0 + 0.5)) & 1023u)];
    let one = vec4u(c);
    var parts: vec4u;
    switch g.palette_format {
        case 1u: { parts = vec4u((one.rgb >> vec3u(11u, 5u, 0u) & vec3u(31u, 63u, 31u)) * vec3u(33u, 65u, 33u) >> vec3u(2u, 4u, 2u), 255u); }
        case 2u: { parts = (one >> vec4u(8u, 4u, 0u, 12u) & vec4u(15u)) * 17u; }
        case 3u: { parts = one >> vec4u(16u, 8u, 0u, 24u) & vec4u(255u); }
        default: { parts = vec4u((one.rgb >> vec3u(10u, 5u, 0u) & vec3u(31u)) * 33u >> vec3u(2u), (c >> 15u & 1u) * 255u); }
    }
    return unpack4x8unorm(parts.x | parts.y << 8u | parts.z << 16u | parts.w << 24u);
}

// Some palettes are looked up here, where Flycast does that in its shader too.
fn numbered(tsp: u32, tcw: u32) -> bool {
    let format = tcw >> 27u & 7u;
    return (format == 5u || format == 6u) && (tcw >> 30u) == 0u && (tsp & 0x4000u) == 0u;
}

// Samples and weighs as Flycast's `palettePixelBilinear` does.
fn looked_up(tsp: u32, tcw: u32, uv: vec2f) -> vec4f {
    if (tsp & 0x2000u) == 0u {
        return color(tcw, textureSampleLevel(texture0, sampler0, uv, 0.0).r);
    }
    let size = vec2f(textureDimensions(texture0));
    let at = uv * size - 0.5;
    let first = floor(at);
    let part = at - first;
    // Gather at the corner that the four texels share, where no rounding can
    // pick others.
    let n = textureGather(0, texture0, sampler0, (first + 1.0) / size);
    let above = mix(color(tcw, n.w), color(tcw, n.z), part.x);
    let below = mix(color(tcw, n.x), color(tcw, n.y), part.x);
    return mix(above, below, part.y);
}

// Like Flycast, only for what has smaller levels. Else a bias would still spread
// the samples of an anisotropic filter.
fn bias(tsp: u32, tcw: u32) -> f32 {
    let planar = (tcw >> 26u & 1u) != 0u && (tcw >> 30u) != 3u;
    if (tcw >> 31u) == 0u || planar { return 0.0; }
    switch tsp >> 8u & 15u {
        case 1u: { return -4.0; }
        case 2u: { return -2.0; }
        case 3u: { return -1.0; }
        default: { return 0.0; }
    }
}

// A device may interpolate a little differently if there is more to interpolate,
// so what has one set of parameters passes on no more than Flycast does.
struct Varying {
    // Later passes compare for equal depth, possibly in another pipeline.
    @invariant @builtin(position) pos: vec4f,
    @location(0) uv: vec3f,                     // and the reciprocal depth
    @location(1) color: vec4f,
    @location(2) offset: vec4f,
    // The material, then both colors of the first vertex for flat shading.
    @location(3) @interpolate(flat) whole: vec3u,
}
struct VaryingBoth {
    @invariant @builtin(position) pos: vec4f,
    @location(0) uv: vec3f,
    @location(1) color: vec4f,
    @location(2) offset: vec4f,
    @location(3) @interpolate(flat) whole: vec3u,
    @location(4) uv1: vec2f,
    @location(5) color1: vec4f,
    @location(6) offset1: vec4f,
    @location(7) @interpolate(flat) whole1: vec2u,
}

fn passed_on(v: In) -> Varying {
    let z = v.pos.z;
    return Varying(
        place(v.pos), vec3f(v.uv0 * z, z), v.color0 * z, v.offset0 * z,
        vec3u(v.material, pack4x8unorm(v.color0), pack4x8unorm(v.offset0)));
}

@vertex
fn vertex(v: In) -> Varying { return passed_on(v); }

@vertex
fn vertex_both(v: In) -> VaryingBoth {
    let one = passed_on(v);
    let z = v.pos.z;
    return VaryingBoth(
        one.pos, one.uv, one.color, one.offset, one.whole,
        v.uv1 * z, v.color1 * z, v.offset1 * z,
        vec2u(pack4x8unorm(v.color1), pack4x8unorm(v.offset1)));
}

// One set of parameters at a pixel. Gouraud colors are still multiplied by the
// reciprocal depth, and flat ones never were.
struct Side { uv: vec2f, color: vec4f, offset: vec4f }

fn side(material: u32, uv: vec2f, color: vec4f, offset: vec4f, whole: vec2u) -> Side {
    if gouraud(material) { return Side(uv, color, offset); }
    return Side(uv, unpack4x8unorm(whole.x), unpack4x8unorm(whole.y));
}

struct Pixel {
    @location(0) color: vec4f,
    @builtin(frag_depth) depth: f32,
}

// Flycast's depth. Surfaces that nearly touch are ordered by how this rounds, and
// all that is nearer than it reaches is equally near.
fn log_depth(z: f32) -> f32 {
    return clamp(log2(1.0 + max(100000.0 * z, -0.999999)) / 34.0, 0.0, 1.0);
}

@fragment
fn fragment(in: Varying) -> Pixel {
    let only = side(in.whole.x, in.uv.xy / in.uv.z, in.color, in.offset, in.whole.yz);
    return finished(in.pos.xy, in.uv.z, in.whole.x, only, only);
}

@fragment
fn fragment_both(in: VaryingBoth) -> Pixel {
    let z = in.uv.z;
    let outside = side(in.whole.x, in.uv.xy / z, in.color, in.offset, in.whole.yz);
    let inside = side(in.whole.x, in.uv1 / z, in.color1, in.offset1, in.whole1);
    return finished(in.pos.xy, z, in.whole.x, outside, inside);
}

fn finished(pos: vec2f, z: f32, material: u32, outside: Side, inside: Side) -> Pixel {
    let color = pixel(pos, z, material, outside, inside);
    return Pixel(blended(color, vec2u(pos)), log_depth(z));
}

// Apple's OpenGL driver blends for a 565 target in half floats. It rounds the
// operands, the factors and the first product, but the second only with the sum.
// Devices need not round like that when they blend.
fn blended(color: vec4f, at: vec2u) -> vec4f {
    if BLEND == BY_DEVICE { return color; }
    let s = half(saturate(color));
    if BLEND == ONLY_ROUND { return s; }
    let d = textureLoad(accumulation, at, 0);
    let source = half(s * half(factor(BLEND >> 5u & 7u, s, d, d)));
    let under = d * half(factor(BLEND >> 2u & 7u, s, d, s));
    return saturate(half(source + under));
}

fn factor(n: u32, s: vec4f, d: vec4f, other: vec4f) -> vec4f {
    switch n {
        case 0u: { return vec4f(); }
        case 1u: { return vec4f(1.0); }
        case 2u: { return other; }
        case 3u: { return 1.0 - other; }
        case 4u: { return vec4f(s.a); }
        case 5u: { return vec4f(1.0 - s.a); }
        case 6u: { return vec4f(d.a); }
        default: { return vec4f(1.0 - d.a); }
    }
}

// To the nearest number with 11 significant bits, or the even one of two.
// `pack2x16float` may round down instead.
fn half(c: vec4f) -> vec4f {
    let bits = bitcast<vec4u>(c);
    let even = bits >> vec4u(13u) & vec4u(1u);
    return bitcast<vec4f>((bits + 0xfffu + even) & vec4u(0xffffe000u));
}

fn pixel(pos: vec2f, z: f32, material: u32, outside: Side, inside: Side) -> vec4f {
    let m = materials[material];
    // Take every sample before anything else can branch. All pixels that share
    // derivatives have the same material.
    let textured = (m.pcw & 8u) != 0u;
    var t = vec4f();
    var t1 = vec4f();
    if textured {
        if numbered(m.tsp0, m.tcw0) {
            t = looked_up(m.tsp0, m.tcw0, outside.uv);
        } else {
            t = textureSampleBias(texture0, sampler0, outside.uv, bias(m.tsp0, m.tcw0));
        }
        if TWO_VOLUME { t1 = textureSampleBias(texture1, sampler1, inside.uv, bias(m.tsp1, m.tcw1)); }
    }

    if REJECTS {
        if clipped(m.pcw, m.clip, pos) { discard; }
    }
    let punch = (m.flags & 7u) == 4u;
    var shadow = false;
    if SHADOWED {
        shadow = in_shadow(m.bins, pos, z);
        if REJECTS {
            let side = m.flags >> 3u & 3u;
            if side != 0u && shadow != (side == 2u) { discard; }
        }
    }

    var tsp = m.tsp0;
    var tcw = m.tcw0;
    var c = outside.color;
    var offset = outside.offset;
    let second = TWO_VOLUME && shadow;
    if second {
        tsp = m.tsp1;
        tcw = m.tcw1;
        c = inside.color;
        offset = inside.offset;
        t = t1;
    }
    let scale = select(1.0, z, gouraud(material));
    offset /= scale;

    let base = c.a;
    c = shade(m.pcw, tsp, tcw, punch, c, offset, t, z, scale);
    if REJECTS && punch {
        if punched_out(m.pcw, tsp, tcw, base, t.a, scale, c.a) { discard; }
        c.a = 1.0;
    }
    if shadow && !second { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { return textureLoad(accumulation, vec2u(pos), 0); }
    return c;
}
