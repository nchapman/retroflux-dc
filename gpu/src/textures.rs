//! Textures that the device can filter, decoded on this side of it. Each is
//! decoded when a scene first uses it, and again once the memory or the palette
//! that it came from has changed. If only some memory has, only what comes from
//! there: games keep many small pictures in one large texture.
use crate::{RAM, Result, Texture};
use std::collections::HashMap;

/// Where a kind of device keeps its textures.
pub(crate) trait Store {
    /// What draws refer to one by.
    type Texture: Copy;

    /// Whether it takes these packed. Otherwise it gets 8 bits a channel.
    fn packs(&self, color: Color) -> bool;

    /// # Errors
    /// If there is no room.
    fn create(&mut self, color: Color, size: [u32; 2], levels: u32) -> Result<Self::Texture>;

    /// Replace an area of a level, all of whose texels are in `bytes`. Rows
    /// follow each other without gaps.
    fn upload(&mut self, to: (Self::Texture, u32, Area), color: Color, bytes: &[u8]);

    /// No draw will use it again.
    fn delete(&mut self, texture: Self::Texture);
}

/// Texels to keep, at up to four bytes each. A scene may go beyond it.
const CAPACITY: usize = 16 << 20;
/// Textures to keep. Each takes the driver some memory, however small it is.
const MOST: usize = 4096;
const PAGE: usize = 4096;
/// Colors that share a palette number.
const BANK: usize = 16;

/// How the guest stores a color. The palette numbers its formats like this.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Color {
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

    /// The order of channels that every device can filter packed.
    #[inline(always)]
    fn pack(self, color: u16) -> u16 {
        if self == Self::Argb4444 {
            // Blue first, and alpha last.
            let c = color.swap_bytes();
            (c & 0x0f0f) << 4 | c >> 4 & 0x0f0f
        } else {
            color
        }
    }

    /// As `expand`, but widened by repeating bits. Flycast does this itself where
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
pub(crate) struct Palette {
    pub format: u32,
    pub colors: Vec<u32>,
}

/// Where the palette of a paletted texture begins.
pub(crate) fn first_color(tcw: u32) -> u32 {
    let first = (tcw >> 21 & 0x3f) * BANK as u32;
    if tcw >> 27 & 7 == 5 {
        first
    } else {
        first & 0x300
    }
}

/// How a draw wants a texture.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Want {
    /// The palette numbers of one without smaller levels. The shader looks up
    /// the colors as it draws: games draw one large sheet with many palettes,
    /// and change those.
    pub numbers: bool,
    /// Planar RGB565 as it is, without widening it.
    pub packed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    texture: Texture,
    /// Which palette it has, if its colors depend on that.
    bank: Option<u32>,
    packed: bool,
}

impl Key {
    /// How the decoded texture holds its colors.
    fn color(self, palette: u32) -> Color {
        let texture = self.texture;
        match texture.format() {
            5 | 6 if self.bank.is_none() => Color::Number,
            5 | 6 => Color::of_palette(palette),
            1 if self.packed => Color::Rgb565,
            // Widened, which takes all of the bytes.
            3 => Color::Argb8888,
            _ if texture.planar() => Color::Argb8888,
            1 => Color::Rgb565,
            // Bump maps have four bits for each number, like colors do.
            2 | 4 => Color::Argb4444,
            _ => Color::Argb1555,
        }
    }
}

