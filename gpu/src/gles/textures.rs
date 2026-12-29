//! Textures that the device can filter, decoded on this side of it. Each is
//! decoded when a scene first uses it, and again once the memory or the palette
//! that it came from has changed.
use super::check;
use crate::{RAM, Result, Texture};
use retroflux_graphics::gles::glow::{self, HasContext};
use std::collections::HashMap;

/// Texels to keep, at up to four bytes each. A scene may go beyond it.
const CAPACITY: usize = 16 << 20;
/// Textures to keep. Each takes the driver some memory, however small it is.
const MOST: usize = 4096;
const PAGE: usize = 4096;
/// Colors that share a palette number.
const BANK: usize = 16;

/// How the guest stores a color. The palette numbers its formats like this.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Color {
    Argb1555,
    Rgb565,
    Argb4444,
    Argb8888,
}

impl Color {
    fn of_palette(format: u32) -> Self {
        [Self::Argb1555, Self::Rgb565, Self::Argb4444, Self::Argb8888][format as usize & 3]
    }

    /// The internal format, and the type of what is uploaded. ARGB1555 and
    /// ARGB4444 become RGBA8888, because their order is not that of OpenGL ES,
    /// and drivers that must change it take several times as long as with twice
    /// the bytes.
    fn format(self) -> (u32, u32, u32) {
        match self {
            Self::Rgb565 => (glow::RGB565, glow::RGB, glow::UNSIGNED_SHORT_5_6_5),
            _ => (glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE),
        }
    }

    /// The bytes red, green, blue and alpha of a color that is not RGB565.
    #[inline(always)]
    fn expand(self, color: u32) -> u32 {
        match self {
            Self::Argb1555 => {
                let part = |at: u32| ((color >> at & 31) * 255 + 15) / 31;
                ((color >> 15 & 1) * 0xff00_0000) | part(0) << 16 | part(5) << 8 | part(10)
            }
            Self::Argb4444 => {
                let part = |at: u32| color >> at & 15;
                (part(12) << 24 | part(0) << 16 | part(4) << 8 | part(8)) * 17
            }
            _ => bytes_of(color),
        }
    }
}

/// 0xAARRGGBB as the bytes R, G, B, A.
fn bytes_of(argb: u32) -> u32 {
    argb & 0xff00_ff00 | argb >> 16 & 0xff | (argb & 0xff) << 16
}

/// The colors that paletted textures refer to.
#[derive(Clone, PartialEq)]
pub(super) struct Palette {
    pub format: u32,
    pub colors: Vec<u32>,
}

/// A texture, and which palette it has if it needs one.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key(Texture, Option<u32>);

struct Entry {
    texture: glow::Texture,
    color: Color,
    texels: usize,
    current: bool,
    /// The last scene that used it.
    used: u64,
}

pub(super) struct Textures {
    ram: Vec<u8>,
    /// Pages of it that were written since the last scene, one bit each.
    written: [u64; RAM / PAGE / 64],
    palette: Palette,
    entries: HashMap<Key, Entry>,
    texels: usize,
    scene: u64,
    decoder: Decoder,
}

impl Default for Textures {
    fn default() -> Self {
        Self {
            ram: vec![0; RAM],
            written: [0; _],
            palette: Palette {
                format: 0,
                colors: vec![0; 1024],
            },
            entries: HashMap::new(),
            texels: 0,
            scene: 0,
            decoder: Decoder::default(),
        }
    }
}

impl Textures {
    pub fn write(&mut self, at: usize, bytes: &[u8]) {
        self.ram[at..][..bytes.len()].copy_from_slice(bytes);
        if !bytes.is_empty() {
            for page in at / PAGE..=(at + bytes.len() - 1) / PAGE {
                self.written[page / 64] |= 1 << (page % 64);
            }
        }
    }

