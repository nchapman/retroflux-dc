//! Video memory that knows which of its pages a renderer has yet to see.
use super::{Words, framebuffer::PackedCommit, narrow};
use crate::snapshot::Field;
use retroflux_state::{Reader, Result, Writer};
use std::{
    ops::{Deref, DerefMut, Range},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

const SIZE: usize = 8 << 20;
const _: () = assert!(SIZE == retroflux_dc_gpu::RAM);
const PAGE: usize = 4096;
const PAGES: usize = SIZE / PAGE;
/// How many pictures may wait beside memory. Games draw to two or three places
/// in turn, or to twice as many if they are interlaced.
const MOST_HELD: usize = 4;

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

    #[cfg(test)]
    fn is_empty(&self) -> bool {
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
    /// Pictures that belong in memory but are not there yet, oldest first.
    /// Hardly any game looks at one, and the next in its place makes it
    /// superfluous, so nothing copies them before something needs what they
    /// cover. What is there does not depend on the host, only where it is.
    held: Vec<Arc<PackedCommit>>,
    /// Memory with those in it, for a look at all of it.
    whole: OnceLock<Box<[u8]>>,
    /// Pictures that are done with, kept for their allocations. A mirror may
    /// still refer to them.
    spent: Vec<Arc<PackedCommit>>,
}

impl Default for Vram {
    fn default() -> Self {
        Self {
            bytes: vec![0; SIZE].into(),
            dirty: Pages::ALL,
            pairing: 0,
            awaited: None,
            held: Vec::new(),
            whole: OnceLock::new(),
            spent: Vec::new(),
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
            held: Vec::new(),
            whole: OnceLock::new(),
            spent: Vec::new(),
        }
    }
}

/// Costs a copy of everything while pictures are held.
impl Deref for Vram {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        self.assert_landed();
        if self.held.is_empty() {
            return &self.bytes;
        }
        self.whole.get_or_init(|| {
            let mut whole = self.bytes.clone();
            for picture in &self.held {
                picture.apply(&mut whole);
            }
            whole
        })
    }
}

impl Words for Vram {
    fn word(&self, addr: usize) -> u32 {
        self.assert_landed();
        word_under(self.held.iter(), &self.bytes, addr)
    }
}

/// The word at an address of the narrow bus, given pictures that go over
/// `bytes`, the last one on top.
fn word_under<'a>(
    held: impl DoubleEndedIterator<Item = &'a Arc<PackedCommit>> + Clone,
    bytes: &[u8],
    addr: usize,
) -> u32 {
    let longword = |at: usize| {
        let picture = held.clone().rev().find_map(|p| p.longword(at));
        picture.unwrap_or_else(|| std::array::from_fn(|i| bytes[narrow(at + i)]))
    };
    let (at, offset) = (addr & !3, addr & 3);
    let first = longword(at);
    if offset == 0 {
        return u32::from_le_bytes(first);
    }
    let both = [first, longword(at + 4)];
    u32::from_le_bytes(std::array::from_fn(|i| both.as_flattened()[offset + i]))
}

impl DerefMut for Vram {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.assert_landed();
        self.put_held();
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
    pub(crate) fn awaits(&self, index: usize) -> bool {
        self.awaited.is_some_and(|(start, len)| {
            (on_narrow_bus(index) as u32).wrapping_sub(start) & 0x7f_ffff < len
        })
    }

    /// Whether a held picture reaches across the longword at `index`.
    #[inline(always)]
    pub(crate) fn holds(&self, index: usize) -> bool {
        let addr = on_narrow_bus(index);
        self.held.iter().any(|picture| picture.reaches(addr))
    }

    /// Whether a held picture may have any of the `len` bytes from `start`.
    fn holds_any(&self, start: usize, len: usize) -> bool {
        // A picture is in one bank, so of its range only every other longword.
        if start % 4 + len <= 4 {
            return self.holds(start);
        }
        self.held.iter().any(|picture| {
            let (other, reach) = picture.extent();
            other.wrapping_sub(start) % SIZE < len || start.wrapping_sub(other) % SIZE < reach
        })
    }

