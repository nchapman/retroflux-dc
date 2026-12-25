// PowerVR2 shading. Triangles arrive in draw order with a flat index to their
// material, so a draw only breaks where fixed-function state changes.
// Textures come decoded, or straight from VRAM when a scene has too many.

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
}
struct Material {
    pcw: u32,
    tsp0: u32, tcw0: u32,
    tsp1: u32, tcw1: u32,
    clip: u32,
    bins: u32,
    flags: u32, // list, then which side of a shadow to draw
    texels0: u32, texels1: u32, // where the textures are decoded
}
// Edge planes hold the same coefficients for both triangles that share an
// edge, so a pixel is always inside exactly one of them.
struct Volume { edge: array<vec4f, 3>, depth: vec4f }

@group(0) @binding(0) var<uniform> g: Globals;
@group(2) @binding(0) var<storage, read> ram: array<u32>;
@group(2) @binding(1) var<storage, read> texels: array<u32>;
@group(0) @binding(1) var<storage, read> tables: array<u32>;
@group(0) @binding(2) var<storage, read> materials: array<Material>;
@group(0) @binding(3) var<storage, read> volumes: array<Volume>;
@group(0) @binding(4) var<storage, read> bins: array<u32>;
@group(1) @binding(0) var accumulation: texture_2d<f32>;

// Fixed per pipeline, so that a plain opaque draw keeps early depth rejection.
override REJECTS: bool = false;
override SHADOWED: bool = false;
override TWO_VOLUME: bool = false;
override SECONDARY: bool = false;
override DECODED: bool = true;

const PALETTE = 128u;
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
    let ndc = v.pos.xy * 2.0 / g.size - 1.0;
    return Varying(
        vec4f(ndc.x, -ndc.y, z * DEPTH_SCALE, 1.0),
        vec4f(v.uv0, v.uv1) * z,
        v.color0 * z, v.offset0 * z, v.color1 * z, v.offset1 * z,
        z, v.material);
}

// How to take a color apart, and what to divide its channels by.
struct Colors { solid: u32, shift: vec4u, mask: vec4u }

fn colors(t: Texture) -> Colors {
    switch select(t.colors, g.palette_format, is_paletted(t.format)) {
        case RGB565: { return Colors(1u << 16u, vec4u(11u, 5u, 0u, 16u), vec4u(31u, 63u, 31u, 1u)); }
        case ARGB4444: { return Colors(0u, vec4u(8u, 4u, 0u, 12u), vec4u(15u)); }
        case ARGB8888: { return Colors(0u, vec4u(16u, 8u, 0u, 24u), vec4u(255u)); }
        default: { return Colors(0u, vec4u(10u, 5u, 0u, 15u), vec4u(31u, 31u, 31u, 1u)); }
    }
}

// `place` is where the texture is decoded.
fn texel(t: Texture, k: Colors, place: u32, p: vec2u) -> vec4f {
    var c: u32;
    if DECODED { c = texels[place + t.start + p.y * t.size.x + p.x]; } else { c = raw(t, p); }
    if is_paletted(t.format) {
        c |= t.tcw >> 17u & select(0x300u, 0x3f0u, t.format == 5u);
        c = tables[PALETTE + c];
        // Dividing can round differently.
        if g.palette_format == ARGB8888 { return unpack4x8unorm(c).zyxw; }
    }
    return vec4f(vec4u(c | k.solid) >> k.shift & k.mask) / vec4f(k.mask);
}

fn wrap(n: i32, size: u32, clamped: bool, mirrored: bool) -> u32 {
    if clamped { return u32(clamp(n, 0, i32(size) - 1)); }
    let u = u32(n);
    return select(u, ~u, mirrored && (u & size) != 0u) & (size - 1u);
}
fn address(tsp: u32, t: Texture, p: vec2i) -> vec2u {
    return vec2u(
        wrap(p.x, t.size.x, (tsp & (1u << 16u)) != 0u, (tsp & (1u << 18u)) != 0u),
        wrap(p.y, t.size.y, (tsp & (1u << 15u)) != 0u, (tsp & (1u << 17u)) != 0u));
}
fn bilinear(tsp: u32, t: Texture, place: u32, uv: vec2f) -> vec4f {
    let k = colors(t);
    // Samplers resolve 1/256 of a texel.
    let at = floor((uv * vec2f(t.size) - 0.5) * 256.0 + 0.5) / 256.0;
    let p = vec2i(floor(at));
    let w = at - floor(at);
    let a = address(tsp, t, p);
    let b = address(tsp, t, p + 1);
    return mix(
        mix(texel(t, k, place, a), texel(t, k, place, vec2u(b.x, a.y)), w.x),
        mix(texel(t, k, place, vec2u(a.x, b.y)), texel(t, k, place, b), w.x), w.y);
}

