// Texture layout, shared by drawing and by decoding in advance. Either shader
// binds VRAM as `ram`.

fn half_at(i: u32) -> u32 {
    let n = i & 0x3fffffu;
    return (ram[n >> 1u] >> ((n & 1u) * 16u)) & 0xffffu;
}
fn byte_at(i: u32) -> u32 {
    let n = i & 0x7fffffu;
    return (ram[n >> 2u] >> ((n & 3u) * 8u)) & 0xffu;
}

fn spread(n: u32) -> u32 {
    var v = n;
    v = (v | v << 8u) & 0x00ff00ffu;
    v = (v | v << 4u) & 0x0f0f0f0fu;
    v = (v | v << 2u) & 0x33333333u;
    return (v | v << 1u) & 0x55555555u;
}
fn morton(p: vec2u, side: u32) -> u32 {
    let mask = side - 1u;
    return (((p.x | p.y) & ~mask) * side) | (spread(p.x & mask) << 1u) | spread(p.y & mask);
}

// How a raw texel holds its color.
const ARGB1555 = 0u;
const RGB565 = 1u;
const ARGB4444 = 2u;
const ARGB8888 = 3u;

struct Texture {
    tcw: u32,
    format: u32,
    colors: u32,
    planar: bool,
    vq: bool,
    base: u32, // bytes
    size: vec2u,
    stride: u32,
    start: u32, // texels before this mip level
    widened: bool, // to 8 bits a channel before filtering
}

fn is_paletted(format: u32) -> bool { return format == 5u || format == 6u; }

// The palette's own format decides the colors of a paletted texture.
fn level(tsp: u32, tcw: u32, stride: u32, lod: u32) -> Texture {
    var t: Texture;
    t.tcw = tcw;
    t.format = tcw >> 27u & 7u;
    t.vq = (tcw & (1u << 30u)) != 0u;
    // Compressed mipmaps are always twiddled.
    let twiddled = is_paletted(t.format) || (t.vq && (tcw >> 31u) != 0u);
    t.planar = (tcw & (1u << 26u)) != 0u && !twiddled;
    t.base = (tcw & 0x1fffffu) * 8u;
    let width = 8u << (tsp >> 3u & 7u);
    if (tcw >> 31u) != 0u && !t.planar {
        let w = max(width >> lod, 1u);
        t.size = vec2u(w);
        t.start = 3u + (w * w - 1u) / 3u;
    } else {
        t.size = vec2u(width, 8u << (tsp & 7u));
    }
    t.stride = select(t.size.x, stride, (tcw & (1u << 25u)) != 0u && stride != 0u);
    switch t.format {
        case 1u: { t.colors = RGB565; }
        case 2u, 4u: { t.colors = ARGB4444; }
        // The one-texel mip level of a YUV texture is RGB565.
        case 3u: { t.colors = select(ARGB8888, RGB565, t.start == 3u && !t.vq); }
        default: { t.colors = ARGB1555; }
    }
    // The reference uploads the rest packed.
    t.widened = t.planar || t.format == 3u;
    return t;
}

// A texel as stored, a color for YUV or a number within its palette.
fn raw(t: Texture, p: vec2u) -> u32 {
    let f = t.format;
    var i: u32;
    if t.planar { i = p.y * t.stride + p.x; } else { i = morton(p, min(t.size.x, t.size.y)); }
    var base = t.base;
    if t.vq {
        let per_word = select(select(4u, 8u, f == 6u), 16u, f == 5u);
        let first = select(t.start / 4u, 1u, t.start == 3u && f == 3u);
        base += 8u * byte_at(t.base + 2048u + first + i / per_word);
        i = select(i % per_word, 3u, t.start == 3u);
    } else {
        i += t.start;
    }
    if f == 5u { return byte_at(base + i / 2u) >> ((i & 1u) * 4u) & 15u; }
    if f == 6u { return byte_at(base + i); }
    let at = base / 2u + i;
    let c = half_at(at);
    if t.colors != ARGB8888 { return c; }
    let pair = select(2u, 1u, t.planar);
    let y = i32(c >> 8u);
    let u = i32(half_at(at & ~pair) & 255u) - 128;
    let v = i32(half_at(at | pair) & 255u) - 128;
    let rgb = vec3u(clamp(
        vec3i(y + v * 11 / 8, y - (11 * u + 22 * v) / 32, y + 110 * u / 64),
        vec3i(0), vec3i(255)));
    return 0xff000000u | rgb.r << 16u | rgb.g << 8u | rgb.b;
}
