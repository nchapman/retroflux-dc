//! Tile replay. All render-local storage is disposable; the pending
//! packed target and guest VRAM are the only images crossing a time boundary.
mod filter;
mod groups;
#[cfg(feature = "hardware")]
mod hardware;
mod rows;
#[cfg(feature = "hardware")]
pub(super) use hardware::Hardware;

#[cfg(feature = "hardware")]
use super::ta::pack;
use super::{
    Pvr, Surface,
    simd::F32x4,
    ta::{Attr, Color, Material, Pass, Triangle, Vertex, unpack},
    texture::Sampler,
};
use std::f32::consts::{FRAC_PI_2, TAU};

// Mac GL sets up both the edges and varying planes on an eight-bit
// subpixel grid. Keep guest positions intact for TA and hardware replay.
#[derive(Clone, Copy)]
struct Point {
    x: f32,
    y: f32,
}

impl Point {
    fn snapped(v: Vertex, half: [f32; 2]) -> Self {
        // Keep the intermediate NDC coordinate at shader precision.
        // Collapsing the two transforms to identity changes subpixel ties.
        let snap = |n: f32, extent: f32| {
            let ndc = n.mul_add(extent.recip(), -1.);
            let window = ndc.mul_add(extent, extent);
            ((f64::from(window) * 256.).round_ties_even() / 256.) as f32
        };
        Self {
            x: snap(v.x, half[0]),
            y: snap(v.y, half[1]),
        }
    }
}

fn edge(a: Point, b: Point, x: f32, y: f32) -> f32 {
    (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)
}
// Keep the edge products exact for normal
// screen coordinates without overflowing on large offscreen vertices.
struct CoverageEdge {
    x: f64,
    y: f64,
    bias: f64,
}

impl CoverageEdge {
    fn new(a: [f64; 2], b: [f64; 2]) -> Self {
        let x = a[1] - b[1];
        let y = b[0] - a[0];
        // A one-unit bias on the integer grid excludes bottom/right ties.
        let exclude = x < 0. || (x == 0. && y <= 0.);
        Self {
            x,
            y,
            bias: -(x * a[0] + y * a[1]) - f64::from(exclude),
        }
    }
    fn contains(&self, x: f64, y: f64) -> bool {
        self.x * x + self.y * y + self.bias >= 0.
    }
}

// Mac GL planar interpolation for projected varyings. The GPU
// rounds the projected origin once per 32x32 tile, then truncates the plane
// value toward zero before perspective division. At a texel boundary this
// decides which side of the edge is sampled.
struct TilePlane {
    origin: f32,
    dx: f32,
    dy: f32,
}

impl TilePlane {
    fn at(&self, x: usize, y: usize, inv_z: f32) -> f32 {
        let value = f64::from(self.origin)
            + f64::from(self.dx) * ((x & 31) as f64 + 0.5)
            + f64::from(self.dy) * ((y & 31) as f64 + 0.5);
        let rounded = value as f32;
        let projected = if f64::from(rounded).abs() > value.abs() {
            f32::from_bits(rounded.to_bits() - 1)
        } else {
            rounded
        };
        projected * inv_z
    }
}

struct GouraudPlanes {
    depth: TilePlane,
    color: [TilePlane; 4],
}

struct Primitive<'a> {
    t: &'a Triangle,
    submission: usize,
    points: [Point; 3],
    area: f32,
    coverage: [CoverageEdge; 3],
    bounds: [usize; 4],
}
impl<'a> Primitive<'a> {
    #[cfg(test)]
    fn new(t: &'a Triangle, limit: f32) -> Option<Self> {
        Self::in_viewport(t, limit, [320., 240.])
    }

    fn in_viewport(t: &'a Triangle, limit: f32, half: [f32; 2]) -> Option<Self> {
        let points = t.v.map(|v| Point::snapped(v, half));
        let [a, b, c] = points;
        let area = edge(a, b, c.x, c.y);
        let cull = t.m.isp >> 27 & 3;
        if !area.is_finite()
            || area == 0.
            || (cull != 0 && area.abs() < limit)
            || (cull == 2 && area < 0.)
            || (cull == 3 && area > 0.)
        {
            return None;
        }
        let [p, q, r] = points.map(|v| [v.x, v.y].map(|n| f64::from(n) * 256.));
        let coverage = [(p, q), (q, r), (r, p)].map(|(a, b)| {
            if area > 0. {
                CoverageEdge::new(a, b)
            } else {
                CoverageEdge::new(b, a)
            }
        });
        let bounds = [
            a.x.min(b.x).min(c.x) as usize,
            a.y.min(b.y).min(c.y) as usize,
            a.x.max(b.x).max(c.x).ceil() as usize,
            a.y.max(b.y).max(c.y).ceil() as usize,
        ];
        Some(Self {
            t,
            submission: 0,
            points,
            area,
            coverage,
            bounds,
        })
    }
    fn nearest_planes(&self, tx: usize, ty: usize) -> Option<[TilePlane; 2]> {
        let m = self.t.m;
        let [a, b, c] = self.t.v;
        if m.pcw & 8 == 0 || m.tsp[0] & 0x6000 != 0 || a.z != b.z || a.z != c.z || !a.z.is_normal()
        {
            return None;
        }
        Some(std::array::from_fn(|i| {
            self.plane(tx, ty, self.t.v.map(|p| p.attr[0].uv[i] * p.z))
        }))
    }

