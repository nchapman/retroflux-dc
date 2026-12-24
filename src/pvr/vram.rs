//! Video memory that knows which of its pages a renderer has yet to see.
use crate::snapshot::Field;
use retroflux_state::{Reader, Result, Writer};
use std::{
    ops::{Deref, DerefMut, Range},
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) const SIZE: usize = 8 << 20;
const PAGE: usize = 4096;
const PAGES: usize = SIZE / PAGE;

/// A set of pages. Positions past the end of memory wrap.
#[derive(Clone, Default)]
pub(super) struct Pages([u64; PAGES / 64]);

impl Pages {
    const NONE: Self = Self([0; PAGES / 64]);
    const ALL: Self = Self([u64::MAX; PAGES / 64]);

    pub fn clear(&mut self) {
        *self = Self::NONE;
    }

    /// Add every page of the `len` bytes from `start`.
    pub fn cover(&mut self, start: usize, len: usize) {
        for page in start / PAGE..(start + len).div_ceil(PAGE) {
            self.insert(page);
        }
    }

    #[inline(always)]
    fn insert(&mut self, page: usize) {
        self.0[page / 64 % (PAGES / 64)] |= 1 << (page % 64);
    }

    fn remove(&mut self, page: usize) {
        self.0[page / 64] &= !(1 << (page % 64));
    }

    fn contains(&self, page: usize) -> bool {
        self.0[page / 64] >> (page % 64) & 1 != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; PAGES / 64]
    }

    /// Whether any page of the `len` bytes from `start` is in the set.
    pub fn touch(&self, start: usize, len: usize) -> bool {
        (start / PAGE..(start + len).div_ceil(PAGE)).any(|page| self.contains(page % PAGES))
    }

    fn merge(&mut self, other: &Self) {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a |= b;
        }
    }

    /// Byte ranges of the pages in the set, joined across gaps of up to `gap`
    /// other pages.
    fn runs(&self, gap: usize) -> impl Iterator<Item = Range<usize>> {
        let mut pages = (0..PAGES).filter(|&page| self.contains(page)).peekable();
        std::iter::from_fn(move || {
            let first = pages.next()?;
            let mut last = first;
            while let Some(page) = pages.next_if(|page| page - last <= gap + 1) {
                last = page;
            }
            Some(first * PAGE..(last + 1) * PAGE)
        })
    }
}

/// The 8 MiB of texture memory, in the wide bus's byte order. Borrowing all of
/// it mutably is always safe, but costs a copy of it at the next render: use
/// `written` where the extent of a write is known.
pub(crate) struct Vram {
    bytes: Box<[u8]>,
    dirty: Pages,
    /// Matches the one mirror that `dirty` is relative to.
    pairing: u64,
}

impl Default for Vram {
    fn default() -> Self {
        Self {
            bytes: vec![0; SIZE].into(),
            dirty: Pages::ALL,
            pairing: 0,
        }
    }
}

impl Clone for Vram {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            dirty: Pages::ALL,
            pairing: 0,
        }
    }
}

impl Deref for Vram {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl DerefMut for Vram {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.dirty = Pages::ALL;
        &mut self.bytes
    }
}

impl Vram {
    /// All of memory, for a caller that only writes the `len` bytes from
    /// `start`, wrapping at the end.
    pub(crate) fn written(&mut self, start: usize, len: usize) -> &mut [u8] {
        self.dirty.cover(start, len);
        &mut self.bytes
    }

    /// Store up to a longword that does not cross a page.
    #[inline(always)]
    pub(crate) fn put(&mut self, index: usize, size: usize, value: u32) {
        self.dirty.insert(index / PAGE);
        self.bytes[index..index + size].copy_from_slice(&value.to_le_bytes()[..size]);
    }
}

