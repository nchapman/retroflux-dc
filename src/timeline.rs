//! When each thread works on what, and when the host thread waits. Unlike work
//! counters this keeps the machine as it ships: same interpreter, same workers.
//! Without the `timeline` feature nothing here costs anything.

macro_rules! spans {
    ($($(#[$doc:meta])* $variant:ident => $name:literal),+ $(,)?) => {
        /// What a thread was doing.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[cfg_attr(not(feature = "timeline"), allow(dead_code, reason = "names for `span` alone"))]
        pub enum Span { $(#[doc = concat!("`", $name, "`")] #[doc = ""] $(#[$doc])* $variant,)+ }

        #[cfg(feature = "timeline")]
        impl Span {
            /// Every span there is.
            pub const ALL: &[Self] = &[$(Self::$variant,)+];
            /// The thread and the work, as in reports.
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ }
            }
        }
    };
}

// `host` is work on the thread that calls the core, `wait` is that thread
// waiting, and the others are workers. Spans on one thread nest.
spans! {
    /// One field, less what the spans within it take: mostly SH-4.
    HostField => "host.sh4_and_devices",
    HostPasses => "host.collect_lists",
    HostLatch => "host.latch_render",
    HostDraw => "host.draw_to_texture",
    HostCommit => "host.store_picture",
    HostSound => "host.sound",
    /// Recorded even if the render was done, as the point it was needed at.
    WaitRender => "wait.render",
    WaitGpu => "wait.gpu_rest",
    /// The GPU, for a picture the host thread draws itself.
    WaitDraw => "wait.draw",
    WaitSound => "wait.sound",
    WaitDisc => "wait.disc",
    /// From latched inputs to a packed picture.
    Render => "render.other",
    RenderPrepare => "render.prepare",
    RenderGpu => "render.gpu",
    RenderCopy => "render.copy_back",
    RenderPack => "render.pack",
    Lists => "lists.parse",
    Sound => "sound.run",
    Disc => "disc.decode",
}

#[cfg(not(feature = "timeline"))]
pub(crate) struct Guard;

#[cfg(not(feature = "timeline"))]
#[inline(always)]
pub(crate) fn span(_: Span) -> Guard {
    Guard
}

#[cfg(not(feature = "timeline"))]
impl Guard {
    #[inline(always)]
    pub(crate) fn end(self) {}
}

#[cfg(feature = "timeline")]
pub(crate) use recording::span;
#[cfg(feature = "timeline")]
pub use recording::{Event, take};

#[cfg(feature = "timeline")]
mod recording {
    use super::Span;
    use std::{
        sync::{Mutex, OnceLock, PoisonError},
        thread::{self, ThreadId},
        time::Instant,
    };

    /// One span, with its times in nanoseconds since the first of the process.
    #[derive(Clone, Copy, Debug)]
    pub struct Event {
        /// What the thread was doing.
        pub span: Span,
        /// The thread that did it.
        pub thread: ThreadId,
        /// When it began.
        pub start: u64,
        /// When it was done.
        pub end: u64,
    }

    static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

    fn now() -> u64 {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    pub(crate) struct Guard(Span, u64);

    pub(crate) fn span(span: Span) -> Guard {
        Guard(span, now())
    }

    impl Guard {
        /// Sooner than at the end of the scope.
        pub(crate) fn end(self) {}
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let event = Event {
                span: self.0,
                thread: thread::current().id(),
                start: self.1,
                end: now(),
            };
            let mut events = EVENTS.lock().unwrap_or_else(PoisonError::into_inner);
            events.push(event);
        }
    }

    /// Everything that ended since the last call, in every machine, in the
    /// order it ended. Workers are at rest between steps, so a step's work is
    /// all there after it.
    pub fn take() -> Vec<Event> {
        std::mem::take(&mut EVENTS.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