    /// Begin a scene that has this palette.
    pub fn begin(&mut self, gl: &glow::Context, palette: Palette) {
        // A host has its own ways to upload. These are the defaults.
        // SAFETY: the context is current.
        unsafe {
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            for name in [
                glow::UNPACK_ROW_LENGTH,
                glow::UNPACK_SKIP_ROWS,
                glow::UNPACK_SKIP_PIXELS,
            ] {
                gl.pixel_store_i32(name, 0);
            }
        }
        self.scene += 1;
        let written = std::mem::take(&mut self.written);
        let format = palette.format != self.palette.format;
        let banks: u64 = palette
            .colors
            .chunks(BANK)
            .zip(self.palette.colors.chunks(BANK))
            .enumerate()
            .filter(|(_, (new, old))| format || new != old)
            .fold(0, |all, (bank, _)| all | 1 << bank);
        self.palette = palette;
        if written != [0; _] || banks != 0 {
            for (Key(texture, bank), entry) in &mut self.entries {
                let (start, len) = texture.extent();
                let colors = bank.map_or(0, |bank| match texture.format() {
                    5 => 1 << bank,
                    _ => 0xffff << (bank & 0x30),
                });
                entry.current &= !touches(&written, start, len) && banks & colors == 0;
            }
        }
        if self.texels > CAPACITY || self.entries.len() > MOST {
            let scene = self.scene;
            let texels = &mut self.texels;
            self.entries.retain(|_, entry| {
                let keep = entry.used + 1 >= scene;
                if !keep {
                    *texels -= entry.texels;
                    // SAFETY: the context is current, and nobody else has it.
                    unsafe { gl.delete_texture(entry.texture) };
                }
                keep
            });
        }
    }

    /// The texture that these words of a material mean.
    pub fn find(
        &mut self,
        gl: &glow::Context,
        tsp: u32,
        tcw: u32,
        stride: u32,
    ) -> Result<glow::Texture> {
        let texture = Texture::new(tsp, tcw, stride as usize);
        let bank = texture.paletted().then_some(tcw >> 21 & 0x3f);
        let key = Key(texture, bank);
        let color = color_of(texture, self.palette.format);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = self.scene;
            if entry.current {
                return Ok(entry.texture);
            }
            if entry.color == color {
                entry.current = true;
                let name = entry.texture;
                self.fill(gl, key, color, name);
                return Ok(name);
            }
            // SAFETY: the context is current, and nobody else has it.
            unsafe { gl.delete_texture(entry.texture) };
            self.texels -= entry.texels;
            self.entries.remove(&key);
        }
        let (format, ..) = color.format();
        let [width, height] = texture.size(0).map(|n| n as i32);
        let levels = texture.levels() as i32;
        // SAFETY: the context is current, and the texture new.
        let name = unsafe {
            let name = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(name));
            gl.tex_storage_2d(glow::TEXTURE_2D, levels, format, width, height);
            name
        };
        let texels = texture.texels() as usize;
        self.texels += texels;
        let entry = Entry {
            texture: name,
            color,
            texels,
            current: true,
            used: self.scene,
        };
        self.entries.insert(key, entry);
        check(gl)?;
        self.fill(gl, key, color, name);
        Ok(name)
    }

    /// Decode every level.
    fn fill(&mut self, gl: &glow::Context, key: Key, color: Color, name: glow::Texture) {
        let Key(texture, bank) = key;
        let (_, format, kind) = color.format();
        // SAFETY: the context is current.
        unsafe { gl.bind_texture(glow::TEXTURE_2D, Some(name)) };
        for level in 0..texture.levels() {
            let bytes = self
                .decoder
                .level(&self.ram, &self.palette, texture, bank, level);
            let [width, height] = texture.size(level).map(|n| n as i32);
            // SAFETY: as above. A level has as many texels as `size` says, and
            // `begin` had rows start at multiples of four bytes, as these do.
            unsafe {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    level as i32,
                    0,
                    0,
                    width,
                    height,
                    format,
                    kind,
                    glow::PixelUnpackData::Slice(Some(bytes)),
                );
            }
        }
    }

    pub fn destroy(self, gl: &glow::Context) {
        for entry in self.entries.into_values() {
            // SAFETY: the context is current, and nobody else has it.
            unsafe { gl.delete_texture(entry.texture) };
        }
    }
}