    /// Take a picture as if it were written now.
    pub(super) fn hold(&mut self, picture: PackedCommit) {
        self.assert_landed();
        self.whole.take();
        let covered: Vec<_> = self
            .held
            .extract_if(.., |old| picture.covers(old))
            .collect();
        covered.into_iter().for_each(|old| self.retire(old));
        if self.held.len() == MOST_HELD {
            self.put_oldest(1);
        }
        self.held.push(Arc::new(picture));
    }

    /// Write every held picture.
    #[inline(always)]
    pub(super) fn put_held(&mut self) {
        if !self.held.is_empty() {
            self.put_oldest(self.held.len());
        }
    }

    #[cold]
    fn put_oldest(&mut self, count: usize) {
        self.whole.take();
        for picture in self.held.drain(..count).collect::<Vec<_>>() {
            let (start, len) = picture.extent();
            self.dirty.cover(start, len);
            picture.apply(&mut self.bytes);
            self.retire(picture);
        }
    }

    /// Keep a picture that is done with if it has an allocation. One that nobody
    /// looked at has none, but would keep memory of the device.
    fn retire(&mut self, picture: Arc<PackedCommit>) {
        if picture.is_ready() {
            if self.spent.len() == MOST_HELD {
                self.spent.remove(0);
            }
            self.spent.push(picture);
        }
    }

    /// The allocation of a picture that nothing refers to any more.
    pub(super) fn spare(&mut self) -> Option<Vec<[u8; 4]>> {
        let unused = self.spent.iter().position(|p| Arc::strong_count(p) == 1);
        let unused = unused.map(|i| self.spent.swap_remove(i));
        unused.and_then(Arc::into_inner).map(PackedCommit::into_buf)
    }

    #[inline(always)]
    fn assert_landed(&self) {
        assert!(!self.is_awaiting(), "VRAM used before a picture landed");
    }

    /// Load up to a longword, after `Pvr::land_at`.
    #[inline(always)]
    pub(crate) fn get(&self, index: usize, size: usize) -> u32 {
        debug_assert!(
            !self.awaits(index) && !self.holds(index),
            "VRAM read before a picture landed"
        );
        crate::board::get(&self.bytes, index, size)
    }

    /// All of memory, for a caller that only writes the `len` bytes from
    /// `start`, wrapping at the end.
    pub(crate) fn written(&mut self, start: usize, len: usize) -> &mut [u8] {
        self.assert_landed();
        if self.holds_any(start, len) {
            self.put_held();
        }
        self.whole.take();
        self.dirty.cover(start, len);
        &mut self.bytes
    }

    /// Store up to a longword that does not cross a page, after `Pvr::land_at`.
    #[inline(always)]
    pub(crate) fn put(&mut self, index: usize, size: usize, value: u32) {
        debug_assert!(
            !self.awaits(index) && !self.holds(index),
            "VRAM written before a picture landed"
        );
        if self.whole.get().is_some() {
            self.whole.take();
        }
        self.dirty.insert(index / PAGE);
        crate::board::put(&mut self.bytes, index, size, value);
    }
}

impl Field for Vram {
    fn size(&self) -> usize {
        self.bytes.size()
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        w.bytes(self)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.assert_landed();
        self.put_held();
        self.dirty = Pages::ALL;
        self.bytes.load(r)
    }
}

/// The address on the narrow bus of the byte at `index`. Consecutive longwords
/// alternate between the banks that it selects with bit 22.
#[inline(always)]
fn on_narrow_bus(index: usize) -> usize {
    (index >> 1 & 0x3f_fffc) | (index & 4) << 20 | (index & 3)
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
    /// The pictures that VRAM held then, and whether each is in `bytes`.
    held: Vec<(Arc<PackedCommit>, bool)>,
}

