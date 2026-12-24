//! Wave RAM that can take back its latest stores.
use crate::snapshot::Field;
use std::ops::{Deref, DerefMut};

/// What the sound hardware needs of its memory.
pub(crate) trait WaveRam: Deref<Target = [u8]> {
    /// Store within one longword.
    fn store<const N: usize>(&mut self, at: usize, bytes: [u8; N]);
}

impl WaveRam for Vec<u8> {
    fn store<const N: usize>(&mut self, at: usize, bytes: [u8; N]) {
        self[at..at + N].copy_from_slice(&bytes);
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Wave {
    bytes: Box<[u8]>,
    /// The longword each store replaced, oldest first.
    replaced: Vec<(u32, [u8; 4])>,
    journaling: bool,
}

/// A copy has nothing to take back.
impl Clone for Wave {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            replaced: Vec::new(),
            journaling: false,
        }
    }
}

impl Wave {
    pub(super) fn new(size: usize) -> Self {
        Self {
            bytes: vec![0; size].into_boxed_slice(),
            replaced: Vec::new(),
            journaling: false,
        }
    }

    /// Start or stop noting stores. Either way, forget those noted so far.
    pub(super) fn journal(&mut self, on: bool) {
        self.replaced.clear();
        self.journaling = on;
    }

    /// Stores since the journal started.
    pub(super) fn stores(&self) -> usize {
        self.replaced.len()
    }

    /// Take back all but the first `kept` of them.
    pub(super) fn undo(&mut self, kept: usize) {
        for (at, bytes) in self.replaced.drain(kept..).rev() {
            self.bytes[at as usize..][..4].copy_from_slice(&bytes);
        }
    }

    /// A copy from when there were only `kept`.
    pub(super) fn before(&self, kept: usize) -> Self {
        let mut wave = self.clone();
        for (at, bytes) in self.replaced[kept..].iter().rev() {
            wave.bytes[*at as usize..][..4].copy_from_slice(bytes);
        }
        wave
    }

    /// Make the `count` oldest permanent.
    pub(super) fn confirm(&mut self, count: usize) {
        self.replaced.drain(..count);
    }
}

impl WaveRam for Wave {
    #[inline(always)]
    fn store<const N: usize>(&mut self, at: usize, bytes: [u8; N]) {
        debug_assert!(at % 4 + N <= 4);
        if self.journaling {
            let word = at & !3;
            let old = std::array::from_fn(|i| self.bytes[word + i]);
            self.replaced.push((word as u32, old));
        }
        self.bytes[at..at + N].copy_from_slice(&bytes);
    }
}

impl Deref for Wave {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

/// For the main CPU, whose stores are never taken back.
impl DerefMut for Wave {
    fn deref_mut(&mut self) -> &mut [u8] {
        assert!(!self.journaling, "store bypasses the wave journal");
        &mut self.bytes
    }
}

impl Field for Wave {
    fn size(&self) -> usize {
        self.bytes.size()
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        self.bytes.save(w)
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        self.journal(false);
        self.bytes.load(r)
    }
}
