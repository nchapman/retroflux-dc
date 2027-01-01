use super::{Pvr, Words, gpu::clips, narrow, ta::Pass};

mod state;
use retroflux_dc_gpu::{Later, Pixels, View};

/// Native active picture, top row first, opaque 0xffRRGGBB.
#[derive(Clone, Default)]
pub(crate) struct Scanout {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) pixels: Pixels,
}

/// The smallest rectangle that has both.
fn around(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

impl Pvr {
    // transform_matrix.cpp getVideoShift and gles/postprocess.cpp.
    // Unit scale at 480 lines, 100% stretch. The display origin belongs to
    // presentation, not guest addressing or feedback from VRAM.
    pub(super) fn position(&self, mut frame: Scanout, clip: [u32; 4]) -> Option<Scanout> {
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
        frame.pixels = frame.pixels.show(View {
            width: frame.width,
            height: frame.height,
            offset: [x, y],
            clip,
            border: 0xff000000 | self.read(0x40),
        });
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

    /// Of the lines drawn, how many are shown.
    pub(super) fn picture_height(&self, drawn: usize) -> usize {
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
        limit.min(drawn)
    }

    /// The part of the lines drawn that is shown: left, top, right and bottom.
    // transform_matrix.cpp intersectTileAndFBScissor. The framebuffer clip
    // counts pixels after scaling, and this picture has not been scaled.
    // A scale of 0 lets nothing through there either.
    fn display_clip(&self, target: &Surface, vram: &impl Words) -> [u32; 4] {
        let scaler = self.read(0xf4);
        let across = if scaler & 65536 != 0 { 2. } else { 1. };
        let down = match scaler & 65535 {
            1024 | 1025 => 1.,
            n => n as f32 / 1024.,
        };
        let [left, top, right, bottom] = self
            .region_clip(vram)
            .unwrap_or([0, 0, target.width, target.height])
            .map(|n| n as u32);
        let (x, y) = (self.read(0x68), self.read(0x6c));
        let unscaled = |n: u32, scale: f32| (n as f32 * scale).round() as u32;
        [
            unscaled(x & 2047, across).max(left),
            unscaled(y & 1023, down).max(top),
            unscaled((x >> 16 & 2047) + 1, across).min(right),
            unscaled((y >> 16 & 1023) + 1, down).min(bottom),
        ]
    }

    /// The clips in a picture to show that reach beyond that of the framebuffer,
    /// as one: left, top, right and bottom.
    // transform_matrix.cpp getTileClip drops what it has in common with the
    // base scissor, so the clip of a header replaces it.
    fn own_clip(target: &Surface, all: [u32; 4], passes: &[Pass]) -> Option<[u32; 4]> {
        passes
            .iter()
            .flat_map(|pass| pass.triangles.headers())
            .filter(|m| {
                m.list & 1 == 0 && m.pcw >> 16 & 3 == 2 && clips(m, [target.width, target.height])
            })
            .map(|m| {
                let [left, top, right, bottom] = m.clip;
                [left * 32, top * 32, (right + 1) * 32, (bottom + 1) * 32]
            })
            .filter(|own| own[0] < all[0] || own[1] < all[1] || own[2] > all[2] || own[3] > all[3])
            .reduce(around)
    }

    /// What to cut everything to that has no clip of its own, if `queue_display`
    /// cannot do that afterwards because something else reaches further.
    pub(super) fn drawing_clip(
        &self,
        target: &Surface,
        vram: &impl Words,
        passes: &[Pass],
    ) -> Option<[u32; 4]> {
        if target.is_texture() {
            return None;
        }
        let all = self.display_clip(target, vram);
        Self::own_clip(target, all, passes).map(|_| all)
    }

    // The default libretro renderer presents the full-color TA output, not
    // the packed, potentially interlaced framebuffer used for CPU readback.
    pub(super) fn queue_display(&mut self, target: &Surface, vram: &impl Words, passes: &[Pass]) {
        if target.is_texture() {
            return;
        }
        let frame = Scanout {
            width: target.width,
            height: self.picture_height(target.height),
            pixels: target.pixels.clone(),
        };
        let all = self.display_clip(target, vram);
        let clip = Self::own_clip(target, all, passes).map_or(all, |own| around(all, own));
        self.display.queued = self.position(frame, clip);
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
                        let c = vram.word(((base + y * stride) & !3) + x * bpp);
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
            width,
            height,
            pixels: pixels.into(),
        }
    }
}

/// A picture in the format that the guest finds in memory, ready to go to the
/// narrow bus. The render thread makes it if the device has given it the pixels
/// already, so that the CPU's only has to copy it. If not, whoever needs it does.
pub(super) struct PackedCommit {
    /// Address on the narrow bus of the first row.
    start: usize,
    pitch: usize,
    row_words: usize,
    words: Later<Vec<[u8; 4]>>,
    /// How many words there are.
    count: usize,
    /// Bytes from the start of the first row to the end of the last.
    len: usize,
}

impl PackedCommit {
    pub(super) fn new(start: usize, pitch: usize, row_words: usize, words: Vec<[u8; 4]>) -> Self {
        Self::later(start, pitch, row_words, words.len(), words.into())
    }

    /// With this many words.
    pub(super) fn later(
        start: usize,
        pitch: usize,
        row_words: usize,
        count: usize,
        words: Later<Vec<[u8; 4]>>,
    ) -> Self {
        let rows = count.checked_div(row_words).unwrap_or(0);
        let len = rows.saturating_sub(1) * pitch + row_words * 4;
        Self {
            start: start & 0x7f_ffff,
            pitch,
            row_words,
            words,
            count,
            len,
        }
    }

    /// Whether its words are there already.
    pub(super) fn is_ready(&self) -> bool {
        self.words.is_ready()
    }

    /// The allocation, if it has one.
    pub(super) fn into_buf(self) -> Vec<[u8; 4]> {
        self.words.into_ready().unwrap_or_default()
    }

    /// Whether an address of the narrow bus is between its first and last word.
    #[inline(always)]
    pub(super) fn reaches(&self, addr: usize) -> bool {
        addr.wrapping_sub(self.start) & 0x7f_ffff < self.len
    }

    /// What it has for the longword at an address of the narrow bus.
    pub(super) fn longword(&self, addr: usize) -> Option<[u8; 4]> {
        if !self.reaches(addr) {
            return None;
        }
        let offset = addr.wrapping_sub(self.start) & 0x7f_ffff;
        let (row, column) = (offset / self.pitch, offset % self.pitch / 4);
        (column < self.row_words).then(|| self.words[row * self.row_words + column])
    }

    /// Whether it leaves nothing to see of `other`.
    pub(super) fn covers(&self, other: &Self) -> bool {
        let layout = |p: &Self| (p.start, p.pitch, p.row_words);
        layout(self) == layout(other) && self.count >= other.count
    }

    /// Start and length of the range of the wide bus that it is in. That may
    /// go past the end of memory, and then wraps.
    pub(super) fn extent(&self) -> (usize, usize) {
        on_wide_bus(self.start, self.len)
    }

    pub(super) fn apply(&self, vram: &mut [u8]) {
        if self.row_words == 0 {
            return;
        }
        let vram8 = <&mut [u8; 0x80_0000]>::try_from(vram).expect("all of VRAM");
        let v64 = vram8.as_chunks_mut::<4>().0.as_chunks_mut::<2>().0;
        // Rows without gaps are as good as one long one.
        let row_words = if self.pitch == self.row_words * 4 {
            self.count
        } else {
            self.row_words
        };
        for (i, row) in self.words.chunks_exact(row_words).enumerate() {
            let addr = self.start + i * self.pitch;
            let first = (addr & 0x3f_fffc) >> 2;
            if first + row_words <= 0x10_0000 {
                let bank = (addr >> 22) & 1;
                for (dst, &word) in v64[first..first + row_words].iter_mut().zip(row) {
                    dst[bank] = word;
                }
            } else {
                for (j, &word) in row.iter().enumerate() {
                    let addr = addr + j * 4;
                    v64[(addr & 0x3f_fffc) >> 2][(addr >> 22) & 1] = word;
                }
            }
        }
    }
}

/// The range of the wide bus that a range of the narrow bus is in. Consecutive
/// longwords of one bank are eight bytes apart, with the other bank's between.
fn on_wide_bus(start: usize, len: usize) -> (usize, usize) {
    let longwords = (start % 4 + len).div_ceil(4);
    ((start & 0x3f_fffc) * 2, longwords * 8)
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

/// Pack rows of an even number of pixels, two to a word. Dithering adds up to
/// 15 shifted right by `dither` to each channel, in blue, green, red, alpha
/// order, before `f` drops the low bits.
#[inline(always)]
fn pack_pairs(
    pixels: &[u32],
    width: usize,
    clip: [usize; 4],
    words: &mut [[u8; 4]],
    dither: Option<[u32; 4]>,
    f: impl Fn(u32) -> u16,
) {
    // Wide enough for the compiler to use vectors throughout.
    const LANES: usize = 16;
    let [left, top, x_end, bottom] = clip;
    for (to, y) in words.chunks_exact_mut((x_end - left) / 2).zip(top..bottom) {
        let from = &pixels[y * width + left..y * width + x_end];
        let added: [u8; LANES * 4] = std::array::from_fn(|i| {
            let threshold = BAYER[y & 3][(left + i / 4) & 3];
            dither.map_or(0, |shift| (threshold >> shift[i % 4]) as u8)
        });
        let pack = |from: [u32; LANES]| -> [[u8; 4]; LANES / 2] {
            let mut channels: [u8; LANES * 4] = bytemuck::cast(from.map(u32::to_le));
            for (channel, &d) in channels.iter_mut().zip(&added) {
                *channel = channel.saturating_add(d);
            }
            let from: [u32; LANES] = bytemuck::cast(channels);
            let mut to = [0_u16; LANES];
            for (to, c) in to.iter_mut().zip(from) {
                *to = f(u32::from_le(c)).to_le();
            }
            bytemuck::cast(to)
        };
        let (from, from_rest) = from.as_chunks::<LANES>();
        let (to, to_rest) = to.as_chunks_mut::<{ LANES / 2 }>();
        for (to, &from) in to.iter_mut().zip(from) {
            *to = pack(from);
        }
        let mut last = [0; LANES];
        last[..from_rest.len()].copy_from_slice(from_rest);
        to_rest.copy_from_slice(&pack(last)[..to_rest.len()]);
    }
}

/// Of each byte, with halves rounded up.
fn mean(a: u32, b: u32) -> u32 {
    (a | b) - ((a ^ b) >> 1 & 0x7f7f_7f7f)
}

/// How many rendered textures to remember.
pub(super) const MOST_PACKED: usize = 64;

/// Tells rendered textures apart by the size and address in a texture's words.
pub(super) fn packed_key(tsp: u32, tcw: u32) -> u32 {
    (tsp & 0x3f) << 21 | tcw & 0xf_ffff
}

/// Pixels and destination are latched together at STARTRENDER. Keep writes
/// separate from texture reads, including aliased source and target regions.
#[derive(Clone, Default)]
pub(super) struct Surface {
    pub width: usize,
    pub height: usize,
    pub pixels: Pixels,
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
            pixels: Pixels::default(),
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
        on_wide_bus(start, len)
    }
    // The display scaler runs after tiling and before clipped writeback.
    // Render-to-texture bypasses it. Keep rows padded to the TA grid so
    // that pending renders retain a single in-memory layout.
    pub fn resolve(&mut self, p: &Pvr, vram: &impl Words) {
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
        // By far the most common, for a television that shows every other line.
        let (size, clip) = ([self.width, self.height], self.clip);
        let pixels = std::mem::take(&mut self.pixels);
        self.height = clip[3].next_multiple_of(32);
        self.pixels = pixels.map(self.width * self.height, move |pixels| {
            if half == 0 && divisor == 2048 {
                Self::halve_lines(pixels, size[0], clip)
            } else {
                Self::scale(&pixels, size, clip, half, height)
            }
        });
    }
    /// Rows to the end of the clip, padded, from as many as `height` stands for.
    fn scale(
        pixels: &[u32],
        [width, lines]: [usize; 2],
        clip: [usize; 4],
        half: usize,
        height: usize,
    ) -> Vec<u32> {
        let rows = clip[3].next_multiple_of(32);
        let mut scaled = vec![0; width * rows];
        for y in clip[1]..clip[3] {
            let sy = ((y as f32 + 0.5) * lines as f32 / height as f32 - 0.5).max(0.);
            let y0 = sy as usize;
            let y1 = (y0 + 1).min(lines - 1);
            for x in clip[0]..clip[2] {
                let row = |line: usize| {
                    let index = line * width + (x << half);
                    let a = pixels[index].to_le_bytes();
                    let b = pixels[index + half].to_le_bytes();
                    std::array::from_fn::<_, 4, _>(|i| (a[i] as f32 + b[i] as f32) * 0.5)
                };
                let a = row(y0);
                let b = row(y1);
                scaled[y * width + x] = u32::from_le_bytes(std::array::from_fn(|i| {
                    (a[i] + (b[i] - a[i]) * sy.fract()).round() as u8
                }));
            }
        }
        scaled
    }
    /// What `scale` does if every line is the mean of two. It comes no later
    /// than those, so it can replace what is there.
    fn halve_lines(mut pixels: Vec<u32>, width: usize, clip: [usize; 4]) -> Vec<u32> {
        let [left, top, right, bottom] = clip;
        let rows = bottom.next_multiple_of(32);
        let columns = left.min(right)..right;
        for y in 0..rows {
            let start = y * width;
            if (top..bottom).contains(&y) {
                let (above, pair) = pixels.split_at_mut(2 * start);
                let (first, second) = pair.split_at_mut(width);
                let second = &second[columns.clone()];
                if y == 0 {
                    for (to, &b) in first[columns.clone()].iter_mut().zip(second) {
                        *to = mean(*to, b);
                    }
                } else {
                    let to = &mut above[start..][columns.clone()];
                    for ((to, &a), &b) in to.iter_mut().zip(&first[columns.clone()]).zip(second) {
                        *to = mean(a, b);
                    }
                }
                let line = &mut pixels[start..start + width];
                line[..columns.start].fill(0);
                line[columns.end..].fill(0);
            } else {
                pixels[start..start + width].fill(0);
            }
        }
        pixels.truncate(rows * width);
        pixels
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
                Some(PackedCommit::new(self.base, pitch, 0, words)),
                Vec::new(),
            );
        }
        if (self.base & 3) != 0 || (pitch & 3) != 0 {
            return (None, words);
        }
        let row_words = match bpp {
            2 if (left & 1) == 0 && (x_end & 1) == 0 => (x_end - left) >> 1,
            // Four pixels fill three words.
            3 if (left & 3) == 0 && (x_end & 3) == 0 => (x_end - left) / 4 * 3,
            4 => x_end - left,
            _ => return (None, words),
        };
        let total_words = (bottom - top) * row_words;
        let clip = [left, top, x_end, bottom];
        let start = self.base + top * pitch + left * bpp;
        if self.pixels.is_ready() {
            words.resize(total_words, [0; 4]);
            self.pack(clip, row_words, &mut words);
            let packed = PackedCommit::new(start, pitch, row_words, words);
            return (Some(packed), Vec::new());
        }
        let surface = self.clone();
        let packing = Later::new(move || {
            let mut words = vec![[0; 4]; total_words];
            surface.pack(clip, row_words, &mut words);
            words
        });
        let packed = PackedCommit::later(start, pitch, row_words, total_words, packing);
        (Some(packed), words)
    }

    /// Fill rows of this many words with what `clip` has, in the guest's format.
    fn pack(&self, clip: [usize; 4], row_words: usize, words: &mut [[u8; 4]]) {
        let [left, top, x_end, bottom] = clip;
        let pixels: &[u32] = &self.pixels;
        let format = self.control & 7;
        let dither = self.control & 8 != 0;
        let high0 = self.control & 0x8000;
        let thresh3 = (self.control >> 16) & 255;
        if format < 4 {
            // Alpha that only picks one bit is not dithered.
            const NONE: u32 = u32::BITS - 1;
            let shift = match format {
                0 | 3 => [1, 1, 1, NONE],
                1 => [1, 2, 1, NONE],
                _ => [0; 4],
            };
            let shift = dither.then_some(shift);
            // One loop for each, so that none decides anything per pixel.
            macro_rules! pack {
                ($f:expr) => {
                    pack_pairs(pixels, self.width, clip, words, shift, $f)
                };
            }
            match format {
                0 => pack!(|c| pack_16_nodither_1555(c, high0)),
                1 => pack!(pack_16_nodither_565),
                3 => pack!(|c| pack_16_nodither_1555_thresh(c, thresh3)),
                _ => pack!(pack_16_nodither_4444),
            }
        } else if format == 4 {
            for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
                let src = &pixels[y * self.width + left..y * self.width + x_end];
                let (dst, _) = dst_row.as_flattened_mut().as_chunks_mut::<12>();
                for (dst, &[a, b, c, d]) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    let packed = [a, b, c, d]
                        .iter()
                        .rev()
                        .fold(0u128, |all, &c| (all << 24) | u128::from(c & 0xff_ffff));
                    dst.copy_from_slice(&packed.to_le_bytes()[..12]);
                }
            }
        } else {
            let alpha_mask = (self.control << 16) & 0xff00_0000;
            if format == 5 {
                for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
                    let src = &pixels[y * self.width + left..y * self.width + x_end];
                    for (dst, &c) in dst_row.iter_mut().zip(src) {
                        *dst = ((c & 0xff_ffff) | alpha_mask).to_le_bytes();
                    }
                }
            } else {
                for (dst_row, y) in words.chunks_exact_mut(row_words).zip(top..bottom) {
                    let src = &pixels[y * self.width + left..y * self.width + x_end];
                    for (dst, &c) in dst_row.iter_mut().zip(src) {
                        *dst = c.to_le_bytes();
                    }
                }
            }
        }
    }

    /// Whether Flycast would draw this to a 565 texture, which its driver
    /// dithers whatever the guest asked for.
    pub(super) fn is_565_texture(&self) -> bool {
        self.is_texture() && self.control & 7 == 1
    }

    /// The texture that Flycast would keep this as, packed, where it widens
    /// other planar ones: its address and size as in a texture's own words.
    pub(super) fn packed_texture(&self) -> Option<u32> {
        let [_, _, right, bottom] = self.clip;
        let size = |n: usize| n.max(8).next_power_of_two().ilog2() - 3;
        let (width, height) = (size(right), size(bottom));
        (self.is_565_texture() && width <= 7 && height <= 7)
            .then(|| packed_key(width << 3 | height, (self.base >> 3) as u32))
    }

    /// The pixels are dithered already, so do not do what the guest asked for.
    pub(super) fn set_dithered(&mut self) {
        self.control &= !8;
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
        let pixels: &[u32] = &self.pixels;
        let dither = self.control & 8 != 0;
        if let Ok(vram8) = <&mut [u8; 0x80_0000]>::try_from(&mut *vram) {
            if bpp == 2 && (self.base & 1) == 0 && (pitch & 1) == 0 {
                let high0 = self.control & 0x8000;
                let thresh3 = (self.control >> 16) & 255;
                let v16: &mut [[u8; 2]; 0x40_0000] =
                    vram8.as_chunks_mut::<2>().0.try_into().unwrap();
                if !dither {
                    let mut commit_rows = |f: &dyn Fn(u32) -> u16| {
                        for y in top..bottom {
                            let src_row = &pixels[y * self.width..];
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
                        let src_row = &pixels[y * self.width..];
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
                    let src_row = &pixels[y * self.width..];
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
                let c = pixels[y * self.width + x];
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
    let width = 64;
    let height = 8;
    let mut pixels = vec![0u32; width * height];
    for (i, p) in pixels.iter_mut().enumerate() {
        let v = (i as u32).wrapping_mul(0x9e37_79b9);
        *p = v;
    }
    let mut expected = vec![0u8; 0x80_0000];
    let mut actual = vec![0u8; 0x80_0000];
    let mut buf = Vec::new();
    for format in [0u32, 1, 2, 3, 4, 5, 6] {
        // Dithering, then the alpha bit or the least alpha that sets it.
        for options in [0, 8, 0x0080_8000, 0x0080_8008, 0x00ff_0000, 0x00ff_0008] {
            let control = format | options;
            // Rows longer and shorter than what is packed at once, and crossing
            // the end of either bank.
            for (base, clip) in [
                (0x0001_0000, [0, 0, 64, 8]),
                (0x0001_0000, [2, 1, 28, 7]),
                (0x0001_0000, [6, 0, 8, 8]),
                (0x0001_0000, [4, 3, 18, 4]),
                (0x0001_0000, [4, 1, 12, 6]),
                (0x0001_0000, [2, 0, 64, 8]),
                (0x003f_ff80, [0, 0, 64, 8]),
                (0x007f_ff80, [0, 0, 64, 8]),
            ] {
                let surface = Surface {
                    width,
                    height,
                    pixels: pixels.clone().into(),
                    clip,
                    base,
                    stride: 0,
                    control,
                };
                expected.fill(0x5a);
                actual.fill(0x5a);
                let (packed, leftover) = surface.prepare_commit(buf);
                // Three-byte pixels are packed when they fill whole words.
                let whole = format != 4 || (clip[0] % 4 == 0 && clip[2] % 4 == 0);
                assert_eq!(packed.is_some(), whole);
                let (start, len) = surface.extent();
                surface.clone().commit(&mut expected);
                buf = if let Some(packed) = packed {
                    packed.apply(&mut actual);
                    for addr in (0..0x80_0000).step_by(if packed.reaches(0) { 4 } else { 0x1004 }) {
                        let there = std::array::from_fn(|i| expected[narrow(addr + i)]);
                        let has = packed.longword(addr);
                        assert_eq!(has.unwrap_or(there), there, "{addr:x}");
                        assert!(has.is_some() || there == [0x5a; 4], "{addr:x}");
                    }
                    let (first, reach) = packed.extent();
                    assert!(first >= start && first + reach <= start + len);
                    packed.into_buf()
                } else {
                    surface.commit(&mut actual);
                    leftover
                };
                assert!(buf.capacity() > 0, "packed buffer kept");
                let mut untouched = expected.clone();
                for i in start..start + len {
                    untouched[i % 0x80_0000] = 0x5a;
                }
                assert!(untouched.iter().all(|&b| b == 0x5a), "outside the extent");
                assert_eq!(
                    actual, expected,
                    "mismatch for control={control:#x} base={base:#x} clip={clip:?}"
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn halving_the_lines_in_place_gives_what_the_scaler_does() {
    let (width, height) = (64, 64);
    // Every pair of bytes comes up at some place.
    let noise = |i: usize| {
        (i as u32 + 1)
            .wrapping_mul(0x9e37_79b9)
            .rotate_left(i as u32 % 32)
    };
    for (seed, clip) in [
        [0, 0, 64, 32],
        [0, 0, 64, 31],
        [2, 0, 62, 32],
        [5, 1, 6, 3],
        [0, 7, 64, 20],
        [0, 31, 64, 32],
        [9, 0, 9, 32],
        [40, 0, 8, 32],
        [0, 20, 64, 10],
    ]
    .into_iter()
    .cycle()
    .take(90)
    .enumerate()
    {
        let pixels = (0..width * height).map(|i| noise(i + seed * 5000));
        let pixels: Vec<_> = pixels.collect();
        let expected = Surface::scale(&pixels, [width, height], clip, 0, height / 2);
        let actual = Surface::halve_lines(pixels, width, clip);
        assert!(actual == expected, "{clip:?}");
    }
}
