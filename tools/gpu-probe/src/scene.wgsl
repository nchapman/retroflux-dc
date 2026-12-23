struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) @interpolate(flat) layer: u32,
}

@vertex fn vertex(@builtin(vertex_index) i: u32, @builtin(instance_index) layer: u32) -> Vertex {
    let corner = array(vec2f(0,0), vec2f(1,0), vec2f(0,1))[i];
    let size = select(2.0, 1.0, layer == 1u);
    let z = array(0.75, 0.25, 0.5)[layer];
    let xy = vec2f(-1,1) + corner * vec2f(2,-2) * size;
    return Vertex(vec4f(xy,z,1), corner * vec2f(4,2), layer);
}

@group(0) @binding(0) var colors: texture_2d<f32>;

@fragment fn fragment(v: Vertex) -> @location(0) vec4f {
    if v.layer == 1u {
        return textureLoad(colors, vec2u(v.uv) % 2u, 0);
    }
    if v.layer == 2u {
        // Behind the textured triangle, in front of the pattern.
        return vec4f(240,30,60,85) / 255.0;
    }
    let p = vec2u(v.position.xy);
    let rgb = vec3u(p.x, p.y, p.x + 3u*p.y) % 85u;
    return vec4f(vec3f(rgb) / 85.0, 1.0);
}
