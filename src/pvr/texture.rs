use super::{
    Pvr,
    simd::F32x4,
    ta::{Color, unpack},
};

static SPREAD: [u32; 1024] = {
    let mut table = [0; 1024];
    let mut i = 0;
    while i < table.len() {
        let mut v = i as u32;
        v = (v | v << 8) & 0x00ff00ff;
        v = (v | v << 4) & 0x0f0f0f0f;
        v = (v | v << 2) & 0x33333333;
        table[i] = (v | v << 1) & 0x55555555;
        i += 1;
    }
    table
};

#[inline(always)]
fn expand_rgb565<const PACKED: bool>(bits: u32) -> F32x4 {
    if PACKED {
        F32x4::from_array([
            ((bits >> 11) & 31) as f32,
            ((bits >> 5) & 63) as f32,
            (bits & 31) as f32,
            1.0,
        ])
    } else {
        let r = (bits >> 11) & 31;
        let g = (bits >> 5) & 63;
        let b = bits & 31;
        F32x4::from_array([
            ((r << 3) | (r >> 2)) as f32 / 255.,
            ((g << 2) | (g >> 4)) as f32 / 255.,
            ((b << 3) | (b >> 2)) as f32 / 255.,
            1.,
        ])
    }
}

#[inline(always)]
fn expand_argb4444<const PACKED: bool>(bits: u32) -> F32x4 {
    if PACKED {
        F32x4::from_array([
            ((bits >> 8) & 15) as f32,
            ((bits >> 4) & 15) as f32,
            (bits & 15) as f32,
            ((bits >> 12) & 15) as f32,
        ])
    } else {
        F32x4::from_array([
            (((bits >> 8) & 15) * 17) as f32 / 255.,
            (((bits >> 4) & 15) * 17) as f32 / 255.,
            ((bits & 15) * 17) as f32 / 255.,
            (((bits >> 12) & 15) * 17) as f32 / 255.,
        ])
    }
}

#[inline(always)]
fn expand_argb1555<const PACKED: bool>(bits: u32) -> F32x4 {
    if PACKED {
        F32x4::from_array([
            ((bits >> 10) & 31) as f32,
            ((bits >> 5) & 31) as f32,
            (bits & 31) as f32,
            ((bits >> 15) & 1) as f32,
        ])
    } else {
        let r = (bits >> 10) & 31;
        let g = (bits >> 5) & 31;
        let b = bits & 31;
        let a = (bits >> 15) & 1;
        F32x4::from_array([
            ((r << 3) | (r >> 2)) as f32 / 255.,
            ((g << 3) | (g >> 2)) as f32 / 255.,
            ((b << 3) | (b >> 2)) as f32 / 255.,
            (a * 255) as f32 / 255.,
        ])
    }
}

#[inline(always)]
fn expand<const PACKED: bool>(format: u32, bits: u32) -> F32x4 {
    match format {
        1 => expand_rgb565::<PACKED>(bits),
        2 | 4 => expand_argb4444::<PACKED>(bits),
        3 => F32x4::from_array(unpack(bits)),
        _ => expand_argb1555::<PACKED>(bits),
    }
}

#[inline(always)]
fn wrap(x: i32, size: usize, clamp: bool, mirror: bool) -> usize {
    if clamp {
        return x.clamp(0, size as i32 - 1) as usize;
    }
    let n = x as usize;
    (if mirror && n & size != 0 { !n } else { n }) & (size - 1)
}

/// Interleave low coordinates (Y first); the longer dimension indexes
/// consecutive squares rather than leaving holes in a rectangular texture.
#[inline(always)]
fn morton(x: usize, y: usize, side: usize) -> usize {
    let mask = side - 1;
    let block = ((x | y) & !mask) * side;
    block | ((SPREAD[x & mask] << 1) | SPREAD[y & mask]) as usize
}

#[test]
fn rectangular_levels_match_bit_interleaving() {
    for level in 0..=10 {
        let side = 1 << level;
        for long in 0usize..1024 {
            let short = long.wrapping_mul(73usize) & (side - 1);
            for (x, y) in [(long, short), (short, long)] {
                let mut expected = long / side * side * side;
                for bit in 0..level {
                    expected |= ((x >> bit & 1) * 2 + (y >> bit & 1)) << (2 * bit);
                }
                assert_eq!(morton(x, y, side), expected);
            }
        }
    }
}

