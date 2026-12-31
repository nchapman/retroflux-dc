//! Where things are in a picture.

/// Every pixel that something can touch, and perhaps more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    /// Left and top.
    pub low: [i32; 2],
    /// Right and bottom, which it still includes.
    pub high: [i32; 2],
}

impl Rect {
    /// What is between the lowest and highest position of any vertex. Those
    /// must be finite.
    pub fn around([left, top, right, bottom]: [f32; 4]) -> Self {
        // GPUs move vertices to a grid, and compute with limited precision.
        let slack = |at: f32| 1. / 16. + at.abs() * 1e-6;
        // Pixels count if their center is inside. The casts saturate.
        Self {
            low: [left, top].map(|at| (at - 0.5 - slack(at)).ceil() as i32),
            high: [right, bottom].map(|at| (at - 0.5 + slack(at)).floor() as i32),
        }
    }

    pub fn cover(&mut self, other: Self) {
        for axis in 0..2 {
            self.low[axis] = self.low[axis].min(other.low[axis]);
            self.high[axis] = self.high[axis].max(other.high[axis]);
        }
    }

    pub fn meets(self, other: Self) -> bool {
        // Either may have no pixels at all.
        (0..2).all(|axis| {
            self.low[axis].max(other.low[axis]) <= self.high[axis].min(other.high[axis])
        })
    }
}
