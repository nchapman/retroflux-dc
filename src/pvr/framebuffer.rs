use super::{Pvr, narrow, word};

mod state;

/// Native active picture, top row first, opaque 0xffRRGGBB.
#[derive(Clone, Default)]
pub(crate) struct Scanout {
    pub(crate) rate: f64,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) pixels: Vec<u32>,
}

impl Pvr {
    // transform_matrix.cpp getVideoShift and gles/postprocess.cpp.
    // Unit scale at 480 lines, 100% stretch. The display origin belongs to
    // presentation, not guest addressing or feedback from VRAM.
    pub(super) fn position(&self, mut frame: Scanout) -> Option<Scanout> {
        // retro_resize_renderer ignores transient unprogrammed dimensions.
        if frame.width < 4 || frame.height < 4 {
            return None;
        }
        let load = self.read(0xd8);
        let vga = self.read(0x44) & (1 << 23) != 0;
        let origin = |addr, center| (self.read(addr) & 1023) as i32 - center;
        let x = match load & 1023 {
            857 => origin(0xec, if vga { 0xa8 } else { 0xa4 }),
            863 => origin(0xec, 0xae),
            _ => 0,
        };
        let y = match (load >> 16) & 1023 {
            524 => origin(0xf0, if vga { 0x28 } else { 0x12 }),
            262 => origin(0xf0, 0x11),
            624 => origin(0xf0, 0x2d),
            312 => origin(0xf0, 0x2e),
            _ => 0,
        };
        let border = 0xff000000 | self.read(0x40);
        shift(&mut frame.pixels, y * frame.width as i32, border);
        if x != 0 {
            for row in frame.pixels.chunks_exact_mut(frame.width) {
                shift(row, x, border);
            }
        }
        Some(frame)
    }

    pub(super) fn swap_display(&mut self, address: u32) {
        if self.display.write_address == Some(address)
            && let Some(frame) = self.display.queued.take()
        {
            self.display.image = Some(frame);
            self.display.presented = true;
        }
    }

    // The default libretro renderer presents the full-color TA output, not
    // the packed, potentially interlaced framebuffer used for CPU readback.
    pub(super) fn queue_display(&mut self, target: &Surface) {
        if target.is_texture() {
            return;
        }
        let ctrl = self.read(0x44);
        let interlaced = self.read(0xd0) & 16 != 0;
        let mut limit = if !interlaced && ctrl & (1 << 23) == 0 {
            240
        } else {
            480
        };
        let scale = (self.read(0xf4) & 0xffff) as usize;
        if !interlaced && !matches!(scale, 0 | 1024 | 1025) {
            limit = limit * scale / 1024;
        }
        if ctrl & 2 != 0 {
            limit /= 2;
        }
        let height = limit.min(target.height);
        let pixels = target.pixels[..target.width * height]
            .iter()
            .map(|&p| p | 0xff000000)
            .collect();
        self.display.queued = self.position(Scanout {
            width: target.width,
            height,
            pixels,
            rate: self.field_rate(),
        });
        self.swap_display(self.read(0x50));
    }

