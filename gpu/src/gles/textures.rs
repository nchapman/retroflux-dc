//! Textures that the device can filter, decoded on this side of it. Each is
//! decoded when a scene first uses it, and again once the memory or the palette
//! that it came from has changed. If only some memory has, only what comes from
//! there: games keep many small pictures in one large texture.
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
    /// A place in the palette.
    Number,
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
            Self::Number => (glow::R8, glow::RED, glow::UNSIGNED_BYTE),
            _ => (glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE),
        }
    }

    /// The bytes red, green, blue and alpha of a color.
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
            Self::Rgb565 => {
                let part = |at: u32, most: u32| ((color >> at & most) * 255 + most / 2) / most;
                0xff00_0000 | part(0, 31) << 16 | part(5, 63) << 8 | part(11, 31)
            }
            _ => bytes_of(color),
        }
    }

    /// The same, but widened by repeating bits. Flycast does this itself where
    /// it does not leave a packed texture to the driver.
    #[inline(always)]
    fn repeat(self, color: u32) -> u32 {
        let five = |at: u32| ((color >> at & 31) * 33) >> 2;
        match self {
            Self::Argb1555 => {
                ((color >> 15 & 1) * 0xff00_0000) | five(0) << 16 | five(5) << 8 | five(10)
            }
            Self::Rgb565 => {
                let green = ((color >> 5 & 63) * 65) >> 4;
                0xff00_0000 | five(0) << 16 | green << 8 | five(11)
            }
            _ => self.expand(color),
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

/// Whether the device gets the palette numbers of a texture, and the colors as
/// it draws. Games draw one large sheet with many palettes, and change those.
/// It cannot choose between mip levels that way.
pub(super) fn numbered(texture: Texture) -> bool {
    texture.paletted() && !texture.mipped()
}

/// Where the palette of a paletted texture begins.
pub(super) fn first_color(tcw: u32) -> u32 {
    let first = (tcw >> 21 & 0x3f) * BANK as u32;
    if tcw >> 27 & 7 == 5 {
        first
    } else {
        first & 0x300
    }
}

/// A texture, and which palette it has if its colors depend on that.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key(Texture, Option<u32>);

struct Entry {
    texture: glow::Texture,
    color: Color,
    texels: usize,
    stale: Stale,
    /// The last scene that used it.
    used: u64,
}

/// What of a texture is no longer as in memory.
#[derive(Clone, PartialEq, Debug)]
enum Stale {
    Nothing,
    /// These of its `Parts`, in order.
    Parts(Vec<u32>),
    Everything,
}

/// How a texture of one level divides into rectangles, each of which comes from
/// a page's worth of memory of its own.
#[derive(Clone, Copy)]
struct Parts {
    texture: Texture,
    /// Texels from one to the next.
    texels: u32,
    count: u32,
}

/// Where in a level, as column, row, width and height.
type Area = [u32; 4];

impl Parts {
    /// None if there would be only one, or if memory is not in such an order.
    fn of(texture: Texture) -> Option<Self> {
        if texture.compressed() || texture.mipped() {
            return None;
        }
        let [width, height] = texture.size(0);
        let page = (PAGE * 8 / bits(texture)) as u32;
        let (texels, count) = if texture.planar() {
            let stride = texture.stride();
            let rows = (page / stride).max(1);
            (rows * stride, height.div_ceil(rows))
        } else {
            (page, width * height / page)
        };
        // Twiddled squares follow each other, so a part has to fit in one.
        let fits = texture.planar() || page <= width.min(height).pow(2);
        (fits && count > 1).then_some(Self {
            texture,
            texels,
            count,
        })
    }

    /// The bytes that one comes from, as a start and a length. They overlap if
    /// rows are longer than the stride.
    fn extent(self, part: u32) -> (usize, usize) {
        let bytes = |texels: u32| texels as usize * bits(self.texture) / 8;
        let beyond = if self.texture.planar() {
            self.texture.size(0)[0].saturating_sub(self.texture.stride())
        } else {
            0
        };
        let start = self.texture.base() + part as usize * bytes(self.texels);
        (start, bytes(self.texels + beyond))
    }

    fn area(self, part: u32) -> Area {
        let [width, height] = self.texture.size(0);
        if self.texture.planar() {
            let rows = self.texels / self.texture.stride();
            let top = part * rows;
            return [0, top, width, rows.min(height - top)];
        }
        let side = width.min(height);
        let first = part * self.texels;
        let [square, place] = [first / side.pow(2), first % side.pow(2)];
        let [x, y] = [gather(place >> 1), gather(place)];
        let bits = self.texels.ilog2();
        let [w, h] = [1 << (bits / 2), 1 << bits.div_ceil(2)];
        if width > height {
            [square * side + x, y, w, h]
        } else {
            [x, square * side + y, w, h]
        }
    }
}

/// Bits to a texel, if it is not compressed.
fn bits(texture: Texture) -> usize {
    match texture.format() {
        5 => 4,
        6 => 8,
        _ => 16,
    }
}

impl Stale {
    /// Memory of this texture was written, in these pages.
    fn write(&mut self, texture: Texture, written: &[u64]) {
        let more = if let Some(parts) = Parts::of(texture) {
            let old = match self {
                Self::Nothing => &[][..],
                Self::Parts(old) => old,
                Self::Everything => return,
            };
            let all: Vec<u32> = (0..parts.count)
                .filter(|part| {
                    let (start, len) = parts.extent(*part);
                    old.binary_search(part).is_ok() || touches(written, start, len)
                })
                .collect();
            // Many small uploads take longer than a large one.
            (all.len() <= parts.count as usize / 2).then_some(all)
        } else {
            None
        };
        *self = more.map_or(Self::Everything, Self::Parts);
    }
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

    /// All of the palette, as the bytes red, green, blue and alpha.
    pub fn colors(&self) -> Vec<u32> {
        let format = Color::of_palette(self.palette.format);
        let colors = self.palette.colors.iter();
        colors.map(|&color| format.repeat(color)).collect()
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
                if banks & colors != 0 {
                    entry.stale = Stale::Everything;
                } else if touches(&written, start, len) {
                    entry.stale.write(*texture, &written);
                }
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
        let bank = (texture.paletted() && !numbered(texture)).then_some(tcw >> 21 & 0x3f);
        let key = Key(texture, bank);
        let color = color_of(texture, self.palette.format);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = self.scene;
            if entry.stale == Stale::Nothing {
                return Ok(entry.texture);
            }
            if entry.color == color {
                let stale = std::mem::replace(&mut entry.stale, Stale::Nothing);
                let name = entry.texture;
                self.fill(gl, key, name, &stale);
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
            stale: Stale::Nothing,
            used: self.scene,
        };
        self.entries.insert(key, entry);
        check(gl)?;
        self.fill(gl, key, name, &Stale::Everything);
        Ok(name)
    }

    /// Decode what is stale.
    fn fill(&mut self, gl: &glow::Context, key: Key, name: glow::Texture, stale: &Stale) {
        // SAFETY: the context is current.
        unsafe { gl.bind_texture(glow::TEXTURE_2D, Some(name)) };
        let texture = key.0;
        if let (Stale::Parts(stale), Some(parts)) = (stale, Parts::of(texture)) {
            for &part in stale {
                self.upload(gl, key, 0, parts.area(part));
            }
        } else {
            for level in 0..texture.levels() {
                let [width, height] = texture.size(level);
                self.upload(gl, key, level, [0, 0, width, height]);
            }
        }
    }

    /// Decode this much of the bound texture.
    fn upload(&mut self, gl: &glow::Context, Key(texture, bank): Key, level: u32, area: Area) {
        let (_, format, kind) = color_of(texture, self.palette.format).format();
        let bytes = self
            .decoder
            .level(&self.ram, &self.palette, texture, bank, level, area);
        let [x, y, width, height] = area.map(|n| n as i32);
        // SAFETY: the context is current. There are as many texels as `area`
        // says, and `begin` had rows start at multiples of four bytes, as these
        // do.
        unsafe {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                level as i32,
                x,
                y,
                width,
                height,
                format,
                kind,
                glow::PixelUnpackData::Slice(Some(bytes)),
            );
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
    if numbered(texture) {
        return Color::Number;
    }
    match texture.format() {
        // Widened, which takes all of the bytes.
        1 if texture.planar() => Color::Argb8888,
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
    bytes: Vec<u8>,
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

/// Take every other bit, from the lowest. The reverse of `spread`.
fn gather(n: u32) -> u32 {
    let n = n & 0x5555_5555;
    let n = (n | n >> 1) & 0x3333_3333;
    let n = (n | n >> 2) & 0x0f0f_0f0f;
    let n = (n | n >> 4) & 0x00ff_00ff;
    (n | n >> 8) & 0x0000_ffff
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
        area: Area,
    ) -> &[u8] {
        // Texels ahead of this level.
        let start = texture.start(level) as usize;
        let base = texture.base();
        let format = texture.format();
        self.places.set(texture, texture.size(level), area);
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
        match color_of(texture, palette.format) {
            Color::Number => &self.out.bytes,
            Color::Rgb565 => bytemuck::cast_slice(&self.out.halves),
            _ => bytemuck::cast_slice(&self.out.words),
        }
    }
}

impl Places {
    /// Decode an area, given what to make of the texel at each position.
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

    /// Tell where each column and row of an area of a level is.
    fn set(&mut self, texture: Texture, [width, height]: [u32; 2], [x, y, w, h]: Area) {
        self.columns.clear();
        self.rows.clear();
        if texture.planar() {
            let stride = texture.stride().max(1);
            self.columns.extend(x..x + w);
            self.rows.extend((y..y + h).map(|y| y * stride));
        } else {
            // Squares of the shorter side follow each other along the longer.
            let side = width.min(height);
            let mask = side - 1;
            let place = |n: u32| (n & !mask) * side;
            self.columns
                .extend((x..x + w).map(|x| place(x) | spread(x & mask) << 1));
            self.rows
                .extend((y..y + h).map(|y| place(y) | spread(y & mask)));
        }
    }
}

/// Where the texels of one area come from.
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
            3 if source.plain => {
                places.fill(&mut self.words, |i| Color::Rgb565.repeat(stored(i).into()))
            }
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
                let number = |i| {
                    let (base, i) = find(i);
                    if format == 5 {
                        byte(ram, base + i / 2) >> ((i & 1) * 4) & 15
                    } else {
                        byte(ram, base + i)
                    }
                };
                let Some(bank) = source.bank else {
                    return places.fill(&mut self.bytes, number);
                };
                let bank = bank as usize * BANK;
                let first = if format == 5 { bank } else { bank & 0x300 };
                let colors: &[u32] = &palette.colors[first..];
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
            1 if source.texture.planar() => {
                places.fill(&mut self.words, |i| Color::Rgb565.repeat(stored(i).into()))
            }
            1 => places.fill(&mut self.halves, stored),
            2 | 4 => places.fill(&mut self.words, |i| {
                Color::Argb4444.expand(stored(i).into())
            }),
            _ if source.texture.planar() => places.fill(&mut self.words, |i| {
                Color::Argb1555.repeat(stored(i).into())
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

    const TWIDDLED: u32 = 0;
    const PLANAR: u32 = 1 << 26;
    const STRIDED: u32 = 3 << 25;

    fn palette() -> Palette {
        Palette {
            format: 3,
            colors: (0..1024u32).map(|n| n.wrapping_mul(0x9e37_79b9)).collect(),
        }
    }

    /// The pixels of the first level.
    fn pixels(gl: &glow::Context, texture: glow::Texture, [w, h]: [u32; 2]) -> Vec<u8> {
        let mut pixels = vec![0; (w * h * 4) as usize];
        // SAFETY: the context is current, and the pixels have room for a level.
        unsafe {
            let framebuffer = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            gl.delete_framebuffer(framebuffer);
        }
        check(gl).unwrap();
        pixels
    }

    #[test]
    fn a_texture_of_which_some_memory_changed_is_as_if_decoded_anew() {
        let own = Own::open().unwrap();
        let gl = own.context().gl();
        // Not at the start of a page, so that parts share pages.
        let base = 0x12_3458_usize;
        let stride = 544;
        for (format, layout, [u, v]) in (0..=6u32)
            .filter(|format| *format != 4)
            .flat_map(|format| [TWIDDLED, PLANAR, STRIDED].map(|layout| (format, layout)))
            .filter(|&(format, layout)| format < 5 || layout == TWIDDLED)
            .flat_map(|(format, layout)| [[6, 6], [6, 4], [4, 6]].map(|s| (format, layout, s)))
        {
            let tsp = u << 3 | v;
            let tcw = (format << 27) | layout | (base as u32 / 8);
            let texture = Texture::new(tsp, tcw, stride as usize);
            let mut old = Textures::default();
            let mut new = Textures::default();
            let noise: Vec<u8> = (0..RAM as u32)
                .map(|n| (n.wrapping_mul(n) >> 7) as u8)
                .collect();
            old.write(0, &noise);
            new.write(0, &noise);
            old.begin(gl, palette());
            old.find(gl, tsp, tcw, stride).unwrap();
            // Two writes with a scene in between that does not use it.
            let (start, len) = texture.extent();
            for at in [start + 5, start + len - 9] {
                for textures in [&mut old, &mut new] {
                    textures.write(at, &[0x5a; 9]);
                }
                old.begin(gl, palette());
            }
            let entry = old.entries.values().next().unwrap();
            assert!(matches!(entry.stale, Stale::Parts(_)), "{texture:?}");
            new.begin(gl, palette());
            let [old_pixels, new_pixels] = [&mut old, &mut new].map(|textures| {
                let name = textures.find(gl, tsp, tcw, stride).unwrap();
                pixels(gl, name, texture.size(0))
            });
            assert!(old_pixels == new_pixels, "{texture:?}");
            old.destroy(gl);
            new.destroy(gl);
        }
    }

    #[test]
    fn rows_longer_than_the_stride_are_decoded_again_where_they_overlap() {
        let own = Own::open().unwrap();
        let gl = own.context().gl();
        // 1024 texels in rows that begin 640 apart.
        let (tsp, tcw, stride) = (7 << 3 | 6, 1 << 27 | STRIDED, 640);
        let size = Texture::new(tsp, tcw, stride as usize).size(0);
        for page in 0..16 {
            let mut old = Textures::default();
            old.begin(gl, palette());
            old.find(gl, tsp, tcw, stride).unwrap();
            let mut new = Textures::default();
            for textures in [&mut old, &mut new] {
                textures.write(page * PAGE, &[0x5a; PAGE]);
                textures.begin(gl, palette());
            }
            let entry = old.entries.values().next().unwrap();
            assert!(matches!(entry.stale, Stale::Parts(_)), "page {page}");
            let [old_pixels, new_pixels] = [&mut old, &mut new].map(|textures| {
                let name = textures.find(gl, tsp, tcw, stride).unwrap();
                pixels(gl, name, size)
            });
            assert!(old_pixels == new_pixels, "page {page}");
            old.destroy(gl);
            new.destroy(gl);
        }
    }

    #[test]
    fn a_page_of_a_sheet_is_a_small_part_of_it() {
        // 1024x1024 with four bits to a texel, at the start of a page.
        let sheet = Texture::new(0o77, 5 << 27, 0);
        let mut written = [0; RAM / PAGE / 64];
        written[0] = 1 << 5;
        let mut stale = Stale::Nothing;
        stale.write(sheet, &written);
        assert_eq!(stale, Stale::Parts(vec![5]));
        assert_eq!(Parts::of(sheet).unwrap().area(5), [192, 0, 64, 128]);
        written.fill(!0);
        stale.write(sheet, &written);
        assert_eq!(stale, Stale::Everything);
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
