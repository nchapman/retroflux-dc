//! Pictures whose pixels are made when somebody first looks at them.
use crate::gles::Rows;
use std::{
    ops::Deref,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

type Make<T> = Box<dyn FnOnce() -> T + Send>;

/// A value that may still have to be made. Whoever needs it first does that.
pub struct Later<T> {
    ready: OnceLock<T>,
    make: Mutex<Option<Make<T>>>,
}

impl<T> Later<T> {
    /// What this will return.
    pub fn new(make: impl FnOnce() -> T + Send + 'static) -> Self {
        Self {
            ready: OnceLock::new(),
            make: Mutex::new(Some(Box::new(make))),
        }
    }

    /// Whether it is there already.
    pub fn is_ready(&self) -> bool {
        self.ready.get().is_some()
    }

    /// The value, but only if it is there already.
    pub fn into_ready(self) -> Option<T> {
        self.ready.into_inner()
    }
}

impl<T> From<T> for Later<T> {
    fn from(value: T) -> Self {
        Self {
            ready: value.into(),
            make: Mutex::default(),
        }
    }
}

impl<T> Deref for Later<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.ready.get_or_init(|| {
            let make = self
                .make
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            make.expect("making this panicked before")()
        })
    }
}

/// What to show of some rows that are as wide as this.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct View {
    /// In pixels.
    pub width: usize,
    /// In pixels, at most as many as there are rows.
    pub height: usize,
    /// How far to move everything to the right and down.
    pub offset: [i32; 2],
    /// The part that is shown, before it moves: left, top, right and bottom,
    /// without the last two.
    pub clip: [u32; 4],
    /// What is there instead of the rest, as an 0xffRRGGBB word.
    pub border: u32,
}

impl View {
    fn of(&self, rows: &[u32]) -> Vec<u32> {
        let [right, down] = self.offset.map(|n| n as isize);
        let mut out = vec![self.border; self.width * self.height];
        let [x0, y0, x1, y1] = self.clip.map(|n| n as usize);
        // The columns to show, which have to stay inside after they have moved.
        let start = x0.max(right.min(0).unsigned_abs());
        let end = x1
            .min(self.width)
            .min(self.width.saturating_add_signed(-right));
        if start >= end {
            return out;
        }
        let first = start.strict_add_signed(right);
        for (y, to) in out.chunks_exact_mut(self.width).enumerate() {
            let Some(from) = y
                .checked_add_signed(-down)
                .filter(|y| (y0..y1.min(self.height)).contains(y))
            else {
                continue;
            };
            let from = &rows[from * self.width..][start..end];
            for (to, from) in to[first..].iter_mut().zip(from) {
                *to = from | 0xff00_0000;
            }
        }
        out
    }
}

/// Rows of 0xAARRGGBB words, top first, without gaps. Copies share them. They
/// may still be on the device, or not even drawn: looking at them waits for
/// that, but asking how many there are does not.
#[derive(Clone)]
pub struct Pixels(Arc<Inner>);

struct Inner {
    len: usize,
    words: Later<Vec<u32>>,
    /// Where a device has the rows that they come from, and what of those.
    device: Option<(Arc<Rows>, Option<View>)>,
}

impl Default for Pixels {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl From<Vec<u32>> for Pixels {
    fn from(words: Vec<u32>) -> Self {
        Self(Arc::new(Inner {
            len: words.len(),
            words: words.into(),
            device: None,
        }))
    }
}

impl Deref for Pixels {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        let words: &Vec<u32> = &self.0.words;
        debug_assert_eq!(words.len(), self.0.len);
        words
    }
}

impl Pixels {
    /// All of a device's rows.
    pub(crate) fn on_device(rows: Arc<Rows>) -> Self {
        let source = Arc::clone(&rows);
        Self(Arc::new(Inner {
            len: rows.len(),
            words: Later::new(move || source.read()),
            device: Some((rows, None)),
        }))
    }

