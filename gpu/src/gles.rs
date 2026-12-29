//! Drawing with OpenGL ES 3.1.
mod order;
mod own;
mod painter;
mod present;
mod rows;
mod shaders;
mod textures;

pub(crate) use own::Own;
pub(crate) use painter::Painter;
pub use present::Screen;
pub(crate) use rows::Rows;

use crate::Result;
use retroflux_graphics::gles::glow::{self, HasContext};

/// Forget what went wrong while a host had the context.
fn take_over(gl: &glow::Context) -> Result<()> {
    // Drivers may keep an error of each kind. A lost context never runs out.
    for _ in 0..16 {
        // SAFETY: the context is current.
        match unsafe { gl.get_error() } {
            glow::NO_ERROR => break,
            glow::CONTEXT_LOST => return Err("the GPU was lost".into()),
            _ => (),
        }
    }
    Ok(())
}

/// What went wrong since the last call, if anything did.
fn check(gl: &glow::Context) -> Result<()> {
    // SAFETY: the context is current.
    match unsafe { gl.get_error() } {
        glow::NO_ERROR => Ok(()),
        glow::OUT_OF_MEMORY => Err("the GPU is out of memory".into()),
        glow::CONTEXT_LOST => Err("the GPU was lost".into()),
        error => Err(format!("OpenGL ES error {error:#x}").into()),
    }
}