impl Words for Mirror {
    fn word(&self, addr: usize) -> u32 {
        word_under(
            self.held.iter().map(|(picture, _)| picture),
            &self.bytes,
            addr,
        )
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
        // One that is in place stays there, unless that copied over it.
        let before = std::mem::take(&mut self.held);
        self.held.extend(vram.held.iter().map(|picture| {
            let (start, len) = picture.extent();
            let placed = |(old, placed): &(_, bool)| *placed && Arc::ptr_eq(old, picture);
            let placed = before.iter().any(placed) && !vram.dirty.touch(start, len);
            (picture.clone(), placed)
        }));
        vram.dirty = Pages::NONE;
    }

    /// Put the pictures in place that `read` needs.
    fn place(&mut self, read: &Pages) {
        let needed = self.held.iter().position(|(picture, placed)| {
            let (start, len) = picture.extent();
            !placed && read.touch(start, len)
        });
        // Later ones may be on top of it.
        for (picture, placed) in self.held.iter_mut().skip(needed.unwrap_or(usize::MAX)) {
            let (start, len) = picture.extent();
            picture.apply(&mut self.bytes);
            self.stale.cover(start, len);
            *placed = true;
        }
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
        self.place(read);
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
    use retroflux_dc_gpu::Later;

    fn uploads(mirror: &mut Mirror) -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        mirror.refresh(&Pages::ALL, |at, bytes| runs.push((at, bytes.len())));
        runs
    }

    #[test]
    fn pictures_that_are_done_with_do_not_pile_up() {
        let mut vram = Vram::default();
        let device = Arc::new(());
        for i in 0..100 {
            // Nobody asks for an allocation, as when there is one to spare.
            let rows = Arc::clone(&device);
            let words = Later::new(move || {
                let _rows = rows;
                vec![[0; 4]; 320]
            });
            vram.hold(PackedCommit::later(i % 2 * 1280, 1280, 320, 320, words));
            if i % 10 == 0 {
                vram.hold(PackedCommit::new(0x10_0000, 1280, 320, vec![[0; 4]; 320]));
                vram.put_oldest(1);
            }
            assert!(vram.spent.len() <= MOST_HELD);
            // Those that nobody looked at have no allocation to keep them for.
            assert!(Arc::strong_count(&device) <= 1 + MOST_HELD);
        }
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
        assert!(mirror.bytes[..] == vram[..]);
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
        assert!(a.bytes[..] == vram[..]);

        let mut copy = vram.clone();
        copy.put(PAGE, 4, 2);
        a.update(&mut copy);
        assert!(a.bytes[..] == copy[..]);
        a.update(&mut vram);
        assert!(a.bytes[..] == vram[..]);

        vram[SIZE - 1] = 3;
        a.update(&mut vram);
        assert!(a.bytes[..] == vram[..]);
    }

    /// A picture of `rows` rows in which every longword is `fill`.
    fn picture(
        start: usize,
        pitch: usize,
        row_words: usize,
        rows: usize,
        fill: u32,
    ) -> PackedCommit {
        let words = vec![fill.to_le_bytes(); row_words * rows];
        PackedCommit::new(start, pitch, row_words, words)
    }

