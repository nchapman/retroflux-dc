//! What the guest calls a texture, as far as decoding it goes.

/// Everything that decides which texels memory decodes to. Palettes apply
/// when drawing, so that changing one leaves the texture alone.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Texture {
    size: u32,
    tcw: u32,
    stride: u32,
}

impl Texture {
    /// What a material's words say, given the register for the stride.
    #[must_use]
    pub fn new(tsp: u32, tcw: u32, stride: usize) -> Self {
        let paletted = matches!(tcw >> 27 & 7, 5 | 6);
        let size = tsp & 0x3f;
        // The palette number overlaps the bits for other layouts.
        let tcw = if paletted { tcw & !(0x3f << 21) } else { tcw };
        let mut texture = Self {
            size,
            tcw,
            stride: 0,
        };
        if texture.planar() && texture.bit(25) {
            texture.stride = stride as u32;
        }
        texture
    }

    fn bit(self, n: u32) -> bool {
        self.tcw >> n & 1 != 0
    }

    /// How it stores its texels, as the guest numbers that.
    #[must_use]
    pub fn format(self) -> u32 {
        self.tcw >> 27 & 7
    }

    /// Its texels are numbers within a palette.
    #[must_use]
    pub fn paletted(self) -> bool {
        matches!(self.format(), 5 | 6)
    }

    /// Its texels come from a codebook at its start.
    #[must_use]
    pub fn compressed(self) -> bool {
        self.bit(30)
    }

    /// The byte that it starts at.
    #[must_use]
    pub fn base(self) -> usize {
        (self.tcw & 0x1f_ffff) as usize * 8
    }

    /// Texels from one row to the next, if it is in rows.
    #[must_use]
    pub fn stride(self) -> u32 {
        if self.stride == 0 {
            self.width()
        } else {
            self.stride
        }
    }

    /// Mip levels, from the full size down to one texel.
    #[must_use]
    pub fn levels(self) -> u32 {
        if self.mipped() {
            self.width().ilog2() + 1
        } else {
            1
        }
    }

    /// Width and height of a level.
    #[must_use]
    pub fn size(self, level: u32) -> [u32; 2] {
        if self.mipped() {
            [self.width() >> level; 2]
        } else {
            [self.width(), 8 << (self.size & 7)]
        }
    }

    /// Texels ahead of a level.
    #[must_use]
    pub fn start(self, level: u32) -> u32 {
        if self.mipped() {
            before(self.width() >> level)
        } else {
            0
        }
    }

    /// In rows, not twiddled. Compressed mipmaps are always twiddled.
    #[must_use]
    pub fn planar(self) -> bool {
        self.bit(26) && !(self.bit(30) && self.bit(31))
    }

    /// It has smaller levels, of which the smallest comes first.
    #[must_use]
    pub fn mipped(self) -> bool {
        self.bit(31) && !self.planar()
    }

    /// Of the full-size level.
    #[must_use]
    pub fn width(self) -> u32 {
        8 << (self.size >> 3)
    }

    /// Texels in the full-size level.
    #[must_use]
    pub fn area(self) -> u32 {
        if self.mipped() {
            self.width() * self.width()
        } else {
            self.width() * (8 << (self.size & 7))
        }
    }

    /// Texels in all levels.
    #[must_use]
    pub fn texels(self) -> u32 {
        // Smaller levels come first.
        let before = if self.mipped() {
            before(self.width())
        } else {
            0
        };
        before + self.area()
    }

    /// The bytes that decoding reads, as a start and a length that may run past
    /// the end of memory.
    #[must_use]
    pub fn extent(self) -> (usize, usize) {
        let before = self.start(0);
        let last_row = self.size(0)[1] - 1;
        let texels = if self.stride == 0 {
            self.area()
        } else {
            last_row * self.stride + self.width()
        };
        let len = if self.compressed() {
            let per_index = match self.format() {
                5 => 16,
                6 => 8,
                _ => 4,
            };
            2048 + before / 4 + texels.div_ceil(per_index)
        } else {
            match self.format() {
                5 => (before + texels).div_ceil(2),
                6 => before + texels,
                _ => (before + texels) * 2,
            }
        };
        (self.base(), len as usize)
    }
}

/// Texels ahead of the mip level with this many to a side.
fn before(side: u32) -> u32 {
    3 + (side * side - 1) / 3
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
