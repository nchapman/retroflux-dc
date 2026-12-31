//! The thread that has the GPU. A device's context stays on one thread, so
//! machines send their work there: to a thread of ours that opened a device,
//! or to the host's, for as long as it lends us one.
use super::{Drawer, Mirror, Pass, Pvr, Result, Surface};
use retroflux_dc_gpu::{Api, Context, Own};
use retroflux_sdk::GraphicsError;
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex, PoisonError, Weak,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread,
    time::Duration,
};

/// An idle GPU can power down within 1.5 ms, and then take 0.3 ms to start.
pub(in crate::pvr) const NUDGE: Duration = Duration::from_millis(1);

type Job = Box<dyn FnOnce(&mut Seat<'_>) + Send>;

enum Message {
    Work(Job),
    /// Keep the GPU from powering down until there is something to draw.
    Await,
    /// Stop that, and tell when the GPU has nothing left to do.
    Rest(Sender<()>),
    /// The host wants its thread back.
    Leave,
}

/// Where to send work. Waiting for a reply fails if nobody serves it.
#[derive(Clone)]
pub(crate) struct Gpu(Arc<Link>);

struct Link {
    messages: Mutex<Option<Sender<Message>>>,
    /// Ours, if the device is.
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        *self.messages.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if let Some(thread) = self.thread.take() {
            // An export may be unloaded after its last machine.
            let _ = thread.join();
        }
    }
}

/// One device of ours serves every machine, and goes with the last one.
static SHARED: Mutex<Weak<Link>> = Mutex::new(Weak::new());

impl Gpu {
    pub fn open() -> std::result::Result<Self, String> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(link) = shared.upgrade() {
            return Ok(Self(link));
        }
        let gpu = Self::spawn()?;
        *shared = Arc::downgrade(&gpu.0);
        Ok(gpu)
    }

    /// Open a device that no other machine shares.
    pub fn spawn() -> std::result::Result<Self, String> {
        Self::spawn_with(None)
    }

    /// As `spawn`, with a device of this kind if one is given.
    pub fn spawn_with(api: Option<Api>) -> std::result::Result<Self, String> {
        let (messages, theirs) = channel();
        let (opened, result) = channel();
        let thread = thread::Builder::new()
            .name("dc-render".into())
            .spawn(move || {
                let mut home = Home::default();
                home.api = api;
                let open = home.open().map(|_| ()).map_err(|e| e.to_string());
                let failed = open.is_err();
                let _ = opened.send(open);
                if !failed {
                    serve(&theirs, &mut Seat::Own(&mut home));
                }
            })
            .map_err(|e| e.to_string())?;
        let gpu = Self(Arc::new(Link {
            messages: Mutex::new(Some(messages)),
            thread: Some(thread),
        }));
        result
            .recv()
            .unwrap_or_else(|_| Err("the driver crashed".into()))
            .map_err(|e| format!("Dreamcast needs a GPU: {e}"))?;
        Ok(gpu)
    }

    fn send(&self, message: Message) {
        let messages = self.0.messages.lock();
        if let Some(messages) = &*messages.unwrap_or_else(PoisonError::into_inner) {
            // If nobody is there, there is no reply either.
            let _ = messages.send(message);
        }
    }

    /// Have the thread do something. What comes back is the result, or what it
    /// panicked with.
    pub fn start<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Seat<'_>) -> T + Send + 'static,
    ) -> Receiver<thread::Result<T>> {
        let (done, result) = channel();
        self.send(Message::Work(Box::new(move |seat| {
            let worked = catch_unwind(AssertUnwindSafe(|| work(seat)));
            if worked.is_err() {
                // It may have left anything half updated.
                seat.start_over();
            }
            let _ = done.send(worked);
        })));
        result
    }

    /// Keep the device awake until the next work, or `rest`.
    pub fn keep_awake(&self) {
        self.send(Message::Await);
    }

    /// Wait until nothing is left on the device from keeping it awake.
    pub fn rest(&self) {
        let (rested, rest) = channel();
        self.send(Message::Rest(rested));
        let _ = rest.recv();
    }
}

/// The host's device, which only its own thread may use, and only while the
/// host waits for us.
pub(crate) struct Loan {
    pub gpu: Gpu,
    messages: Receiver<Message>,
}

