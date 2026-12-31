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

fn bias(tsp: u32) -> f32 {
    switch tsp >> 8u & 15u {
        case 1u: { return -4.0; }
        case 2u: { return -2.0; }
        case 3u: { return -1.0; }
        default: { return 0.0; }
    }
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
    return Pixel(pixel(in), log_depth(in.z));
}

fn pixel(in: Varying) -> vec4f {
    let m = materials[in.material];
    let uv = in.uv / in.z;
    // Take every sample before anything else can branch. All pixels that share
    // derivatives have the same material.
    let textured = (m.pcw & 8u) != 0u;
    var t = vec4f();
    var t1 = vec4f();
    if textured {
        if numbered(m.tsp0, m.tcw0) {
            t = looked_up(m.tsp0, m.tcw0, uv.xy);
        } else {
            t = textureSampleBias(texture0, sampler0, uv.xy, bias(m.tsp0));
        }
        if TWO_VOLUME { t1 = textureSampleBias(texture1, sampler1, uv.zw, bias(m.tsp1)); }
    }

    if REJECTS {
        if clipped(m.pcw, m.clip, in.pos.xy) { discard; }
    }
    let punch = (m.flags & 7u) == 4u;
    var shadow = false;
    if SHADOWED {
        shadow = in_shadow(m.bins, in.pos.xy, in.z);
        if REJECTS {
            let side = m.flags >> 3u & 3u;
            if side != 0u && shadow != (side == 2u) { discard; }
        }
    }

    var tsp = m.tsp0;
    var tcw = m.tcw0;
    var c = in.color0;
    var offset = in.offset0;
    let second = TWO_VOLUME && shadow;
    if second {
        tsp = m.tsp1;
        tcw = m.tcw1;
        c = in.color1;
        offset = in.offset1;
        t = t1;
    }
    let scale = select(1.0, in.z, gouraud(in.material));
    offset /= scale;

    c = shade(m.pcw, tsp, tcw, punch, c, offset, t, in.z, scale);
    if REJECTS && punch {
        if u32(floor(saturate(c.a) * 255.0 + 0.5)) < g.alpha_ref { discard; }
        c.a = 1.0;
    }
    if shadow && !second { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { return textureLoad(accumulation, vec2u(in.pos.xy), 0); }
    return c;
}
