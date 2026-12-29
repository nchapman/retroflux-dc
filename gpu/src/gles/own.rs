//! A context of the core's own, without any window.
use crate::{Result, SOFTWARE_GPU};
use khronos_egl as egl;
use retroflux_graphics::{Acceleration, gles::GlesContext};
use retroflux_sdk::{GlesRequirements, GlesVersion};
use std::{ffi::c_void, sync::LazyLock};

pub(super) type Egl = egl::DynamicInstance<egl::EGL1_5>;

/// Stays loaded, because contexts of a host may use it as well.
static EGL: LazyLock<std::result::Result<Egl, String>> = LazyLock::new(|| {
    if cfg!(target_vendor = "apple") {
        return Err("Apple has no OpenGL ES".into());
    }
    // SAFETY: this is the platform's EGL library, and is never unloaded.
    unsafe { Egl::load_required() }.map_err(|e| format!("EGL 1.5 is not installed: {e}"))
});

/// The platform's EGL.
pub(super) fn egl() -> Result<&'static Egl> {
    Ok(EGL.as_ref().map_err(|e| e.as_str())?)
}

/// What the driver has under this name, for any context. Null if nothing.
pub(super) fn function(name: &str) -> *const c_void {
    egl()
        .ok()
        .and_then(|egl| egl.get_proc_address(name))
        .map_or(std::ptr::null(), |f| f as *const c_void)
}

const SURFACELESS: egl::Enum = 0x31dd;

/// Current on the thread that opened it, until this is dropped there. The
/// display stays initialized, because a host may have the same.
struct Handle {
    display: egl::Display,
    context: egl::Context,
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Ok(egl) = egl() {
            // Nothing is left to do about a failure.
            let _ = egl.make_current(self.display, None, None, None);
            let _ = egl.destroy_context(self.display, self.context);
        }
    }
}

/// The first GPU with OpenGL ES 3.1, for one thread.
pub(crate) struct Own {
    context: GlesContext,
    _handle: Handle,
}

impl Own {
    /// # Errors
    /// Without a usable GPU.
    pub fn open() -> Result<Self> {
        let egl = egl()?;
        // SAFETY: the platform takes the default display, and no attributes.
        let display = unsafe {
            egl.get_platform_display(SURFACELESS, egl::DEFAULT_DISPLAY, &[egl::ATTRIB_NONE])
        }?;
        egl.initialize(display)?;
        egl.bind_api(egl::OPENGL_ES_API)?;
        let config = [
            egl::SURFACE_TYPE,
            egl::PBUFFER_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::NONE,
        ];
        let config = egl
            .choose_first_config(display, &config)?
            .ok_or("EGL has no configuration for OpenGL ES 3")?;
        let version = [
            egl::CONTEXT_MAJOR_VERSION,
            3,
            egl::CONTEXT_MINOR_VERSION,
            1,
            egl::NONE,
        ];
        let handle = Handle {
            display,
            context: egl.create_context(display, config, None, &version)?,
        };
        egl.make_current(display, None, None, Some(handle.context))?;
        // SAFETY: the context was just made current, stays on this thread for
        // as long as `handle` lives, and EGL 1.5 finds every function.
        let context =
            unsafe { GlesContext::load(function, GlesRequirements::new(GlesVersion::Es31))? };
        if context.acceleration() == Acceleration::Software
            && std::env::var_os(SOFTWARE_GPU).is_none()
        {
            return Err("no OpenGL ES driver has a GPU to draw with".into());
        }
        Ok(Self {
            context,
            _handle: handle,
        })
    }

    /// What to draw with.
    pub fn context(&self) -> &GlesContext {
        &self.context
    }
}
