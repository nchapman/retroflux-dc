//! Making triangles while the rest of a list still arrives. A field's list
//! mostly comes during the field before it, when a core has time, but the
//! picture has to be done soon after the render starts.
//!
//! This only ever saves time. The bursts stay where they are, and what comes of
//! them depends on nothing else, so whoever draws can do without it, and a
//! copied or saved machine does.
use super::{Parser, Pass};
use crate::timeline::{Span, span};
use retroflux_worker::{Mode, Stopped, Worker};
use std::sync::{Arc, Mutex, PoisonError, Weak};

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

/// Only the list worker writes this. The claim keeps it alive between chunks;
/// dropping the claim abandons it without having to send a cancellation.
type State = Arc<Mutex<Box<(Parser, Pass)>>>;

struct Batch {
    state: State,
    chunk: Arc<Vec<Burst>>,
}

impl Batch {
    fn parse(batch: &mut Option<Self>) {
        // Release the chunk and any abandoned pass on the worker. Only an
        // acknowledgement needs to make the return trip.
        let batch = batch.take().unwrap();
        let _span = span(Span::Lists);
        let mut state = batch.state.lock().unwrap();
        let (parser, pass) = &mut **state;
        parser.feed(batch.chunk.as_flattened(), pass);
    }
}

/// One queue for every machine. The SH-4 submits work and either it or the
/// renderer can take a pass. Parsing never needs the queue lock.
struct Lists(Mutex<Worker<Option<Batch>>>);

static SHARED: Mutex<Weak<Lists>> = Mutex::new(Weak::new());

impl Lists {
    fn shared() -> Arc<Self> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lists) = shared.upgrade() {
            return lists;
        }
        let worker = Worker::new("dc-lists", Mode::Auto, Batch::parse);
        let lists = Arc::new(Self(Mutex::new(worker)));
        *shared = Arc::downgrade(&lists);
        lists
    }

    fn submit(&self, batch: Batch) -> Result<(), Stopped> {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // A guest can start lists repeatedly without ever drawing them.
        if worker.pending() >= 64 {
            worker.receive()?;
        }
        worker.submit(Some(batch))
    }

    fn rest(&self) -> Result<(), Stopped> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rest(drop)
    }
}

/// Keep the worker between passes, once one needed it.
#[derive(Clone, Default)]
pub(super) struct Helper {
    lists: Option<Arc<Lists>>,
    busy: bool,
}

impl Helper {
    pub fn rest(&mut self) {
        if std::mem::take(&mut self.busy)
            && let Some(lists) = &self.lists
        {
            // A stopped worker is also at rest. Claims still have the bursts.
            let _ = lists.rest();
        }
    }

    #[cfg(test)]
    pub fn with_worker(mode: Mode, mut before: impl FnMut() + Send + 'static) -> Self {
        let worker = Worker::new("test-lists", mode, move |batch| {
            before();
            Batch::parse(batch);
        });
        assert_eq!(worker.threaded(), mode == Mode::Thread);
        Self {
            lists: Some(Arc::new(Lists(Mutex::new(worker)))),
            busy: false,
        }
    }
}

struct Claim {
    lists: Arc<Lists>,
    state: State,
    chunks: usize,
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
        let claim = self.0.take()?;
        // A failed worker may have parsed only a prefix. In that case the
        // caller replays the original bursts, just as it does for a copy.
        claim.lists.rest().ok()?;
        let state = Arc::into_inner(claim.state)?.into_inner().ok()?;
        Some((claim.chunks, state))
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
            let pass = Self {
                bytes: self.bytes - 32 * self.raw.len(),
                triangles: std::mem::take(&mut self.triangles),
                ..Self::default()
            };
            self.ahead.0 = Some(Claim {
                lists: Arc::clone(helper.lists.get_or_insert_with(Lists::shared)),
                state: Arc::new(Mutex::new(Box::new((parser.clone(), pass)))),
                chunks: 0,
            });
        }
        if let Some(claim) = &mut self.ahead.0 {
            let buffer = Vec::with_capacity(CHUNK + CHUNK / 4);
            let chunk = Arc::new(std::mem::replace(&mut self.raw.open, buffer));
            let batch = Batch {
                state: Arc::clone(&claim.state),
                chunk: Arc::clone(&chunk),
            };
            self.raw.sealed.push(chunk);
            if claim.lists.submit(batch).is_ok() {
                claim.chunks += 1;
                helper.busy = true;
            } else {
                self.ahead.0 = None;
            }
        }
    }
}
