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

// What can differ between draws with one program.
struct Here {
    clip: u32,
    bins: u32,
    side: u32, // of a shadow, if only one is drawn
}
var<immediate> here: Here;
// Four entries to a vector.
@group(0) @binding(1) var<uniform> fog_table: array<vec4u, 32>;
@group(1) @binding(0) var accumulation: texture_2d<f32>;
@group(1) @binding(1) var texture0: texture_2d<f32>;
@group(1) @binding(2) var texture1: texture_2d<f32>;
@group(1) @binding(3) var sampler0: sampler;
@group(1) @binding(4) var sampler1: sampler;

fn fog_pair(i: u32) -> u32 { return fog_table[i >> 2u][i & 3u]; }

fn bias(tsp: u32) -> f32 {
    switch tsp >> 8u & 15u {
        case 1u: { return -4.0; }
        case 2u: { return -2.0; }
        case 3u: { return -1.0; }
        default: { return 0.0; }
    }
}

@fragment
fn fragment(in: Varying) -> @location(0) vec4f {
    let w = 1.0 / in.z;
    // Take every sample before anything can branch.
    var t = vec4f();
    var t1 = vec4f();
    if (PCW & 8u) != 0u {
        t = textureSampleBias(texture0, sampler0, in.uv.xy * w, bias(TSP0));
        if TWO_VOLUME { t1 = textureSampleBias(texture1, sampler1, in.uv.zw * w, bias(TSP1)); }
    }
    if REJECTS {
        if clipped(PCW, here.clip, in.pos.xy) { discard; }
    }
    var shadow = false;
    if SHADOWED {
        shadow = in_shadow(here.bins, in.pos.xy, in.z);
        if REJECTS && here.side != 0u && shadow != (here.side == 2u) { discard; }
    }
    var c: vec4f;
    if TWO_VOLUME && shadow {
        c = shade(PCW, TSP1, TCW1, PUNCH, in.color1 * w, in.offset1 * w, t1, in.z);
    } else {
        c = shade(PCW, TSP0, TCW0, PUNCH, in.color0 * w, in.offset0 * w, t, in.z);
    }
    if PUNCH {
        if u32(floor(saturate(c.a) * 255.0 + 0.5)) < g.alpha_ref { discard; }
        c.a = 1.0;
    }
    if shadow && !TWO_VOLUME { c = vec4f(c.rgb * g.shadow_scale, c.a); }
    if SECONDARY { return textureLoad(accumulation, vec2u(in.pos.xy), 0); }
    return c;
}
