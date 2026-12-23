//! Implicit texture gradients for the Mac GL sampling path. See docs/pvr.md.
use super::{super::simd::F32x4, Color, Primitive};

#[derive(Default)]
pub(super) struct Filter {
    offset: [f32; 2],
    lod: f32,
}

impl Primitive<'_> {
    pub(super) fn filter(
        &self,
        index: usize,
        uv: [f32; 2],
        z: f32,
        pixel: [usize; 2],
        adjacent: [Option<&Primitive>; 2],
        interior_quad: bool,
    ) -> Filter {
        let m = self.t.m;
        let (tsp, tcw) = (m.tsp[index], m.tcw[index]);
        if tsp & 0x6000 == 0 {
            return Filter::default();
        }
        let planar = tcw & (1 << 26) != 0 && !matches!(tcw >> 27 & 7, 5 | 6);
        let mip = tcw >> 31 != 0 && !planar;
        let width = (8 << (tsp >> 3 & 7)) as f32;
        let height = if mip { width } else { (8 << (tsp & 7)) as f32 };
        let size = [width, height];
        let [a, b, c] = self.points;
        let [u, v, w] = &self.t.v;
        // Derivatives of projected UV relative to this sample, normalized
        // by its depth. The last component is the relative change in depth.
        let denom = self.area * z;
        let sx = c.y - a.y;
        let tx = a.y - b.y;
        let sy = a.x - c.x;
        let ty = b.x - a.x;

        let ru0 = (u.attr[index].uv[0] - uv[0]) * u.z;
        let rv0 = (v.attr[index].uv[0] - uv[0]) * v.z;
        let rw0 = (w.attr[index].uv[0] - uv[0]) * w.z;
        let ru1 = (u.attr[index].uv[1] - uv[1]) * u.z;
        let rv1 = (v.attr[index].uv[1] - uv[1]) * v.z;
        let rw1 = (w.attr[index].uv[1] - uv[1]) * w.z;

        let d0_v = rv0 - ru0;
        let d0_w = rw0 - ru0;
        let d1_v = rv1 - ru1;
        let d1_w = rw1 - ru1;
        let q = F32x4::from_array([
            d0_v * sx + d0_w * tx,
            d1_v * sx + d1_w * tx,
            d0_v * sy + d0_w * ty,
            d1_v * sy + d1_w * ty,
        ])
        .div(F32x4::splat(denom))
        .mul(F32x4::from_array([width, height, width, height]))
        .to_array();
        let dx = [q[0], q[1], ((v.z - u.z) * sx + (w.z - u.z) * tx) / denom];
        let dy = [q[2], q[3], ((v.z - u.z) * sy + (w.z - u.z) * ty) / denom];
        let shared =
            if !interior_quad && tsp >> 26 != 8 && (adjacent[0].is_some() || adjacent[1].is_some())
            {
                self.shared_gradients(index, pixel, size, adjacent)
            } else {
                None
            };
        let gradients = shared.unwrap_or_else(|| quad_gradients(dx, dy, pixel));
        let (axis, major, area) = footprint(gradients);
        if major <= 1. || !major.is_finite() {
            return Filter::default();
        }
        // Flycast requests trilinear filtering except on punch-through.
        let bias = if mip && m.list != 4 {
            match tsp >> 8 & 15 {
                1 => -4.,
                2 => -2.,
                3 => -1.,
                _ => 0.,
            }
        } else {
            f32::NEG_INFINITY
        };
        let (scale, lod) = tap_parameters(major, area, bias, width);
        let offset = [axis[0] * scale / width, axis[1] * scale / height];
        Filter { offset, lod }
    }

    // With fragment depth writes the Mac driver can coalesce blended
    // strip triangles sharing two vertex indices, but not replacement
    // draws. Only use mixed gradients for a fully covered fragment quad.
    fn shared_gradients(
        &self,
        index: usize,
        pixel: [usize; 2],
        size: [f32; 2],
        adjacent: [Option<&Primitive>; 2],
    ) -> Option<[[f32; 2]; 3]> {
        let [x, y] = pixel.map(|n| (n & !1) as f32 + 0.5);
        // Interior quads need no helper-lane interpolation. Check coverage
        // first, before evaluating four complete projected UVs.
        if self.covers(x, y)
            && self.covers(x + 1., y)
            && self.covers(x, y + 1.)
            && self.covers(x + 1., y + 1.)
        {
            return None;
        }
        let at = |x, y| {
            let sample = |p: &Primitive| {
                let (weights, depth) = p.sample(x, y)?;
                Some(p.interpolate(index, weights, depth).uv)
            };
            sample(self).or_else(|| adjacent.into_iter().flatten().find_map(sample))
        };
        let (a, b, c, d) = (
            at(x, y)?,
            at(x + 1., y)?,
            at(x, y + 1.)?,
            at(x + 1., y + 1.)?,
        );
        Some([b, c, d].map(|corner| [0, 1].map(|i| (corner[i] - a[i]) * size[i])))
    }
}