#[test]
fn twiddle_interleaves_all_ten_coordinate_bits() {
    for bit in 0..10 {
        assert_eq!(morton(1 << bit, 0, 1024), 2 << (2 * bit));
        assert_eq!(morton(0, 1 << bit, 1024), 1 << (2 * bit));
    }
    assert_eq!(morton(1023, 1023, 1024), 1024 * 1024 - 1);
    assert_eq!(morton(512, 0, 512), 512 * 512);
}

/// The Mac sampler keeps the largest whole multiple of each channel's range
/// that fits in 12 bits (31*132, 63*65, 255*16).
#[inline(always)]
fn channel_units(fmt: u32) -> Option<(Color, Color)> {
    match fmt {
        0 | 7 => Some(([132., 132., 132., 4080.], [4092., 4092., 4092., 4080.])),
        1 => Some(([132., 65., 132., 4080.], [4092., 4095., 4092., 4080.])),
        2 | 4 => Some(([272.; 4], [4080.; 4])),
        _ => None,
    }
}

#[inline(always)]
pub(super) fn finish(tcw: u32, color: Color) -> Color {
    let Some((units, scale)) = channel_units(tcw >> 27 & 7) else {
        return color;
    };
    F32x4::from_array(color)
        .mul(F32x4::from_array(units))
        .round_away()
        .div(F32x4::from_array(scale))
        .to_array()
}

#[inline(always)]
fn read_u16_8m(vram16: &[[u8; 2]; 0x40_0000], idx: usize) -> u32 {
    u16::from_le_bytes(vram16[idx & 0x3f_ffff]) as u32
}

/// Channel masks of a direct 16-bit format, and the powers of two that shift
/// the fields down. Scaling is exact, so it can follow the filter. Formats
/// without alpha read a constant one from bit 16.
#[inline(always)]
fn packed_fields(fmt: u32) -> ([u32; 4], [f32; 4]) {
    const fn shift(n: u32) -> f32 {
        1. / (1u32 << n) as f32
    }
    match fmt {
        1 => (
            [0xf800, 0x07e0, 0x001f, 0x1_0000],
            [shift(11), shift(5), 1., shift(16)],
        ),
        2 | 4 => (
            [0x0f00, 0x00f0, 0x000f, 0xf000],
            [shift(8), shift(4), 1., shift(12)],
        ),
        _ => (
            [0x7c00, 0x03e0, 0x001f, 0x8000],
            [shift(10), shift(5), 1., shift(15)],
        ),
    }
}

#[test]
fn packed_fields_match_scalar_expansion() {
    for fmt in [0, 1, 2, 4, 7] {
        let (masks, scale) = packed_fields(fmt);
        for bits in 0..=0xffff {
            assert_eq!(
                F32x4::fields(bits | 0x1_0000, masks)
                    .mul(F32x4::from_array(scale))
                    .to_array(),
                expand::<true>(fmt, bits).to_array()
            );
        }
    }
}

impl Pvr {
    #[cfg(test)]
    pub(super) fn sample(&self, vram: &[u8], tsp: u32, tcw: u32, uv: [f32; 2], lod: f32) -> Color {
        finish(tcw, self.sample_as::<true>(vram, tsp, tcw, uv, lod))
    }

