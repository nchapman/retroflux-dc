//! Drawing on a device that the host lends.
use crate::{
    Dreamcast,
    pvr::{Drawer, Gpu, Loan},
};
use retroflux_dc_gpu::{
    Context, Features, GlesContext, GlesFrame, GlesScreen, Picture, VkContext, VkFrame, VkScreen,
};
use retroflux_sdk::{
    CoreError, FrameContext, GlesRequirements, GlesVersion, GraphicsError, PixelFormat, Renderer,
    Renderers, VkRequirements,
};
use std::{
    ops::{Deref, DerefMut},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

pub(super) const DISPLAY: Renderers<Picture> = Renderers::new()
    .with::<VkContext, Display<VkScreen>>()
    .with::<GlesContext, Display<GlesScreen>>()
    .or_pixels(PixelFormat::Xrgb8888);

/// All that is on the host's device.
pub(super) struct Display<S> {
    maker: Maker,
    screen: S,
}

/// What draws the guest's pictures.
enum Maker {
    /// The host's device.
    Lent(Box<Drawer>),
    /// One of ours. The host's only shows them.
    Own(Gpu),
}

impl Maker {
    /// `slow` is a device that draws on the CPU. Hosts can have one next to a
    /// GPU that they have no other driver for.
    fn choose(slow: bool, open: impl FnOnce() -> Result<Gpu, String>) -> Self {
        let own = slow.then(open).and_then(Result::ok);
        own.map_or_else(|| Self::Lent(Box::default()), Self::Own)
    }

    fn prepare(&mut self, context: Context<'_>) -> Result<(), GraphicsError> {
        match self {
            Self::Lent(drawer) => drawer.prepare(context).map(|_| ()),
            Self::Own(_) => Ok(()),
        }
    }

    fn release(&mut self, context: Context<'_>) {
        if let Self::Lent(drawer) = self {
            // If it is stuck, that is for the host to deal with.
            let _ = drawer.release(context);
        }
    }
}

impl<S> Display<S> {
    fn new(
        context: Context<'_>,
        screen: impl FnOnce() -> Result<S, GraphicsError>,
    ) -> Result<Self, GraphicsError> {
        let mut maker = Maker::choose(context.is_too_slow(), Gpu::open);
        // Find out now, while some hosts can still ask for pixels instead.
        maker.prepare(context)?;
        match screen() {
            Ok(screen) => Ok(Self { maker, screen }),
            Err(e) => {
                maker.release(context);
                Err(e)
            }
        }
    }
}

impl Renderer<VkContext, Picture> for Display<VkScreen> {
    const REQUIREMENTS: VkRequirements = VkRequirements::GRAPHICS_COMPUTE.with_sampler_anisotropy();

    fn create(context: &VkContext) -> Result<Self, GraphicsError> {
        Self::new(Context::Vulkan(context, Features::of(context)), || {
            VkScreen::new(context)
        })
    }

    fn render(&mut self, frame: VkFrame<'_>, picture: &Picture) -> Result<(), GraphicsError> {
        self.screen.draw(&frame, picture)
    }

    fn destroy(mut self, context: &VkContext) {
        self.maker
            .release(Context::Vulkan(context, Features::of(context)));
        self.screen.destroy(context);
    }
}

impl Renderer<GlesContext, Picture> for Display<GlesScreen> {
    const REQUIREMENTS: GlesRequirements = GlesRequirements::new(GlesVersion::Es31);

    fn create(context: &GlesContext) -> Result<Self, GraphicsError> {
        Self::new(Context::Gles(context), || GlesScreen::new(context))
    }

    fn render(&mut self, frame: GlesFrame<'_>, picture: &Picture) -> Result<(), GraphicsError> {
        self.screen.draw(&frame, picture)
    }

    fn destroy(mut self, context: &GlesContext) {
        self.maker.release(Context::Gles(context));
        self.screen.destroy(context);
    }
}

/// The machine. It is away only during `Lender::run_field`.
pub(super) struct Guest(Option<Box<Dreamcast>>);

impl Guest {
    pub fn new(dc: Dreamcast) -> Self {
        Self(Some(Box::new(dc)))
    }
}

impl Deref for Guest {
    type Target = Dreamcast;
    fn deref(&self) -> &Dreamcast {
        self.0.as_ref().expect("the machine is running")
    }
}

impl DerefMut for Guest {
    fn deref_mut(&mut self) -> &mut Dreamcast {
        self.0.as_mut().expect("the machine is running")
    }
}

type Outcome = thread::Result<Result<bool, String>>;

/// The machine after a field, and how that went.
struct Finished {
    dc: Box<Dreamcast>,
    outcome: Outcome,
    #[cfg(feature = "profile")]
    work: crate::profile::Work,
}

/// Runs the machine on a thread of its own. Only the host's thread may use its
/// device, so that one draws meanwhile. The thread is kept from one field to
/// the next, but the machine is back by the time that a field is over.
pub(super) struct Lender {
    loan: Loan,
    /// None only while this is dropped.
    machines: Option<Sender<(Box<Dreamcast>, Gpu)>>,
    results: Receiver<Finished>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Lender {
    pub fn new() -> std::io::Result<Self> {
        let (machines, theirs) = channel::<(Box<Dreamcast>, Gpu)>();
        let (done, results) = channel();
        let thread = thread::Builder::new()
            .name("dc-sh4".into())
            .spawn(move || {
                for (mut dc, gpu) in theirs {
                    dc.set_gpu(gpu.clone());
                    let outcome = catch_unwind(AssertUnwindSafe(|| dc.run_field()));
                    let _ = done.send(Finished {
                        dc,
                        outcome,
                        #[cfg(feature = "profile")]
                        work: crate::profile::take_work(),
                    });
                    Loan::end(&gpu);
                }
            })?;
        Ok(Self {
            loan: Loan::default(),
            machines: Some(machines),
            results,
            thread: Some(thread),
        })
    }

    /// As `Dreamcast::run_field`, with every render on the host's device unless
    /// that is too slow.
    pub fn run_field(
        &mut self,
        guest: &mut Guest,
        frame: &mut FrameContext<'_>,
    ) -> Result<(), CoreError> {
        let outcome = frame.with_renderer(&DISPLAY, |mut access| {
            let (maker, context) =
                if let Some((display, context)) = access.get::<VkContext, Display<VkScreen>>() {
                    (
                        &mut display.maker,
                        Context::Vulkan(context, Features::of(context)),
                    )
                } else if let Some((display, context)) =
                    access.get::<GlesContext, Display<GlesScreen>>()
                {
                    (&mut display.maker, Context::Gles(context))
                } else {
                    return Err("the host has another device than it said".into());
                };
            match maker {
                Maker::Lent(drawer) => self.lend(guest, |loan| loan.serve(drawer, context)),
                Maker::Own(gpu) => {
                    guest.set_gpu(gpu.clone());
                    Ok(catch_unwind(AssertUnwindSafe(|| guest.run_field())))
                }
            }
        })?;
        match outcome {
            Ok(result) => result.map(|_| ()).map_err(Into::into),
            Err(panic) => resume_unwind(panic),
        }
    }

    /// Have the machine run a field while `serve` does the work of the loan.
    fn lend(
        &mut self,
        guest: &mut Guest,
        serve: impl FnOnce(&Loan) -> Result<(), GraphicsError>,
    ) -> Result<Outcome, CoreError> {
        let dc = guest.0.take().expect("the machine is running");
        let machines = self.machines.as_ref().expect("not dropped");
        if let Err(back) = machines.send((dc, self.loan.gpu.clone())) {
            guest.0 = Some(back.0.0);
            return Err("the SH-4 thread is gone".into());
        }
        let served = catch_unwind(AssertUnwindSafe(|| serve(&self.loan)));
        if served.is_err() {
            // Nobody will reply any more. Let the machine know, or it waits.
            self.loan = Loan::default();
        }
        let finished = self.results.recv()?;
        guest.0 = Some(finished.dc);
        #[cfg(feature = "profile")]
        crate::profile::merge(finished.work);
        served.unwrap_or_else(|panic| resume_unwind(panic))?;
        Ok(finished.outcome)
    }
}

impl Drop for Lender {
    fn drop(&mut self) {
        self.machines = None;
        if let Some(thread) = self.thread.take() {
            // An export may be unloaded after its machine.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_slow_device_is_not_drawn_on_and_only_if_there_is_another() {
        let choose = |slow, open: fn() -> Result<Gpu, String>| {
            matches!(Maker::choose(slow, open), Maker::Own(_))
        };
        assert!(choose(true, Gpu::open));
        assert!(!choose(false, || panic!("not needed")));
        assert!(!choose(true, || Err("no GPU".into())));
    }

    #[test]
    fn the_machine_comes_back_even_if_serving_it_panics() {
        // BRA to itself, with a NOP in the slot.
        let dc = Dreamcast::from_program(&[0xfe, 0xaf, 9, 0]).unwrap();
        let mut guest = Guest::new(dc);
        let mut lender = Lender::new().unwrap();
        let served = catch_unwind(AssertUnwindSafe(|| {
            lender.lend(&mut guest, |_| resume_unwind(Box::new("broken")))
        }));
        assert!(served.is_err());
        guest.reset();
        // Nor does that keep it from running again, or the thread from ending.
        let ticks = guest.ticks();
        let own = retroflux_dc_gpu::Own::open().unwrap();
        let mut drawer = Drawer::default();
        let outcome = lender.lend(&mut guest, |loan| loan.serve(&mut drawer, own.context()));
        assert!(outcome.unwrap().unwrap().is_ok());
        assert!(guest.ticks() > ticks);
        assert!(drawer.release(own.context()));
    }
}
