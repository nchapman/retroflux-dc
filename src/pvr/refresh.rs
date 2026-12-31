//! The refresh rate that the host is told. Reference: Flycast
//! 6c97987589022eb883dcdc02c02ed69f1c44d247, core/hw/pvr/spg.cpp
//! CalculateSync and shell/libretro/libretro.cpp setAVInfo.

use super::Pvr;
use crate::snapshot::{invalid, record};

/// The host hears of a new rate only when the size of the picture changes, or
/// when a PAL signal comes or goes.
#[derive(Clone)]
pub(super) struct Refresh {
    /// The scan timing changed, and its rate is still to be worked out.
    due: bool,
    /// Fields a second that the scan timing gives.
    rate: f64,
    /// The rate that the host was told.
    told: f64,
    size: Option<(usize, usize)>,
    pal: bool,
}

record!(Refresh { due, rate, told, size, pal }
    check |r| [r.rate, r.told].iter().all(|rate| *rate > 0. && *rate < 100.) => invalid("refresh rate"));

impl Default for Refresh {
    fn default() -> Self {
        let rate = divide(263 * (858 * 400 / 27), false);
        Self {
            due: false,
            rate,
            told: rate,
            size: None,
            pal: false,
        }
    }
}

/// Fields a second of this many cycles each.
fn divide(cycles: u32, toward_zero: bool) -> f64 {
    let (clock, cycles) = (200_000_000., f64::from(cycles));
    let rate: f64 = clock / cycles;
    if toward_zero && rate.mul_add(cycles, -clock) > 0. {
        rate.next_down()
    } else {
        rate
    }
}

impl Refresh {
    pub(super) fn retime(&mut self) {
        self.due = true;
    }

    /// A picture of this size is about to be drawn.
    pub(super) fn resize(&mut self, width: usize, height: usize) {
        let size = Some((width, height));
        if width >= 4 && height >= 4 && self.size != size {
            self.size = size;
            if (self.rate - self.told).abs() >= 1e-5 {
                self.told = self.rate;
            }
        }
    }
}

impl Pvr {
    /// Work out the rate if the scan timing changed. Flycast does so with the
    /// rounding mode that the guest's CPU is in.
    pub(crate) fn update_rate(&mut self, toward_zero: bool) {
        if !std::mem::take(&mut self.refresh.due) {
            return;
        }
        let lines = (self.read(0xd8) >> 16 & 1023) + 1;
        let rate = divide(lines * self.line_cycles(), toward_zero);
        if rate < 100. {
            self.refresh.rate = rate;
        }
    }

    /// Look for a PAL signal at the end of a field.
    pub(crate) fn check_signal(&mut self) {
        let pal = self.read(0xd0) >> 6 & 3 == 2;
        if std::mem::replace(&mut self.refresh.pal, pal) != pal {
            self.refresh.told = self.refresh.rate;
        }
    }

    pub(crate) fn refresh_rate(&self) -> f64 {
        self.refresh.told
    }
}
