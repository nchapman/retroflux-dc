//! Which textures the GPU holds decoded, and where. Each is decoded when a
//! scene first uses it and again once the memory under it has changed.
use super::super::vram::Pages;
use retroflux_dc_gpu::ITEM;
pub(super) use retroflux_dc_gpu::{Item, Texture};
use std::collections::HashMap;

/// Texels that fit, at one word each.
pub(super) const CAPACITY: u32 = 1 << 24;
/// Textures to keep track of. With the texels, this bounds the items.
const COUNT: u32 = 1 << 12;
/// In place of a position: decode from VRAM while drawing.
pub(super) const ABSENT: u32 = u32::MAX;
// Each of up to 11 levels can end in a partly used item. One dispatch may have
// this many on any device.
const _: () = assert!(CAPACITY / ITEM + COUNT * 11 <= 65535);

struct Entry {
    at: u32,
    current: bool,
}

#[derive(Default)]
pub(super) struct Textures {
    entries: HashMap<Texture, Entry>,
    /// Where free space begins.
    end: u32,
}

impl Textures {
    /// Memory in these pages is no longer what was decoded.
    pub fn changed(&mut self, pages: &Pages) {
        if pages.is_empty() {
            return;
        }
        for (texture, entry) in &mut self.entries {
            let (start, len) = texture.extent();
            entry.current &= !pages.touch(start, len);
        }
    }

    /// Find room for every texture of a scene, and list what must be decoded
    /// before it is drawn. Returns their positions in order, or decodes nothing
    /// if they do not all fit.
    pub fn place(&mut self, used: &[Texture], capacity: u32, items: &mut Vec<Item>) -> Vec<u32> {
        items.clear();
        let mut places = Vec::with_capacity(used.len());
        places.extend(used.iter().map(|&t| self.find(t, capacity, items)));
        if places.contains(&ABSENT) {
            // Start over with nothing but this scene.
            self.entries.clear();
            self.end = 0;
            items.clear();
            places.clear();
            places.extend(used.iter().map(|&t| self.find(t, capacity, items)));
        }
        if places.contains(&ABSENT) {
            *self = Self::default();
            items.clear();
            places.fill(ABSENT);
        }
        places
    }

    fn find(&mut self, texture: Texture, capacity: u32, items: &mut Vec<Item>) -> u32 {
        let full = self.entries.len() >= COUNT as usize;
        let entry = match self.entries.entry(texture) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(vacant) => {
                let texels = texture.texels();
                if full || texels > capacity - self.end {
                    return ABSENT;
                }
                let at = self.end;
                self.end += texels;
                vacant.insert(Entry { at, current: false })
            }
        };
        if !std::mem::replace(&mut entry.current, true) {
            texture.decode(entry.at, items);
        }
        entry.at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWIDDLED: u32 = 1 << 27;
    const PAGE: usize = 4096;

    fn at(page: u32) -> Texture {
        // 32 by 32 texels, half a page.
        Texture::new(0o22, TWIDDLED | (page * (PAGE as u32 / 8)), 0)
    }

    fn place(textures: &mut Textures, used: &[Texture], capacity: u32) -> (Vec<u32>, usize) {
        let mut items = Vec::new();
        let places = textures.place(used, capacity, &mut items);
        (places, items.len())
    }

    #[test]
    fn textures_are_decoded_once_until_their_memory_changes() {
        let mut textures = Textures::default();
        let used = [at(1), at(2), at(1)];
        assert_eq!(place(&mut textures, &used, CAPACITY), (vec![0, 1024, 0], 2));
        assert_eq!(place(&mut textures, &used, CAPACITY), (vec![0, 1024, 0], 0));
        let mut pages = Pages::default();
        pages.cover(2 * PAGE + 5, 1);
        textures.changed(&pages);
        assert_eq!(place(&mut textures, &[at(1)], CAPACITY).1, 0);
        assert_eq!(place(&mut textures, &used, CAPACITY).1, 1);
        assert_eq!(place(&mut textures, &used, CAPACITY).1, 0);
    }