// Implicit derivatives compare neighboring fragments of the same 2x2
// quad, including helper positions outside the covered triangle.
fn quad_gradients(dx: [f32; 3], dy: [f32; 3], pixel: [usize; 2]) -> [[f32; 2]; 3] {
    if dx[2] == 0. && dy[2] == 0. {
        return [
            [dx[0], dx[1]],
            [dy[0], dy[1]],
            [dx[0] + dy[0], dx[1] + dy[1]],
        ];
    }
    let x = -((pixel[0] & 1) as f32);
    let y = -((pixel[1] & 1) as f32);
    let sv = F32x4::from_array([x, x + 1., x, x + 1.]);
    let tv = F32x4::from_array([y, y, y + 1., y + 1.]);
    let denom = F32x4::splat(1.)
        .add(F32x4::splat(dx[2]).mul(sv))
        .add(F32x4::splat(dy[2]).mul(tv));
    let u = F32x4::splat(dx[0])
        .mul(sv)
        .add(F32x4::splat(dy[0]).mul(tv))
        .div(denom)
        .to_array();
    let v = F32x4::splat(dx[1])
        .mul(sv)
        .add(F32x4::splat(dy[1]).mul(tv))
        .div(denom)
        .to_array();
    [
        [u[1] - u[0], v[1] - v[0]],
        [u[2] - u[0], v[2] - v[0]],
        [u[3] - u[0], v[3] - v[0]],
    ]
}

// A GL angle sweep gives two nearly linear segments per octant.
// The perpendicular extent is the texel area divided by the long axis.
fn footprint([dx, dy, opposite]: [[f32; 2]; 3]) -> ([f32; 2], f32, f32) {
    let length = |[x, y]: [f32; 2]| {
        let a = x.abs().max(y.abs());
        let b = x.abs().min(y.abs());
        (a + (12. / 64.) * b).max((49. / 64.) * a + (42. / 64.) * b)
    };
    // Projection need not preserve parallelograms. The long diagonal
    // is a direct corner difference, not the sum of the two edge slopes.
    let diagonal = |v: [f32; 2]| v.map(|n| n * (11. / 16.));
    let cross = [dx[0] - dy[0], dx[1] - dy[1]];
    let mut axis = dx;
    let mut major = length(dx);
    for direction in [dy, diagonal(opposite), diagonal(cross)] {
        let len = length(direction);
        if len > major {
            axis = direction;
            major = len;
        }
    }
    // Half the cross product of the two diagonals accounts for all
    // four projected corners, even across a shared strip edge.
    let cross = cross.map(sampler_precision);
    let opposite = opposite.map(sampler_precision);
    let area = 0.5 * (cross[0] * opposite[1] - cross[1] * opposite[0]).abs();
    (axis, major, area)
}

// The GL ramp has slope changes at quarter intervals in both length
// and log space. Approximate the two stages independently; an exact
// log2/exp2 round trip would lose the measured subtexel steps.
fn quarter(table: [f32; 5], x: f32) -> f32 {
    let at = x * 4.;
    let i = (at as usize).min(3);
    table[i] + (at - i as f32) * (table[i + 1] - table[i])
}

// The GL slope sweep resolves 12 mantissa bits at each input to the
// area and log stages, and 13 fractional bits in the log table itself.
fn sampler_precision(x: f32) -> f32 {
    f32::from_bits(x.to_bits() & !0x7ff)
}

const LOG: [f32; 5] = [0., 2637. / 8192., 4792. / 8192., 6614. / 8192., 1.];

