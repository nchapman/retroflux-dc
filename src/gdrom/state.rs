use super::{Drive, NO_DISC, OPEN, PAUSE, PLAY, Phase, STANDBY};
use crate::snapshot::{Field, invalid};
use retroflux_state::{Reader, Result, Writer};

impl Field for Phase {
    fn size(&self) -> usize {
        match self {
            Self::Mode(offset) => 1 + offset.size(),
            _ => 1,
        }
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let tag: u8 = match self {
            Self::Idle => 0,
            Self::Packet => 1,
            Self::Mode(_) => 2,
            Self::Pio => 3,
            Self::Dma => 4,
        };
        w.write(&tag)?;
        if let Self::Mode(offset) = self {
            offset.save(w)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        *self = match r.read::<u8>()? {
            0 => Self::Idle,
            1 => Self::Packet,
            2 => {
                let mut offset = 0usize;
                offset.load(r)?;
                Self::Mode(offset)
            }
            3 => Self::Pio,
            4 => Self::Dma,
            _ => return Err(invalid("GD-ROM transfer phase")),
        };
        Ok(())
    }
}

impl Drive {
    // Check the mounted geometry even during spin-up. Never serialize handles,
    // paths, decompressor state or the shared read cache.
    fn geometry(&self) -> Option<(u8, u32)> {
        self.disc.as_ref().map(|disc| (disc.format, disc.lead_out))
    }

    fn valid_transfer(&self, len: usize) -> bool {
        if !matches!(self.width, 2048 | 2340 | 2352)
            || self.remaining > 0xff_ffff
            || self.next_fad > 2 * 0xff_ffff - self.remaining
            || self.spin_up > 200_000_000
            || (self.spin_up != 0 && self.disc.is_none())
            || !matches!(self.unit, 0 | PAUSE | STANDBY | PLAY | OPEN | NO_DISC)
            || self.select & !31 != 0xa0
            || self.reason > 3
        {
            return false;
        }
        match self.phase {
            // An odd-length PIO reply consumes a final padded word.
            Phase::Idle => self.pos <= len.next_multiple_of(2),
            Phase::Packet => {
                self.remaining == 0 && self.pos == 0 && len < 12 && len.is_multiple_of(2)
            }
            Phase::Mode(offset) => {
                self.remaining == 0
                    && offset < 10
                    && len <= 10 - offset
                    && self.pos < len
                    && self.pos.is_multiple_of(2)
            }
            Phase::Pio => {
                self.pos < len
                    && self.pos.is_multiple_of(2)
                    && (self.remaining == 0 || len == (65535 / self.width) * self.width)
            }
            // A bus transfer may end exactly at the next refill boundary.
            Phase::Dma => {
                len != 0
                    && len.is_multiple_of(self.width)
                    && len <= 16 * self.width
                    && (self.remaining == 0 || len == 16 * self.width)
                    && self.pos <= len
                    && (self.pos < len || self.remaining != 0)
            }
        }
    }
}

// Keep one exhaustive wire order for the fixed fields, with a device-specific
// length bound for the transfer FIFO rather than a global Vec<u8> codec.
macro_rules! drive_fields {
    ($($field:ident),+ $(,)?) => {
        impl Field for Drive {
            fn size(&self) -> usize {
                self.geometry().size() + 4 + self.buffer.len() $(+ self.$field.size())+
            }

            fn save(&self, w: &mut Writer<'_>) -> Result<()> {
                let Self { disc: _, buffer: _, $($field: _,)+ } = self;
                self.geometry().save(w)?;
                $(self.$field.save(w)?;)+
                w.write(&(self.buffer.len() as u32))?;
                w.bytes(&self.buffer)
            }

            fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
                let mut geometry: Option<(u8, u32)> = None;
                geometry.load(r)?;
                if geometry != self.geometry() {
                    return Err(invalid("GD-ROM media mismatch"));
                }
                $(self.$field.load(r)?;)+
                let len = r.read::<u32>()? as usize;
                if len > u16::MAX as usize {
                    return Err(invalid("GD-ROM transfer size"));
                }
                if !self.valid_transfer(len) {
                    return Err(invalid("GD-ROM transfer state"));
                }
                self.buffer = r.bytes(len)?.to_vec();
                Ok(())
            }
        }
    };
}

drive_fields!(
    spin_up, phase, status, unit, select, features, error, sense, reason, count, irq, mode, pos,
    next_fad, remaining, width, dma, audio,
);
