//! Making triangles while the rest of a list still arrives. A field's list
//! mostly comes during the field before it, when a core has time, but the
//! picture has to be done soon after the render starts.
//!
//! This only ever saves time. The bursts stay where they are, and what comes of
//! them depends on nothing else, so whoever draws can do without it, and a
//! copied or saved machine does.
use super::{Parser, Pass};
use crate::timeline::{Span, span};
use std::{
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
};

type Burst = [u8; 32];

/// How many bursts to hand over at once. Waking a thread for fewer costs about
/// as much as it saves.
const CHUNK: usize = if cfg!(test) { 8 } else { 1024 };

/// What has arrived but has yet to be parsed.
#[derive(Clone, Default)]
pub(super) struct Raw {
    /// The first so many, in chunks that can be read elsewhere.
    sealed: Vec<Arc<Vec<Burst>>>,
    /// The rest.
    open: Vec<Burst>,
}

impl Raw {
    pub fn with_buffer(open: Vec<Burst>) -> Self {
        Self {
            sealed: Vec::new(),
            open,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sealed.is_empty() && self.open.is_empty()
    }

    pub fn len(&self) -> usize {
        self.sealed.iter().map(|chunk| chunk.len()).sum::<usize>() + self.open.len()
    }

    #[inline]
    pub fn extend(&mut self, bursts: &[Burst]) {
        self.open.extend_from_slice(bursts);
    }

    #[inline]
    pub fn push(&mut self, burst: Burst) {
        self.open.push(burst);
    }

    /// Whether there is enough for `Ahead::hand_over`.
    #[inline]
    pub fn is_plenty(&self) -> bool {
        self.open.len() >= CHUNK
    }

    /// All of it but the first so many chunks.
    pub fn after(&self, chunks: usize) -> impl Iterator<Item = &[Burst]> {
        let sealed = self.sealed[chunks..].iter().map(|chunk| &chunk[..]);
        sealed.chain([&self.open[..]])
    }

    pub fn clear(&mut self) {
        self.sealed.clear();
        self.open.clear();
    }

    /// Memory for another.
    pub fn into_buffer(self) -> Vec<Burst> {
        self.open
    }
}

enum Message {
    /// Parse what follows for this one, starting like this.
    Begin(u64, Box<(Parser, Pass)>),
    More(u64, Arc<Vec<Burst>>),
    /// Hand over what has come of it.
    Take(u64, Sender<Box<(Parser, Pass)>>),
    /// Nobody wants it.
    Forget(u64),
    /// Tell when all that came before is done.
    Rest(Sender<()>),
}

/// The thread that does it, for every machine in the process.
struct Worker {
    /// None only while this is dropped.
    messages: Option<Sender<Message>>,
    thread: Option<thread::JoinHandle<()>>,
}

/// Keeps the thread from ending between passes, once one needed it.
#[derive(Clone, Default)]
pub(super) struct Helper {
    worker: Option<Arc<Worker>>,
    /// The host gave us none, so do not ask for every burst.
    refused: bool,
    /// It may still have work of this machine's.
    busy: bool,
}

impl Helper {
    /// Wait until the thread has nothing left to do for this machine.
    pub fn rest(&mut self) {
        if std::mem::take(&mut self.busy)
            && let Some(worker) = &self.worker
        {
            let (to, rested) = channel();
            worker.send(Message::Rest(to));
            // It has nothing left to do either if it is gone.
            let _ = rested.recv();
        }
    }

    /// The thread, unless the host gives us none.
    fn worker(&mut self) -> Option<Arc<Worker>> {
        if self.worker.is_none() && !self.refused {
            self.worker = Worker::shared().ok();
            self.refused = self.worker.is_none();
        }
        self.worker.clone()
    }
}

static SHARED: Mutex<Weak<Worker>> = Mutex::new(Weak::new());

impl Worker {
    fn shared() -> std::io::Result<Arc<Self>> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(worker) = shared.upgrade() {
            return Ok(worker);
        }
        let (messages, theirs) = channel();
        let thread = thread::Builder::new()
            .name("dc-lists".into())
            .spawn(move || serve(&theirs))?;
        let worker = Arc::new(Self {
            messages: Some(messages),
            thread: Some(thread),
        });
        *shared = Arc::downgrade(&worker);
        Ok(worker)
    }