    fn plane(&self, tx: usize, ty: usize, [u, v, w]: [f32; 3]) -> TilePlane {
        let [a, b, c] = self.points;
        let dx = ((v - u) * (c.y - a.y) - (w - u) * (b.y - a.y)) / self.area;
        let dy = ((w - u) * (b.x - a.x) - (v - u) * (c.x - a.x)) / self.area;
        let origin = f64::from(u)
            + f64::from(dx) * (tx as f64 - f64::from(a.x))
            + f64::from(dy) * (ty as f64 - f64::from(a.y));
        TilePlane {
            origin: origin as f32,
            dx,
            dy,
        }
    }

    fn gouraud_planes(&self, tx: usize, ty: usize, index: usize) -> Option<GouraudPlanes> {
        let [a, b, c] = self.t.v;
        if self.t.m.pcw & 2 == 0 || (a.z == b.z && b.z == c.z) {
            return None;
        }
        Some(GouraudPlanes {
            depth: self.plane(tx, ty, [a.z, b.z, c.z]),
            color: std::array::from_fn(|i| {
                self.plane(tx, ty, self.t.v.map(|v| v.attr[index].color[i] * v.z))
            }),
        })
    }
    /// Opaque and written straight to the picture, whatever is beneath it.
    fn replaces(&self) -> bool {
        let m = self.t.m;
        let direct = |tsp: u32| tsp >> 24 == 0x20;
        m.list == 0 && direct(m.tsp[0]) && (m.pcw & 64 == 0 || direct(m.tsp[1]))
    }

    /// Edge functions at a pixel center, in 1/256 pixel units.
    #[inline(always)]
    fn edges(&self, x: usize, y: usize) -> [f64; 3] {
        let x = (x as f64 + 0.5) * 256.;
        let y = (y as f64 + 0.5) * 256.;
        self.coverage.each_ref().map(|c| c.x * x + c.y * y + c.bias)
    }

    /// Visit covered pixel centers in one 32x32 tile, in raster order.
    #[inline(always)]
    fn fragments(&self, [tx, ty]: [usize; 2], mut visit: impl FnMut(usize, usize, [f64; 3])) {
        let [l, t, r, b] = self.bounds;
        let x0 = tx.max(l);
        let x1 = (tx + 32).min(r);
        let y0 = ty.max(t);
        let y1 = (ty + 32).min(b);
        if x0 >= x1 {
            return;
        }
        for y in y0..y1 {
            for x in self.span(y, x0, x1) {
                visit(x, y, self.edges(x, y));
            }
        }
    }

    /// The covered pixel centers of one row, a single run for a triangle.
    #[inline(always)]
    fn span(&self, y: usize, x0: usize, x1: usize) -> std::ops::Range<usize> {
        let edges = self.edges(x0, y);
        // Solve for the crossings instead of testing every center. Edges are
        // whole numbers, so a quotient cannot round across an integer.
        let (mut first, mut last) = (0., (x1 - x0) as f64 - 1.);
        for (e, c) in edges.into_iter().zip(&self.coverage) {
            let step = c.x * 256.;
            if step > 0. {
                first = f64::max(first, (-e / step).ceil());
            } else if step < 0. {
                last = f64::min(last, (e / -step).floor());
            } else if e < 0. {
                return x0..x0;
            }
        }
        if first > last {
            return x0..x0;
        }
        x0 + first as usize..x0 + last as usize + 1
    }

    #[inline(always)]
    fn weights(&self, x: usize, y: usize) -> [f32; 2] {
        let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
        let [a, b, c] = self.points;
        [edge(c, a, x, y) / self.area, edge(a, b, x, y) / self.area]
    }

    /// Barycentric weights and a usable reciprocal depth at a pixel center.
    #[inline(always)]
    fn depth(&self, x: usize, y: usize) -> Option<([f32; 2], f32)> {
        let weights = self.weights(x, y);
        let [a, b, c] = &self.t.v;
        let z = a.z + (b.z - a.z) * weights[0] + (c.z - a.z) * weights[1];
        (z.is_finite() && z > 0.).then_some((weights, z))
    }