struct Entry<T> {
    texture: T,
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
pub(crate) type Area = [u32; 4];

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

pub(crate) struct Textures<T> {
    ram: Vec<u8>,
    /// Pages of it that were written since the last scene, one bit each.
    written: [u64; RAM / PAGE / 64],
    palette: Palette,
    entries: HashMap<Key, Entry<T>>,
    texels: usize,
    scene: u64,
    decoder: Decoder,
}

impl<T> Default for Textures<T> {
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

impl<T: Copy> Textures<T> {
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
    pub fn begin(&mut self, store: &mut impl Store<Texture = T>, palette: Palette) {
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
            for (Key { texture, bank, .. }, entry) in &mut self.entries {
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
                    store.delete(entry.texture);
                }
                keep
            });
        }
    }

    /// The texture that these words of a material mean.
    pub fn find(
        &mut self,
        store: &mut impl Store<Texture = T>,
        [tsp, tcw]: [u32; 2],
        stride: u32,
        want: Want,
    ) -> Result<T> {
        let texture = Texture::new(tsp, tcw, stride as usize);
        let key = Key {
            texture,
            bank: (texture.paletted() && !want.numbers).then_some(tcw >> 21 & 0x3f),
            packed: want.packed,
        };
        let color = key.color(self.palette.format);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = self.scene;
            if entry.stale == Stale::Nothing {
                return Ok(entry.texture);
            }
            if entry.color == color {
                let stale = std::mem::replace(&mut entry.stale, Stale::Nothing);
                let name = entry.texture;
                self.fill(store, key, name, &stale);
                return Ok(name);
            }
            store.delete(entry.texture);
            self.texels -= entry.texels;
            self.entries.remove(&key);
        }
        let name = store.create(color, texture.size(0), texture.levels())?;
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
        self.fill(store, key, name, &Stale::Everything);
        Ok(name)
    }

    /// Decode what is stale.
    fn fill(&mut self, store: &mut impl Store<Texture = T>, key: Key, name: T, stale: &Stale) {
        let texture = key.texture;
        if let (Stale::Parts(stale), Some(parts)) = (stale, Parts::of(texture)) {
            for &part in stale {
                self.upload(store, key, (name, 0, parts.area(part)));
            }
        } else {
            for level in 0..texture.levels() {
                let [width, height] = texture.size(level);
                self.upload(store, key, (name, level, [0, 0, width, height]));
            }
        }
    }

    fn upload(&mut self, store: &mut impl Store<Texture = T>, key: Key, to: (T, u32, Area)) {
        let color = key.color(self.palette.format);
        let packs = store.packs(color);
        let (_, level, area) = to;
        let bytes = self
            .decoder
            .level(&self.ram, &self.palette, key, packs, level, area);
        store.upload(to, color, bytes);
    }

    pub fn destroy(self, store: &mut impl Store<Texture = T>) {
        for entry in self.entries.into_values() {
            store.delete(entry.texture);
        }
    }
}