    pub(crate) fn scanout(&self, vram: &[u8]) -> Scanout {
        let control = self.read(0x44);
        let size = self.read(0x5c) as usize;
        let format = (control >> 2) & 3;
        let bpp = [2, 2, 3, 4][format as usize];
        let bytes = ((size & 1023) + 1) * 4;
        let width = bytes / bpp;
        let mut height = ((size >> 10) & 1023) + 1;
        let modulus = ((size >> 20) & 1023) as isize - 1;
        // Packed RGB consumes whole longwords per row. Flycast converts padding
        // to whole pixels separately and aligns each bus fetch down to a word.
        let pad = modulus * 4 / bpp as isize;
        let mut stride = (width * bpp)
            .next_multiple_of(4)
            .wrapping_add_signed(pad * bpp as isize);
        let mut base = self.read(0x50) as usize;
        if self.read(0xd0) & 16 != 0 {
            let other = self.read(0x54) as usize;
            if stride == 2 * bytes && other == base + bytes {
                stride = bytes;
                height *= 2;
            } else if self.read(0x10c) & 1024 != 0 {
                base = other;
            }
        } else if control & (1 << 23) == 0 {
            height = height.min(240);
        }
        let border = 0xff000000 | self.read(0x40);
        let mut pixels = vec![border; width * height];
        if control & 1 != 0 && self.read(0xe8) & 8 == 0 {
            let low = (control >> 4) & 7;
            if let (1, Ok(vram8)) = (format, <&[u8; 0x80_0000]>::try_from(vram)) {
                let v16: &[[u8; 2]; 0x40_0000] = vram8.as_chunks::<2>().0.try_into().unwrap();
                let lo_mask = 0xff00_0000 | (low * 0x010001) | ((low & 3) << 8);
                for (y, row) in pixels.chunks_mut(width).enumerate() {
                    let row_base = (base + y * stride) & !3;
                    for (x, dst) in row.iter_mut().enumerate() {
                        let c = u32::from(u16::from_le_bytes(v16[narrow(row_base + x * 2) >> 1]));
                        *dst = lo_mask
                            | (((c >> 11) & 31) << 19)
                            | (((c >> 5) & 63) << 10)
                            | ((c & 31) << 3);
                    }
                }
            } else if let (0, Ok(vram8)) = (format, <&[u8; 0x80_0000]>::try_from(vram)) {
                let v16: &[[u8; 2]; 0x40_0000] = vram8.as_chunks::<2>().0.try_into().unwrap();
                let lo_mask = 0xff00_0000 | (low * 0x010101);
                for (y, row) in pixels.chunks_mut(width).enumerate() {
                    let row_base = (base + y * stride) & !3;
                    for (x, dst) in row.iter_mut().enumerate() {
                        let c = u32::from(u16::from_le_bytes(v16[narrow(row_base + x * 2) >> 1]));
                        *dst = lo_mask
                            | (((c >> 10) & 31) << 19)
                            | (((c >> 5) & 31) << 11)
                            | ((c & 31) << 3);
                    }
                }
            } else {
                for (y, row) in pixels.chunks_mut(width).enumerate() {
                    for (x, dst) in row.iter_mut().enumerate() {
                        let c = word(vram, ((base + y * stride) & !3) + x * bpp);
                        let rgb = match format {
                            0 => {
                                (((c >> 10) & 31) << 19)
                                    | (((c >> 5) & 31) << 11)
                                    | ((c & 31) << 3)
                                    | (low * 0x010101)
                            }
                            1 => {
                                (((c >> 11) & 31) << 19)
                                    | (((c >> 5) & 63) << 10)
                                    | ((c & 31) << 3)
                                    | (low * 0x010001)
                                    | ((low & 3) << 8)
                            }
                            _ => c,
                        };
                        *dst = 0xff000000 | rgb;
                    }
                }
            }
        }
        Scanout {
            rate: self.field_rate(),
            width,
            height,
            pixels,
        }
    }
}

fn shift(pixels: &mut [u32], delta: i32, border: u32) {
    let len = pixels.len();
    let n = (delta.unsigned_abs() as usize).min(len);
    if delta > 0 {
        pixels.copy_within(..len - n, n);
        pixels[..n].fill(border);
    } else if delta < 0 {
        pixels.copy_within(n.., 0);
        pixels[len - n..].fill(border);
    }
}

/// Pre-packed 32-bit word rows for narrow-VRAM framebuffer commit.
/// Built on the PVR worker thread so the main thread only writes
/// pre-packed words into the narrow bank-interleaved aperture.
pub(super) struct PackedCommit {
    base: usize,
    pitch: usize,
    top: usize,
    x_byte_offset: usize,
    row_words: usize,
    words: Vec<[u8; 4]>,
}

impl PackedCommit {
    pub(super) fn into_buf(self) -> Vec<[u8; 4]> {
        self.words
    }

    pub(super) fn apply(&self, vram: &mut [u8]) -> bool {
        if self.row_words == 0 {
            return true;
        }
        let Ok(vram8) = <&mut [u8; 0x80_0000]>::try_from(vram) else {
            return false;
        };
        let v32 = vram8.as_chunks_mut::<4>().0;
        let v64 = v32.as_chunks_mut::<2>().0;
        let row_bytes = self.row_words * 4;
        let first_addr = self.base + self.top * self.pitch + self.x_byte_offset;
        let total_bytes = self.words.len() * 4;
        if self.pitch == row_bytes && (first_addr & 0x3ffffc) + total_bytes <= 0x400000 {
            let bank = (first_addr >> 22) & 1;
            let start = (first_addr & 0x3ffffc) >> 2;
            for (dst, &word) in v64[start..start + self.words.len()]
                .iter_mut()
                .zip(&self.words)
            {
                dst[bank] = word;
            }
            return true;
        }
        for (i, src_row) in self.words.chunks_exact(self.row_words).enumerate() {
            let row_addr = self.base + (self.top + i) * self.pitch + self.x_byte_offset;
            let off = row_addr & 0x3ffffc;
            if off + row_bytes <= 0x400000 {
                let bank = (row_addr >> 22) & 1;
                let start = off >> 2;
                for (dst, &word) in v64[start..start + self.row_words].iter_mut().zip(src_row) {
                    dst[bank] = word;
                }
            } else {
                for (j, &word) in src_row.iter().enumerate() {
                    let addr = row_addr + j * 4;
                    v64[(addr & 0x3ffffc) >> 2][(addr >> 22) & 1] = word;
                }
            }
        }
        true
    }
}