// Clamping the mip level shrinks the sample separation by the
// reciprocal of the discarded extent, quantized per octave.
#[inline(always)]
fn reciprocal(log: f32) -> f32 {
    static EXP2_NEG_64: [f32; 65] = [
        64.0, 63.0, 63.0, 62.0, 61.0, 61.0, 60.0, 59.0, 59.0, 58.0, 57.0, 57.0, 56.0, 56.0, 55.0,
        54.0, 54.0, 53.0, 53.0, 52.0, 52.0, 51.0, 50.0, 50.0, 49.0, 49.0, 48.0, 48.0, 47.0, 47.0,
        46.0, 46.0, 45.0, 45.0, 44.0, 44.0, 43.0, 43.0, 42.0, 42.0, 41.0, 41.0, 41.0, 40.0, 40.0,
        39.0, 39.0, 38.0, 38.0, 38.0, 37.0, 37.0, 36.0, 36.0, 36.0, 35.0, 35.0, 35.0, 34.0, 34.0,
        33.0, 33.0, 33.0, 32.0, 32.0,
    ];
    let octave = log.floor();
    let idx = ((log - octave) * 64.).round() as usize;
    let num = if idx < EXP2_NEG_64.len() {
        EXP2_NEG_64[idx]
    } else {
        (64. * (-(idx as f32) / 64.).exp2()).round()
    };
    let oct_i = octave as i32;
    let den = if (-120..=120).contains(&oct_i) {
        f32::from_bits(((oct_i + 133) as u32) << 23)
    } else {
        64. * octave.exp2()
    };
    num / den
}

fn aspect_scale(ratio: f32) -> f32 {
    // A 4096-step GL sweep distinguishes independently quantized
    // segments from interpolation between shared exp2 endpoints.
    // Each pair is (origin, rise) in 1/4096 units of aspect minus one.
    const SEGMENTS: [(f32, f32); 4] = [
        (0., 775.),
        (774.75, 921.75),
        (1697., 1096.),
        (2792.5, 1303.5),
    ];
    let at = ratio * 4.;
    let i = (at as usize).min(3);
    let (origin, rise) = SEGMENTS[i];
    let length = (origin + rise * (at - i as f32)).round();
    (length / 16.).round() / 1024.
}

fn log_extent(x: f32) -> f32 {
    let x = x.max(1.);
    let octave = f32::from_bits(x.to_bits() & 0x7f80_0000);
    let fraction = quarter(LOG, sampler_precision(x) / octave - 1.);
    ((octave.to_bits() >> 23) - 127) as f32 + (fraction * 4096.).round() / 4096.
}

#[inline(always)]
fn pow2_bias(bias: f32) -> f32 {
    if bias == 0. {
        1.
    } else if bias == -1. {
        0.5
    } else if bias == -2. {
        0.25
    } else if bias == -4. {
        0.0625
    } else {
        bias.exp2()
    }
}

fn tap_parameters(major: f32, area: f32, bias: f32, width: f32) -> (f32, f32) {
    let minor = area / major;
    let base = bias == f32::NEG_INFINITY || minor.max(major * 0.5) * pow2_bias(bias) <= 1.;
    let long = log_extent(major);
    if base && major >= 2. * minor.max(1.) {
        // Saturation fixes separation at half a texel per tap.
        return (0.5 * reciprocal(long), 0.);
    }
    // Estimate area and length separately. Taking log(area / major)
    // instead would erase the change in weight at fixed minor extent.
    let short = (log_extent(area) - long).max(long - 1.).max(0.);
    if base {
        return (
            aspect_scale((long - short).clamp(0., 1.)) * reciprocal(short),
            0.,
        );
    }
    let max_lod = ((width.to_bits() >> 23) as i32 - 127) as f32;
    let lod = (short + bias).clamp(0., max_lod);
    let ratio = (long - short).clamp(0., 1.);
    let diff = (lod - short).min(0.);
    let exp_diff = if diff == 0. {
        1.
    } else if diff == bias {
        pow2_bias(bias)
    } else {
        diff.exp2()
    };
    // Tap separation uses the unrounded aspect; only the blend weight
    // drops to eight bits.
    let scale = aspect_scale(ratio) * exp_diff;
    (scale, (lod * 256.).round() / 256.)
}

