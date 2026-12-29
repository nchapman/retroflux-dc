//! Textures that the device can filter, decoded on this side of it. Each is
//! decoded when a scene first uses it, and again once the memory or the palette
//! that it came from has changed.
use super::check;
use crate::{RAM, Result, Texture};
use retroflux_graphics::gles::glow::{self, HasContext};
use std::collections::HashMap;

/// Texels to keep, at up to four bytes each. A scene may go beyond it.
const CAPACITY: usize = 16 << 20;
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

    /// The internal format, and the type of what is uploaded.
    fn format(self) -> (u32, u32, u32) {
        match self {
            Self::Argb1555 => (glow::RGB5_A1, glow::RGBA, glow::UNSIGNED_SHORT_5_5_5_1),
            Self::Rgb565 => (glow::RGB565, glow::RGB, glow::UNSIGNED_SHORT_5_6_5),
            Self::Argb4444 => (glow::RGBA4, glow::RGBA, glow::UNSIGNED_SHORT_4_4_4_4),
            Self::Argb8888 => (glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE),
        }
    }

    /// OpenGL ES has alpha last.
    fn arrange(self, color: u16) -> u16 {
        match self {
            Self::Argb1555 => color.rotate_left(1),
            Self::Argb4444 => color.rotate_left(4),
            _ => color,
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
        if self.texels > CAPACITY {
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
            // they have no gaps between the rows.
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

fn half(ram: &[u8], n: usize) -> u16 {
    let at = (n * 2) & (RAM - 1);
    u16::from_le_bytes([ram[at], ram[at + 1]])
}

fn byte(ram: &[u8], n: usize) -> u8 {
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
        let Places { columns, rows } = &self.places;
        let positions = rows
            .iter()
            .flat_map(|row| columns.iter().map(move |column| (row + column) as usize));
        // Positions of texels, given their order.
        if texture.compressed() {
            let per_word = match format {
                5 => 16,
                6 => 8,
                _ => 4,
            };
            let first = if start == 3 && format == 3 {
                1
            } else {
                start / 4
            };
            let codes = base + 2048 + first;
            let last = start == 3;
            let texels = positions.map(move |i| {
                let word = base + 8 * usize::from(byte(ram, codes + i / per_word));
                (word, if last { 3 } else { i % per_word })
            });
            self.out.colors(ram, palette, texture, bank, false, texels);
        } else {
            let texels = positions.map(move |i| (base, i + start));
            // The one-texel mip level of a YUV texture is RGB565.
            let plain = start == 3 && format == 3;
            self.out.colors(ram, palette, texture, bank, plain, texels);
        }
        if color_of(texture, palette.format) == Color::Argb8888 {
            bytemuck::cast_slice(&self.out.words)
        } else {
            bytemuck::cast_slice(&self.out.halves)
        }
    }
}

impl Places {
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

impl Output {
    /// Decode texels, each a byte address and how many texels to go from there.
    fn colors(
        &mut self,
        ram: &[u8],
        palette: &Palette,
        texture: Texture,
        bank: Option<u32>,
        plain: bool,
        texels: impl Iterator<Item = (usize, usize)>,
    ) {
        // What the loops index, whose length lets them do without checks.
        let ram = &ram[..RAM];
        self.halves.clear();
        self.words.clear();
        match texture.format() {
            3 if plain => {
                self.words.extend(texels.map(|(base, i)| {
                    let c = u32::from(half(ram, base / 2 + i));
                    let [r, g, b] = [c >> 11, c >> 5 & 63, c & 31];
                    let [r, g, b] = [
                        (r * 255 + 15) / 31,
                        (g * 255 + 31) / 63,
                        (b * 255 + 15) / 31,
                    ];
                    0xff00_0000 | b << 16 | g << 8 | r
                }));
            }
            3 => {
                let pair = if texture.planar() { 1 } else { 2 };
                self.words.extend(texels.map(|(base, i)| {
                    let at = base / 2 + i;
                    let y = i32::from(half(ram, at) >> 8);
                    let u = i32::from(half(ram, at & !pair) & 255) - 128;
                    let v = i32::from(half(ram, at | pair) & 255) - 128;
                    let [r, g, b] = [y + v * 11 / 8, y - (11 * u + 22 * v) / 32, y + 110 * u / 64]
                        .map(|n| n.clamp(0, 255) as u32);
                    0xff00_0000 | b << 16 | g << 8 | r
                }));
            }
            format @ (5 | 6) => {
                let bank = bank.unwrap_or(0) as usize * BANK;
                let first = if format == 5 { bank } else { bank & 0x300 };
                let colors = &palette.colors[first..];
                let index = |(base, i): (usize, usize)| {
                    if format == 5 {
                        usize::from(byte(ram, base + i / 2) >> ((i & 1) * 4) & 15)
                    } else {
                        usize::from(byte(ram, base + i))
                    }
                };
                match Color::of_palette(palette.format) {
                    Color::Argb8888 => self
                        .words
                        .extend(texels.map(|texel| bytes_of(colors[index(texel)]))),
                    color => self
                        .halves
                        .extend(texels.map(|texel| color.arrange(colors[index(texel)] as u16))),
                }
            }
            _ => {
                let color = color_of(texture, 0);
                self.halves
                    .extend(texels.map(|(base, i)| color.arrange(half(ram, base / 2 + i))));
            }
        }
    }
}
