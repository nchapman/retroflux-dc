//! Shows a finished picture in the frame that a host lends.
use super::{check, shaders};
use crate::{Picture, Result, shaders::shader};
use retroflux_graphics::gles::{
    GlesContext, GlesFrame,
    glow::{self, HasContext},
};

/// Stretches pictures over a host's frames. Every method must be given the
/// context it was created in. Dropping it leaks what it holds; `destroy` does
/// not.
#[derive(Default)]
pub struct Screen {
    program: Option<glow::Program>,
    /// A vertex array without attributes.
    inputs: Option<glow::VertexArray>,
    sizes: Option<glow::Buffer>,
    pixels: Option<glow::Texture>,
    size: [u32; 2],
}

impl Screen {
    /// # Errors
    /// If the context lacks something, such as memory.
    pub fn new(context: &GlesContext) -> Result<Self> {
        let mut screen = Self::default();
        if let Err(e) = screen.create(context.gl()) {
            screen.destroy(context);
            return Err(e);
        }
        Ok(screen)
    }

    fn create(&mut self, gl: &glow::Context) -> Result<()> {
        let shader = shader(include_str!("present.wgsl"));
        let places = &[((0, 0), 0), ((0, 1), 0)];
        self.program = Some(shaders::program(gl, &shader, &[], places)?.0);
        // SAFETY: the context is current, and each object is recorded for
        // `destroy`.
        unsafe {
            self.inputs = Some(gl.create_vertex_array()?);
            self.sizes = Some(gl.create_buffer()?);
        }
        check(gl)
    }

    /// Fill the frame, whatever its size, with a picture.
    ///
    /// # Errors
    /// If the context is lost or lacks something, such as memory.
    ///
    /// # Panics
    /// If the picture is empty, or does not have as many pixels as it says.
    pub fn draw(&mut self, frame: &GlesFrame<'_>, picture: &Picture) -> Result<()> {
        let count = picture.width as usize * picture.height as usize;
        assert!(count > 0 && picture.pixels.len() == count, "not a picture");
        let gl = frame.gl();
        let source = [picture.width, picture.height];
        let shown: [u32; 2] = frame.extent().into();
        // SAFETY: the context is current, all of it was made to go together,
        // and the picture has as many pixels as it says.
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            self.fill(gl, source, bytemuck::cast_slice(&picture.pixels))?;
            gl.bind_buffer(glow::UNIFORM_BUFFER, self.sizes);
            let sizes = [source, shown];
            gl.buffer_data_u8_slice(
                glow::UNIFORM_BUFFER,
                bytemuck::bytes_of(&sizes),
                glow::STREAM_DRAW,
            );
            gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, self.sizes);
            gl.bind_framebuffer(glow::FRAMEBUFFER, frame.framebuffer());
            for off in [
                glow::BLEND,
                glow::CULL_FACE,
                glow::DEPTH_TEST,
                glow::SCISSOR_TEST,
                glow::STENCIL_TEST,
            ] {
                gl.disable(off);
            }
            gl.color_mask(true, true, true, true);
            gl.viewport(0, 0, shown[0] as i32, shown[1] as i32);
            gl.use_program(self.program);
            gl.bind_vertex_array(self.inputs);
            gl.bind_sampler(0, None);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, None);
        }
        check(gl)
    }

    /// Bind the texture, and put the picture in it.
    ///
    /// # Safety
    /// The context must be current, and `bytes` four times the pixels.
    unsafe fn fill(&mut self, gl: &glow::Context, size: [u32; 2], bytes: &[u8]) -> Result<()> {
        let [width, height] = size.map(|n| n as i32);
        // SAFETY: as the caller promises. Nothing else has the texture.
        unsafe {
            if self.size != size {
                if let Some(old) = self.pixels.take() {
                    gl.delete_texture(old);
                }
                self.pixels = Some(gl.create_texture()?);
                gl.bind_texture(glow::TEXTURE_2D, self.pixels);
                gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width, height);
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
                }
                self.size = size;
            }
            gl.bind_texture(glow::TEXTURE_2D, self.pixels);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                width,
                height,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(bytes)),
            );
        }
        Ok(())
    }

    /// Give everything back to the context.
    pub fn destroy(self, context: &GlesContext) {
        let gl = context.gl();
        // SAFETY: the context is current, and these are its own.
        unsafe {
            if let Some(program) = self.program {
                gl.delete_program(program);
            }
            if let Some(inputs) = self.inputs {
                gl.delete_vertex_array(inputs);
            }
            if let Some(sizes) = self.sizes {
                gl.delete_buffer(sizes);
            }
            if let Some(pixels) = self.pixels {
                gl.delete_texture(pixels);
            }
        }
        let _ = check(gl);
    }
}