    fn covers(&self, x: f32, y: f32) -> bool {
        self.coverage
            .iter()
            .all(|e| e.contains(f64::from(x) * 256., f64::from(y) * 256.))
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "hot pixel shader avoids extra struct packing"
    )]
    fn sample(&self, x: f32, y: f32) -> Option<([f32; 2], f32)> {
        if !self.covers(x, y) {
            return None;
        }
        let [a, b, c] = self.points;
        let weights = [edge(c, a, x, y) / self.area, edge(a, b, x, y) / self.area];
        let [a, b, c] = self.t.v;
        let z = a.z + (b.z - a.z) * weights[0] + (c.z - a.z) * weights[1];
        if !z.is_finite() || z <= 0. {
            return None;
        }
        Some((weights, z))
    }
    fn visible(&self, x: usize, y: usize, [width, height]: [usize; 2]) -> bool {
        let [left, top, right, bottom] = self.bounds;
        if x + 32 <= left || y + 32 <= top || x >= right || y >= bottom {
            return false;
        }
        let [a, b, c, d] = self.t.m.clip;
        if a == 0 && b == 0 && (c as usize + 1) * 32 >= width && (d as usize + 1) * 32 >= height {
            return true;
        }
        let (u, v) = ((x / 32) as u32, (y / 32) as u32);
        let inside = u >= a && u <= c && v >= b && v <= d;
        match self.t.m.pcw >> 16 & 3 {
            2 => inside,
            3 => !inside,
            _ => true,
        }
    }
    #[inline(always)]
    fn interpolate(&self, index: usize, weights: [f32; 2], z: f32) -> Attr {
        let v = &self.t.v;
        let [a, b, c] = v.each_ref().map(|p| &p.attr[index]);
        // TA Z already holds reciprocal W. Flat shading uses the last vertex
        // even on reversed strip triangles; UVs always vary across the primitive.
        // Evaluate the plane relative to the first vertex, as for depth.
        // Three rounded weights need not sum to one, which can move even
        // a constant UV across a nearest-filter repeat boundary.
        let t = weights[0] * v[1].z / z;
        let u = weights[1] * v[2].z / z;
        let vary = |x, y, w| x + t * (y - x) + u * (w - x);
        let mut attr = *c;
        attr.uv = std::array::from_fn(|i| vary(a.uv[i], b.uv[i], c.uv[i]));
        if self.t.m.pcw & 2 != 0 {
            // GL interpolates base color multiplied by reciprocal W.
            // Leave it projected until the fragment's shading mode is known.
            let ca = F32x4::from_array(a.color).mul(F32x4::splat(v[0].z));
            let cb = F32x4::from_array(b.color).mul(F32x4::splat(v[1].z));
            let cc = F32x4::from_array(c.color).mul(F32x4::splat(v[2].z));
            attr.color = ca
                .add(F32x4::splat(weights[0]).mul(cb.sub(ca)))
                .add(F32x4::splat(weights[1]).mul(cc.sub(ca)))
                .to_array();
            if self.t.m.pcw & 4 != 0 || (self.t.m.tcw[index] >> 27 & 7 == 4) {
                let oa = F32x4::from_array(a.offset);
                let ob = F32x4::from_array(b.offset);
                let oc = F32x4::from_array(c.offset);
                attr.offset = oa
                    .add(F32x4::splat(t).mul(ob.sub(oa)))
                    .add(F32x4::splat(u).mul(oc.sub(oa)))
                    .to_array();
            }
        }
        attr
    }
}
#[test]
fn viewport_round_trip_precedes_subpixel_snapping() {
    // Just below the halfway point in guest coordinates, but exactly
    // halfway after the 640-wide GL viewport transform.
    let mut t = Triangle::default();
    t.v[0].x = f32::from_bits((8179.5f32 / 256.).to_bits() - 1);
    t.v[1].y = 1.;
    let prim = Primitive::new(&t, 0.).unwrap();
    assert_eq!(prim.points[0].x, 31.953125);
}

#[test]
fn row_spans_match_testing_every_pixel_center() {
    let mut covered = 0;
    for i in 0..4000u32 {
        let mut t = Triangle::default();
        for (k, v) in t.v.iter_mut().enumerate() {
            let n = (i * 3 + k as u32).wrapping_mul(0x9e37_79b9);
            let m = n.wrapping_mul(0x85eb_ca6b);
            // Mix on-screen, whole-pixel and far offscreen vertices.
            let scale = [1., 1., 40., 3000.][i as usize % 4];
            v.x = ((n >> 8 & 0xffff) as f32 / 1024. - 16.) * scale;
            v.y = ((m >> 8 & 0xffff) as f32 / 1024. - 16.) * scale;
            if i % 4 == 0 {
                (v.x, v.y) = (v.x.round(), v.y.round());
            }
            v.z = 1.;
        }
        let Some(prim) = Primitive::new(&t, 0.) else {
            continue;
        };
        let mut found = Vec::new();
        prim.fragments([0, 0], |x, y, _| found.push((x, y)));
        let [l, t, r, b] = prim.bounds;
        let expected: Vec<_> = (t..b.min(32))
            .flat_map(|y| (l..r.min(32)).map(move |x| (x, y)))
            .filter(|&(x, y)| prim.covers(x as f32 + 0.5, y as f32 + 0.5))
            .collect();
        assert_eq!(found, expected, "triangle {i}");
        covered += found.len();
    }
    assert!(covered > 50_000, "{covered}");
}

#[test]
fn subpixel_coverage_and_varyings_share_the_same_grid() {
    for (left, covered) in [(5.501, true), (5.503, false)] {
        let mut triangle = Triangle::default();
        for (v, (x, y)) in triangle
            .v
            .iter_mut()
            .zip([(left, 0.), (left, 8.), (left + 8., 8.)])
        {
            v.x = x;
            v.y = y;
            v.z = 1.;
            v.attr[0].uv[0] = if x == left { 0. } else { 8. };
        }
        for _ in 0..2 {
            let prim = Primitive::new(&triangle, 0.).unwrap();
            let sample = prim.sample(5.5, 5.5);
            assert_eq!(sample.is_some(), covered, "left={left}");
            if let Some((weights, z)) = sample {
                assert_eq!(prim.interpolate(0, weights, z).uv[0], 0.);
            }
            let (weights, z) = prim.sample(6.5, 5.5).unwrap();
            let expected = if covered { 1. } else { 0.99609375 };
            assert_eq!(prim.interpolate(0, weights, z).uv[0], expected);
            triangle.v.swap(0, 1);
        }
    }
}