    // gltex.cpp uploads 16-bit textures directly on macOS. The independent
    // TexConvFP32 oracle instead requests the 32-bit staging conversion.
    #[inline(always)]
    pub(super) fn sample_as<const PACKED: bool>(
        &self,
        vram: &[u8],
        tsp: u32,
        tcw: u32,
        uv: [f32; 2],
        lod: f32,
    ) -> Color {
        let fmt = tcw >> 27 & 7;
        let planar = tcw & (1 << 26) != 0 && !matches!(fmt, 5 | 6);
        let mip = tcw >> 31 != 0 && !planar;
        let top = 8usize << ((tsp >> 3) & 7);
        let width = if mip {
            top >> (lod.round() as u32).min(top.ilog2())
        } else {
            top
        };
        let height = if mip { width } else { 8usize << (tsp & 7) };
        let stride = if tcw & (1 << 25) != 0 && self.read(0xe4) & 31 != 0 {
            (self.read(0xe4) as usize & 31) * 32
        } else {
            width
        };
        let start = if mip { 3 + (width * width - 1) / 3 } else { 0 };
        let base = (tcw as usize & 0x1fffff) * 8;
        let vq = tcw & (1 << 30) != 0;
        let clamp_u = tsp & (1 << 16) != 0;
        let mirror_u = tsp & (1 << 18) != 0;
        let clamp_v = tsp & (1 << 15) != 0;
        let mirror_v = tsp & (1 << 17) != 0;

        let x = uv[0] * width as f32;
        let y = uv[1] * height as f32;
        if tsp & 0x6000 == 0 {
            let ux = wrap(x.floor() as i32, width, clamp_u, mirror_u);
            let vy = wrap(y.floor() as i32, height, clamp_v, mirror_v);
            let i = if planar {
                vy * stride + ux
            } else {
                morton(ux, vy, width.min(height))
            };
            return self
                .texel_fast::<PACKED>(vram, tcw, fmt, base, vq, i, start, planar)
                .to_array();
        }
        // The Mac GL sampler snaps linear weights to 1/256 of a texel.
        let fx_raw = (x - 0.5).mul_add(256., 0.5).floor() * (1.0 / 256.0);
        let fy_raw = (y - 0.5).mul_add(256., 0.5).floor() * (1.0 / 256.0);
        let fx_floor = fx_raw.floor();
        let fy_floor = fy_raw.floor();
        let u = fx_floor as i32;
        let v = fy_floor as i32;
        let wx = fx_raw - fx_floor;
        let wy = fy_raw - fy_floor;

        let x0 = wrap(u, width, clamp_u, mirror_u);
        let x1 = wrap(u.saturating_add(1), width, clamp_u, mirror_u);
        let y0 = wrap(v, height, clamp_v, mirror_v);
        let y1 = wrap(v.saturating_add(1), height, clamp_v, mirror_v);

        let (i00, i10, i01, i11) = if planar {
            let r0 = y0 * stride;
            let r1 = y1 * stride;
            (r0 + x0, r0 + x1, r1 + x0, r1 + x1)
        } else {
            let side = width.min(height);
            let mask = side - 1;
            let sx0 = (SPREAD[x0 & mask] << 1) as usize;
            let sx1 = (SPREAD[x1 & mask] << 1) as usize;
            let sy0 = SPREAD[y0 & mask] as usize;
            let sy1 = SPREAD[y1 & mask] as usize;
            let bx0 = x0 & !mask;
            let bx1 = x1 & !mask;
            let by0 = y0 & !mask;
            let by1 = y1 & !mask;
            (
                ((bx0 | by0) * side) | sx0 | sy0,
                ((bx1 | by0) * side) | sx1 | sy0,
                ((bx0 | by1) * side) | sx0 | sy1,
                ((bx1 | by1) * side) | sx1 | sy1,
            )
        };

        // Spell out the four taps: `array::map` is not reliably inlined, and
        // passing them through memory costs more than the filter itself.
        if let Ok(vram_arr) = <&[u8; 0x80_0000]>::try_from(vram)
            && !matches!(fmt, 3 | 5 | 6)
        {
            let vram16: &[[u8; 2]; 0x40_0000] = vram_arr.as_chunks::<2>().0.try_into().unwrap();
            let base16 = base >> 1;
            let (b00, b10, b01, b11) = if !vq {
                let first = base16 + start;
                (
                    read_u16_8m(vram16, first + i00),
                    read_u16_8m(vram16, first + i10),
                    read_u16_8m(vram16, first + i01),
                    read_u16_8m(vram16, first + i11),
                )
            } else {
                let codes = base + 2048 + (start >> 2);
                let fetch = |i: usize| {
                    let code = vram_arr[(codes + (i >> 2)) & 0x7f_ffff] as usize;
                    let slot = if start == 3 { 3 } else { i & 3 };
                    read_u16_8m(vram16, base16 + (code << 2) + slot)
                };
                (fetch(i00), fetch(i10), fetch(i01), fetch(i11))
            };
            if PACKED {
                let (masks, scale) = packed_fields(fmt);
                let c00 = F32x4::fields(b00 | 0x1_0000, masks);
                let c10 = F32x4::fields(b10 | 0x1_0000, masks);
                let c01 = F32x4::fields(b01 | 0x1_0000, masks);
                let c11 = F32x4::fields(b11 | 0x1_0000, masks);
                return c00
                    .lerp(c10, wx)
                    .lerp(c01.lerp(c11, wx), wy)
                    .mul(F32x4::from_array(scale))
                    .to_array();
            }
            let (c00, c10) = (expand::<false>(fmt, b00), expand::<false>(fmt, b10));
            let (c01, c11) = (expand::<false>(fmt, b01), expand::<false>(fmt, b11));
            return c00.lerp(c10, wx).lerp(c01.lerp(c11, wx), wy).to_array();
        }
        let texel = |i| self.texel_fast::<PACKED>(vram, tcw, fmt, base, vq, i, start, planar);
        let (c00, c10, c01, c11) = (texel(i00), texel(i10), texel(i01), texel(i11));
        let row0 = c00.lerp(c10, wx);
        let row1 = c01.lerp(c11, wx);
        row0.lerp(row1, wy).to_array()
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments, reason = "hot fast-path texel fetch")]
    fn texel_fast<const PACKED: bool>(
        &self,
        vram: &[u8],
        tcw: u32,
        fmt: u32,
        base: usize,
        vq: bool,
        index: usize,
        start: usize,
        planar: bool,
    ) -> F32x4 {
        let read = |addr: usize| vram[addr & 0x7fffff];
        // Fast path: non-VQ 16-bit uncompressed formats (RGB565, ARGB1555, ARGB4444, Bump, Reserved)
        if !vq && !matches!(fmt, 3 | 5 | 6) {
            let p = (base + (index + start) * 2) & 0x7fffff;
            let lo = vram[p];
            let hi = vram[(p + 1) & 0x7fffff];
            return expand::<PACKED>(fmt, u16::from_le_bytes([lo, hi]) as u32);
        }
        let per_word = match fmt {
            5 => 16,
            6 => 8,
            _ => 4,
        };
        let (addr, i) = if vq {
            let level = if start == 3 && fmt == 3 { 1 } else { start / 4 };
            let code = read(base + 2048 + level + index / per_word);
            let slot = if start == 3 { 3 } else { index % per_word };
            (base + 8 * code as usize, slot)
        } else {
            (base, index + start)
        };
        if matches!(fmt, 5 | 6) {
            let palette = if fmt == 5 {
                ((tcw >> 17) & 0x3f0) | ((read(addr + i / 2) as u32 >> ((i & 1) * 4)) & 15)
            } else {
                ((tcw >> 17) & 0x300) | read(addr + i) as u32
            };
            return expand::<false>(self.read(0x108) & 3, self.read(0x1000 + palette * 4));
        }
        let p = addr + i * 2;
        if fmt == 3 && start == 3 && !vq {
            return expand::<false>(1, u16::from_le_bytes([read(p), read(p + 1)]) as u32);
        }
        if fmt == 3 {
            let dx = if planar { 2 } else { 4 };
            let y = read(p + 1) as i32;
            let u = read(p & !dx) as i32 - 128;
            let v = read(p | dx) as i32 - 128;
            return F32x4::from_array([
                (y + v * 11 / 8).clamp(0, 255) as f32 / 255.,
                (y - (11 * u + 22 * v) / 32).clamp(0, 255) as f32 / 255.,
                (y + 110 * u / 64).clamp(0, 255) as f32 / 255.,
                1.,
            ]);
        }
        expand::<PACKED>(fmt, u16::from_le_bytes([read(p), read(p + 1)]) as u32)
    }
}