    fn send(&self, message: Message) {
        if let Some(messages) = &self.messages {
            // If it is gone, whoever wants a result finds out.
            let _ = messages.send(message);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.messages = None;
        if let Some(thread) = self.thread.take() {
            // An export may be unloaded after its last machine.
            let _ = thread.join();
        }
    }
}

fn serve(messages: &Receiver<Message>) {
    let mut begun: Vec<(u64, Box<(Parser, Pass)>)> = Vec::new();
    for message in messages {
        match message {
            Message::Begin(id, start) => begun.push((id, start)),
            Message::More(id, chunk) => {
                if let Some((_, state)) = begun.iter_mut().find(|(other, _)| *other == id) {
                    let _span = span(Span::Lists);
                    let (parser, pass) = &mut **state;
                    parser.feed(chunk.as_flattened(), pass);
                }
            }
            Message::Take(id, to) => {
                if let Some(at) = begun.iter().position(|(other, _)| *other == id) {
                    let _ = to.send(begun.swap_remove(at).1);
                }
            }
            Message::Forget(id) => begun.retain(|(other, _)| *other != id),
            Message::Rest(to) => {
                let _ = to.send(());
            }
        }
    }
}

/// A pass's claim to what the thread makes of its first chunks.
struct Claim {
    worker: Arc<Worker>,
    id: u64,
    chunks: usize,
    /// The thread has nothing left of it.
    taken: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.taken {
            self.worker.send(Message::Forget(self.id));
        }
    }
}

/// How far another thread got with a pass, if it has any of it. A copy starts
/// without.
#[derive(Default)]
pub(super) struct Ahead(Option<Claim>);

impl Clone for Ahead {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl Ahead {
    #[cfg(test)]
    pub fn is_begun(&self) -> bool {
        self.0.is_some()
    }

    /// What was made of the first so many chunks.
    pub fn take(&mut self) -> Option<(usize, Box<(Parser, Pass)>)> {
        let mut claim = self.0.take()?;
        let (to, made) = channel();
        claim.worker.send(Message::Take(claim.id, to));
        claim.taken = true;
        // If the thread has failed, so will whoever parses it all again.
        Some((claim.chunks, made.recv().ok()?))
    }
}

impl Pass {
    /// Have the other thread parse what has arrived, given the parser as it was
    /// before any of `raw`.
    #[cold]
    pub(super) fn hand_over(&mut self, parser: &Parser, helper: &mut Helper) {
        if self.ahead.0.is_none() {
            // Triangles of its own would have to go first.
            if !self.raw.sealed.is_empty() || !self.triangles.is_empty() {
                return;
            }
            let Some(worker) = helper.worker() else {
                return;
            };
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let pass = Self {
                bytes: self.bytes - 32 * self.raw.len(),
                triangles: std::mem::take(&mut self.triangles),
                ..Self::default()
            };
            worker.send(Message::Begin(id, Box::new((parser.clone(), pass))));
            self.ahead.0 = Some(Claim {
                worker,
                id,
                chunks: 0,
                taken: false,
            });
        }
        if let Some(claim) = &mut self.ahead.0 {
            let buffer = Vec::with_capacity(CHUNK + CHUNK / 4);
            let chunk = Arc::new(std::mem::replace(&mut self.raw.open, buffer));
            claim
                .worker
                .send(Message::More(claim.id, Arc::clone(&chunk)));
            claim.chunks += 1;
            helper.busy = true;
            self.raw.sealed.push(chunk);
        }
    }
}