/// Whether any of these bytes, which wrap at the end of memory, was written.
fn touches(written: &[u64], start: usize, len: usize) -> bool {
    (start / PAGE..=(start + len.max(1) - 1) / PAGE)
        .map(|page| page % (RAM / PAGE))
        .any(|page| written[page / 64] >> (page % 64) & 1 != 0)
}

/// How a decoded texture holds its colors.
fn color_of(texture: Texture, palette: u32) -> Color {
    match texture.format() {
        1 => Color::Rgb565,
        // Bump maps have four bits for each number, like colors do.
        2 | 4 => Color::Argb4444,
        3 => Color::Argb8888,
        5 | 6 => Color::of_palette(palette),
        _ => Color::Argb1555,
    }
}

/// Decodes one level at a time, into memory that it keeps.
#[derive(Default)]
struct Decoder {
    places: Places,
    out: Output,
}

/// What a column and a row add to the position of a texel.
#[derive(Default)]
struct Places {
    columns: Vec<u32>,
    rows: Vec<u32>,
}

/// Decoded texels, in whichever has their size.
#[derive(Default)]
struct Output {
    halves: Vec<u16>,
    words: Vec<u32>,
}

/// Put a zero bit after each bit.
fn spread(n: u32) -> u32 {
    let n = (n | n << 8) & 0x00ff_00ff;
    let n = (n | n << 4) & 0x0f0f_0f0f;
    let n = (n | n << 2) & 0x3333_3333;
    (n | n << 1) & 0x5555_5555
}

#[inline(always)]
fn half(ram: &[u8; RAM], n: usize) -> u16 {
    u16::from_le_bytes(ram.as_chunks::<2>().0[n & (RAM / 2 - 1)])
}

#[inline(always)]
fn byte(ram: &[u8; RAM], n: usize) -> u8 {
    ram[n & (RAM - 1)]
}

impl Decoder {
    /// The bytes to upload. Mirrors `level` and `raw` in `texture.wgsl`.
    fn level(
        &mut self,
        ram: &[u8],
        palette: &Palette,
        texture: Texture,
        bank: Option<u32>,
        level: u32,
    ) -> &[u8] {
        let [width, height] = texture.size(level);
        // Texels ahead of this level.
        let start = texture.start(level) as usize;
        let base = texture.base();
        let format = texture.format();
        self.places.set(texture, [width, height]);
        // The one-texel mip level of a YUV texture is RGB565, unless that is
        // in a codebook.
        let last = start == 3;
        let source = Source {
            ram: ram[..].try_into().expect("all of video memory"),
            palette,
            texture,
            bank,
            places: &self.places,
            plain: last && !texture.compressed(),
        };
        if texture.compressed() {
            let per_word = match format {
                5 => 16,
                6 => 8,
                _ => 4,
            };
            let first = if last && format == 3 { 1 } else { start / 4 };
            let codes = base + 2048 + first;
            self.out.decode(&source, |i| {
                let word = base + 8 * usize::from(byte(source.ram, codes + i / per_word));
                (word, if last { 3 } else { i % per_word })
            });
        } else if format == 3 && start == 0 && base.is_multiple_of(8) {
            self.out.pairs(&source);
        } else {
            self.out.decode(&source, |i| (base, i + start));
        }
        if color_of(texture, palette.format) == Color::Rgb565 {
            bytemuck::cast_slice(&self.out.halves)
        } else {
            bytemuck::cast_slice(&self.out.words)
        }
    }
}