/// Texture state of one draw, decoded once for all its samples.
pub(super) struct Sampler<'a> {
    pvr: &'a Pvr,
    vram: &'a [u8],
    tsp: u32,
    tcw: u32,
    /// Present for the 16-bit formats that filter as raw bit fields.
    direct: Option<Direct<'a>>,
}

struct Direct<'a> {
    vram: &'a [u8; 0x80_0000],
    texels: &'a [[u8; 2]; 0x40_0000],
    masks: [u32; 4],
    /// Final rounding of `finish`, including the shift down of each field.
    units: F32x4,
    range: F32x4,
    base: usize,
    width: usize,
    height: usize,
    stride: usize,
    vq: bool,
    planar: bool,
    mip: bool,
    nearest: bool,
    clamp: [bool; 2],
    mirror: [bool; 2],
}

impl<'a> Sampler<'a> {
    pub(super) fn new(pvr: &'a Pvr, vram: &'a [u8], tsp: u32, tcw: u32) -> Self {
        Self {
            pvr,
            vram,
            tsp,
            tcw,
            direct: Direct::new(pvr, vram, tsp, tcw),
        }
    }

    /// Average two taps either side of `uv`, blending mip levels at each.
    #[inline(always)]
    pub(super) fn sample(&self, uv: [f32; 2], offset: [f32; 2], lod: f32) -> Color {
        if let Some(direct) = &self.direct {
            let color = taps(uv, offset, lod, |uv, lod| direct.texel(uv, lod));
            return color
                .mul(direct.units)
                .round_away()
                .div(direct.range)
                .to_array();
        }
        self.sample_general(uv, offset, lod)
    }

