//! One interface to either kind of device.
use crate::{
    Features, Frame, GlesContext, Pixels, Result, SOFTWARE_GPU, VkContext,
    gles::{Own as GlesOwn, Painter as GlesPainter},
    vulkan::{Own as VkOwn, Painter as VkPainter},
};
use retroflux_graphics::Acceleration;

/// Set to `gles` or `vulkan` to try nothing else.
const KIND: &str = "RETROFLUX_DC_GPU";

/// What a device is driven with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Api {
    /// Vulkan 1.0 or later.
    Vulkan,
    /// OpenGL ES 3.1.
    Gles,
}

/// The device that every method of a [`Painter`] must be given.
#[derive(Clone, Copy)]
pub enum Context<'a> {
    /// Vulkan, and what its device was asked for.
    Vulkan(&'a VkContext, Features),
    /// OpenGL ES 3.1, current on this thread.
    Gles(&'a GlesContext),
}

impl Context<'_> {
    /// Whether the driver draws on the CPU, and nobody asked for that.
    #[must_use]
    pub fn is_too_slow(self) -> bool {
        let acceleration = match self {
            Self::Vulkan(context, _) => context.acceleration(),
            Self::Gles(context) => context.acceleration(),
        };
        acceleration == Acceleration::Software && std::env::var_os(SOFTWARE_GPU).is_none()
    }
}

/// A device of the core's own, for one thread and for hosts that only take
/// pixels. Whoever draws with it must destroy their objects before dropping
/// this.
pub struct Own(OwnKind);

enum OwnKind {
    Vulkan(Box<VkOwn>),
    Gles(Box<GlesOwn>),
}

impl Own {
    /// # Errors
    /// Without a usable GPU.
    pub fn open() -> Result<Self> {
        match std::env::var(KIND).as_deref() {
            Ok("vulkan") => Self::open_with(Api::Vulkan),
            Ok("gles") => Self::open_with(Api::Gles),
            Ok(other) => Err(format!("{KIND} is {other}, not gles or vulkan").into()),
            Err(_) => Self::open_with(Api::Vulkan).or_else(|first| {
                Self::open_with(Api::Gles).map_err(|second| format!("{first}, and {second}").into())
            }),
        }
    }

    /// # Errors
    /// Without a usable GPU that has this.
    pub fn open_with(api: Api) -> Result<Self> {
        Ok(Self(match api {
            Api::Vulkan => OwnKind::Vulkan(Box::new(VkOwn::open()?)),
            Api::Gles => OwnKind::Gles(Box::new(GlesOwn::open()?)),
        }))
    }

    /// What to draw with.
    #[must_use]
    pub fn context(&self) -> Context<'_> {
        match &self.0 {
            OwnKind::Vulkan(own) => Context::Vulkan(own.context(), own.features()),
            OwnKind::Gles(own) => Context::Gles(own.context()),
        }
    }
}

/// Draws scenes on the device it was created on, which all of its methods must
/// be given. Dropping it leaks what it holds; `destroy` does not.
pub struct Painter(Kind);

enum Kind {
    Vulkan(Box<VkPainter>),
    Gles(Box<GlesPainter>),
}

/// Do the same with whichever kind of device this is.
macro_rules! either {
    ($self:expr, $context:expr, |$painter:ident, $device:ident| $body:expr) => {
        match ($self, $context) {
            (Kind::Vulkan($painter), Context::Vulkan($device, _)) => $body,
            (Kind::Gles($painter), Context::Gles($device)) => $body,
            _ => panic!("another device"),
        }
    };
}

impl Painter {
    /// # Errors
    /// If the device lacks something, such as memory.
    pub fn new(context: Context<'_>) -> Result<Self> {
        Ok(Self(match context {
            Context::Vulkan(c, has) => Kind::Vulkan(Box::new(VkPainter::new(c, has)?)),
            Context::Gles(c) => Kind::Gles(Box::new(GlesPainter::new(c)?)),
        }))
    }

    /// What it draws with.
    #[must_use]
    pub fn api(&self) -> Api {
        match self.0 {
            Kind::Vulkan(_) => Api::Vulkan,
            Kind::Gles(_) => Api::Gles,
        }
    }

    /// Whether it can do [`Step::Cast`](crate::Step::Cast) and
    /// [`Step::Darken`](crate::Step::Darken).
    #[must_use]
    pub fn casts(&self) -> bool {
        self.api() == Api::Gles
    }