#[test]
fn constant_varyings_stay_exact_on_a_wrapped_texture_seam() {
    let mut triangle = Triangle::default();
    triangle.m.pcw = 2;
    for (v, (x, y)) in triangle
        .v
        .iter_mut()
        .zip([(0., 0.), (530., 8.), (530., 0.)])
    {
        v.x = x;
        v.y = y;
        v.z = 0.09980039;
        v.attr[0].uv = [1., 1. - y / 8.];
        v.attr[0].color = [1.; 4];
    }
    let prim = Primitive::new(&triangle, 0.).unwrap();
    for x in 0..530 {
        let Some((weights, z)) = prim.sample(x as f32 + 0.5, 0.5) else {
            continue;
        };
        let attr = prim.interpolate(0, weights, z);
        // Nearest repeat must read column zero, not the last column.
        assert_eq!(attr.uv, [1., 0.9375]);
        assert_eq!(attr.color, [z; 4]);
    }
}

fn depth_state(m: Material, autosort: bool) -> (u32, bool) {
    let sorted = m.list == 2 && autosort;
    let mode = if sorted || m.list == 4 {
        6
    } else {
        m.isp >> 29
    };
    let write = !sorted && (m.list == 4 || m.isp & (1 << 26) == 0);
    (mode, write)
}
fn depth_test(mode: u32, z: f32, old: f32) -> bool {
    match mode {
        0 => false,
        1 => z < old,
        2 => z == old,
        3 => z <= old,
        4 => z > old,
        5 => z != old,
        6 => z >= old,
        _ => true,
    }
}
#[inline(always)]
fn blend_fast(src: Color, dst_px: u32, tsp: u32) -> u32 {
    let mode = tsp >> 26;
    // Fast path: opaque replacement (src=ONE, dst=ZERO -> mode == 8)
    if mode == 8 {
        return F32x4::from_array(src).pack_argb8();
    }
    let s = F32x4::from_array(src);
    let d = F32x4::unpack_argb8(dst_px);
    // Fast path: standard alpha blend (src=SRC_ALPHA=4, dst=INV_SRC_ALPHA=5 -> mode == (4<<3)|5 == 37)
    if mode == 37 {
        let a = F32x4::splat(src[3]);
        let ia = F32x4::splat(1. - src[3]);
        return s.mul(a).add(d.mul(ia)).pack_argb8();
    }
    // Fast path: additive blend (src=SRC_ALPHA=4, dst=ONE=1 -> mode == 33)
    if mode == 33 {
        let a = F32x4::splat(src[3]);
        return s.mul(a).add(d).pack_argb8();
    }
    let dst = d.to_array();
    let sf = match (tsp >> 29) & 7 {
        0 => F32x4::splat(0.),
        1 => F32x4::splat(1.),
        2 => d,
        3 => F32x4::splat(1.).sub(d),
        4 => F32x4::splat(src[3]),
        5 => F32x4::splat(1. - src[3]),
        6 => F32x4::splat(dst[3]),
        _ => F32x4::splat(1. - dst[3]),
    };
    let df = match (tsp >> 26) & 7 {
        0 => F32x4::splat(0.),
        1 => F32x4::splat(1.),
        2 => s,
        3 => F32x4::splat(1.).sub(s),
        4 => F32x4::splat(src[3]),
        5 => F32x4::splat(1. - src[3]),
        6 => F32x4::splat(dst[3]),
        _ => F32x4::splat(1. - dst[3]),
    };
    s.mul(sf).add(d.mul(df)).pack_argb8()
}
fn shadowed(volumes: &[&Primitive<'_>], list: u32, x: f32, y: f32, z: f32) -> bool {
    let mut parity = false;
    let mut shadow = false;
    for vol in volumes.iter().filter(|p| p.t.m.list == list) {
        let isp = vol.t.m.isp;
        let mode = isp >> 29;
        if vol.sample(x, y).is_some_and(|(_, depth)| depth > z) {
            if isp & (1 << 26) == 0 && mode > 0 {
                parity = true;
            } else {
                parity = !parity;
            }
        }
        if mode == 1 || mode == 2 {
            if mode == 1 {
                shadow |= parity;
            } else {
                shadow &= !parity;
            }
            parity = false;
        }
    }
    shadow || parity
}

/// Per-tile constants of one draw, evaluated once for all its fragments.
struct Setup<'a> {
    prim: &'a Primitive<'a>,
    adjacent: [Option<&'a Primitive<'a>>; 2],
    volume_list: u32,
    has_shadow: bool,
    planes: Option<[TilePlane; 2]>,
    colors: [Option<GouraudPlanes>; 2],
    quad_margin: [f64; 3],
    samplers: [Sampler<'a>; 2],
}

impl<'a> Setup<'a> {
    fn new(
        (pvr, vram): (&'a Pvr, &'a [u8]),
        pass: &Pass,
        prim: &'a Primitive<'a>,
        volumes: &[&Primitive],
        [tx, ty]: [usize; 2],
        adjacent: [Option<&'a Primitive<'a>>; 2],
    ) -> Self {
        let m = prim.t.m;
        Self {
            prim,
            adjacent,
            volume_list: if m.list == 2 && !pass.shared { 3 } else { 1 },
            has_shadow: m.pcw & 128 != 0 && !volumes.is_empty(),
            planes: prim.nearest_planes(tx, ty),
            colors: [
                prim.gouraud_planes(tx, ty, 0),
                if m.pcw & 64 != 0 {
                    prim.gouraud_planes(tx, ty, 1)
                } else {
                    None
                },
            ],
            quad_margin: prim
                .coverage
                .each_ref()
                .map(|c| (c.x * 256.).abs() + (c.y * 256.).abs() + 1.),
            samplers: [0, 1].map(|i| Sampler::new(pvr, vram, m.tsp[i], m.tcw[i])),
        }
    }

    /// The whole 2x2 quad around a pixel with these edge values is covered.
    #[inline(always)]
    fn interior(&self, edges: [f64; 3]) -> bool {
        edges
            .iter()
            .zip(self.quad_margin)
            .all(|(e, margin)| *e >= margin)
    }
}

/// Evaluate `shadowed` for a whole tile of known depths. Row masks hold the
/// state of every pixel, so each volume only visits the pixels it covers.
fn shadow_mask(
    volumes: &[&Primitive<'_>],
    list: u32,
    [tx, ty]: [usize; 2],
    heights: &[f32; 1024],
) -> [u32; 32] {
    let mut parity = [0u32; 32];
    let mut shadow = [0u32; 32];
    for vol in volumes.iter().filter(|p| p.t.m.list == list) {
        let isp = vol.t.m.isp;
        let mode = isp >> 29;
        let set = isp & (1 << 26) == 0 && mode > 0;
        vol.fragments([tx, ty], |x, y, _| {
            let (x, y) = (x - tx, y - ty);
            if vol
                .depth(x + tx, y + ty)
                .is_some_and(|(_, depth)| depth > heights[y * 32 + x])
            {
                let bit = 1 << x;
                parity[y] = if set {
                    parity[y] | bit
                } else {
                    parity[y] ^ bit
                };
            }
        });
        if mode == 1 || mode == 2 {
            for (shadow, parity) in shadow.iter_mut().zip(&mut parity) {
                if mode == 1 {
                    *shadow |= *parity;
                } else {
                    *shadow &= !*parity;
                }
                *parity = 0;
            }
        }
    }
    std::array::from_fn(|i| shadow[i] | parity[i])
}

#[test]
fn opaque_visibility_first_matches_drawing_in_order() {
    let mut n = 0x9e37_79b9_u32;
    let mut random = || {
        n ^= n << 13;
        n ^= n >> 17;
        n ^= n << 5;
        n
    };
    let heights = [0.25, 0.5, 0.5, 1., 2., 0., f32::NAN, f32::INFINITY];
    let p = Pvr::default();
    let (mut drawn, mut shaded) = (0, 0);
    for scene in 0..60 {
        let triangles: Vec<_> = (0..24)
            .map(|i| {
                let mut t = Triangle::default();
                // Every depth mode, with and without writes, one and two volumes.
                t.m.isp = (random() & 7) << 29 | (random() & 1) << 26;
                t.m.pcw = (random() & 3) << 6 | random() & 2;
                t.m.tsp = [0x20 << 24 | 2 << 22 | (random() & 1) << 20; 2];
                t.m.list = u32::from(i >= 20);
                let flat = random() & 1 != 0;
                let height = heights[random() as usize & 7];
                for v in &mut t.v {
                    v.x = (random() & 511) as f32 / 8.;
                    v.y = (random() & 511) as f32 / 8.;
                    v.z = if flat {
                        height
                    } else {
                        heights[random() as usize & 7]
                    };
                    for attr in &mut v.attr {
                        attr.color = std::array::from_fn(|_| (random() & 255) as f32 / 255.);
                    }
                }
                t
            })
            .collect();
        let prims: Vec<_> = triangles
            .iter()
            .filter_map(|t| Primitive::new(t, 0.))
            .collect();
        let (volumes, draws): (Vec<_>, Vec<_>) = prims.iter().partition(|p| p.t.m.list == 1);
        assert!(draws.iter().all(|p| p.replaces()));
        let pass = Pass::default();
        let run = |visibility_first: bool| {
            let mut pixels = vec![0; 1024];
            let mut depth = vec![0.; 1024];
            let mut secondary = vec![0; 1024];
            let mut render = Render {
                p: &p,
                vram: &[],
                size: [64, 64],
                row_stride: 32,
                origin_x: 32,
                pixels: &mut pixels,
                depth: &mut depth,
                secondary: &mut secondary,
                #[cfg(feature = "profile")]
                work: [0; 2],
            };
            if visibility_first {
                render.solid(&pass, &draws, &volumes, [32, 32]);
            } else {
                for prim in &draws {
                    render.draw(&pass, prim, &volumes, [32, 32], [None; 2]);
                }
            }
            let depth: Vec<_> = depth.into_iter().map(f32::to_bits).collect();
            (pixels, depth, secondary)
        };
        let expected = run(false);
        drawn += expected.0.iter().filter(|p| **p != 0).count();
        shaded += expected.1.iter().filter(|z| **z != 0).count();
        assert!(run(true) == expected, "scene {scene}");
    }
    assert!(drawn > 5000 && shaded > 5000, "{drawn} {shaded}");
}

#[test]
fn tile_shadows_match_the_per_pixel_parity_walk() {
    let triangle = |i: u32, isp: u32, list: u32| {
        let mut t = Triangle::default();
        t.m.isp = isp;
        t.m.list = list;
        for (k, v) in t.v.iter_mut().enumerate() {
            let n = (i * 3 + k as u32).wrapping_mul(0x9e37_79b9);
            v.x = (n >> 8 & 127) as f32 * 0.75 + 20.;
            v.y = (n >> 16 & 127) as f32 * 0.75 + 20.;
            v.z = (n >> 24) as f32 / 255. + 0.01;
        }
        t
    };
    // Open, inclusive and exclusive groups, depth-write modes and both lists.
    let isps = [
        0,
        1 << 26,
        1 << 29,
        3 << 29,
        2 << 29,
        4 << 29 | 1 << 26,
        0,
        1 << 29,
    ];
    let triangles: Vec<_> = (0..40)
        .map(|i| triangle(i, isps[i as usize % 8], if i % 7 == 0 { 3 } else { 1 }))
        .collect();
    let prims: Vec<_> = triangles
        .iter()
        .filter_map(|t| Primitive::new(t, 0.))
        .collect();
    let volumes: Vec<_> = prims.iter().collect();
    let heights = std::array::from_fn(|i| (i * 37 % 101) as f32 / 101.);
    let mut lit = [0; 2];
    for tile in [[32, 32], [64, 32], [32, 64]] {
        for list in [1, 3] {
            let rows = shadow_mask(&volumes, list, tile, &heights);
            for (i, &z) in heights.iter().enumerate() {
                let [x, y] = [tile[0] + i % 32, tile[1] + i / 32].map(|n| n as f32 + 0.5);
                let expected = shadowed(&volumes, list, x, y, z);
                assert_eq!(rows[i / 32] >> (i % 32) & 1 != 0, expected);
                lit[usize::from(expected)] += 1;
            }
        }
    }
    assert!(lit.iter().all(|n| *n > 500), "{lit:?}");
}

struct Render<'a> {
    p: &'a Pvr,
    vram: &'a [u8],
    size: [usize; 2],
    row_stride: usize,
    origin_x: usize,
    pixels: &'a mut [u32],
    #[cfg(feature = "profile")]
    work: [u64; 2],
    depth: &'a mut [f32],
    secondary: &'a mut [u32],
}
impl Pvr {
    pub(super) fn render(&mut self, vram: &[u8], passes: &[Pass]) -> Surface {
        let mut target = Surface::new(self);
        let count = target.width * target.height;
        let mut depth = Vec::new();
        let mut secondary = Vec::new();
        let background = self.background(vram);
        for (index, pass) in passes.iter().enumerate() {
            if index > 0 && !pass.keep_z {
                depth.fill(0.);
            }
            let bg = background.iter().take(if index == 0 { 2 } else { 0 });
            let limit = f32::from_bits(self.read(0x78));
            let mut prims: Vec<_> = bg
                .chain(&pass.triangles)
                .enumerate()
                .filter_map(|(submission, t)| {
                    let half = [target.width as f32 * 0.5, target.height as f32 * 0.5];
                    let mut prim = Primitive::in_viewport(t, limit, half)?;
                    prim.submission = submission;
                    Some(prim)
                })
                .collect();
            prims.sort_by(|a, b| {
                let rank = |p: &Primitive| match p.t.m.list {
                    0 => 0,
                    4 => 1,
                    2 => 2,
                    _ => 3,
                };
                let z = |p: &Primitive| p.t.v.iter().map(|v| v.z).fold(f32::INFINITY, f32::min);
                rank(a).cmp(&rank(b)).then_with(|| {
                    if pass.autosort && a.t.m.list == 2 {
                        z(a).total_cmp(&z(b))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
            });
            #[cfg(feature = "hardware")]
            if passes.len() == 1 && self.try_hardware(vram, pass, &prims, &mut target) {
                break;
            }
            let single_pass = passes.len() == 1;
            if !single_pass {
                depth.resize(count, 0.);
                secondary.resize(count, 0);
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::PvrTriangles, prims.len() as u64);
            Render {
                p: self,
                vram,
                size: [target.width, target.height],
                row_stride: target.width,
                origin_x: 0,
                pixels: &mut target.pixels,
                depth: &mut depth,
                secondary: &mut secondary,
                #[cfg(feature = "profile")]
                work: [0; 2],
            }
            .tiles(pass, &prims, single_pass);
        }
        self.queue_display(&target);
        target.resolve(self, vram);
        target
    }
    fn fog(&self, z: f32) -> f32 {
        let d = self.read(0xb8);
        let exp = d as i8 as i32;
        let density = if exp >= -119 {
            (d >> 8 & 255) as f32 * f32::from_bits(((exp + 120) as u32) << 23)
        } else {
            (d >> 8 & 255) as f32 / 128. * 2f32.powi(exp)
        };
        let arg = (density / z).clamp(1., 255.9999);
        let bits = arg.to_bits();
        let exponent = (bits >> 23) - 127;
        let inv_pow2 = f32::from_bits((127 - exponent) << 23);
        let m = arg * 16. * inv_pow2 - 16.;
        let pair = self.read(0x200 + 4 * (16 * exponent + m as u32));
        let first = (pair >> 8 & 255) as f32;
        let next = (pair & 255) as f32;
        (first + (next - first) * m.fract()) / 255.
    }
}
impl Render<'_> {
    fn row(&mut self, y: usize, pass: &Pass, prims: &[Primitive]) {
        let mut bins = vec![Vec::new(); self.size[0] / 32];
        for prim in prims {
            let [l, t, r, b] = prim.bounds;
            if y >= b || y + 32 <= t {
                continue;
            }
            for (i, bin) in bins
                .iter_mut()
                .enumerate()
                .take(r.div_ceil(32))
                .skip(l / 32)
            {
                if prim.visible(i * 32, y, self.size) {
                    bin.push(prim);
                }
            }
        }
        for (i, bin) in bins.iter().enumerate() {
            self.tile(i * 32, y, pass, bin);
        }
    }
    fn tile(&mut self, tx: usize, ty: usize, pass: &Pass, bin: &[&Primitive]) {
        let mid = bin.partition_point(|p| p.t.m.list & 1 == 0);
        let (draws, volumes) = bin.split_at(mid);
        let solid = draws.iter().take_while(|p| p.replaces()).count();
        let (solid, draws) = draws.split_at(solid);
        self.solid(pass, solid, volumes, [tx, ty]);
        groups::visit(draws, [tx, ty], |draws| {
            for (k, prim) in draws.iter().enumerate() {
                let adjacent = [k.wrapping_sub(1), k + 1].map(|n| {
                    draws.get(n).copied().filter(|p| {
                        let (first, second) = if p.submission < prim.submission {
                            (*p, *prim)
                        } else {
                            (*prim, *p)
                        };
                        second.t.continues_strip && first.submission + 1 == second.submission
                    })
                });
                self.draw(pass, prim, volumes, [tx, ty], adjacent);
            }
        });
    }

    /// Resolve visibility for opaque draws before shading, as the hardware
    /// does. A replacement fragment depends on nothing already in the tile,
    /// so only the last one to pass the depth test is worth computing.
    fn solid(
        &mut self,
        pass: &Pass,
        draws: &[&Primitive],
        volumes: &[&Primitive],
        [tx, ty]: [usize; 2],
    ) {
        const NONE: u32 = u32::MAX;
        let mut owner = [NONE; 1024];
        let mut heights = [0.; 1024];
        for (i, prim) in draws.iter().enumerate() {
            let (mode, write) = depth_state(prim.t.m, pass.autosort);
            prim.fragments([tx, ty], |x, y, _| {
                let Some((_, z)) = prim.depth(x, y) else {
                    return;
                };
                let depth = &mut self.depth[(y - ty) * self.row_stride + x - self.origin_x];
                if depth_test(mode, z, *depth) {
                    let cell = (y - ty) * 32 + x - tx;
                    owner[cell] = i as u32;
                    heights[cell] = z;
                    if write {
                        *depth = z;
                    }
                }
            });
        }
        let shadows = (!volumes.is_empty() && draws.iter().any(|p| p.t.m.pcw & 128 != 0))
            .then(|| shadow_mask(volumes, 1, [tx, ty], &heights));
        let source = (self.p, self.vram);
        let mut setups: Vec<Option<Setup>> = Vec::new();
        setups.resize_with(draws.len(), || None);
        for (cell, (&i, z)) in owner.iter().zip(heights).enumerate() {
            if i == NONE {
                continue;
            }
            let prim = draws[i as usize];
            let setup = setups[i as usize].get_or_insert_with(|| {
                Setup::new(source, pass, prim, volumes, [tx, ty], [None; 2])
            });
            let (x, y) = (tx + cell % 32, ty + cell / 32);
            let interior = setup.interior(prim.edges(x, y));
            let shadow = prim.t.m.pcw & 128 != 0
                && shadows.is_some_and(|rows| rows[cell / 32] >> (cell % 32) & 1 != 0);
            let weights = prim.weights(x, y);
            let Some((src, tsp)) = self.fragment(setup, x, y, weights, z, interior, shadow) else {
                continue;
            };
            let pixel = (y - ty) * self.row_stride + x - self.origin_x;
            self.pixels[pixel] = blend_fast(src, 0, tsp);
        }
    }

    fn draw(
        &mut self,
        pass: &Pass,
        prim: &Primitive,
        volumes: &[&Primitive],
        tile: [usize; 2],
        adjacent: [Option<&Primitive>; 2],
    ) {
        let (mode, write) = depth_state(prim.t.m, pass.autosort);
        let setup = Setup::new((self.p, self.vram), pass, prim, volumes, tile, adjacent);
        prim.fragments(tile, |x, y, edges| {
            let Some((weights, z)) = prim.depth(x, y) else {
                return;
            };
            let pixel = (y - tile[1]) * self.row_stride + x - self.origin_x;
            if !depth_test(mode, z, self.depth[pixel]) {
                return;
            }
            let interior = setup.interior(edges);
            let shadow = setup.has_shadow
                && shadowed(
                    volumes,
                    setup.volume_list,
                    x as f32 + 0.5,
                    y as f32 + 0.5,
                    z,
                );
            let Some((mut src, tsp)) = self.fragment(&setup, x, y, weights, z, interior, shadow)
            else {
                return;
            };
            if tsp & 1 << 25 != 0 {
                src = F32x4::unpack_argb8(self.secondary[pixel]).to_array();
            }
            let dest = if tsp & 1 << 24 != 0 {
                &mut self.secondary[pixel]
            } else {
                &mut self.pixels[pixel]
            };
            *dest = blend_fast(src, *dest, tsp);
            if write {
                self.depth[pixel] = z;
            }
        });
    }

    /// Color and blend state of one visible fragment, unless alpha rejects it.
    #[inline(always)]
    #[allow(
        clippy::too_many_arguments,
        reason = "hot pixel shader avoids extra struct packing"
    )]
    fn fragment(
        &mut self,
        setup: &Setup,
        x: usize,
        y: usize,
        weights: [f32; 2],
        z: f32,
        interior_quad: bool,
        shadow: bool,
    ) -> Option<(Color, u32)> {
        let prim = setup.prim;
        let m = prim.t.m;
        let second = usize::from(shadow && m.pcw & 64 != 0);
        let mut attr = prim.interpolate(second, weights, z);
        if second == 0
            && let Some(planes) = &setup.planes
        {
            for (uv, plane) in attr.uv.iter_mut().zip(planes) {
                if plane.dx != 0. || plane.dy != 0. {
                    *uv = plane.at(x, y, z.recip());
                }
            }
        }
        // Fragment varyings are rounded independently of the ISP
        // depth comparison. Keep the original Z for depth writes.
        let mut fragment_z = z;
        if let Some(planes) = &setup.colors[second] {
            let depth = planes.depth.at(x, y, 1.);
            if depth > 0. && depth.is_finite() {
                fragment_z = depth;
                attr.color = planes.color.each_ref().map(|p| p.at(x, y, 1.));
            }
        }
        #[cfg(feature = "profile")]
        {
            self.work[0] += 1;
            self.work[1] += u64::from(m.pcw & 8 != 0);
        }
        let mut src = self.shade(setup, second, attr, fragment_z, [x, y], interior_quad);
        if m.list == 4 {
            if (src[3] * 255.).round() < (self.p.read(0x11c) & 255) as f32 {
                return None;
            }
            src[3] = 1.;
        }
        if shadow && second == 0 {
            for c in &mut src[..3] {
                *c *= (self.p.read(0x74) & 255) as f32 / 256.;
            }
        }
        Some((src, m.tsp[second]))
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "hot pixel shader avoids extra struct packing"
    )]
    fn shade(
        &self,
        setup: &Setup,
        index: usize,
        attr: Attr,
        z: f32,
        pixel: [usize; 2],
        interior_quad: bool,
    ) -> Color {
        let prim = setup.prim;
        let m = prim.t.m;
        let (tsp, tcw) = (m.tsp[index], m.tcw[index]);
        let mut c = attr.color;
        let off = attr.offset;
        let fog = tsp >> 22 & 3;
        let projected = m.pcw & 2 != 0 && fog != 3;
        let shading = tsp >> 6 & 3;
        // On Mac GL the shader combines the texture product with the
        // projected varying before applying reciprocal depth. Dividing
        // first changes RGBA8 rounding at half-byte boundaries.
        let modulate = projected && m.pcw & 8 != 0 && matches!(shading, 1 | 3);
        if projected && !modulate {
            c = F32x4::from_array(c).div(F32x4::splat(z)).to_array();
        }
        if tsp & 1 << 20 == 0 {
            c[3] = 1.;
        }
        if fog == 3 {
            c = unpack(self.p.read(0xb0));
            c[3] = self.p.fog(z);
        }
        let bump = tcw >> 27 & 7 == 4;
        if m.pcw & 8 != 0 {
            let filter = prim.filter(index, attr.uv, z, pixel, setup.adjacent, interior_quad);
            let mut tex = filter.sample(&setup.samplers[index], attr.uv);
            if bump {
                let s = FRAC_PI_2 * (16. * tex[3] + tex[0]) / 17.;
                let r = TAU * ((16. * tex[1] + tex[2]) / 17. - off[2]);
                tex = [
                    1.,
                    1.,
                    1.,
                    (off[3] + off[0] * s.sin() + off[1] * s.cos() * r.cos()).clamp(0., 1.),
                ];
            } else if tsp & 1 << 19 != 0 {
                tex[3] = 1.;
            }
            c = match shading {
                0 => tex,
                1 => [c[0] * tex[0], c[1] * tex[1], c[2] * tex[2], tex[3]],
                2 => mix_rgb(c, tex, tex[3]),
                _ => std::array::from_fn(|i| c[i] * tex[i]),
            };
            if modulate {
                let d = F32x4::from_array(c).div(F32x4::splat(z)).to_array();
                let keep_a = c[3];
                c = d;
                if !(shading == 3 && tsp & 1 << 20 != 0) {
                    c[3] = keep_a;
                }
            }
            if m.pcw & 4 != 0 && !bump {
                for i in 0..3 {
                    c[i] += off[i];
                }
            }
        }
        if tsp & 1 << 21 != 0 {
            let min = unpack(self.p.read(0xc0));
            let max = unpack(self.p.read(0xbc));
            c = std::array::from_fn(|i| c[i].max(min[i]).min(max[i]));
        }
        if fog == 0 {
            c = mix_rgb(c, unpack(self.p.read(0xb0)), self.p.fog(z));
        }
        if fog == 1 && m.pcw & 4 != 0 && !bump {
            c = mix_rgb(c, unpack(self.p.read(0xb4)), off[3]);
        }
        if m.pcw & 8 != 0 && tcw >> 31 != 0 && tsp & 0x4000 != 0 && m.list != 4 {
            let alpha = (tsp >> 8 & 3) as f32 * 0.25;
            c = c.map(|v| v * if tsp & 0x2000 == 0 { 1. - alpha } else { alpha });
        }
        c
    }
}
fn mix_rgb(mut a: Color, b: Color, k: f32) -> Color {
    for i in 0..3 {
        a[i] += (b[i] - a[i]) * k;
    }
    a
}