    #[inline(never)]
    fn sample_general(&self, uv: [f32; 2], offset: [f32; 2], lod: f32) -> Color {
        let (tsp, tcw) = (self.tsp, self.tcw);
        let color = taps(uv, offset, lod, |uv, lod| {
            F32x4::from_array(self.pvr.sample_as::<true>(self.vram, tsp, tcw, uv, lod))
        });
        finish(tcw, color.to_array())
    }
}

#[inline(always)]
fn taps(uv: [f32; 2], offset: [f32; 2], lod: f32, texel: impl Fn([f32; 2], f32) -> F32x4) -> F32x4 {
    let (low, mix) = (lod.floor(), lod.fract());
    let tap = |uv| {
        let a = texel(uv, low);
        if mix == 0. {
            a
        } else {
            a.lerp(texel(uv, lod.ceil()), mix)
        }
    };
    if offset == [0.; 2] {
        return tap(uv);
    }
    let a = tap([uv[0] + offset[0], uv[1] + offset[1]]);
    let b = tap([uv[0] - offset[0], uv[1] - offset[1]]);
    a.add(b).mul(F32x4::splat(0.5))
}

impl<'a> Direct<'a> {
    fn new(pvr: &Pvr, vram: &'a [u8], tsp: u32, tcw: u32) -> Option<Self> {
        let fmt = tcw >> 27 & 7;
        if matches!(fmt, 3 | 5 | 6) {
            return None;
        }
        let vram: &[u8; 0x80_0000] = vram.try_into().ok()?;
        let planar = tcw & 1 << 26 != 0;
        let mip = tcw >> 31 != 0 && !planar;
        let width = 8 << (tsp >> 3 & 7);
        let row = pvr.read(0xe4) as usize & 31;
        let (masks, shift) = packed_fields(fmt);
        let (units, range) = channel_units(fmt)?;
        Some(Self {
            vram,
            texels: vram.as_chunks::<2>().0.try_into().unwrap(),
            masks,
            units: F32x4::from_array(units).mul(F32x4::from_array(shift)),
            range: F32x4::from_array(range),
            base: (tcw as usize & 0x1f_ffff) * 8,
            width,
            height: if mip { width } else { 8 << (tsp & 7) },
            stride: if tcw & 1 << 25 != 0 && row != 0 {
                row * 32
            } else {
                width
            },
            vq: tcw & 1 << 30 != 0,
            planar,
            mip,
            nearest: tsp & 0x6000 == 0,
            clamp: [tsp & 1 << 16 != 0, tsp & 1 << 15 != 0],
            mirror: [tsp & 1 << 18 != 0, tsp & 1 << 17 != 0],
        })
    }