    /// How many there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether looking at them takes no time.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.0.words.is_ready()
    }

    /// Pixels to change, which are copied only if someone else has them too.
    #[must_use]
    pub fn into_vec(self) -> Vec<u32> {
        match Arc::try_unwrap(self.0) {
            Ok(inner) => {
                let _: &Vec<u32> = &inner.words;
                inner.words.into_ready().expect("just looked at")
            }
            Err(shared) => shared.words.clone(),
        }
    }

    /// What `change` makes of them, which must be `len` pixels. It waits until
    /// someone looks if these are not there yet.
    #[must_use]
    pub fn map(
        self,
        len: usize,
        change: impl FnOnce(Vec<u32>) -> Vec<u32> + Send + 'static,
    ) -> Self {
        if self.is_ready() {
            let words = change(self.into_vec());
            assert_eq!(words.len(), len);
            return words.into();
        }
        Self(Arc::new(Inner {
            len,
            words: Later::new(move || change(self.into_vec())),
            device: None,
        }))
    }

    /// A picture to show, opaque. A device that has the rows can do so without
    /// anyone looking at them.
    ///
    /// # Panics
    /// If they are not whole rows, or fewer than the view needs.
    #[must_use]
    pub fn show(&self, view: View) -> Self {
        let len = view.width * view.height;
        assert!(len <= self.len() && self.len().is_multiple_of(view.width));
        if self.is_ready() {
            return view.of(self).into();
        }
        let device = match &self.0.device {
            Some((rows, None)) => Some((Arc::clone(rows), Some(view))),
            _ => None,
        };
        let from = self.clone();
        Self(Arc::new(Inner {
            len,
            words: Later::new(move || view.of(&from)),
            device,
        }))
    }

    /// The rows on a device that this is a view of.
    pub(crate) fn shown(&self) -> Option<(&Rows, View)> {
        let (rows, view) = self.0.device.as_ref()?;
        Some((rows, (*view)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The same pixels, not made yet, and how often that has happened.
    fn later(words: Vec<u32>) -> (Pixels, Arc<AtomicUsize>) {
        let made = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&made);
        let pixels = Pixels(Arc::new(Inner {
            len: words.len(),
            words: Later::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
                words
            }),
            device: None,
        }));
        (pixels, made)
    }

    #[test]
    fn a_view_moves_the_picture_and_fills_what_that_uncovers() {
        let rows: Vec<u32> = (1..=12).collect();
        let clipped = |offset, clip| {
            let view = View {
                width: 3,
                height: 3,
                offset,
                clip,
                border: 0xff00_0000,
            };
            let ready = Pixels::from(rows.clone()).show(view);
            let (pixels, _) = later(rows.clone());
            assert_eq!(*pixels.show(view), *ready);
            assert!(ready.iter().all(|c| c >> 24 == 255));
            ready.iter().map(|c| c & 0xff).collect::<Vec<_>>()
        };
        let view = |offset| clipped(offset, [0, 0, 3, 3]);
        assert_eq!(view([0, 0]), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(view([1, 0]), [0, 1, 2, 0, 4, 5, 0, 7, 8]);
        assert_eq!(view([-1, 1]), [0, 0, 0, 2, 3, 0, 5, 6, 0]);
        assert_eq!(view([0, -2]), [7, 8, 9, 0, 0, 0, 0, 0, 0]);
        for far in [3, 4, -3, -4] {
            assert_eq!(view([far, 0]), [0; 9]);
            assert_eq!(view([0, far]), [0; 9]);
        }
        let corner = [1, 1, 9, 9];
        assert_eq!(clipped([0, 0], corner), [0, 0, 0, 0, 5, 6, 0, 8, 9]);
        assert_eq!(clipped([-1, 0], corner), [0, 0, 0, 5, 6, 0, 8, 9, 0]);
        assert_eq!(clipped([1, -1], corner), [0, 0, 5, 0, 0, 8, 0, 0, 0]);
        for none in [[0; 4], [2, 0, 1, 3], [0, 3, 3, 3], [4, 0, 9, 3]] {
            assert_eq!(clipped([0, 0], none), [0; 9]);
        }
    }

    #[test]
    fn nothing_is_made_before_someone_looks_and_then_only_once() {
        let (pixels, made) = later(vec![1, 2, 3, 4]);
        let double = |v: Vec<u32>| v.iter().map(|n| n * 2).collect();
        let doubled = pixels.clone().map(4, double);
        assert_eq!((pixels.len(), doubled.len()), (4, 4));
        assert_eq!(made.load(Ordering::Relaxed), 0);
        assert_eq!(*doubled, [2, 4, 6, 8]);
        assert_eq!(*pixels, [1, 2, 3, 4]);
        assert_eq!(*pixels.map(4, double), [2, 4, 6, 8]);
        assert_eq!(made.load(Ordering::Relaxed), 1);
    }
}