impl Default for Loan {
    fn default() -> Self {
        let (messages, ours) = channel();
        let link = Link {
            messages: Mutex::new(Some(messages)),
            thread: None,
        };
        Self {
            gpu: Gpu(Arc::new(link)),
            messages: ours,
        }
    }
}

impl Loan {
    /// Do the work that arrives until `end`.
    pub fn serve(&self, drawer: &mut Drawer, context: Context<'_>) -> Result<()> {
        let mut seat = Seat::Lent {
            drawer,
            context,
            failure: None,
        };
        serve(&self.messages, &mut seat);
        // Nothing may be left on the device when the host has it back.
        seat.rest();
        match seat {
            Seat::Lent {
                failure: Some(e), ..
            } => Err(e),
            _ => Ok(()),
        }
    }

    /// From another thread, that nothing more will come.
    pub fn end(gpu: &Gpu) {
        gpu.send(Message::Leave);
    }
}

fn serve(messages: &Receiver<Message>, seat: &mut Seat<'_>) {
    let mut awake = false;
    loop {
        let message = if awake {
            messages.recv_timeout(NUDGE)
        } else {
            messages.recv().map_err(RecvTimeoutError::from)
        };
        match message {
            Ok(Message::Work(job)) => {
                awake = false;
                job(seat);
            }
            Ok(Message::Await) => {
                awake = seat.nudge();
            }
            Ok(Message::Rest(rested)) => {
                awake = false;
                seat.rest();
                let _ = rested.send(());
            }
            Err(RecvTimeoutError::Timeout) => awake = seat.nudge(),
            Ok(Message::Leave) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// A device of ours, and what is on it. There is none after a failure.
#[derive(Default)]
pub(crate) struct Home {
    /// The only kind of device to open, if that matters.
    api: Option<Api>,
    own: Option<Own>,
    drawer: Drawer,
}

impl Home {
    fn open(&mut self) -> Result<(&mut Drawer, Context<'_>)> {
        if self.own.is_none() {
            self.own = Some(self.api.map_or_else(Own::open, Own::open_with)?);
        }
        let context = self.own.as_ref().expect("just opened").context();
        self.drawer.prepare(context)?;
        Ok((&mut self.drawer, context))
    }

    fn close(&mut self) {
        if let Some(own) = self.own.take()
            && !self.drawer.release(own.context())
        {
            std::mem::forget(own);
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.close();
    }
}

/// What the serving thread has to work with.
pub(crate) enum Seat<'a> {
    Own(&'a mut Home),
    Lent {
        drawer: &'a mut Drawer,
        context: Context<'a>,
        /// Why the host's device is of no more use.
        failure: Option<GraphicsError>,
    },
}

impl Seat<'_> {
    /// Draw every pass into `target`, whose size is already set. A device of
    /// ours is replaced once if it is lost, which takes nothing of the guest's
    /// with it. Only the host can replace its own, so that ends the call.
    pub(in crate::pvr) fn draw(
        &mut self,
        p: &Pvr,
        vram: &mut Mirror,
        passes: &[Pass],
        target: &mut Surface,
    ) {
        match self {
            Self::Lent {
                drawer,
                context,
                failure,
            } => {
                if let Err(e) = drawer.draw(*context, p, vram, passes, target) {
                    let message = format!("GPU render failed: {e}");
                    *failure = Some(e);
                    // The host hears about it, so do not print it as a panic.
                    resume_unwind(Box::new(message));
                }
            }
            Self::Own(home) => {
                let mut draw = || {
                    let (drawer, context) = home.open()?;
                    let drawn = drawer.draw(context, p, vram, passes, target);
                    if drawn.is_err() {
                        home.close();
                    }
                    drawn
                };
                if let Err(first) = draw()
                    && let Err(e) = draw()
                {
                    panic!("GPU render failed: {first}, then {e}");
                }
            }
        }
    }

    fn start_over(&mut self) {
        match self {
            Self::Own(home) => home.close(),
            Self::Lent {
                drawer, context, ..
            } => {
                // If it is stuck, that is for the host to deal with.
                let _ = drawer.release(*context);
            }
        }
    }

    fn drawer(&mut self) -> Option<(&mut Drawer, Context<'_>)> {
        match self {
            Self::Own(home) => Some((&mut home.drawer, home.own.as_ref()?.context())),
            Self::Lent {
                drawer, context, ..
            } => Some((drawer, *context)),
        }
    }

    // The next render reports any failure of these.

    /// Returns whether to go on with it.
    fn nudge(&mut self) -> bool {
        if let Some((drawer, context)) = self.drawer()
            && let Some(painter) = &mut drawer.painter
        {
            painter.nudge(context).unwrap_or(false)
        } else {
            false
        }
    }

    fn rest(&mut self) {
        if let Some((drawer, context)) = self.drawer()
            && let Some(painter) = &mut drawer.painter
        {
            let _ = painter.rest(context);
        }
    }
}

#[cfg(test)]
impl Gpu {
    fn ask<T: Send + 'static>(&self, f: impl FnOnce(&mut Drawer) -> T + Send + 'static) -> T {
        let answer = self.start(|seat| f(seat.drawer().unwrap().0));
        answer.recv().unwrap().unwrap()
    }

    pub fn is_idle(&self) -> bool {
        self.ask(|drawer| drawer.painter.as_ref().is_none_or(|p| p.is_idle()))
    }

    /// What the device is driven with. Another test may just have lost it.
    pub fn api(&self) -> Api {
        let answer = self.start(|seat| {
            if let Seat::Own(home) = seat {
                home.open().unwrap();
            }
            seat.drawer().unwrap().0.painter.as_ref().unwrap().api()
        });
        answer.recv().unwrap().unwrap()
    }

    /// Whether the last render decoded a texture in advance.
    pub fn decodes(&self) -> bool {
        self.ask(|drawer| !drawer.items.is_empty())
    }

    /// Leave room for this many decoded texels.
    pub fn limit_textures(&self, texels: u32) {
        self.start(move |seat| {
            seat.start_over();
            let Seat::Own(home) = seat else { return };
            home.drawer.capacity = texels;
        })
        .recv()
        .unwrap()
        .unwrap();
    }

    /// Have the device fail as if it was lost.
    pub fn lose(&self) {
        self.ask(|drawer| drawer.painter.as_mut().unwrap().fail());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pvr::Vram;

    /// Lend a device of our own while something else uses it.
    fn lend<T: Send>(
        drawer: &mut Drawer,
        own: &Own,
        user: impl FnOnce(&Gpu) -> T + Send,
    ) -> (Result<()>, T) {
        let loan = Loan::default();
        let gpu = loan.gpu.clone();
        thread::scope(|scope| {
            let user = scope.spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| user(&gpu)));
                Loan::end(&gpu);
                result.unwrap()
            });
            let served = loan.serve(drawer, own.context());
            (served, user.join().unwrap())
        })
    }

    /// Whether a render of nothing succeeds.
    fn draw(gpu: &Gpu) -> bool {
        let drawn = gpu.start(|seat| {
            let p = Pvr::default();
            let mut target = Surface::new(&p);
            let mut mirror = Mirror::default();
            mirror.update(&mut Vram::default());
            seat.draw(&p, &mut mirror, &[Pass::default()], &mut target);
        });
        drawn.recv().unwrap().is_ok()
    }

    #[test]
    fn a_failure_of_a_lent_device_reaches_both_sides() {
        let own = Own::open().unwrap();
        let mut drawer = Drawer::default();
        let (served, drawn) = lend(&mut drawer, &own, |gpu| {
            let first = draw(gpu);
            gpu.lose();
            (first, draw(gpu))
        });
        assert_eq!(drawn, (true, false));
        assert!(served.is_err());
        // It starts over if the host lends the device again after all.
        let (served, drawn) = lend(&mut drawer, &own, draw);
        assert!(drawn && served.is_ok());
        assert!(drawer.release(own.context()));
    }

    #[test]
    fn a_panic_in_a_job_leaves_a_lent_device_usable() {
        let own = Own::open().unwrap();
        let mut drawer = Drawer::default();
        let (served, drawn) = lend(&mut drawer, &own, |gpu| {
            let broken = gpu.start(|_| resume_unwind(Box::new("broken")));
            let broken: thread::Result<()> = broken.recv().unwrap();
            broken.is_err() && draw(gpu)
        });
        assert!(drawn && served.is_ok());
        assert!(drawer.release(own.context()));
    }
}