const BAYER: [[u32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

#[inline(always)]
fn pack_16_nodither_565(c: u32) -> u16 {
    ((((c >> 16) & 0xf8) << 8) | (((c >> 8) & 0xfc) << 3) | ((c & 0xf8) >> 3)) as u16
}

#[inline(always)]
fn pack_16_nodither_1555(c: u32, high0: u32) -> u16 {
    (high0 | (((c >> 16) & 0xf8) << 7) | (((c >> 8) & 0xf8) << 2) | ((c & 0xf8) >> 3)) as u16
}

#[inline(always)]
fn pack_16_nodither_1555_thresh(c: u32, thresh3: u32) -> u16 {
    let high = u32::from((c >> 24) >= thresh3) << 15;
    (high | (((c >> 16) & 0xf8) << 7) | (((c >> 8) & 0xf8) << 2) | ((c & 0xf8) >> 3)) as u16
}

#[inline(always)]
fn pack_16_nodither_4444(c: u32) -> u16 {
    ((((c >> 24) & 0xf0) << 8) | (((c >> 16) & 0xf0) << 4) | ((c >> 8) & 0xf0) | ((c & 0xf0) >> 4))
        as u16
}

#[inline(always)]
fn pack_16_dither_565(c: u32, d: u32) -> u16 {
    let d5 = d >> 1;
    let d6 = d >> 2;
    let r = (c >> 16) & 255;
    let g = (c >> 8) & 255;
    let b = c & 255;
    ((((r + d5).min(255) >> 3) << 11) | (((g + d6).min(255) >> 2) << 5) | ((b + d5).min(255) >> 3))
        as u16
}

#[inline(always)]
fn pack_16_dither_1555(c: u32, d: u32, high0: u32) -> u16 {
    let d5 = d >> 1;
    let r = (c >> 16) & 255;
    let g = (c >> 8) & 255;
    let b = c & 255;
    (high0
        | (((r + d5).min(255) >> 3) << 10)
        | (((g + d5).min(255) >> 3) << 5)
        | ((b + d5).min(255) >> 3)) as u16
}

#[inline(always)]
fn pack_16_dither_1555_thresh(c: u32, d: u32, thresh3: u32) -> u16 {
    let d5 = d >> 1;
    let high = u32::from((c >> 24) >= thresh3) << 15;
    let r = (c >> 16) & 255;
    let g = (c >> 8) & 255;
    let b = c & 255;
    (high
        | (((r + d5).min(255) >> 3) << 10)
        | (((g + d5).min(255) >> 3) << 5)
        | ((b + d5).min(255) >> 3)) as u16
}

#[inline(always)]
fn pack_16_dither_4444(c: u32, d: u32) -> u16 {
    let a = c >> 24;
    let r = (c >> 16) & 255;
    let g = (c >> 8) & 255;
    let b = c & 255;
    ((((a + d).min(255) >> 4) << 12)
        | (((r + d).min(255) >> 4) << 8)
        | (((g + d).min(255) >> 4) << 4)
        | ((b + d).min(255) >> 4)) as u16
}

#[inline(always)]
fn pack_pairs_nodither(
    pixels: &[u32],
    width: usize,
    clip: [usize; 4],
    words: &mut [[u8; 4]],
    f: impl Fn(u32) -> u16,
) {
    let [left, top, x_end, bottom] = clip;
    let row_words = (x_end - left) >> 1;
    for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
        let src = &pixels[y * width + left..y * width + x_end];
        for (dst, &[c0, c1]) in dst_row.iter_mut().zip(src.as_chunks::<2>().0) {
            let p0 = u32::from(f(c0));
            let p1 = u32::from(f(c1));
            *dst = (p0 | (p1 << 16)).to_le_bytes();
        }
    }
}

#[inline(always)]
fn pack_pairs_dither(
    pixels: &[u32],
    width: usize,
    clip: [usize; 4],
    words: &mut [[u8; 4]],
    f: impl Fn(u32, u32) -> u16,
) {
    let [left, top, x_end, bottom] = clip;
    let row_words = (x_end - left) >> 1;
    let x_phase = left & 3;
    for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
        let src = &pixels[y * width + left..y * width + x_end];
        let brow = BAYER[y & 3];
        let d0 = brow[x_phase];
        let d1 = brow[(x_phase + 1) & 3];
        let d2 = brow[(x_phase + 2) & 3];
        let d3 = brow[(x_phase + 3) & 3];
        let (src_chunks, src_rem) = src.as_chunks::<4>();
        let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<2>();
        for (dst, q) in dst_chunks.iter_mut().zip(src_chunks) {
            let w0 = u32::from(f(q[0], d0)) | (u32::from(f(q[1], d1)) << 16);
            let w1 = u32::from(f(q[2], d2)) | (u32::from(f(q[3], d3)) << 16);
            dst[0] = w0.to_le_bytes();
            dst[1] = w1.to_le_bytes();
        }
        if let ([dst], [p0, p1]) = (dst_rem, src_rem) {
            let w0 = u32::from(f(*p0, d0)) | (u32::from(f(*p1, d1)) << 16);
            *dst = w0.to_le_bytes();
        }
    }
}

