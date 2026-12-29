//! The geometry of a pass, and what is known about all of it.
use super::{Material, Triangle};
use std::ops::Deref;

/// Triangles in the order they came. Reading them all takes long, since there
/// are more than fit in the CPU's caches, so this keeps count while they are
/// made.
#[derive(Clone, Default)]
pub(in crate::pvr) struct Triangles {
    all: Vec<Triangle>,
    /// Which of them each list has.
    lists: [Vec<u32>; 5],
    /// Every header that any has, without most repetitions.
    headers: Vec<Material>,
}

impl Triangles {
    #[inline]
    pub fn push(&mut self, t: Triangle) {
        if self.headers.last() != Some(&t.m) {
            self.headers.push(t.m);
        }
        self.lists[t.m.list as usize].push(self.all.len() as u32);
        self.all.push(t);
    }

    /// Which triangles are in this list.
    pub fn list(&self, list: usize) -> &[u32] {
        &self.lists[list]
    }

    /// Every header, in the order of their first triangles.
    pub fn headers(&self) -> &[Material] {
        &self.headers
    }

    pub fn clear(&mut self) {
        self.all.clear();
        self.headers.clear();
        for list in &mut self.lists {
            list.clear();
        }
    }

    pub fn capacity(&self) -> usize {
        self.all.capacity()
    }

    pub fn reserve(&mut self, more: usize) {
        self.all.reserve(more);
    }
}

impl Deref for Triangles {
    type Target = [Triangle];

    fn deref(&self) -> &[Triangle] {
        &self.all
    }
}

impl Extend<Triangle> for Triangles {
    fn extend<I: IntoIterator<Item = Triangle>>(&mut self, triangles: I) {
        for t in triangles {
            self.push(t);
        }
    }
}

impl From<Vec<Triangle>> for Triangles {
    fn from(all: Vec<Triangle>) -> Self {
        let mut triangles = Self::default();
        triangles.extend(all);
        triangles
    }
}