    /// Whether it takes [`Frame::indices`](crate::Frame::indices), and has the
    /// device cull. If not, each vertex is its triangle's own, with the colors
    /// of the last one for flat shading.
    #[must_use]
    pub fn shares(&self) -> bool {
        self.api() == Api::Vulkan
    }

    /// Whether it can do what [`Frame::dithers`](crate::Frame::dithers) asks for.
    #[must_use]
    pub fn dithers(&self) -> bool {
        matches!(&self.0, Kind::Vulkan(painter) if painter.dithers())
    }

    /// Replace part of video memory, from byte `at`.
    ///
    /// # Panics
    /// Outside of video memory, or while drawing.
    pub fn write_ram(&mut self, context: Context<'_>, at: usize, bytes: &[u8]) {
        match (&mut self.0, context) {
            (Kind::Vulkan(painter), Context::Vulkan(..)) => painter.write_ram(at, bytes),
            (Kind::Gles(painter), Context::Gles(_)) => painter.write_ram(at, bytes),
            _ => panic!("another device"),
        }
    }

    /// Start drawing. Call `finish` next.
    ///
    /// # Errors
    /// If the device is lost or lacks something, such as memory. The painter
    /// is of no use after that.
    ///
    /// # Panics
    /// If the frame does not have the sizes and ranges that it should.
    pub fn draw(&mut self, context: Context<'_>, frame: &Frame<'_>) -> Result<()> {
        either!(&mut self.0, context, |p, c| p.draw(c, frame))
    }

    /// Wait until the picture is drawn, unless `read` can do without. Call that
    /// next.
    ///
    /// # Errors
    /// If the device is lost or stuck.
    pub fn finish(&mut self, context: Context<'_>) -> Result<()> {
        either!(&mut self.0, context, |p, c| p.finish(c))
    }

    /// The last picture.
    ///
    /// # Errors
    /// If the device is lost.
    ///
    /// # Panics
    /// While drawing.
    pub fn read(&mut self, context: Context<'_>) -> Result<Pixels> {
        match (&mut self.0, context) {
            (Kind::Vulkan(painter), Context::Vulkan(..)) => {
                let mut out = Vec::new();
                painter.read(&mut out);
                Ok(out.into())
            }
            (Kind::Gles(painter), Context::Gles(c)) => painter.read(c),
            _ => panic!("another device"),
        }
    }

    /// Give the device a little to do, so that it does not power down. Returns
    /// false if this kind of device is left alone.
    ///
    /// # Errors
    /// If the device is lost.
    pub fn nudge(&mut self, context: Context<'_>) -> Result<bool> {
        match (&mut self.0, context) {
            (Kind::Vulkan(painter), Context::Vulkan(c, _)) => painter.nudge(c).map(|()| true),
            _ => Ok(false),
        }
    }

    /// Wait until the device has nothing left to do.
    ///
    /// # Errors
    /// If the device is lost or stuck.
    pub fn rest(&mut self, context: Context<'_>) -> Result<()> {
        match (&mut self.0, context) {
            (Kind::Vulkan(painter), Context::Vulkan(c, _)) => painter.rest(c),
            // The host can have its context back while that still draws.
            (Kind::Gles(painter), Context::Gles(c)) => painter.finish(c),
            _ => panic!("another device"),
        }
    }

    /// Whether the device is known to have nothing left to do.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        match &self.0 {
            Kind::Vulkan(painter) => painter.is_idle(),
            Kind::Gles(painter) => painter.is_idle(),
        }
    }

    /// Have the next picture fail as it does on a lost device, to test what
    /// the caller makes of that.
    pub fn fail(&mut self) {
        match &mut self.0 {
            Kind::Vulkan(painter) => painter.fail(),
            Kind::Gles(painter) => painter.fail(),
        }
    }

    /// Give everything back to the device. Returns whether that was possible.
    /// If the device is stuck it still uses some of it, so it must not be
    /// destroyed.
    #[must_use]
    pub fn destroy(self, context: Context<'_>) -> bool {
        match (self.0, context) {
            (Kind::Vulkan(painter), Context::Vulkan(c, _)) => painter.destroy(c),
            (Kind::Gles(painter), Context::Gles(c)) => {
                painter.destroy(c);
                true
            }
            _ => panic!("another device"),
        }
    }
}