fn commit_narrow_565_aligned(
    pixels: &[u32],
    width: usize,
    clip: [usize; 4],
    base: usize,
    pitch: usize,
    dither: bool,
    vram8: &mut [u8; 0x80_0000],
) {
    let [left, top, x_end, bottom] = clip;
    let v32 = vram8.as_chunks_mut::<4>().0;
    let v64 = v32.as_chunks_mut::<2>().0;
    let row_words = (x_end - left) >> 1;
    let row_bytes = row_words * 4;
    if !dither {
        for y in top..bottom {
            let src = &pixels[y * width + left..y * width + x_end];
            let row_addr = base + y * pitch + left * 2;
            let off = row_addr & 0x3ffffc;
            if off + row_bytes <= 0x400000 {
                let bank = (row_addr >> 22) & 1;
                let start = off >> 2;
                for (dst, &[c0, c1]) in v64[start..start + row_words]
                    .iter_mut()
                    .zip(src.as_chunks::<2>().0)
                {
                    let w = u32::from(pack_16_nodither_565(c0))
                        | (u32::from(pack_16_nodither_565(c1)) << 16);
                    dst[bank] = w.to_le_bytes();
                }
            } else {
                for (j, &[c0, c1]) in src.as_chunks::<2>().0.iter().enumerate() {
                    let addr = row_addr + j * 4;
                    let w = u32::from(pack_16_nodither_565(c0))
                        | (u32::from(pack_16_nodither_565(c1)) << 16);
                    v64[(addr & 0x3ffffc) >> 2][(addr >> 22) & 1] = w.to_le_bytes();
                }
            }
        }
        return;
    }
    let x_phase = left & 3;
    for y in top..bottom {
        let src = &pixels[y * width + left..y * width + x_end];
        let row_addr = base + y * pitch + left * 2;
        let brow = BAYER[y & 3];
        let d0 = brow[x_phase];
        let d1 = brow[(x_phase + 1) & 3];
        let d2 = brow[(x_phase + 2) & 3];
        let d3 = brow[(x_phase + 3) & 3];
        let off = row_addr & 0x3ffffc;
        if off + row_bytes <= 0x400000 {
            let bank = (row_addr >> 22) & 1;
            let start = off >> 2;
            let (dst_chunks, dst_rem) = v64[start..start + row_words].as_chunks_mut::<2>();
            let (src_chunks, src_rem) = src.as_chunks::<4>();
            for (dst, q) in dst_chunks.iter_mut().zip(src_chunks) {
                let w0 = u32::from(pack_16_dither_565(q[0], d0))
                    | (u32::from(pack_16_dither_565(q[1], d1)) << 16);
                let w1 = u32::from(pack_16_dither_565(q[2], d2))
                    | (u32::from(pack_16_dither_565(q[3], d3)) << 16);
                dst[0][bank] = w0.to_le_bytes();
                dst[1][bank] = w1.to_le_bytes();
            }
            if let ([dst], [p0, p1]) = (dst_rem, src_rem) {
                let w0 = u32::from(pack_16_dither_565(*p0, d0))
                    | (u32::from(pack_16_dither_565(*p1, d1)) << 16);
                dst[bank] = w0.to_le_bytes();
            }
        } else {
            for (j, &[c0, c1]) in src.as_chunks::<2>().0.iter().enumerate() {
                let x = left + j * 2;
                let w = u32::from(pack_16_dither_565(c0, brow[x & 3]))
                    | (u32::from(pack_16_dither_565(c1, brow[(x + 1) & 3])) << 16);
                let addr = row_addr + j * 4;
                v64[(addr & 0x3ffffc) >> 2][(addr >> 22) & 1] = w.to_le_bytes();
            }
        }
    }
}