    /// One filtered texel, each channel still scaled by its bit position.
    #[inline(always)]
    fn texel(&self, uv: [f32; 2], lod: f32) -> F32x4 {
        let (width, height, start) = if self.mip {
            let side = self.width >> (lod as u32).min(self.width.ilog2());
            (side, side, 3 + (side * side - 1) / 3)
        } else {
            (self.width, self.height, 0)
        };
        let x = uv[0] * width as f32;
        let y = uv[1] * height as f32;
        let column = |x| wrap(x, width, self.clamp[0], self.mirror[0]);
        let row = |y| wrap(y, height, self.clamp[1], self.mirror[1]);
        let side = width.min(height);
        if self.nearest {
            let (x, y) = (column(x.floor() as i32), row(y.floor() as i32));
            let i = if self.planar {
                y * self.stride + x
            } else {
                morton(x, y, side)
            };
            return self.fetch(i, start);
        }
        // The Mac GL sampler snaps linear weights to 1/256 of a texel.
        let fx = (x - 0.5).mul_add(256., 0.5).floor() * (1. / 256.);
        let fy = (y - 0.5).mul_add(256., 0.5).floor() * (1. / 256.);
        let (left, top) = (fx.floor(), fy.floor());
        let (wx, wy) = (fx - left, fy - top);
        let (left, top) = (left as i32, top as i32);
        let (x0, x1) = (column(left), column(left.saturating_add(1)));
        let (y0, y1) = (row(top), row(top.saturating_add(1)));
        let [i00, i10, i01, i11] = if self.planar {
            let (y0, y1) = (y0 * self.stride, y1 * self.stride);
            [y0 + x0, y0 + x1, y1 + x0, y1 + x1]
        } else {
            // Both the interleaved bits and the square index combine by OR.
            let part = |n: usize| ((n & !(side - 1)) * side, SPREAD[n & (side - 1)] as usize);
            let ((bx0, sx0), (bx1, sx1)) = (part(x0), part(x1));
            let ((by0, sy0), (by1, sy1)) = (part(y0), part(y1));
            let (x0, x1) = (bx0 | sx0 << 1, bx1 | sx1 << 1);
            let (y0, y1) = (by0 | sy0, by1 | sy1);
            [x0 | y0, x1 | y0, x0 | y1, x1 | y1]
        };
        // A field has at most six significant bits and each weight eight, so
        // every product and sum is exact whatever the order of evaluation.
        let w11 = wx * wy;
        let w10 = wx - w11;
        let w01 = wy - w11;
        let w00 = (1. - wx) - w01;
        let near = self
            .fetch(i00, start)
            .mul(F32x4::splat(w00))
            .add(self.fetch(i10, start).mul(F32x4::splat(w10)));
        let far = self
            .fetch(i01, start)
            .mul(F32x4::splat(w01))
            .add(self.fetch(i11, start).mul(F32x4::splat(w11)));
        near.add(far)
    }

    #[inline(always)]
    fn fetch(&self, i: usize, start: usize) -> F32x4 {
        let at = if self.vq {
            let code = self.vram[(self.base + 2048 + (start >> 2) + (i >> 2)) & 0x7f_ffff];
            // The smallest level is stored in the last texel of its block.
            let slot = if start == 3 { 3 } else { i & 3 };
            (self.base >> 1) + (usize::from(code) << 2) + slot
        } else {
            (self.base >> 1) + start + i
        };
        // Bit 16 supplies constant alpha to the formats without it.
        F32x4::fields(read_u16_8m(self.texels, at) | 0x1_0000, self.masks)
    }
}

#[test]
fn sampler_matches_the_general_path_for_every_direct_state() {
    let mut seed = 1u32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut pvr = Pvr::default();
    let mut vram = vec![0; 0x80_0000];
    for word in vram.as_chunks_mut::<4>().0 {
        *word = random().to_le_bytes();
    }
    pvr.regs[0xe4 / 4] = 5;
    let mut compared = 0;
    for i in 0..60_000 {
        let tsp = random() & 0x7_e03f;
        let tcw = random();
        let mut unit = |span: f32| (random() as f32 / u32::MAX as f32 - 0.5) * span;
        let mut uv = [unit(6.), unit(6.)];
        // Projection can overflow, and texel centers are filter ties.
        match i % 16 {
            0 => uv[i / 16 % 2] = [f32::NAN, f32::INFINITY, -f32::INFINITY, 1e30][i / 32 % 4],
            1 => uv = uv.map(|n| (n * 16.).round() / 16.),
            _ => {}
        }
        let offset = if i % 3 == 0 {
            [0.; 2]
        } else {
            [unit(0.1), unit(0.1)]
        };
        let mip = tcw >> 31 != 0 && tcw & 1 << 26 == 0;
        let lod = if mip {
            [0., 1., unit(3.) + 1.5, unit(6.) + 3.][i % 4]
        } else {
            0.
        };
        let sampler = Sampler::new(&pvr, &vram, tsp, tcw);
        if sampler.direct.is_some() {
            let bits = |c: Color| c.map(|n| if n.is_nan() { u32::MAX } else { n.to_bits() });
            assert_eq!(
                bits(sampler.sample(uv, offset, lod)),
                bits(sampler.sample_general(uv, offset, lod)),
                "tsp={tsp:#x} tcw={tcw:#x} uv={uv:?} offset={offset:?} lod={lod}"
            );
            compared += 1;
        }
    }
    assert!(compared > 30_000);
}
