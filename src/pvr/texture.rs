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

#[inline(always)]
pub(super) fn finish(tcw: u32, color: Color) -> Color {
    let fmt = tcw >> 27 & 7;
    // The Mac sampler keeps the largest whole multiple of each
    // channel's range that fits in 12 bits (31*132, 63*65, 255*16).
    let (units, scale) = match fmt {
        0 | 7 => ([132., 132., 132., 4080.], [4092., 4092., 4092., 4080.]),
        1 => ([132., 65., 132., 4080.], [4092., 4095., 4092., 4080.]),
        2 | 4 => ([272.; 4], [4080.; 4]),
        _ => return color,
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

        let index = [i00, i10, i01, i11];
        if let Ok(vram_arr) = <&[u8; 0x80_0000]>::try_from(vram)
            && !matches!(fmt, 3 | 5 | 6)
        {
            let vram16: &[[u8; 2]; 0x40_0000] = vram_arr.as_chunks::<2>().0.try_into().unwrap();
            let base16 = base >> 1;
            let bits = if !vq {
                index.map(|i| read_u16_8m(vram16, base16 + start + i))
            } else {
                let codes = base + 2048 + (start >> 2);
                index.map(|i| {
                    let code = vram_arr[(codes + (i >> 2)) & 0x7f_ffff] as usize;
                    let slot = if start == 3 { 3 } else { i & 3 };
                    read_u16_8m(vram16, base16 + (code << 2) + slot)
                })
            };
            if PACKED {
                let (masks, scale) = packed_fields(fmt);
                let [c00, c10, c01, c11] = bits.map(|bits| F32x4::fields(bits | 0x1_0000, masks));
                return c00
                    .lerp(c10, wx)
                    .lerp(c01.lerp(c11, wx), wy)
                    .mul(F32x4::from_array(scale))
                    .to_array();
            }
            let [c00, c10, c01, c11] = bits.map(|bits| expand::<false>(fmt, bits));
            return c00.lerp(c10, wx).lerp(c01.lerp(c11, wx), wy).to_array();
        }
        let [c00, c10, c01, c11] =
            index.map(|i| self.texel_fast::<PACKED>(vram, tcw, fmt, base, vq, i, start, planar));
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