/// Pixels and destination are latched together at STARTRENDER. Keep writes
/// separate from texture reads, including aliased source and target regions.
#[derive(Clone, Default)]
pub(super) struct Surface {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    clip: [usize; 4],
    base: usize,
    stride: usize,
    control: u32,
}
impl Surface {
    pub(super) fn is_texture(&self) -> bool {
        self.base & 0x1000000 != 0
    }

    pub fn new(p: &Pvr) -> Self {
        let tiles = p.read(0x13c) as usize;
        let width = ((tiles & 63) + 1) * 32;
        let height = (((tiles >> 16) & 15) + 1) * 32;
        let x = p.read(0x68) as usize;
        let y = p.read(0x6c) as usize;
        Self {
            width,
            height,
            pixels: vec![0; width * height],
            clip: [
                x & 2047,
                y & 1023,
                (((x >> 16) & 2047) + 1).min(width),
                (((y >> 16) & 1023) + 1).min(height),
            ],
            base: p.read(0x60) as usize,
            stride: (p.read(0x4c) as usize & 511) * 8,
            control: p.read(0x48),
        }
    }
    /// The narrow-bus range, as a start and length in whole longwords, that
    /// holds every pixel the current registers let a render write.
    pub(super) fn footprint(p: &Pvr) -> (u32, u32) {
        let bpp = [2, 2, 2, 2, 3, 4, 4, 0][(p.read(0x48) & 7) as usize];
        let pitch = match (p.read(0x4c) & 511) * 8 {
            0 => ((p.read(0x13c) & 63) + 1) * 32 * bpp,
            stride => stride,
        };
        // Writeback stops at line 512 whatever the scaler does.
        let rows = (((p.read(0x6c) >> 16) & 1023) + 1).min(512);
        let base = p.read(0x60) & 0x7f_ffff;
        let start = base & !3;
        (start, (base + rows * pitch).next_multiple_of(4) - start)
    }
    /// Every byte of VRAM that `commit` can write: the start and length of a
    /// range that wraps at the end of memory.
    pub(super) fn extent(&self) -> (usize, usize) {
        let bpp = [2, 2, 2, 2, 3, 4, 4, 0][(self.control & 7) as usize];
        let pitch = match self.stride {
            0 => self.width * bpp,
            stride => stride,
        };
        let [_, top, _, bottom] = self.clip;
        let start = self.base + top * pitch;
        let len = bottom.saturating_sub(top) * pitch;
        if self.base & 0x100_0000 != 0 {
            return (start & 0x7f_ffff, len);
        }
        // Consecutive longwords of one bank are eight bytes apart.
        ((start & 0x3f_fffc) * 2, len * 2 + 8)
    }
    // The display scaler runs after tiling and before clipped writeback.
    // Render-to-texture bypasses it. Keep rows padded to the TA grid so
    // that pending renders retain a single in-memory layout.
    pub fn resolve(&mut self, p: &Pvr, vram: &[u8]) {
        let scaler = if self.base & 0x1000000 == 0 {
            p.read(0xf4)
        } else {
            0
        };
        let half = usize::from(scaler & 65536 != 0);
        let divisor = match scaler as usize & 65535 {
            0 | 1025 => 1024,
            n => n,
        };
        let width = self.width >> half;
        let height = self.height * 1024 / divisor;
        let [l, t, r, b] = p
            .region_clip(vram)
            .unwrap_or([0, 0, self.width, self.height]);
        self.clip[0] = self.clip[0].max(l >> half);
        self.clip[1] = self.clip[1].max(t * 1024 / divisor).min(1023);
        self.clip[2] = self.clip[2].min(r.min(self.width) >> half);
        self.clip[3] = (((p.read(0x6c) as usize >> 16) & 1023) + 1)
            .min(b.min(self.height) * 1024 / divisor)
            .min(512);
        if self.clip[3] == 0 {
            self.clip[3] = 1;
            self.clip[1] = 1;
            return;
        }
        if half == 0 && divisor == 1024 {
            return;
        }
        if self.stride == 0 {
            self.stride = width * [2, 2, 2, 2, 3, 4, 4, 0][(self.control & 7) as usize];
        }
        let rows = self.clip[3].next_multiple_of(32);
        let mut scaled = vec![0; self.width * rows];
        for y in self.clip[1]..self.clip[3] {
            let sy = ((y as f32 + 0.5) * self.height as f32 / height as f32 - 0.5).max(0.);
            let y0 = sy as usize;
            let y1 = (y0 + 1).min(self.height - 1);
            for x in self.clip[0]..self.clip[2] {
                let row = |line: usize| {
                    let index = line * self.width + (x << half);
                    let a = self.pixels[index].to_le_bytes();
                    let b = self.pixels[index + half].to_le_bytes();
                    std::array::from_fn::<_, 4, _>(|i| (a[i] as f32 + b[i] as f32) * 0.5)
                };
                let a = row(y0);
                let b = row(y1);
                scaled[y * self.width + x] = u32::from_le_bytes(std::array::from_fn(|i| {
                    (a[i] + (b[i] - a[i]) * sy.fract()).round() as u8
                }));
            }
        }
        self.height = rows;
        self.pixels = scaled;
    }
    pub(super) fn prepare_commit(
        &self,
        mut words: Vec<[u8; 4]>,
    ) -> (Option<PackedCommit>, Vec<[u8; 4]>) {
        let format = self.control & 7;
        let bpp = [2, 2, 2, 2, 3, 4, 4, 0][format as usize];
        if bpp == 0 || self.base & 0x1000000 != 0 {
            return (None, words);
        }
        let pitch = if self.stride != 0 {
            self.stride
        } else {
            self.width * bpp
        };
        let [left, top, right, bottom] = self.clip;
        let x_end = right.min(pitch / bpp);
        if left >= x_end || top >= bottom {
            words.clear();
            return (
                Some(PackedCommit {
                    base: self.base,
                    pitch,
                    top,
                    x_byte_offset: 0,
                    row_words: 0,
                    words,
                }),
                Vec::new(),
            );
        }
        if (self.base & 3) != 0 || (pitch & 3) != 0 {
            return (None, words);
        }
        let row_words = match bpp {
            2 if (left & 1) == 0 && (x_end & 1) == 0 => (x_end - left) >> 1,
            4 => x_end - left,
            _ => return (None, words),
        };
        let total_words = (bottom - top) * row_words;
        words.resize(total_words, [0; 4]);
        let clip = [left, top, x_end, bottom];
        let dither = self.control & 8 != 0;
        let high0 = self.control & 0x8000;
        let thresh3 = (self.control >> 16) & 255;
        if bpp == 2 {
            match (dither, format) {
                (false, 1) => pack_pairs_nodither(
                    &self.pixels,
                    self.width,
                    clip,
                    &mut words,
                    pack_16_nodither_565,
                ),
                (false, 0) => {
                    pack_pairs_nodither(&self.pixels, self.width, clip, &mut words, |c| {
                        pack_16_nodither_1555(c, high0)
                    })
                }
                (false, 3) => {
                    pack_pairs_nodither(&self.pixels, self.width, clip, &mut words, |c| {
                        pack_16_nodither_1555_thresh(c, thresh3)
                    })
                }
                (false, _) => pack_pairs_nodither(
                    &self.pixels,
                    self.width,
                    clip,
                    &mut words,
                    pack_16_nodither_4444,
                ),
                (true, 1) => pack_pairs_dither(
                    &self.pixels,
                    self.width,
                    clip,
                    &mut words,
                    pack_16_dither_565,
                ),
                (true, 0) => {
                    pack_pairs_dither(&self.pixels, self.width, clip, &mut words, |c, d| {
                        pack_16_dither_1555(c, d, high0)
                    })
                }
                (true, 3) => {
                    pack_pairs_dither(&self.pixels, self.width, clip, &mut words, |c, d| {
                        pack_16_dither_1555_thresh(c, d, thresh3)
                    })
                }
                (true, _) => pack_pairs_dither(
                    &self.pixels,
                    self.width,
                    clip,
                    &mut words,
                    pack_16_dither_4444,
                ),
            }
        } else {
            let alpha_mask = (self.control << 16) & 0xff00_0000;
            if format == 5 {
                for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
                    let src = &self.pixels[y * self.width + left..y * self.width + x_end];
                    for (dst, &c) in dst_row.iter_mut().zip(src) {
                        *dst = ((c & 0xff_ffff) | alpha_mask).to_le_bytes();
                    }
                }
            } else {
                for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
                    let src = &self.pixels[y * self.width + left..y * self.width + x_end];
                    for (dst, &c) in dst_row.iter_mut().zip(src) {
                        *dst = c.to_le_bytes();
                    }
                }
            }
        }
        (
            Some(PackedCommit {
                base: self.base,
                pitch,
                top,
                x_byte_offset: left * bpp,
                row_words,
                words,
            }),
            Vec::new(),
        )
    }

    pub(super) fn commit_with_packed(
        self,
        vram: &mut [u8],
        packed: Option<PackedCommit>,
    ) -> Option<Vec<[u8; 4]>> {
        if let Some(packed) = packed {
            let applied = packed.apply(vram);
            let buf = packed.into_buf();
            if applied {
                return Some(buf);
            }
            self.commit(vram);
            return Some(buf);
        }
        self.commit(vram);
        None
    }

    #[allow(
        clippy::too_many_lines,
        reason = "monomorphized 16/32-bit narrow/wide framebuffer commit fast paths"
    )]
    pub fn commit(self, vram: &mut [u8]) {
        let format = self.control & 7;
        let bpp = [2, 2, 2, 2, 3, 4, 4, 0][format as usize];
        if bpp == 0 {
            return;
        }
        let wide = self.base & 0x1000000 != 0;
        let pitch = if self.stride != 0 {
            self.stride
        } else {
            self.width * bpp
        };
        let [left, top, right, bottom] = self.clip;
        let x_end = right.min(pitch / bpp);
        if left >= x_end || top >= bottom {
            return;
        }
        let dither = self.control & 8 != 0;
        if let Ok(vram8) = <&mut [u8; 0x80_0000]>::try_from(&mut *vram) {
            if bpp == 2 && (self.base & 1) == 0 && (pitch & 1) == 0 {
                let high0 = self.control & 0x8000;
                let thresh3 = (self.control >> 16) & 255;
                if !wide
                    && format == 1
                    && (self.base & 3) == 0
                    && (pitch & 3) == 0
                    && (left & 1) == 0
                    && (x_end & 1) == 0
                {
                    commit_narrow_565_aligned(
                        &self.pixels,
                        self.width,
                        [left, top, x_end, bottom],
                        self.base,
                        pitch,
                        dither,
                        vram8,
                    );
                    return;
                }
                let v16: &mut [[u8; 2]; 0x40_0000] =
                    vram8.as_chunks_mut::<2>().0.try_into().unwrap();
                if !dither {
                    let mut commit_rows = |f: &dyn Fn(u32) -> u16| {
                        for y in top..bottom {
                            let src_row = &self.pixels[y * self.width..];
                            let row_addr = self.base + y * pitch;
                            for (x, &c) in src_row[..x_end].iter().enumerate().skip(left) {
                                let addr = row_addr + x * 2;
                                let dst = if wide { addr & 0x7ffffe } else { narrow(addr) };
                                v16[dst >> 1] = f(c).to_le_bytes();
                            }
                        }
                    };
                    match format {
                        1 => commit_rows(&pack_16_nodither_565),
                        0 => commit_rows(&|c| pack_16_nodither_1555(c, high0)),
                        3 => commit_rows(&|c| pack_16_nodither_1555_thresh(c, thresh3)),
                        _ => commit_rows(&pack_16_nodither_4444),
                    }
                } else {
                    for y in top..bottom {
                        let src_row = &self.pixels[y * self.width..];
                        let row_addr = self.base + y * pitch;
                        let brow = BAYER[y & 3];
                        for (x, &c) in src_row[..x_end].iter().enumerate().skip(left) {
                            let d = brow[x & 3];
                            let packed = match format {
                                1 => pack_16_dither_565(c, d),
                                0 => pack_16_dither_1555(c, d, high0),
                                3 => pack_16_dither_1555_thresh(c, d, thresh3),
                                _ => pack_16_dither_4444(c, d),
                            };
                            let addr = row_addr + x * 2;
                            let dst = if wide { addr & 0x7ffffe } else { narrow(addr) };
                            v16[dst >> 1] = packed.to_le_bytes();
                        }
                    }
                }
                return;
            }
            if bpp == 4 && (self.base & 3) == 0 && (pitch & 3) == 0 {
                let v32: &mut [[u8; 4]; 0x20_0000] =
                    vram8.as_chunks_mut::<4>().0.try_into().unwrap();
                let alpha_mask = (self.control << 16) & 0xff00_0000;
                for y in top..bottom {
                    let src_row = &self.pixels[y * self.width..];
                    let row_addr = self.base + y * pitch;
                    for (x, &c) in src_row[..x_end].iter().enumerate().skip(left) {
                        let packed = if format == 5 {
                            (c & 0xff_ffff) | alpha_mask
                        } else {
                            c
                        };
                        let addr = row_addr + x * 4;
                        let dst = if wide { addr & 0x7ffffc } else { narrow(addr) };
                        v32[dst >> 2] = packed.to_le_bytes();
                    }
                }
                return;
            }
        }
        for y in top..bottom {
            for x in left..x_end {
                let address = self.base + y * pitch + x * bpp;
                let c = self.pixels[y * self.width + x];
                let bytes = pack(c, self.control, x, y).to_le_bytes();
                for (i, &b) in bytes[..bpp].iter().enumerate() {
                    vram[if wide {
                        (address + i) & 0x7fffff
                    } else {
                        narrow(address + i)
                    }] = b;
                }
            }
        }
    }
}
fn pack(color: u32, control: u32, x: usize, y: usize) -> u32 {
    let [b, g, r, a] = color.to_le_bytes().map(u32::from);
    let d = if control & 8 == 0 {
        0
    } else {
        [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]][y % 4][x % 4]
    };
    let q = |value: u32, bits: u32| (value + (d >> (bits - 4))).min(255) >> (8 - bits);
    match control & 7 {
        0 | 3 => {
            let high = if control & 7 == 0 {
                control & 0x8000
            } else {
                u32::from(a >= ((control >> 16) & 255)) << 15
            };
            high | (q(r, 5) << 10) | (q(g, 5) << 5) | q(b, 5)
        }
        1 => (q(r, 5) << 11) | (q(g, 6) << 5) | q(b, 5),
        2 => (q(a, 4) << 12) | (q(r, 4) << 8) | (q(g, 4) << 4) | q(b, 4),
        5 => (color & 0xffffff) | (control << 16 & 0xff000000),
        _ => color,
    }
}

