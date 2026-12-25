//! Video memory that knows which of its pages a renderer has yet to see.
use crate::snapshot::Field;
use retroflux_state::{Reader, Result, Writer};
use std::{
    ops::{Deref, DerefMut, Range},
    sync::atomic::{AtomicU64, Ordering},
};

const SIZE: usize = 8 << 20;
const _: () = assert!(SIZE == retroflux_dc_vulkan::RAM);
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
        for (word, bits) in Self::words(start, len) {
            self.0[word] |= bits;
        }
    }

    /// The pages of the `len` bytes from `start`, as words of the set and the
    /// bits in each. Going page by page is too slow for scenes of sprites that
    /// each change to another large texture.
    #[inline(always)]
    fn words(start: usize, len: usize) -> impl Iterator<Item = (usize, u64)> {
        let mut page = start / PAGE;
        let end = (start + len).div_ceil(PAGE);
        std::iter::from_fn(move || {
            let count = (64 - page % 64).min(end.checked_sub(page).filter(|&n| n > 0)?);
            let bits = u64::MAX >> (64 - count) << (page % 64);
            let word = page / 64 % (PAGES / 64);
            page += count;
            Some((word, bits))
        })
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
        Self::words(start, len).any(|(word, bits)| self.0[word] & bits != 0)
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
    /// The guest has been told that a render is done, but its picture has yet
    /// to get here: where it goes in the narrow bus's address space, as start
    /// and length. Until `Pvr::land`, what is there depends on the host, so
    /// every access checks this.
    awaited: Option<(u32, u32)>,
}

impl Default for Vram {
    fn default() -> Self {
        Self {
            bytes: vec![0; SIZE].into(),
            dirty: Pages::ALL,
            pairing: 0,
            awaited: None,
        }
    }
}

impl Clone for Vram {
    fn clone(&self) -> Self {
        Self {
            bytes: self[..].into(),
            dirty: Pages::ALL,
            pairing: 0,
            awaited: None,
        }
    }
}

impl Deref for Vram {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        self.assert_landed();
        &self.bytes
    }
}

impl DerefMut for Vram {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.assert_landed();
        self.dirty = Pages::ALL;
        &mut self.bytes
    }
}

impl Vram {
    pub(crate) fn is_awaiting(&self) -> bool {
        self.awaited.is_some()
    }

    pub(super) fn set_awaited(&mut self, picture: Option<(u32, u32)>) {
        self.awaited = picture;
    }

    /// Whether the picture on its way covers the longword at `index`. One
    /// outside it is the same before and after.
    #[inline(always)]
    pub(super) fn awaits(&self, index: usize) -> bool {
        self.awaited.is_some_and(|(start, len)| {
            // Consecutive longwords alternate between the banks that the
            // narrow bus selects with bit 22.
            let narrow = (index >> 1 & 0x3f_fffc) | (index & 4) << 20;
            (narrow as u32).wrapping_sub(start) & 0x7f_ffff < len
        })
    }

    #[inline(always)]
    fn assert_landed(&self) {
        assert!(!self.is_awaiting(), "VRAM used before a picture landed");
    }

    /// Load up to a longword, after `Pvr::land_at`.
    #[inline(always)]
    pub(crate) fn get(&self, index: usize, size: usize) -> u32 {
        debug_assert!(!self.awaits(index), "VRAM read before a picture landed");
        crate::board::get(&self.bytes, index, size)
    }

    /// All of memory, for a caller that only writes the `len` bytes from
    /// `start`, wrapping at the end.
    pub(crate) fn written(&mut self, start: usize, len: usize) -> &mut [u8] {
        self.assert_landed();
        self.dirty.cover(start, len);
        &mut self.bytes
    }

    /// Store up to a longword that does not cross a page, after `Pvr::land_at`.
    #[inline(always)]
    pub(crate) fn put(&mut self, index: usize, size: usize, value: u32) {
        debug_assert!(!self.awaits(index), "VRAM written before a picture landed");
        self.dirty.insert(index / PAGE);
        self.bytes[index..index + size].copy_from_slice(&value.to_le_bytes()[..size]);
    }
}

