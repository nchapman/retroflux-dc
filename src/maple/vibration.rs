//! Guest-visible Puru Puru Pack at A2. See docs/maple.md for source notes.
use super::{ACK, DATA, RETRY, UNKNOWN_COMMAND};

pub(super) const FUNCTION: u32 = 1 << 16;

#[derive(Clone)]
pub(super) struct Pack {
    auto_stop: u8,
    condition: u32,
    remaining: u64,
}

const CYCLES_PER_MS: u64 = 200_000;
crate::snapshot::record!(Pack { auto_stop, condition, remaining }
    check |p| p.remaining <= 64_000 * CYCLES_PER_MS => crate::snapshot::invalid("vibration duration")
);

impl Default for Pack {
    fn default() -> Self {
        Self {
            auto_stop: 19,
            condition: 0,
            remaining: 0,
        }
    }
}

impl super::Maple {
    pub(crate) fn advance_motor(&mut self, cycles: u32) {
        self.pack.remaining = self.pack.remaining.saturating_sub(u64::from(cycles));
    }

    pub(crate) fn rumble(&self) -> u16 {
        self.pack.strength()
    }
}

impl Pack {
    fn motor(&self) -> (u32, u32, u32, u32) {
        let pos = self.condition >> 8 & 7;
        let neg = self.condition >> 12 & 7;
        let frequency = self.condition >> 16 & 255;
        let steps = if self.condition & 0x8800 != 0 {
            (self.condition >> 24) * pos.max(neg)
        } else {
            0
        };
        (pos, neg, frequency, steps)
    }

    fn duration_ms(&self) -> u64 {
        let (_, _, frequency, steps) = self.motor();
        let stop = (u32::from(self.auto_stop) + 1) * 250;
        let duration = if frequency == 0 || (self.condition & 1 != 0 && steps == 0) {
            stop
        } else {
            stop.min(1000 * steps.max(1) / frequency)
        };
        u64::from(duration)
    }

    fn strength(&self) -> u16 {
        if self.remaining == 0 {
            return 0;
        }
        let (pos, neg, frequency, steps) = self.motor();
        let power = ((pos + neg) as f32 / 7.).min(1.);
        let mut strength = power * 65535.;
        // libretro scales only positive inclinations by the remaining time.
        if steps != 0 && frequency != 0 && self.condition & 0x8000 == 0 {
            let ms = self.remaining.div_ceil(CYCLES_PER_MS);
            strength *= ms as f32 * frequency as f32 / (1000 * steps) as f32;
        }
        strength as u16
    }

    pub(super) fn command(&mut self, cmd: u8, payload: &[u8], out: &mut Vec<u8>) -> u8 {
        match cmd {
            3 | 4 => return ACK,
            9..=11 => {
                out.extend(FUNCTION.to_le_bytes());
                match cmd {
                    9 => out.extend(self.condition.to_le_bytes()),
                    10 => out.extend(0x3b07_e010u32.to_le_bytes()),
                    _ => {
                        out.extend(0u32.to_le_bytes());
                        out.extend([2, 0, self.auto_stop, 0]);
                    }
                }
                return DATA;
            }
            12 => {
                let Some(&time) = payload.get(10) else {
                    return RETRY;
                };
                self.auto_stop = time;
            }
            14 => {
                let Some(value) = payload.get(4..8) else {
                    return RETRY;
                };
                self.condition = u32::from_le_bytes(value.try_into().unwrap());
                self.remaining = self.duration_ms() * CYCLES_PER_MS;
            }
            _ => return UNKNOWN_COMMAND,
        }
        ACK
    }
}