impl Places {
    /// Decode a level, given what to make of the texel at each position.
    #[inline(always)]
    fn fill<T: Copy + Default>(&self, out: &mut Vec<T>, texel: impl Fn(usize) -> T) {
        let width = self.columns.len();
        out.resize(width * self.rows.len(), T::default());
        for (row, out) in self.rows.iter().zip(out.chunks_exact_mut(width)) {
            for (column, out) in self.columns.iter().zip(out) {
                *out = texel((row + column) as usize);
            }
        }
    }

    /// Tell where each column and row is.
    fn set(&mut self, texture: Texture, [width, height]: [u32; 2]) {
        self.columns.clear();
        self.rows.clear();
        if texture.planar() {
            let stride = texture.stride().max(1);
            self.columns.extend(0..width);
            self.rows.extend((0..height).map(|y| y * stride));
        } else {
            // Squares of the shorter side follow each other along the longer.
            let side = width.min(height);
            let mask = side - 1;
            let place = |n: u32| (n & !mask) * side;
            self.columns
                .extend((0..width).map(|x| place(x) | spread(x & mask) << 1));
            self.rows
                .extend((0..height).map(|y| place(y) | spread(y & mask)));
        }
    }
}

/// Where the texels of one level come from.
struct Source<'a> {
    ram: &'a [u8; RAM],
    palette: &'a Palette,
    texture: Texture,
    bank: Option<u32>,
    places: &'a Places,
    /// RGB565, although the texture is YUV.
    plain: bool,
}

impl Output {
    /// Decode each texel, given how to find it from its position: a byte
    /// address, and how many texels to go from there.
    fn decode(&mut self, source: &Source<'_>, find: impl Fn(usize) -> (usize, usize) + Copy) {
        let &Source {
            ram,
            palette,
            places,
            ..
        } = source;
        let stored = |i| {
            let (base, i) = find(i);
            half(ram, base / 2 + i)
        };
        match source.texture.format() {
            3 if source.plain => places.fill(&mut self.words, |i| {
                let c = u32::from(stored(i));
                let [r, g, b] = [c >> 11, c >> 5 & 63, c & 31];
                let [r, g, b] = [
                    (r * 255 + 15) / 31,
                    (g * 255 + 31) / 63,
                    (b * 255 + 15) / 31,
                ];
                0xff00_0000 | b << 16 | g << 8 | r
            }),
            3 => {
                let pair = if source.texture.planar() { 1 } else { 2 };
                places.fill(&mut self.words, |i| {
                    let (base, i) = find(i);
                    let at = base / 2 + i;
                    let [u, v] = [at & !pair, at | pair].map(|at| half(ram, at) & 255);
                    chroma(u, v).with(half(ram, at) >> 8)
                });
            }
            format @ (5 | 6) => {
                let bank = source.bank.unwrap_or(0) as usize * BANK;
                let first = if format == 5 { bank } else { bank & 0x300 };
                let colors: &[u32] = &palette.colors[first..];
                let number = |i| {
                    let (base, i) = find(i);
                    if format == 5 {
                        byte(ram, base + i / 2) >> ((i & 1) * 4) & 15
                    } else {
                        byte(ram, base + i)
                    }
                };
                // As many as there are numbers, so that none needs a check.
                let table: [u32; 256] =
                    std::array::from_fn(|n| colors.get(n).copied().unwrap_or(0));
                match Color::of_palette(palette.format) {
                    Color::Rgb565 => {
                        let table = table.map(|c| c as u16);
                        places.fill(&mut self.halves, |i| table[usize::from(number(i))]);
                    }
                    color => {
                        let table = table.map(|c| color.expand(c));
                        places.fill(&mut self.words, |i| table[usize::from(number(i))]);
                    }
                }
            }
            // One loop for each way to expand them.
            1 => places.fill(&mut self.halves, stored),
            2 | 4 => places.fill(&mut self.words, |i| {
                Color::Argb4444.expand(stored(i).into())
            }),
            _ => places.fill(&mut self.words, |i| {
                Color::Argb1555.expand(stored(i).into())
            }),
        }
    }