#[test]
fn rgb565_half_steps_round_before_normalization() {
    let p = super::Pvr::default();
    let mut vram = vec![0; 32 * 32 * 2];
    for row in vram.as_chunks_mut::<64>().0 {
        row[..4].copy_from_slice(&[7, 0, 6, 0]);
    }
    // The 7 -> 6 ramp at 224/256 is 808.5 sampler units. Normalizing
    // before interpolation puts the result just below this tie.
    let uv = [1.375 / 32., 0.5 / 32.];
    let c = Filter::default().sample(&p, &vram, 0x2012, 0x0c000000, uv);
    assert_eq!(c[2], 809. / 4092.);
}

#[test]
fn packed_filter_rounds_once_after_combining_taps() {
    let p = super::Pvr::default();
    let mut vram = vec![0; 32 * 32 * 2];
    for y in 0..32 {
        for x in 0..32 {
            let bits = (((x * 13 + y * 23) % 32) << 11)
                | (((x * 9 + y * 17) % 64) << 5)
                | ((x * 7 + y * 11) % 32);
            let pos = (y * 32 + x) * 2;
            vram[pos..pos + 2].copy_from_slice(&(bits as u16).to_le_bytes());
        }
    }
    let uv = [(16.5 + 4. / 256.) / 32., 16.625 / 32.];
    let filter = Filter {
        offset: [0.1875 / 32., 0.],
        lod: 0.,
    };
    let c = filter.sample(&p, &vram, 0x2012, 0x0c000000, uv);
    // Mac GL RGBA32F capture: individual red taps returned 720 and
    // 621 in 12-bit units, but sampling the pair returned 670, not 670.5.
    assert_eq!(c, [670. / 4092., 2227. / 4095., 514. / 4092., 1.]);
}

#[test]
fn fourth_corner_changes_the_quad_area_without_rotating_the_major_axis() {
    for (delta, weight, offset) in [
        (0., 80., 37.34375),
        (0.125, 98., 29.46875),
        (-0.125, 62., 45.78125),
        (0.25, 116., 23.125),
        (-0.25, 43., 56.109375),
    ] {
        let (axis, major, area) = footprint([[1.75, 0.], [0., 1.25], [1.75, 1.25 + delta]]);
        assert_eq!(axis, [1.75, 0.]);
        let (_, lod) = tap_parameters(major, area, 0., 64.);
        assert_eq!(lod * 256., weight);
        let (scale, _) = tap_parameters(major, area, f32::NEG_INFINITY, 64.);
        assert!(
            (major * scale * 256. - offset).abs() < 0.025,
            "delta {delta}: {}",
            major * scale * 256.
        );
    }
}

#[test]
fn mip_weight_thresholds_include_sampler_input_precision() {
    // Alternate solid black and white mip levels, using slopes that
    // straddle weight transitions rather than exact powers of two.
    for (dx, dy, expected) in [
        (1.4, 1.35, 111.),
        (1.6, 1.25, 83.),
        (1.75, 1.1, 34.),
        (1.75, 1.4, 123.),
        (1.8, 1.1, 35.),
        (1.8, 1.3, 95.),
        (1.85, 1.35, 111.),
    ] {
        let (_, major, area) = footprint([[dx, 0.], [0., dy], [dx, dy]]);
        let (_, lod) = tap_parameters(major, area, 0., 64.);
        assert_eq!(lod * 256., expected, "{dx} x {dy}");
    }
}

#[test]
fn mip_ramp_uses_both_projected_area_and_major_axis() {
    // Alternating black and white mip levels expose the interpolation
    // weight directly. Equal minor lengths need not give equal weights.
    for (dx, dy, weight) in [
        (1.25, 1.25, 82.),
        (1.5, 1.5, 147.),
        (1.75, 1.75, 206.),
        (1.75, 1.25, 80.),
        (1.75, 1.5, 149.),
        (2., 1.25, 82.),
        (2.5, 1.25, 82.),
    ] {
        let mut t = super::Triangle::default();
        t.m.tsp[0] = 0x241b;
        t.m.tcw[0] = 1 << 31;
        for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (4., 0.), (0., 4.)]) {
            v.x = x;
            v.y = y;
            v.z = 1.;
            v.attr[0].uv = [x * dx / 64., y * dy / 64.];
        }
        let prim = Primitive::new(&t, 0.).unwrap();
        let filter = prim.filter(0, [0.; 2], 1., [0, 0], [None; 2], false);
        assert_eq!(filter.lod * 256., weight, "{dx} by {dy}");
    }
}

