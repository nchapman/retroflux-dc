//! Textures of OpenGL ES.
use super::check;
use crate::{
    Result, Texture,
    textures::{Area, Color, Store},
};
use retroflux_graphics::gles::glow::{self, HasContext};

/// The current context, whose first texture unit is active. `new` comes first in
/// a scene.
pub(super) struct Gl<'a>(pub &'a glow::Context);

impl<'a> Gl<'a> {
    /// Have uploads work as they should whatever a host left behind.
    pub fn new(gl: &'a glow::Context) -> Self {
        // SAFETY: the context is current. These are the defaults.
        unsafe {
            gl.active_texture(glow::TEXTURE0);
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
        Self(gl)
    }
}

/// The internal format, and the type of what is uploaded.
fn format(color: Color) -> (u32, u32, u32) {
    match color {
        Color::Rgb565 => (glow::RGB565, glow::RGB, glow::UNSIGNED_SHORT_5_6_5),
        Color::Number => (glow::R8, glow::RED, glow::UNSIGNED_BYTE),
        _ => (glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE),
    }
}

/// Whether the device gets the palette numbers of a texture. It cannot choose
/// between mip levels that way.
pub(super) fn numbered(texture: Texture) -> bool {
    texture.paletted() && !texture.mipped()
}

impl Store for Gl<'_> {
    type Texture = glow::Texture;

    /// The order of ARGB1555 and ARGB4444 is not that of OpenGL ES, and drivers
    /// that must change it take several times as long as with twice the bytes.
    fn packs(&self, color: Color) -> bool {
        color == Color::Rgb565
    }

    fn create(
        &mut self,
        color: Color,
        [width, height]: [u32; 2],
        levels: u32,
    ) -> Result<glow::Texture> {
        let gl = self.0;
        let (format, ..) = format(color);
        // SAFETY: the context is current, and the texture new.
        let name = unsafe {
            let name = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(name));
            gl.tex_storage_2d(
                glow::TEXTURE_2D,
                levels as i32,
                format,
                width as i32,
                height as i32,
            );
            name
        };
        check(gl)?;
        Ok(name)
    }

    fn upload(
        &mut self,
        (name, level, area): (glow::Texture, u32, Area),
        color: Color,
        bytes: &[u8],
    ) {
        let (_, format, kind) = format(color);
        let [x, y, width, height] = area.map(|n| n as i32);
        // SAFETY: the context is current. There are as many texels as `area`
        // says, and `new` had rows start at multiples of four bytes, as these
        // do.
        unsafe {
            self.0.bind_texture(glow::TEXTURE_2D, Some(name));
            self.0.tex_sub_image_2d(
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

    fn delete(&mut self, texture: glow::Texture) {
        // SAFETY: the context is current, and nobody else has it.
        unsafe { self.0.delete_texture(texture) };
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{
        gles::own::Own,
        textures::{Palette, Textures, Want},
    };

    /// The bytes of the 2x2 level of an 8x8 texture with 16 bits to a texel.
    fn second_smallest(gl: &glow::Context) -> [u8; 16] {
        let mut textures = Textures::default();
        let noise: Vec<u8> = (0..256u32).map(|i| (i * 167 + 13) as u8).collect();
        textures.write(0, &noise);
        let palette = Palette {
            format: 0,
            colors: vec![0; 1024],
        };
        let store = &mut Gl::new(gl);
        textures.begin(store, palette);
        let texture = textures
            .find(store, [0, 1 << 31 | 1 << 27], 0, Want::default())
            .unwrap();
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
        textures.destroy(&mut Gl(gl));
        check(gl).unwrap();
        pixels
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
