//! Shows a finished picture in the frame that a host lends.
use super::{check, shaders, take_over};
use crate::{Picture, Result, View, shaders::shader};
use retroflux_graphics::gles::{
    GlesContext, GlesFrame,
    glow::{self, HasContext},
};

const STORAGE: u32 = glow::SHADER_STORAGE_BUFFER;
const UNIFORM: u32 = glow::UNIFORM_BUFFER;

/// Stretches pictures over a host's frames. Every method must be given the
/// context it was created in. Dropping it leaks what it holds; `destroy` does
/// not.
#[derive(Default)]
pub struct Screen {
    /// For frames of the picture's size, and of any other.
    programs: [Option<glow::Program>; 2],
    /// A vertex array without attributes.
    inputs: Option<glow::VertexArray>,
    sizes: Option<glow::Buffer>,
    /// For pictures that are not on the device.
    pixels: Option<glow::Buffer>,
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
        take_over(gl)?;
        let shader = shader(include_str!("present.wgsl"));
        let places = &[((0, 0), 0), ((0, 1), 0)];
        let vertex = shaders::vertex(gl, &shader, places)?;
        let mut made = Ok(());
        for (program, stretched) in self.programs.iter_mut().zip([0, 1]) {
            let constants = [("STRETCHED", stretched)];
            made = shaders::program(
                gl,
                vertex,
                &shader,
                (&constants, Default::default()),
                places,
            )
            .map(|(made, _)| *program = Some(made));
            if made.is_err() {
                break;
            }
        }
        // SAFETY: the context is current, and nothing needs it any more.
        unsafe { gl.delete_shader(vertex) };
        made?;
        // SAFETY: the context is current, and each object is recorded for
        // `destroy`.
        unsafe {
            self.inputs = Some(gl.create_vertex_array()?);
            self.sizes = Some(gl.create_buffer()?);
            self.pixels = Some(gl.create_buffer()?);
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
        take_over(gl)?;
        let source = [picture.width, picture.height];
        let shown: [u32; 2] = frame.extent().into();
        let there = picture
            .pixels
            .shown()
            .and_then(|(rows, view)| Some((Some(rows.buffer()?), view)));
        // SAFETY: the context is current, all of it was made to go together,
        // and the picture has as many pixels as it says.
        unsafe {
            let (pixels, view) = there.unwrap_or_else(|| {
                gl.bind_buffer(STORAGE, self.pixels);
                let bytes = bytemuck::cast_slice(&picture.pixels);
                gl.buffer_data_u8_slice(STORAGE, bytes, glow::STREAM_DRAW);
                let all = View {
                    width: picture.width as usize,
                    height: picture.height as usize,
                    offset: [0; 2],
                    clip: [0, 0, picture.width, picture.height],
                    border: 0,
                };
                (self.pixels, all)
            });
            gl.bind_buffer_base(STORAGE, 0, pixels);
            gl.bind_buffer(UNIFORM, self.sizes);
            let [[a, b], [c, d]] = [source, shown];
            let [right, down] = view.offset.map(|n| n as u32);
            let [x0, y0, x1, y1] = view.clip;
            let sizes = [a, b, c, d, right, down, view.border, 0, x0, y0, x1, y1];
            gl.buffer_data_u8_slice(UNIFORM, bytemuck::cast_slice(&sizes), glow::STREAM_DRAW);
            gl.bind_buffer_base(UNIFORM, 0, self.sizes);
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
            // Nothing of what was there matters, so tilers need not load it.
            let color = if frame.framebuffer().is_some() {
                glow::COLOR_ATTACHMENT0
            } else {
                glow::COLOR
            };
            gl.invalidate_framebuffer(glow::FRAMEBUFFER, &[color]);
            gl.use_program(self.programs[usize::from(source != shown)]);
            gl.bind_vertex_array(self.inputs);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_buffer_base(STORAGE, 0, None);
            gl.bind_buffer_base(UNIFORM, 0, None);
        }
        check(gl)
    }

    /// Give everything back to the context.
    pub fn destroy(self, context: &GlesContext) {
        let gl = context.gl();
        // SAFETY: the context is current, and these are its own.
        unsafe {
            for program in self.programs.into_iter().flatten() {
                gl.delete_program(program);
            }
            if let Some(inputs) = self.inputs {
                gl.delete_vertex_array(inputs);
            }
            for buffer in [self.sizes, self.pixels].into_iter().flatten() {
                gl.delete_buffer(buffer);
            }
        }
        let _ = check(gl);
    }
}
