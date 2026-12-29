//! Fewer draws that make the same picture. Drivers for mobile GPUs take long
//! over each, and guests change their textures back and forth.

/// How many draws to compare each with, at most.
const PATIENCE: usize = 256;
const NONE: u32 = u32::MAX;

/// Every pixel that something can touch, and perhaps more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rect {
    /// Left and top.
    low: [i32; 2],
    /// Right and bottom, which it still includes.
    high: [i32; 2],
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

    fn meets(self, other: Self) -> bool {
        // Either may have no pixels at all.
        (0..2).all(|axis| {
            self.low[axis].max(other.low[axis]) <= self.high[axis].min(other.high[axis])
        })
    }
}

struct Group {
    first: u32,
    last: u32,
    all: Rect,
}

/// Put draws in groups, given where they are and whether two can be one. A draw
/// joins an earlier group if it shares no pixel with any draw that came after
/// that group began and is not in it. So every pixel sees the same draws in the
/// same order as before.
#[derive(Default)]
pub(super) struct Order {
    groups: Vec<Group>,
    /// The next draw of the same group.
    next: Vec<u32>,
}

impl Order {
    pub fn arrange(&mut self, places: &[Rect], same: impl Fn(usize, usize) -> bool) {
        self.groups.clear();
        self.next.clear();
        self.next.resize(places.len(), NONE);
        for (i, &place) in places.iter().enumerate() {
            let mut left = PATIENCE;
            let mut joined = None;
            for (at, group) in self.groups.iter().enumerate().rev() {
                if same(group.first as usize, i) {
                    joined = Some(at);
                    break;
                }
                left = left.saturating_sub(1);
                if left == 0
                    || group.all.meets(place) && {
                        let mut draws = chain(&self.next, group.first);
                        draws.any(|draw| {
                            left = left.saturating_sub(1);
                            left == 0 || places[draw].meets(place)
                        })
                    }
                {
                    break;
                }
            }
            let i = i as u32;
            if let Some(at) = joined {
                let group = &mut self.groups[at];
                self.next[group.last as usize] = i;
                group.last = i;
                group.all.cover(place);
            } else {
                self.groups.push(Group {
                    first: i,
                    last: i,
                    all: place,
                });
            }
        }
    }

    /// The draws of each group, in order.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = impl Iterator<Item = usize>> {
        let groups = self.groups.iter();
        groups.map(|group| chain(&self.next, group.first))
    }
}

fn chain(next: &[u32], first: u32) -> impl Iterator<Item = usize> {
    let after = |&draw: &u32| Some(next[draw as usize]).filter(|&draw| draw != NONE);
    std::iter::successors(Some(first), after).map(|n| n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrange(draws: &[(u32, Rect)]) -> Vec<Vec<usize>> {
        let places: Vec<_> = draws.iter().map(|draw| draw.1).collect();
        let mut order = Order::default();
        // What is left from before must not matter.
        order.arrange(&places[..places.len() / 2], |_, _| true);
        order.arrange(&places, |a, b| draws[a].0 == draws[b].0);
        order.groups().map(Iterator::collect).collect()
    }

    #[test]
    fn every_pixel_sees_the_same_draws_in_the_same_order() {
        let mut state = 1u32;
        let mut next = |below: u32| {
            state = state.wrapping_mul(0x9e37_79b9) ^ state >> 15 ^ 0x55;
            (state >> 8) % below
        };
        let mut joined = 0;
        for case in 0..400 {
            let largest = 1 + case % 9;
            let draws: Vec<_> = (0..60)
                .map(|_| {
                    let low = [next(16) as i32, next(16) as i32];
                    let high = low.map(|n| n + next(largest) as i32);
                    (next(1 + case % 7), Rect { low, high })
                })
                .collect();
            let groups = arrange(&draws);
            joined += draws.len() - groups.len();
            for group in &groups {
                assert!(group.iter().all(|&n| draws[n].0 == draws[group[0]].0));
            }
            let after: Vec<_> = groups.concat();
            let mut all = after.clone();
            all.sort_unstable();
            assert!(all.iter().copied().eq(0..draws.len()));
            for pixel in (0..24 * 24).map(|n| [n % 24, n / 24]) {
                let at = Rect {
                    low: pixel,
                    high: pixel,
                };
                let sees = |&n: &usize| draws[n].1.meets(at);
                let before = (0..draws.len()).filter(|n| sees(n));
                assert!(before.eq(after.iter().copied().filter(sees)), "{case}");
            }
        }
        assert!(joined > 5000, "{joined}");
    }

    #[test]
    fn neighbours_that_share_an_edge_do_not_meet_but_partial_pixels_do() {
        let left = Rect::around([0., 0., 10., 10.]);
        assert!(!left.meets(Rect::around([10., 0., 20., 10.])));
        assert!(!left.meets(Rect::around([0., 10., 10., 20.])));
        // This pixel's center is right on the edge, or as good as.
        for edge in [10.5, 10.49, 10.51] {
            let left = Rect::around([0., 0., edge, 10.]);
            assert!(left.meets(Rect::around([edge, 0., 20., 10.])));
        }
        // Between two centers there is nothing.
        let sliver = Rect::around([5.6, 0., 6.4, 10.]);
        assert!(!sliver.meets(left));
        // However far away it goes.
        let huge = Rect::around([-1e30, -1e30, 1e30, 1e30]);
        assert!(huge.meets(left));
    }
}
