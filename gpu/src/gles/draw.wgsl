// PowerVR2 shading with textures that the device filters. There is a program
// for each way of drawing, with the guest's words for it fixed, so that it does
// nothing that its polygons do not need.

override REJECTS: bool = false;
override SHADOWED: bool = false;
override TWO_VOLUME: bool = false;
override SECONDARY: bool = false;
override PUNCH: bool = false;
override PCW: u32 = 0;
override TSP0: u32 = 0;
override TCW0: u32 = 0;
override TSP1: u32 = 0;
override TCW1: u32 = 0;
// Whether a texture has palette numbers: 1, or 2 if its colors are filtered.
override NUMBERS0: u32 = 0;
override NUMBERS1: u32 = 0;

// What can differ between draws with one program.
struct Here {
    clip: u32,
    bins: u32,
    side: u32, // of a shadow, if only one is drawn
    // Where the palette of each texture begins, if it has numbers.
    palette0: u32,
    palette1: u32,
}
var<immediate> here: Here;
// The fog table, then the palette as bytes of red, green, blue and alpha. Four
// entries to a vector.
@group(0) @binding(1) var<uniform> tables: array<vec4u, 288>;
@group(1) @binding(0) var accumulation: texture_2d<f32>;
@group(1) @binding(1) var texture0: texture_2d<f32>;
@group(1) @binding(2) var texture1: texture_2d<f32>;
@group(1) @binding(3) var sampler0: sampler;
@group(1) @binding(4) var sampler1: sampler;

fn gouraud(material: u32) -> bool { return (PCW & 2u) != 0u; }

fn fog_pair(i: u32) -> u32 { return tables[i >> 2u][i & 3u]; }

// The color of a palette number that was sampled.
fn color(palette: u32, number: f32) -> vec4f {
    let i = (palette + u32(number * 255.0 + 0.5)) & 1023u;
    return unpack4x8unorm(tables[32u + (i >> 2u)][i & 3u]);
}

// The colors of the four texels that were gathered, by how far between them.
fn filtered(palette: u32, numbers: vec4f, part: vec2f) -> vec4f {
    let above = mix(color(palette, numbers.w), color(palette, numbers.z), part.x);
    let below = mix(color(palette, numbers.x), color(palette, numbers.y), part.x);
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
    return Varying(
        place(v.pos),
        vec4f(v.uv0, v.uv1) * z,
        v.color0 * k, v.offset0 * k, v.color1 * k, v.offset1 * k,
        z, v.material);
}

@fragment
fn fragment(in: Varying) -> @location(0) vec4f {
    let w = 1.0 / in.z;
    // Take every sample before anything can branch.
    var t = vec4f();
    var t1 = vec4f();
    if (PCW & 8u) != 0u {
        let uv = in.uv * w;
        // Gather at the corner that the four texels share, where no rounding
        // can pick others.
        if NUMBERS0 == 2u {
            let size = vec2f(textureDimensions(texture0));
            let at = uv.xy * size + 0.5;
            t = filtered(here.palette0, textureGather(0, texture0, sampler0, floor(at) / size), fract(at));
        } else if NUMBERS0 == 1u {
            t = color(here.palette0, textureSampleLevel(texture0, sampler0, uv.xy, 0.0).r);
        } else {
            t = textureSampleBias(texture0, sampler0, uv.xy, bias(TSP0, TCW0));
        }
        if TWO_VOLUME {
            if NUMBERS1 == 2u {
                let size = vec2f(textureDimensions(texture1));
                let at = uv.zw * size + 0.5;
                t1 = filtered(here.palette1, textureGather(0, texture1, sampler1, floor(at) / size), fract(at));
            } else if NUMBERS1 == 1u {
                t1 = color(here.palette1, textureSampleLevel(texture1, sampler1, uv.zw, 0.0).r);
            } else {
                t1 = textureSampleBias(texture1, sampler1, uv.zw, bias(TSP1, TCW1));
            }
        }
    }
    if REJECTS {
        if clipped(PCW, here.clip, in.pos.xy) { discard; }
    }
    var shadow = false;
    if SHADOWED {
        shadow = in_shadow(here.bins, in.pos.xy, in.z);
        if REJECTS && here.side != 0u && shadow != (here.side == 2u) { discard; }
    }
    let scale = select(1.0, in.z, gouraud(in.material));
    var c: vec4f;
    var out = false;
    if TWO_VOLUME && shadow {
        c = shade(PCW, TSP1, TCW1, PUNCH, in.color1, in.offset1 / scale, t1, in.z, scale);
        out = punched_out(PCW, TSP1, TCW1, in.color1.a, t1.a, scale, c.a);
    } else {
        c = shade(PCW, TSP0, TCW0, PUNCH, in.color0, in.offset0 / scale, t, in.z, scale);
        out = punched_out(PCW, TSP0, TCW0, in.color0.a, t.a, scale, c.a);
    }
    if PUNCH {
        if out { discard; }
        c.a = 1.0;
    }
    if shadow && !TWO_VOLUME { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { return textureLoad(accumulation, vec2u(in.pos.xy), 0); }
    return c;
}