    #[test]
    fn a_full_buffer_keeps_only_the_scene_and_nothing_of_one_that_cannot_fit() {
        let mut textures = Textures::default();
        place(&mut textures, &[at(1), at(2)], 2048);
        assert_eq!(
            place(&mut textures, &[at(2), at(3)], 2048),
            (vec![0, 1024], 2)
        );
        for _ in 0..2 {
            assert_eq!(
                place(&mut textures, &[at(4), at(5), at(6), at(4)], 2048),
                (vec![ABSENT; 4], 0)
            );
        }
        assert_eq!(place(&mut textures, &[at(4)], 2048), (vec![0], 1));
    }

    #[test]
    fn a_scene_has_as_many_textures_as_one_dispatch_can_decode() {
        let mut textures = Textures::default();
        // The most levels, and the most items for each texel.
        let tiny = |n: u32| Texture::new(0, 1 << 31 | n, 0);
        let used: Vec<_> = (0..COUNT).map(tiny).collect();
        assert_eq!(place(&mut textures, &used, CAPACITY).1, used.len() * 4);
        let used: Vec<_> = (0..=COUNT).map(tiny).collect();
        let (places, items) = place(&mut textures, &used, CAPACITY);
        assert_eq!((places, items), (vec![ABSENT; used.len()], 0));
    }

    #[test]
    fn only_what_changes_the_texels_tells_textures_apart() {
        let paletted = |bank: u32| Texture::new(0o22, 5 << 27 | bank << 21, 640);
        assert_eq!(paletted(1), paletted(0x3f));
        // Filtering, wrapping and blending apply when drawing.
        assert_eq!(Texture::new(0o22, 0, 0), Texture::new(!0o55, 0, 0));
        let strided = |stride: usize| Texture::new(0o22, 3 << 25, stride);
        assert_ne!(strided(320), strided(640));
        let twiddled = |stride: usize| Texture::new(0o22, 1 << 25, stride);
        assert_eq!(twiddled(320), twiddled(640));
    }

    /// Games keep textures right in front of the picture. One that seemed to
    /// reach into it would have every render wait for the last.
    #[test]
    fn a_texture_ends_with_its_last_texel() {
        let len = |tsp, tcw| Texture::new(tsp, tcw, 640).extent().1;
        let (large, compressed, mipped) = (0o77, 1 << 30, 1 << 31);
        for (format, bytes) in [(1, 2 << 20), (3, 2 << 20), (5, 1 << 19), (6, 1 << 20)] {
            assert_eq!(len(large, format << 27), bytes, "format {format}");
        }
        // After 2 KiB of codebook, an index is for 4, 16 or 8 texels.
        for (format, indices) in [(1, 1 << 18), (5, 1 << 16), (6, 1 << 17)] {
            let tcw = format << 27 | compressed;
            assert_eq!(len(large, tcw), 2048 + indices, "format {format}");
        }
        // The levels of 1, 2 and 4 to a side come after three unused texels.
        assert_eq!(len(0, 1 << 27 | mipped), (3 + 1 + 4 + 16 + 64) * 2);
        assert_eq!(len(0, 1 << 27 | mipped | compressed), 2048 + 6 + 16);
        // The last row is no longer than the texture is wide.
        let planar = 1 << 27 | 3 << 25;
        assert_eq!(len(0o62, planar), (31 * 640 + 512) * 2);
        assert_eq!(len(0o72, planar), (31 * 640 + 1024) * 2);
    }

    #[test]
    fn items_cover_every_texel_of_every_level_once() {
        for texture in [
            Texture::new(0o13, 0, 0),
            Texture::new(0o77, 0, 0),
            Texture::new(0o50, 1 << 31, 0),
            Texture::new(0o00, 3 << 30, 0),
        ] {
            let mut items = Vec::new();
            texture.decode(0, &mut items);
            let mut seen = vec![0; texture.texels() as usize];
            for [size, _, _, lod, first, at] in items {
                let width = 8 << (size >> 3) >> lod;
                let count = if texture.mipped() {
                    width * width
                } else {
                    texture.area()
                };
                for i in first..count.min(first + ITEM) {
                    seen[(at + i) as usize] += 1;
                }
            }
            // Only the gap ahead of the smallest level stays unused.
            let gap = if texture.mipped() { 3 } else { 0 };
            assert!(seen[..gap].iter().all(|&n| n == 0));
            assert!(seen[gap..].iter().all(|&n| n == 1), "{texture:?}");
        }
    }
}