// Trilinear with up to two taps along the longer axis of the footprint, the
// setting the reference recordings use.
fn sample(tsp: u32, tcw: u32, place: u32, uv: vec2f, dx: vec2f, dy: vec2f, punch: bool) -> vec4f {
    let base = level(tsp, tcw, g.stride, 0u);
    if (tsp & 0x6000u) == 0u {
        return texel(base, colors(base), place, address(tsp, base, vec2i(floor(uv * vec2f(base.size)))));
    }
    let size = vec2f(base.size);
    let x = dx * size;
    let y = dy * size;
    let along_x = dot(x, x) >= dot(y, y);
    let axis = select(y, x, along_x);
    let major = length(axis);
    if !(major > 1.0) || major > 1e18 { return bilinear(tsp, base, place, uv); }
    let minor = clamp(abs(x.x * y.y - x.y * y.x) / major, max(major * 0.5, 1.0), major);
    let mipped = (tcw >> 31u) != 0u && !base.planar && !punch;
    var lod = 0.0;
    if mipped {
        let adjust = array<f32, 4>(0.0, -4.0, -2.0, -1.0);
        let d = tsp >> 8u & 15u;
        lod = clamp(log2(minor) + select(0.0, adjust[d & 3u], d < 4u), 0.0, f32(3u + (tsp >> 3u & 7u)));
    }
    // The taps sit no further apart than the texels of the level they read.
    let reach = (major / minor - 1.0) * 0.25 * min(exp2(lod) / minor, 1.0);
    let offset = axis / size * reach;
    let first = u32(lod);
    let blend = fract(lod);
    let near = level(tsp, tcw, g.stride, first);
    var c = bilinear(tsp, near, place, uv - offset);
    let two = reach > 0.0;
    if two { c = (c + bilinear(tsp, near, place, uv + offset)) * 0.5; }
    if blend > 0.0 {
        let far = level(tsp, tcw, g.stride, first + 1u);
        var d = bilinear(tsp, far, place, uv - offset);
        if two { d = (d + bilinear(tsp, far, place, uv + offset)) * 0.5; }
        c = mix(c, d, blend);
    }
    return c;
}

// `z` is already 1/W, which shrinks with distance along with the table index.
fn fog(z: f32) -> f32 {
    let arg = clamp(g.fog_density * z, 1.0, 255.9999);
    let exponent = (bitcast<u32>(arg) >> 23u) - 127u;
    let m = arg * 16.0 / f32(1u << exponent) - 16.0;
    let pair = tables[16u * exponent + u32(m)];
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

@fragment
fn fragment(in: Varying) -> @location(0) vec4f {
    let m = materials[in.material];
    let w = 1.0 / in.z;
    let uv = in.uv * w;
    // Derivatives need every lane, so take them before anything can branch.
    let dx = dpdx(uv);
    let dy = dpdy(uv);

    if REJECTS {
        let mode = m.pcw >> 16u & 3u;
        if mode >= 2u {
            let tile = vec2u(in.pos.xy) / 32u;
            let clip = vec4u(m.clip, m.clip >> 8u, m.clip >> 16u, m.clip >> 24u) & vec4u(255u);
            let inside = all(tile >= clip.xy) && all(tile <= clip.zw);
            if inside != (mode == 2u) { discard; }
        }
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
    var place = m.texels0;
    var c = in.color0;
    var offset = in.offset0;
    var st = uv.xy;
    var ddx = dx.xy;
    var ddy = dy.xy;
    let second = TWO_VOLUME && shadow;
    if second {
        tsp = m.tsp1;
        tcw = m.tcw1;
        place = m.texels1;
        c = in.color1;
        offset = in.offset1;
        st = uv.zw;
        ddx = dx.zw;
        ddy = dy.zw;
    }
    c *= w;
    offset *= w;

    if (tsp & (1u << 20u)) == 0u { c.a = 1.0; }
    let fogging = tsp >> 22u & 3u;
    if fogging == 3u { c = vec4f(g.fog_color.rgb, fog(in.z)); }
    let textured = (m.pcw & 8u) != 0u;
    let bump = (tcw >> 27u & 7u) == 4u;
    let offsets = (m.pcw & 4u) != 0u && !bump;
    if textured {
        var t = sample(tsp, tcw, place, st, ddx, ddy, punch);
        if bump {
            let s = 1.5707964 * (16.0 * t.a + t.r) / 17.0;
            let r = 6.2831855 * ((16.0 * t.g + t.b) / 17.0 - offset.b);
            t = vec4f(1.0, 1.0, 1.0, clamp(offset.a + offset.r * sin(s) + offset.g * cos(s) * cos(r), 0.0, 1.0));
        } else if (tsp & (1u << 19u)) != 0u {
            t.a = 1.0;
        }
        switch tsp >> 6u & 3u {
            case 0u: { c = t; }
            case 1u: { c = vec4f(c.rgb * t.rgb, t.a); }
            case 2u: { c = vec4f(mix(c.rgb, t.rgb, t.a), c.a); }
            default: { c *= t; }
        }
        if offsets { c = vec4f(c.rgb + offset.rgb, c.a); }
    }
    if (tsp & (1u << 21u)) != 0u { c = min(max(c, g.clamp_min), g.clamp_max); }
    if fogging == 0u { c = vec4f(mix(c.rgb, g.fog_color.rgb, fog(in.z)), c.a); }
    if fogging == 1u && offsets { c = vec4f(mix(c.rgb, g.fog_offset.rgb, offset.a), c.a); }
    if textured && (tcw >> 31u) != 0u && (tsp & 0x4000u) != 0u && !punch {
        // The two passes of guest trilinear filtering.
        let k = f32(tsp >> 8u & 3u) * 0.25;
        c *= select(k, 1.0 - k, (tsp & 0x2000u) == 0u);
    }
    if REJECTS && punch {
        if u32(floor(saturate(c.a) * 255.0 + 0.5)) < g.alpha_ref { discard; }
        c.a = 1.0;
    }
    if shadow && !second { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { c = textureLoad(accumulation, vec2u(in.pos.xy), 0); }
    return c;
}
