// PowerVR2 shading. Triangles arrive in draw order with a flat index to their
// material, so a draw only breaks where fixed-function state changes.
// Textures come decoded, or straight from VRAM when a scene has too many.

struct Material {
    pcw: u32,
    tsp0: u32, tcw0: u32,
    tsp1: u32, tcw1: u32,
    clip: u32,
    bins: u32,
    // List, which side of a shadow to draw, and which textures were rendered
    // to and stay packed.
    flags: u32,
    texels0: u32, texels1: u32, // where the textures are decoded
}
@group(2) @binding(0) var<storage, read> ram: array<u32>;
@group(2) @binding(1) var<storage, read> texels: array<u32>;
@group(0) @binding(1) var<storage, read> tables: array<u32>;
@group(0) @binding(2) var<storage, read> materials: array<Material>;
@group(1) @binding(0) var accumulation: texture_2d<f32>;

// Fixed per pipeline, so that a plain opaque draw keeps early depth rejection.
override REJECTS: bool = false;
override SHADOWED: bool = false;
override TWO_VOLUME: bool = false;
override SECONDARY: bool = false;
override DECODED: bool = true;

const PALETTE = 128u;

fn fog_pair(i: u32) -> u32 { return tables[i]; }

// How to take a color apart, and what to divide its channels by. To widen a
// channel to 8 bits by repeating its own, multiply and shift down.
struct Colors { solid: u32, shift: vec4u, mask: vec4u, times: vec4u, down: vec4u }

fn colors(t: Texture) -> Colors {
    switch select(t.colors, g.palette_format, is_paletted(t.format)) {
        case RGB565: { return Colors(1u << 16u, vec4u(11u, 5u, 0u, 16u), vec4u(31u, 63u, 31u, 1u), vec4u(33u, 65u, 33u, 255u), vec4u(2u, 4u, 2u, 0u)); }
        case ARGB4444: { return Colors(0u, vec4u(8u, 4u, 0u, 12u), vec4u(15u), vec4u(17u), vec4u()); }
        case ARGB8888: { return Colors(0u, vec4u(16u, 8u, 0u, 24u), vec4u(255u), vec4u(1u), vec4u()); }
        default: { return Colors(0u, vec4u(10u, 5u, 0u, 15u), vec4u(31u, 31u, 31u, 1u), vec4u(33u, 33u, 33u, 255u), vec4u(2u, 2u, 2u, 0u)); }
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
    let parts = vec4u(c | k.solid) >> k.shift & k.mask;
    if t.widened { return unpack4x8unorm(pack4xU8(parts * k.times >> k.down)); }
    return vec4f(parts) / vec4f(k.mask);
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
    return blend(tsp, t, k, place, at);
}
// The four texels around `at`, which counts from the center of the first.
fn blend(tsp: u32, t: Texture, k: Colors, place: u32, at: vec2f) -> vec4f {
    let p = vec2i(floor(at));
    let w = at - floor(at);
    let a = address(tsp, t, p);
    let b = address(tsp, t, p + 1);
    return mix(
        mix(texel(t, k, place, a), texel(t, k, place, vec2u(b.x, a.y)), w.x),
        mix(texel(t, k, place, vec2u(a.x, b.y)), texel(t, k, place, b), w.x), w.y);
}
// Samplers give multiples of about a sixteenth of an 8-bit level: the nearest
// that the channel's own steps divide into evenly.
fn rounded(t: Texture, c: vec4f) -> vec4f {
    var steps = vec4f(4080.0);
    if t.widened { return floor(c * steps + 0.5) / steps; }
    switch select(t.colors, g.palette_format, is_paletted(t.format)) {
        case RGB565: { steps = vec4f(4092.0, 4095.0, 4092.0, 4080.0); }
        case ARGB1555: { steps = vec4f(4092.0, 4092.0, 4092.0, 4080.0); }
        default: {}
    }
    return floor(c * steps + 0.5) / steps;
}

// Trilinear with up to two taps along the longer axis of the footprint, the
// setting the reference recordings use.
fn sample(tsp: u32, tcw: u32, place: u32, uv: vec2f, dx: vec2f, dy: vec2f, punch: bool, second: bool, packed: bool) -> vec4f {
    var base = level(tsp, tcw, g.stride, 0u);
    // The reference looks these palettes up in its shader, a texel at a time,
    // but not for what is inside a volume.
    let simple = !second && is_paletted(base.format) && (tcw >> 30u) == 0u && (tsp & 0x4000u) == 0u;
    base.widened = (base.widened && !packed) || simple;
    if (tsp & 0x6000u) == 0u {
        return texel(base, colors(base), place, address(tsp, base, vec2i(floor(uv * vec2f(base.size)))));
    }
    let size = vec2f(base.size);
    if simple { return blend(tsp, base, colors(base), place, uv * size - 0.5); }
    let x = dx * size;
    let y = dy * size;
    // The longest of both steps and of the diagonals, scaled down, as fitted to
    // what GL 4.1 does on an M4 Max.
    var axis = x;
    for (var i = 0u; i < 3u; i++) {
        let other = array<vec2f, 3>(y, (x + y) * 0.6875, (x - y) * 0.6875)[i];
        if dot(other, other) > dot(axis, axis) { axis = other; }
    }
    let major = length(axis);
    if !(major > 1.0) || major > 1e18 {
        return rounded(base, bilinear(tsp, base, place, uv));
    }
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
    let between = fract(lod);
    var near = level(tsp, tcw, g.stride, first);
    near.widened = base.widened;
    var c = bilinear(tsp, near, place, uv - offset);
    let two = reach > 0.0;
    if two { c = (c + bilinear(tsp, near, place, uv + offset)) * 0.5; }
    if between > 0.0 {
        var far = level(tsp, tcw, g.stride, first + 1u);
        far.widened = base.widened;
        var d = bilinear(tsp, far, place, uv - offset);
        if two { d = (d + bilinear(tsp, far, place, uv + offset)) * 0.5; }
        c = mix(c, d, between);
    }
    return rounded(base, c);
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

    let textured = (m.pcw & 8u) != 0u;
    var t = vec4f();
    let packed = (m.flags >> select(5u, 6u, second) & 1u) != 0u;
    if textured { t = sample(tsp, tcw, place, st, ddx, ddy, punch, second, packed); }
    c = shade(m.pcw, tsp, tcw, punch, c, offset, t, in.z);
    if REJECTS && punch {
        if u32(floor(saturate(c.a) * 255.0 + 0.5)) < g.alpha_ref { discard; }
        c.a = 1.0;
    }
    if shadow && !second { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { return textureLoad(accumulation, vec2u(in.pos.xy), 0); }
    return c;
}
