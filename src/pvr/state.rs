use super::{Pvr, framebuffer::MOST_PACKED};
use crate::snapshot::{Field, invalid};
use retroflux_state::{Reader, Result, Writer};

// Only for fixed-width elements. Check both the device limit and presence of
// the complete payload before reserving any space, even for truncated states.
pub(super) fn save_vec<T: Field>(items: &[T], w: &mut Writer<'_>) -> Result<()> {
    w.write(&u32::try_from(items.len()).map_err(|_| invalid("PVR vector length"))?)?;
    T::save_slice(items, w)
}

pub(super) fn load_vec<T: Field + Default>(
    items: &mut Vec<T>,
    lengths: std::ops::RangeInclusive<usize>,
    r: &mut Reader<'_>,
) -> Result<()> {
    let count = r.read::<u32>()? as usize;
    if !lengths.contains(&count) {
        return Err(invalid("PVR vector length"));
    }
    r.section("PVR vector", count * T::default().size(), |r| {
        items.clear();
        items
            .try_reserve_exact(count)
            .map_err(|_| invalid("PVR vector allocation"))?;
        items.resize_with(count, T::default);
        T::load_slice(items, r)
    })
}

impl Field for Pvr {
    fn size(&self) -> usize {
        self.regs.size()
            + self.line.size()
            + self.phase.size()
            + self.deferred.size()
            + self.callback.size()
            + self.display.size()
            + self.refresh.size()
            + self.remaining.size()
            + self.pending.size()
            + self.ta.size()
            + self.yuv_ready.size()
            + 4
            + self.packed_textures.len() * 4
            + 4
            + self.yuv.len()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let Self {
            regs,
            line,
            phase,
            deferred,
            callback,
            display,
            refresh,
            remaining,
            #[cfg(feature = "timing-controls")]
                render_clock: _,
            pending,
            copies_screens: _, // Belongs to the host.
            packed_textures,
            queue: _, // A field always joins its render before returning.
            ta,
            yuv_ready,
            yuv,
        } = self;
        regs.save(w)?;
        line.save(w)?;
        phase.save(w)?;
        deferred.save(w)?;
        callback.save(w)?;
        display.save(w)?;
        refresh.save(w)?;
        remaining.save(w)?;
        pending.save(w)?;
        save_vec(packed_textures, w)?;
        ta.save(w)?;
        yuv_ready.save(w)?;
        save_vec(yuv, w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.regs.load(r)?;
        if self.read(0) != 0x17fd11db
            || self.read(4) != 17
            || self.read(8) != 7
            || self.read(0x14) != 0
            || self.read(0x144) != 0
            || (self.read(0x50) | self.read(0x54)) & !0xfffffc != 0
            || (self.read(0x60) | self.read(0x64)) & !0x1fffffc != 0
            || self.read(0xc8) & !0x3ff33ff != 0
            || self.read(0x148) & !0xfffff8 != 0
        {
            return Err(invalid("PVR register value"));
        }
        self.line.load(r)?;
        self.phase.load(r)?;
        self.deferred.load(r)?;
        self.callback.load(r)?;
        self.display.load(r)?;
        self.refresh.load(r)?;
        self.remaining.load(r)?;
        let total = (self.read(0xd8) >> 16 & 1023) + 1;
        if self.line >= total
            || self.callback > total - self.line
            || self.callback == 0
            || self.deferred > self.callback
            || (self.deferred == self.callback && self.phase != 0)
            || self.phase >= self.line_cycles()
        {
            return Err(invalid("PVR scan timing"));
        }
        self.forget_packed();
        self.pending.load(r)?;
        // STARTRENDER without a matching TA context still arms a short timer.
        let valid_timer = match self.pending {
            Some(_) => matches!(self.remaining, Some(0..=1_500_000)),
            None => self.remaining.is_none_or(|timer| timer <= 4096),
        };
        if !valid_timer {
            return Err(invalid("PVR render timer"));
        }
        load_vec(&mut self.packed_textures, 0..=MOST_PACKED, r)?;
        self.ta.load(r)?;
        self.yuv_ready.load(r)?;
        load_vec(&mut self.yuv, 0..=383, r)?;
        let config = self.read(0x14c);
        let total = ((config & 63) + 1) * (((config >> 8) & 63) + 1);
        let done = self.read(0x150);
        if done > total
            || (done == total && !self.yuv.is_empty())
            || ((!self.yuv_ready || config & (1 << 24) != 0) && (done != 0 || !self.yuv.is_empty()))
        {
            return Err(invalid("PVR YUV transfer"));
        }
        Ok(())
    }
}
