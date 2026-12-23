use super::{
    Pvr,
    ta::{Color, unpack},
};

fn expand<const PACKED: bool>(format: u32, bits: u32) -> Color {
    // The 32-bit texture converter fills low bits by replication. Scaling
    // directly to [0,1] rounds a few RGB555/565 channels differently.
    let chan = |shift: u32, mask: u32| {
        let n = (bits >> shift) & mask;
        if PACKED {
            // Keep native channel units through all taps and mip levels.
            // Dividing here can move exact half steps below the rounding tie.
            return n as f32;
        }
        let byte = match mask {
            31 => (n << 3) | (n >> 2),
            63 => (n << 2) | (n >> 4),
            _ => n * (255 / mask),
        };
        byte as f32 / 255.
    };
    match format {
        1 => [chan(11, 31), chan(5, 63), chan(0, 31), 1.],
        2 | 4 => [chan(8, 15), chan(4, 15), chan(0, 15), chan(12, 15)],
        3 => unpack(bits),
        _ => [chan(10, 31), chan(5, 31), chan(0, 31), chan(15, 1)],
    }
}
fn wrap(x: i32, size: usize, clamp: bool, mirror: bool) -> usize {
    if clamp {
        return x.clamp(0, size as i32 - 1) as usize;
    }
    let n = x as usize;
    (if mirror && n & size != 0 { !n } else { n }) & (size - 1)
}
/// Interleave low coordinates (Y first); the longer dimension indexes
/// consecutive squares rather than leaving holes in a rectangular texture.
fn morton(x: usize, y: usize, side: usize) -> usize {
    // All levels are powers of two, and wrapped coordinates fit ten
    // bits. Only the longer axis can contribute a whole square.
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
    std::array::from_fn(|i| (color[i] * units[i]).round() / scale[i])
}

impl Pvr {
    #[cfg(test)]
    pub(super) fn sample(&self, vram: &[u8], tsp: u32, tcw: u32, uv: [f32; 2], lod: f32) -> Color {
        finish(tcw, self.sample_as::<true>(vram, tsp, tcw, uv, lod))
    }

    // gltex.cpp uploads 16-bit textures directly on macOS. The independent
    // TexConvFP32 oracle instead requests the 32-bit staging conversion.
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
        let texel = |u: i32, v: i32| {
            let x = wrap(u, width, tsp & (1 << 16) != 0, tsp & (1 << 18) != 0);
            let y = wrap(v, height, tsp & (1 << 15) != 0, tsp & (1 << 17) != 0);
            let i = if planar {
                y * stride + x
            } else {
                morton(x, y, width.min(height))
            };
            // Mips are stored smallest first, starting after three pad texels.
            let start = if mip { 3 + (width * width - 1) / 3 } else { 0 };
            self.texel::<PACKED>(vram, tcw, i, start, planar)
        };
        let x = uv[0] * width as f32;
        let y = uv[1] * height as f32;
        if tsp & 0x6000 == 0 {
            return texel(x.floor() as i32, y.floor() as i32);
        }
        // The Mac GL sampler snaps linear weights to 1/256 of a texel.
        let coord = |n: f32| (n - 0.5).mul_add(256., 0.5).floor() / 256.;
        let x = coord(x);
        let y = coord(y);
        let u = x.floor() as i32;
        let v = y.floor() as i32;
        let mix = |a: Color, b: Color, f: f32| std::array::from_fn(|i| a[i] + (b[i] - a[i]) * f);
        let row = |j| mix(texel(u, j), texel(u.saturating_add(1), j), x - x.floor());
        mix(row(v), row(v.saturating_add(1)), y - y.floor())
    }
    fn texel<const PACKED: bool>(
        &self,
        vram: &[u8],
        tcw: u32,
        index: usize,
        start: usize,
        planar: bool,
    ) -> Color {
        let base = (tcw as usize & 0x1fffff) * 8;
        let fmt = tcw >> 27 & 7;
        let per_word = match fmt {
            5 => 16,
            6 => 8,
            _ => 4,
        };
        let read = |addr: usize| vram[addr & 0x7fffff];
        let (addr, i) = if tcw & (1 << 30) != 0 {
            // The 1x1 VQ level takes the lower-right sample. A lone YUV
            // texel has no chroma partner, so use the 2x2 level for VQ.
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
        if fmt == 3 && start == 3 && tcw & (1 << 30) == 0 {
            return expand::<false>(1, u16::from_le_bytes([read(p), read(p + 1)]) as u32);
        }
        if fmt == 3 {
            let dx = if planar { 2 } else { 4 };
            let y = read(p + 1) as i32;
            let u = read(p & !dx) as i32 - 128;
            let v = read(p | dx) as i32 - 128;
            return [
                y + v * 11 / 8,
                y - (11 * u + 22 * v) / 32,
                y + 110 * u / 64,
                255,
            ]
            .map(|c| c.clamp(0, 255) as f32 / 255.);
        }
        expand::<PACKED>(fmt, u16::from_le_bytes([read(p), read(p + 1)]) as u32)
    }
}