#[cfg(test)]
#[test]
fn packed_commit_matches_scalar_commit_across_formats_clips_and_bank_boundary() {
    let width = 32;
    let height = 8;
    let mut pixels = vec![0u32; width * height];
    for (i, p) in pixels.iter_mut().enumerate() {
        let v = (i as u32).wrapping_mul(0x9e37_79b9);
        *p = v;
    }
    let mut expected = vec![0u8; 0x80_0000];
    let mut actual = vec![0u8; 0x80_0000];
    let mut buf = Vec::new();
    for format in [0u32, 1, 2, 3, 5, 6] {
        for dither in [0u32, 8] {
            let control = format | dither | 0x0080_8000;
            for (base, clip) in [
                (0x0001_0000, [0, 0, 32, 8]),
                (0x0001_0000, [2, 1, 28, 7]),
                (0x003f_ff80, [0, 0, 32, 8]),
                (0x007f_ff80, [0, 0, 32, 8]),
            ] {
                let surface = Surface {
                    width,
                    height,
                    pixels: pixels.clone(),
                    clip,
                    base,
                    stride: 0,
                    control,
                };
                expected.fill(0x5a);
                actual.fill(0x5a);
                let (packed, leftover) = surface.prepare_commit(buf);
                assert!(packed.is_some());
                assert!(leftover.is_empty());
                let (start, len) = surface.extent();
                surface.clone().commit(&mut expected);
                buf = surface
                    .commit_with_packed(&mut actual, packed)
                    .expect("packed buffer recycled");
                let mut untouched = expected.clone();
                for i in start..start + len {
                    untouched[i % 0x80_0000] = 0x5a;
                }
                assert!(untouched.iter().all(|&b| b == 0x5a), "outside the extent");
                assert_eq!(
                    actual, expected,
                    "mismatch for format={format} dither={dither} base={base:#x} clip={clip:?}"
                );
            }
        }
    }
}