impl Field for Vram {
    fn size(&self) -> usize {
        self.bytes.size()
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.bytes.save(w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.dirty = Pages::ALL;
        self.bytes.load(r)
    }
}

/// VRAM as it was at a render's start. It is brought up to date by copying
/// pages, and in turn knows which of them its copy on the GPU lacks.
#[derive(Default)]
pub(super) struct Mirror {
    pairing: u64,
    bytes: Vec<u8>,
    stale: Pages,
    pub gpu: Option<super::gpu::Memory>,
}

impl Deref for Mirror {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Mirror {
    pub fn update(&mut self, vram: &mut Vram) {
        if vram.pairing != self.pairing || self.pairing == 0 {
            // Either side may have been paired with something else since.
            static NEXT: AtomicU64 = AtomicU64::new(1);
            self.pairing = NEXT.fetch_add(1, Ordering::Relaxed);
            vram.pairing = self.pairing;
            vram.dirty = Pages::ALL;
        }
        self.bytes.resize(SIZE, 0);
        for run in vram.dirty.runs(0) {
            self.bytes[run.clone()].copy_from_slice(&vram.bytes[run]);
        }
        self.stale.merge(&vram.dirty);
        vram.dirty = Pages::NONE;
    }

    /// The GPU lost its copy, or never had one.
    pub fn forget(&mut self) {
        self.stale = Pages::ALL;
    }

    /// Hand the stale pages among those `read` to `upload`. Returns every
    /// stale page that went, whether read or along with others.
    pub fn refresh(&mut self, read: &Pages, mut upload: impl FnMut(u64, &[u8])) -> Pages {
        let before = self.stale.clone();
        let wanted = Pages(std::array::from_fn(|i| self.stale.0[i] & read.0[i]));
        // An upload costs about as much to start as 64 KiB does to copy.
        for run in wanted.runs(16) {
            for page in run.start / PAGE..run.end / PAGE {
                self.stale.remove(page);
            }
            upload(run.start as u64, &self.bytes[run]);
        }
        Pages(std::array::from_fn(|i| before.0[i] & !self.stale.0[i]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uploads(mirror: &mut Mirror) -> Vec<(u64, usize)> {
        let mut runs = Vec::new();
        mirror.refresh(&Pages::ALL, |at, bytes| runs.push((at, bytes.len())));
        runs
    }

    #[test]
    fn mirrors_copy_only_what_changed_since_their_last_update() {
        let mut vram = Vram::default();
        let mut mirror = Mirror::default();
        mirror.update(&mut vram);
        assert_eq!(uploads(&mut mirror), [(0, SIZE)]);

        vram.put(5 * PAGE + 4, 4, 0x1234_5678);
        // Nearby pages go together; a write that wraps lands at both ends.
        vram.written(8 * PAGE - 1, 2)[8 * PAGE] = 9;
        vram.written(SIZE - 1, 2)[0] = 7;
        mirror.update(&mut vram);
        assert!(mirror[..] == vram[..]);
        assert_eq!(
            uploads(&mut mirror),
            [(0, 9 * PAGE), ((SIZE - PAGE) as u64, PAGE)]
        );
        mirror.update(&mut vram);
        assert_eq!(uploads(&mut mirror), []);

        // Updates accumulate until the GPU has them.
        vram.put(100 * PAGE, 1, 1);
        mirror.update(&mut vram);
        vram.put(200 * PAGE, 1, 1);
        mirror.update(&mut vram);
        assert_eq!(
            uploads(&mut mirror),
            [100, 200].map(|page| ((page * PAGE) as u64, PAGE))
        );

        // Pages that nothing reads yet stay stale until something does.
        vram.written(300 * PAGE, 8 * PAGE);
        mirror.update(&mut vram);
        let mut read = Pages::NONE;
        read.cover(301 * PAGE + 1, PAGE);
        let mut runs = Vec::new();
        mirror.refresh(&read, |at, bytes| runs.push((at, bytes.len())));
        assert_eq!(runs, [((301 * PAGE) as u64, 2 * PAGE)]);
        assert_eq!(
            uploads(&mut mirror),
            [((300 * PAGE) as u64, 8 * PAGE)],
            "small gaps go along"
        );
    }

    #[test]
    fn sharing_or_replacing_memory_never_leaves_a_mirror_behind() {
        let mut vram = Vram::default();
        let (mut a, mut b) = (Mirror::default(), Mirror::default());
        a.update(&mut vram);
        vram.put(0, 4, 1);
        b.update(&mut vram);
        a.update(&mut vram);
        assert!(a[..] == vram[..]);

        let mut copy = vram.clone();
        copy.put(PAGE, 4, 2);
        a.update(&mut copy);
        assert!(a[..] == copy[..]);
        a.update(&mut vram);
        assert!(a[..] == vram[..]);

        vram[SIZE - 1] = 3;
        a.update(&mut vram);
        assert!(a[..] == vram[..]);
    }
}