impl Field for Vram {
    fn size(&self) -> usize {
        self.bytes.size()
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.assert_landed();
        self.bytes.save(w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.assert_landed();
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
    /// Matches that of the renderer that has all but the stale pages.
    renderer: u64,
}

impl Deref for Mirror {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Mirror {
    pub fn update(&mut self, vram: &mut Vram) {
        vram.assert_landed();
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

    /// Pair up with the renderer that has this number. Returns false if its
    /// copy on the GPU was of something else, or never was.
    pub fn claim(&mut self, renderer: &mut u64) -> bool {
        let paired = self.renderer == *renderer && *renderer != 0;
        if !paired {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            *renderer = NEXT.fetch_add(1, Ordering::Relaxed);
            self.renderer = *renderer;
            self.stale = Pages::ALL;
        }
        paired
    }

    /// Hand the stale pages among those `read` to `upload`. Returns every
    /// stale page that went, whether read or along with others.
    pub fn refresh(&mut self, read: &Pages, mut upload: impl FnMut(usize, &[u8])) -> Pages {
        let before = self.stale.clone();
        let wanted = Pages(std::array::from_fn(|i| self.stale.0[i] & read.0[i]));
        // An upload costs about as much to start as 64 KiB does to copy.
        for run in wanted.runs(16) {
            for page in run.start / PAGE..run.end / PAGE {
                self.stale.remove(page);
            }
            upload(run.start, &self.bytes[run]);
        }
        Pages(std::array::from_fn(|i| before.0[i] & !self.stale.0[i]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uploads(mirror: &mut Mirror) -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        mirror.refresh(&Pages::ALL, |at, bytes| runs.push((at, bytes.len())));
        runs
    }

    #[test]
    fn a_range_covers_and_touches_each_page_that_it_reaches() {
        let edges = [0, 1, 62, 63, 64, 65, 127, 128, 200, PAGES - 1];
        for first in edges {
            for count in [0, 1, 2, 63, 64, 65, 130, PAGES - 1, PAGES, PAGES + 3] {
                for (before, after) in [(0, 0), (1, 0), (0, 1), (PAGE - 1, PAGE - 1)] {
                    let start = first * PAGE + before;
                    let len = (count * PAGE + after).saturating_sub(before);
                    let range = start / PAGE..(start + len).div_ceil(PAGE);
                    let mut expected = Pages::default();
                    range.clone().for_each(|page| expected.insert(page));
                    let mut pages = Pages::default();
                    pages.cover(start, len);
                    assert_eq!(pages.0, expected.0, "{start:x} {len:x}");
                    let ends = [range.start, range.end].map(|end| end + PAGES);
                    let near = ends.into_iter().flat_map(|end| end - 2..end + 2);
                    for page in near.map(|page| page % PAGES).chain(edges) {
                        let mut one = Pages::default();
                        one.insert(page);
                        let touches = one.touch(start, len);
                        assert_eq!(touches, expected.contains(page), "{start:x} {len:x}");
                    }
                }
            }
        }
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
        assert_eq!(uploads(&mut mirror), [(0, 9 * PAGE), (SIZE - PAGE, PAGE)]);
        mirror.update(&mut vram);
        assert_eq!(uploads(&mut mirror), []);

        // Updates accumulate until the GPU has them.
        vram.put(100 * PAGE, 1, 1);
        mirror.update(&mut vram);
        vram.put(200 * PAGE, 1, 1);
        mirror.update(&mut vram);
        assert_eq!(
            uploads(&mut mirror),
            [100, 200].map(|page| (page * PAGE, PAGE))
        );

        // Pages that nothing reads yet stay stale until something does.
        vram.written(300 * PAGE, 8 * PAGE);
        mirror.update(&mut vram);
        let mut read = Pages::NONE;
        read.cover(301 * PAGE + 1, PAGE);
        let mut runs = Vec::new();
        mirror.refresh(&read, |at, bytes| runs.push((at, bytes.len())));
        assert_eq!(runs, [(301 * PAGE, 2 * PAGE)]);
        assert_eq!(
            uploads(&mut mirror),
            [(300 * PAGE, 8 * PAGE)],
            "small gaps go along"
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    fn only_longwords_outside_an_awaited_picture_are_accessible() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let mut vram = Vram::default();
        // On the narrow bus. Its next longword is 8 bytes on.
        vram.set_awaited(Some((0x100, 8)));
        for (index, inside) in [(0x200, true), (0x208, true), (0x210, false), (0x204, false)] {
            assert_eq!(vram.awaits(index), inside, "{index:x}");
            let access = AssertUnwindSafe(|| vram.put(index, 4, 1));
            assert_eq!(catch_unwind(access).is_err(), inside, "{index:x}");
        }
        assert!(catch_unwind(AssertUnwindSafe(|| vram[0])).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| vram.written(0, 4)[0] = 1)).is_err());
        vram.set_awaited(None);
        assert_eq!(vram[0x210], 1);
    }

    #[test]
    fn a_renderer_starts_over_with_memory_it_did_not_draw_from_last() {
        let mut vram = Vram::default();
        let (mut a, mut b) = (Mirror::default(), Mirror::default());
        a.update(&mut vram);
        b.update(&mut vram.clone());
        let (mut one, mut two) = (0, 0);
        let all = [(0, SIZE)];
        assert!(!a.claim(&mut one));
        assert_eq!(uploads(&mut a), all);
        assert!(a.claim(&mut one));
        assert_eq!(uploads(&mut a), []);
        // Another machine drew in between, on this renderer or for it.
        assert!(!b.claim(&mut one));
        assert!(!a.claim(&mut one));
        assert_eq!(uploads(&mut a), all);
        assert!(!a.claim(&mut two));
        assert!(!a.claim(&mut one));
        assert_eq!(uploads(&mut a), all);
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