/// Whether any of these bytes, which wrap at the end of memory, was written.
fn touches(written: &[u64], start: usize, len: usize) -> bool {
    (start / PAGE..=(start + len.max(1) - 1) / PAGE)
        .map(|page| page % (RAM / PAGE))
        .any(|page| written[page / 64] >> (page % 64) & 1 != 0)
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
    /// The bytes to upload.
    fn level(
        &mut self,
        ram: &[u8],
        palette: &Palette,
        key: Key,
        packs: bool,
        level: u32,
        area: Area,
    ) -> &[u8] {
        let Key { texture, bank, .. } = key;
        let color = key.color(palette.format);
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
            packed: packs.then_some(color),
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
        match color {
            Color::Number => &self.out.bytes,
            Color::Argb1555 | Color::Rgb565 | Color::Argb4444 if packs => {
                bytemuck::cast_slice(&self.out.halves)
            }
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
    /// Leave 16 bits to a texel, of this kind.
    packed: Option<Color>,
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
                if let Some(color) = source.packed
                    && color != Color::Argb8888
                {
                    let table = table.map(|c| color.pack(c as u16));
                    return places.fill(&mut self.halves, |i| table[usize::from(number(i))]);
                }
                let color = Color::of_palette(palette.format);
                let table = table.map(|c| color.expand(c));
                places.fill(&mut self.words, |i| table[usize::from(number(i))]);
            }
            format => {
                let color = match format {
                    1 => Color::Rgb565,
                    2 | 4 => Color::Argb4444,
                    _ => Color::Argb1555,
                };
                // One loop for each way to expand them.
                macro_rules! each {
                    ($($color:pat => $known:expr),*) => {
                        match color {
                            $($color if source.packed == Some(color) => {
                                places.fill(&mut self.halves, |i| $known.pack(stored(i)));
                            }
                            $color if source.texture.planar() => {
                                places.fill(&mut self.words, |i| $known.repeat(stored(i).into()));
                            }
                            $color => {
                                places.fill(&mut self.words, |i| $known.expand(stored(i).into()));
                            })*
                        }
                    };
                }
                each!(
                    Color::Rgb565 => Color::Rgb565,
                    Color::Argb4444 => Color::Argb4444,
                    _ => Color::Argb1555
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Keeps the bytes of the first level of each texture.
    #[derive(Default)]
    struct Memory(Vec<Level>);

    #[derive(Clone, PartialEq, Default)]
    struct Level {
        width: usize,
        /// To a texel.
        size: usize,
        bytes: Vec<u8>,
    }

    impl Store for Memory {
        type Texture = usize;

        fn packs(&self, _: Color) -> bool {
            false
        }

        fn create(&mut self, color: Color, [width, height]: [u32; 2], _: u32) -> Result<usize> {
            let size = if color == Color::Number { 1 } else { 4 };
            let width = width as usize;
            let bytes = vec![0; width * height as usize * size];
            self.0.push(Level { width, size, bytes });
            Ok(self.0.len() - 1)
        }

        fn upload(&mut self, (to, level, area): (usize, u32, Area), _: Color, bytes: &[u8]) {
            assert_eq!(level, 0);
            let to = &mut self.0[to];
            let [x, y, w, h] = area.map(|n| n as usize);
            assert_eq!(bytes.len(), w * h * to.size);
            for (row, bytes) in bytes.chunks_exact(w * to.size).enumerate() {
                let start = ((y + row) * to.width + x) * to.size;
                to.bytes[start..][..bytes.len()].copy_from_slice(bytes);
            }
        }

        fn delete(&mut self, texture: usize) {
            self.0[texture] = Level::default();
        }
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

    #[test]
    fn a_texture_of_which_some_memory_changed_is_as_if_decoded_anew() {
        let store = &mut Memory::default();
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
            old.begin(store, palette());
            old.find(store, [tsp, tcw], stride, Want::default())
                .unwrap();
            // Two writes with a scene in between that does not use it.
            let (start, len) = texture.extent();
            for at in [start + 5, start + len - 9] {
                for textures in [&mut old, &mut new] {
                    textures.write(at, &[0x5a; 9]);
                }
                old.begin(store, palette());
            }
            let entry = old.entries.values().next().unwrap();
            assert!(matches!(entry.stale, Stale::Parts(_)), "{texture:?}");
            new.begin(store, palette());
            let [old_pixels, new_pixels] = [&mut old, &mut new].map(|textures| {
                let name = textures
                    .find(store, [tsp, tcw], stride, Want::default())
                    .unwrap();
                store.0[name].clone()
            });
            assert!(old_pixels == new_pixels, "{texture:?}");
        }
    }

    #[test]
    fn rows_longer_than_the_stride_are_decoded_again_where_they_overlap() {
        let store = &mut Memory::default();
        // 1024 texels in rows that begin 640 apart.
        let (tsp, tcw, stride) = (7 << 3 | 6, 1 << 27 | STRIDED, 640);
        for page in 0..16 {
            let mut old = Textures::default();
            old.begin(store, palette());
            old.find(store, [tsp, tcw], stride, Want::default())
                .unwrap();
            let mut new = Textures::default();
            for textures in [&mut old, &mut new] {
                textures.write(page * PAGE, &[0x5a; PAGE]);
                textures.begin(store, palette());
            }
            let entry = old.entries.values().next().unwrap();
            assert!(matches!(entry.stale, Stale::Parts(_)), "page {page}");
            let [old_pixels, new_pixels] = [&mut old, &mut new].map(|textures| {
                let name = textures
                    .find(store, [tsp, tcw], stride, Want::default())
                    .unwrap();
                store.0[name].clone()
            });
            assert!(old_pixels == new_pixels, "page {page}");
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
}
