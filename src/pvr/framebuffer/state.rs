use super::Surface;
use crate::pvr::state::{load_vec, save_vec};
use crate::snapshot::{Field, invalid};
use retroflux_dc_gpu::Pixels;
use retroflux_state::{Reader, Result, Writer};

fn load_pixels(pixels: &mut Pixels, count: usize, r: &mut Reader<'_>) -> Result<()> {
    let mut words = Vec::new();
    load_vec(&mut words, count..=count, r)?;
    *pixels = words.into();
    Ok(())
}

impl Field for super::Scanout {
    fn size(&self) -> usize {
        self.width.size() + self.height.size() + self.rate.size() + 4 + self.pixels.len() * 4
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.width.save(w)?;
        self.height.save(w)?;
        self.rate.save(w)?;
        save_vec(&self.pixels, w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.width.load(r)?;
        self.height.load(r)?;
        self.rate.load(r)?;
        if !(4..=2048).contains(&self.width)
            || !(4..=2048).contains(&self.height)
            || !self.rate.is_finite()
            || self.rate <= 0.
        {
            return Err(invalid("displayed framebuffer"));
        }
        let count = self.width * self.height;
        load_pixels(&mut self.pixels, count, r)
    }
}

impl Field for Surface {
    fn size(&self) -> usize {
        self.width.size()
            + self.height.size()
            + self.clip.size()
            + self.base.size()
            + self.stride.size()
            + self.control.size()
            + 4
            + self.pixels.len() * 4
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let Self {
            width,
            height,
            clip,
            base,
            stride,
            control,
            pixels,
        } = self;
        width.save(w)?;
        height.save(w)?;
        clip.save(w)?;
        base.save(w)?;
        stride.save(w)?;
        control.save(w)?;
        save_vec(pixels, w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.width.load(r)?;
        self.height.load(r)?;
        self.clip.load(r)?;
        self.base.load(r)?;
        self.stride.load(r)?;
        self.control.load(r)?;
        // These are latched independently of the current framebuffer registers.
        let [left, top, right, bottom] = self.clip;
        if !(32..=2048).contains(&self.width)
            || !self.width.is_multiple_of(32)
            || !(32..=512).contains(&self.height)
            || !self.height.is_multiple_of(32)
            || left > 2047
            || top > 1023
            || !(1..=self.width).contains(&right)
            || !(1..=self.height).contains(&bottom)
            || self.base & !0x1fffffc != 0
            // The scaler can resolve a zero stride to a full 32-bit row.
            || self.stride > 2048 * 4
            || !self.stride.is_multiple_of(8)
        {
            return Err(invalid("PVR render destination"));
        }
        let count = self.width * self.height;
        load_pixels(&mut self.pixels, count, r)
    }
}