#[test]
fn tap_spacing_resolves_fractional_slope_transitions() {
    // Measured at 1/4096-texel intervals near three tap transitions.
    for (step, expected) in [
        (837, 51.),
        (838, 52.),
        (1765, 109.),
        (1766, 110.),
        (2877, 179.),
    ] {
        let major = 1. + step as f32 / 4096.;
        let (scale, _) = tap_parameters(major, 0., f32::NEG_INFINITY, 32.);
        assert_eq!(scale * 1024., expected, "slope {major}");
    }
}

#[test]
fn tap_spacing_follows_the_gl_minification_ramp() {
    // Moving the ramp center by 1/65536 texel reveals fractional offsets
    // even when a sample at the center would round to the same byte.
    for (dx, expected) in [
        ([1.0541, 0.], 3.703125),
        ([1.125, 0.], 8.71875),
        ([1.5, 0.], 48.375),
        ([1.75, 0.], 84.4375),
        ([2.125, 0.], 129.625),
        ([4.25, 0.], 129.625),
        ([5.41, 0.], 129.84375),
        ([5.411, 0.], 127.15625),
        ([1.5, 0.375], 54.75),
        ([1.25, 1.], 49.0625),
    ] {
        let mut t = super::Triangle::default();
        t.m.tsp[0] = 0x2012;
        for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (4., 0.), (0., 4.)]) {
            v.x = x;
            v.y = y;
            v.z = 1.;
            v.attr[0].uv = dx.map(|s| x * s / 32.);
        }
        let prim = Primitive::new(&t, 0.).unwrap();
        let filter = prim.filter(0, [0.; 2], 1., [0, 0], [None; 2], false);
        let observed = filter.offset[0] * 32. * 256.;
        assert!(
            (observed - expected).abs() <= 1. / 64.,
            "{dx:?}: {observed} vs {expected}"
        );
    }
}

#[test]
fn projected_diagonal_uses_the_opposite_quad_corner() {
    let mut t = super::Triangle::default();
    t.m.tsp[0] = 0x2012;
    for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (4., 0.), (0., 4.)]) {
        v.x = x;
        v.y = y;
        v.z = 1. - (x + y - 1.) / 8.;
        v.attr[0].uv[0] = (x + y - 1.) * 0.75 / (32. * v.z);
    }
    let prim = Primitive::new(&t, 0.).unwrap();
    let filter = prim.filter(0, [0.; 2], 1., [0, 0], [None; 2], false);
    // The diagonal spans two texels after projection; the GL sample of
    // the black center between white neighbors is 33/256 to 8-bit precision.
    assert_eq!((filter.offset[0] * 32. * 256.).round(), 33.);
}

impl Filter {
    #[inline(always)]
    pub(super) fn sample(
        &self,
        p: &super::Pvr,
        vram: &[u8],
        tsp: u32,
        tcw: u32,
        uv: [f32; 2],
    ) -> Color {
        let color = if self.offset == [0.; 2] {
            if self.lod == 0. {
                p.sample_as::<true>(vram, tsp, tcw, uv, 0.)
            } else {
                let a = p.sample_as::<true>(vram, tsp, tcw, uv, self.lod.floor());
                let mix = self.lod.fract();
                if mix == 0. {
                    a
                } else {
                    let b = p.sample_as::<true>(vram, tsp, tcw, uv, self.lod.ceil());
                    F32x4::from_array(a)
                        .lerp(F32x4::from_array(b), mix)
                        .to_array()
                }
            }
        } else {
            let uv_a = [uv[0] + self.offset[0], uv[1] + self.offset[1]];
            let uv_b = [uv[0] - self.offset[0], uv[1] - self.offset[1]];
            let lo = self.lod.floor();
            let mix = self.lod.fract();
            let (ta, tb) = if mix == 0. {
                (
                    F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_a, lo)),
                    F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_b, lo)),
                )
            } else {
                let hi = self.lod.ceil();
                let a0 = F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_a, lo));
                let a1 = F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_a, hi));
                let b0 = F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_b, lo));
                let b1 = F32x4::from_array(p.sample_as::<true>(vram, tsp, tcw, uv_b, hi));
                (a0.lerp(a1, mix), b0.lerp(b1, mix))
            };
            ta.add(tb).mul(F32x4::splat(0.5)).to_array()
        };
        super::super::texture::finish(tcw, color)
    }
}