    /// Decode YUV, two texels at a time, where they share their chroma with
    /// the one beside them.
    fn pairs(&mut self, source: &Source<'_>) {
        let ram = source.ram;
        let base = source.texture.base() / 2;
        let Places { columns, rows } = source.places;
        self.words.resize(columns.len() * rows.len(), 0);
        for (row, out) in rows.iter().zip(self.words.chunks_exact_mut(columns.len())) {
            let columns = columns.as_chunks::<2>().0;
            for (at, out) in columns.iter().zip(out.as_chunks_mut::<2>().0) {
                let [left, right] = at.map(|column| half(ram, base + (row + column) as usize));
                let chroma = chroma(left & 255, right & 255);
                *out = [left, right].map(|luma| chroma.with(luma >> 8));
            }
        }
    }
}

/// What two texels have in common, added to the luma of each.
struct Chroma([i32; 3]);

#[inline(always)]
fn chroma(u: u16, v: u16) -> Chroma {
    let [u, v] = [u, v].map(|n| i32::from(n) - 128);
    Chroma([v * 11 / 8, -((11 * u + 22 * v) / 32), 110 * u / 64])
}

impl Chroma {
    #[inline(always)]
    fn with(&self, luma: u16) -> u32 {
        let [r, g, b] = self.0.map(|n| (i32::from(luma) + n).clamp(0, 255) as u32);
        0xff00_0000 | b << 16 | g << 8 | r
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::gles::own::Own;

    /// The bytes of the 2x2 level of an 8x8 texture with 16 bits to a texel.
    fn second_smallest(gl: &glow::Context) -> [u8; 16] {
        let mut textures = Textures::default();
        let noise: Vec<u8> = (0..256u32).map(|i| (i * 167 + 13) as u8).collect();
        textures.write(0, &noise);
        let palette = Palette {
            format: 0,
            colors: vec![0; 1024],
        };
        textures.begin(gl, palette);
        let texture = textures.find(gl, 0, 1 << 31 | 1 << 27, 0).unwrap();
        let mut pixels = [0; 16];
        // SAFETY: the context is current, and the pixels have room for a level.
        unsafe {
            let framebuffer = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                2,
            );
            gl.read_pixels(
                0,
                0,
                2,
                2,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            gl.delete_framebuffer(framebuffer);
        }
        textures.destroy(gl);
        check(gl).unwrap();
        pixels
    }

    #[test]
    fn expanded_colors_are_the_nearest() {
        for color in 0..=0xffffu32 {
            let part = |at: u32, most: u32| {
                let n = color >> at & most;
                (f64::from(n) * 255. / f64::from(most)).round() as u8
            };
            let expected = [part(10, 31), part(5, 31), part(0, 31), part(15, 1)];
            assert_eq!(Color::Argb1555.expand(color).to_le_bytes(), expected);
            let expected = [part(8, 15), part(4, 15), part(0, 15), part(12, 15)];
            assert_eq!(Color::Argb4444.expand(color).to_le_bytes(), expected);
        }
    }

    #[test]
    fn how_a_host_uploads_does_not_change_textures() {
        let own = Own::open().unwrap();
        let gl = own.context().gl();
        let expected = second_smallest(gl);
        assert_ne!(expected[..8], expected[8..]);
        for (name, value) in [
            (glow::UNPACK_ALIGNMENT, 8),
            (glow::UNPACK_ROW_LENGTH, 16),
            (glow::UNPACK_SKIP_ROWS, 1),
            (glow::UNPACK_SKIP_PIXELS, 1),
        ] {
            // SAFETY: the context is current.
            unsafe { gl.pixel_store_i32(name, value) };
            assert_eq!(second_smallest(gl), expected, "{name:#x}");
        }
        // SAFETY: the context is current.
        unsafe {
            let buffer = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(buffer));
            gl.buffer_data_size(glow::PIXEL_UNPACK_BUFFER, 4096, glow::STREAM_DRAW);
        }
        assert_eq!(second_smallest(gl), expected);
    }
}