    #[test]
    fn nobody_can_tell_that_a_picture_is_not_in_memory_yet() {
        let mut random = 1u32;
        let mut below = |n: usize| {
            random = random.wrapping_mul(0x915f_77f5).wrapping_add(12345);
            (random >> 8) as usize % n
        };
        // Few enough places that everything overlaps everything at times, also
        // across the end of either bank.
        let starts = [0, 0x40, 0x1000, 0x3f_f000, 0x40_0000, 0x7f_f800];
        let mut vram = Vram::default();
        let mut plain = vec![0u8; SIZE];
        let mut mirror = Mirror::default();
        let mut gpu = vec![0u8; SIZE];
        let mut longest = 0;
        for step in 0..3000 {
            let fill = step as u32 * 0x0101 + 1;
            let near = narrow((starts[below(6)] + below(0x3000)) & 0x7f_fffc);
            match below(8) {
                0..=2 => {
                    let pitch = [0x40, 0x100][below(2)];
                    let (start, rows) = (starts[below(6)], 1 + below(60));
                    let row_words = [4, 16][below(2)];
                    picture(start, pitch, row_words, rows, fill).apply(&mut plain);
                    vram.hold(picture(start, pitch, row_words, rows, fill));
                    longest = longest.max(vram.held.len());
                }
                3 => {
                    if vram.holds(near) {
                        vram.put_held();
                    }
                    vram.put(near, 4, fill);
                    plain[near..near + 4].copy_from_slice(&fill.to_le_bytes());
                }
                4 => {
                    let len = [1, 4, 32, 5000][below(4)].min(SIZE - near);
                    vram.written(near, len)[near..near + len].fill(fill as u8);
                    plain[near..near + len].fill(fill as u8);
                }
                5 => {
                    let addr = starts[below(6)] + below(0x3000);
                    assert_eq!(vram.word(addr), plain.word(addr), "{step}: {addr:x}");
                }
                6 if step % 9 == 0 => assert!(vram[..] == plain[..], "{step}"),
                _ => {
                    mirror.update(&mut vram);
                    let addr = starts[below(6)] + below(0x3000);
                    assert_eq!(mirror.word(addr), plain.word(addr), "{step}: {addr:x}");
                    let mut read = Pages::NONE;
                    for _ in 0..below(4) {
                        read.cover(near + below(8) * PAGE, 2 * PAGE);
                    }
                    mirror.refresh(&read, |at, bytes| {
                        gpu[at..at + bytes.len()].copy_from_slice(bytes);
                    });
                    for run in read.runs(0) {
                        assert!(gpu[run.clone()] == plain[run], "{step}");
                    }
                }
            }
        }
        assert_eq!(longest, MOST_HELD);
        assert!(vram.clone()[..] == plain[..]);
        assert!(vram[..] == plain[..]);
    }

    /// Many games have their textures begin right behind the last picture.
    #[test]
    fn what_begins_where_a_picture_ends_does_not_need_it() {
        for bank in [0, 0x40_0000] {
            let mut vram = Vram::default();
            let mut mirror = Mirror::default();
            // Two pages of the narrow bus, so four of the wide one.
            vram.hold(picture(bank + 2 * PAGE, 128, 32, 64, 1));
            mirror.update(&mut vram);
            for (page, needs) in [(3, false), (4, true), (7, true), (8, false)] {
                let mut mirror = Mirror {
                    held: mirror.held.clone(),
                    bytes: mirror.bytes.clone(),
                    ..Mirror::default()
                };
                let mut read = Pages::default();
                read.cover(page * PAGE, PAGE);
                mirror.place(&read);
                assert_eq!(mirror.held[0].1, needs, "{bank:x} {page}");
            }
        }
    }

    #[test]
    fn a_picture_that_the_next_one_covers_never_goes_to_memory() {
        let mut vram = Vram::default();
        let mut mirror = Mirror::default();
        mirror.update(&mut vram);
        uploads(&mut mirror);
        for fill in 1..10 {
            for start in [0, 0x20_0000] {
                vram.hold(picture(start, 1280, 320, 480, fill));
                mirror.update(&mut vram);
                assert!(vram.dirty.is_empty());
            }
        }
        assert!(vram.bytes.iter().all(|&b| b == 0));
        // Its memory serves again as soon as the renderer moves on.
        assert!(vram.spare().is_some());
        // Something else in the same pages but not in the picture.
        vram.written(narrow(0x40_0000), 1)[4] = 1;
        assert_eq!(vram.held.len(), 2);
    }
}
