//! A slot keeps its two decoded endpoints across register writes. The
//! fractional sample position advances only after the current mix.
use super::envelope::{Envelope, Filter, Stage};
use crate::snapshot::{invalid, record};
use std::sync::LazyLock;

// A gain octave spans sixteen attenuation codes. All powers of two can
// share one octave of Q15 values because the chip truncates down.
pub(super) fn gain(attenuation: u16) -> i64 {
    const OCTAVE: [i64; 16] = [
        32768, 31378, 30048, 28774, 27554, 26386, 25267, 24196, 23170, 22188, 21247, 20346, 19483,
        18657, 17866, 17109,
    ];
    let code = attenuation.min(255);
    OCTAVE[(code & 15) as usize] >> (code >> 4)
}

pub(super) fn send(level: u16) -> u16 {
    match level & 15 {
        0 => 255,
        n => (15 - n) * 8,
    }
}

#[derive(Clone, Copy)]
struct Predictor {
    value: i32,
    width: i32,
}

impl Default for Predictor {
    fn default() -> Self {
        Self {
            value: 0,
            width: 127,
        }
    }
}

impl Predictor {
    fn decode(mut self, code: u8) -> Self {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::AicaAdpcmDecodes, 1);
        let magnitude = i32::from(code & 7);
        let delta = ((self.width * (2 * magnitude + 1)) >> 3).min(32767);
        self.value = (self.value + if code & 8 == 0 { delta } else { -delta }).clamp(-32768, 32767);
        let scale = match magnitude {
            4 => 307,
            5 => 409,
            6 => 512,
            7 => 614,
            _ => 230,
        };
        self.width = ((self.width * scale) >> 8).clamp(127, 24576);
        self
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Voice {
    active: bool,
    looped: bool,
    at: usize,
    fraction: i32,
    current: i32,
    next: i32,
    width: i32,
    restart: Option<Predictor>,
    noise: u32,
    envelope: Envelope,
    filter: Filter,
    lfo: Lfo,
}

record!(Predictor { value, width }
    check |p| i16::try_from(p.value).is_ok() && (127..=24576).contains(&p.width)
        => invalid("AICA ADPCM predictor")
);
record!(Lfo { phase, left }
    check |lfo| lfo.left <= Lfo::period(0) => invalid("AICA LFO counter")
);
record!(Voice {
    active, looped, at, fraction, current, next, width, restart, noise, envelope, filter, lfo
} check |v| u16::try_from(v.at).is_ok() && (0..1024).contains(&v.fraction)
    && i16::try_from(v.current).is_ok() && i16::try_from(v.next).is_ok()
    && ((!v.active && v.width == 0) || (127..=24576).contains(&v.width))
    => invalid("AICA voice state")
);

impl Voice {
    pub(super) fn key(&mut self, r: &[u16], wave: &[u8]) {
        if r[0] & 0x4000 == 0 {
            if self.envelope.stage != Stage::Release {
                self.envelope.stage = Stage::Release;
                self.filter.release();
            }
        } else if self.envelope.stage == Stage::Release {
            self.active = true;
            self.looped = false;
            self.at = 0;
            self.fraction = 0;
            self.current = 0;
            self.width = 127;
            self.restart = None;
            self.envelope.attack();
            self.filter.attack(r);
            self.fetch(r, wave, true);
        }
    }

    fn stop(&mut self) {
        self.active = false;
        self.at = 0;
        self.envelope = Envelope::default();
    }

    pub(super) fn monitor(&mut self, clear: bool) -> u16 {
        let flag = u16::from(self.looped) << 15;
        if clear {
            self.looped = false;
        }
        let volume = self.envelope.level();
        flag | (self.envelope.stage as u16) << 13 | if volume > 0x3bf { 0x1fff } else { volume }
    }

    pub(super) fn position(&self, r: &[u16]) -> u16 {
        let end = r[6];
        if end > r[4] && end > 3 {
            (self.at as u16).min(end - 3)
        } else {
            self.at as u16
        }
    }

    pub(super) fn lfo_write(&mut self, control: u16) {
        if control & 0x8000 != 0 {
            self.lfo.phase = 0;
        }
        self.lfo.left = Lfo::period(control);
    }

    /// Returns whether its key goes up by itself.
    pub(super) fn render(
        &mut self,
        r: &[u16],
        wave: &[u8],
        mix: &mut [i32; 2],
        inputs: &mut [i32; 16],
    ) -> bool {
        if !self.active {
            return false;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::AicaVoiceSteps, 1);
        let a = (self.current * (1024 - self.fraction)) >> 10;
        let b = (self.next * self.fraction) >> 10;
        let sample = i64::from(self.filter.apply((a + b) << 4, r));
        let level = if r[0x28 / 2] & 64 == 0 {
            (r[0x28 / 2] >> 8) + (self.envelope.level() >> 2) + self.lfo.amplitude(r[0x1c / 2])
        } else {
            0
        };
        let direct = r[0x24 / 2];
        let loud = level + send(direct >> 8);
        let side = usize::from(direct & 16 == 0);
        mix[side] += ((sample * gain(loud)) >> 19) as i32;
        mix[side ^ 1] += ((sample * gain(loud + send(!direct))) >> 19) as i32;
        let bus = r[0x20 / 2];
        inputs[(bus & 15) as usize] += ((sample * gain(level + send(bus >> 4))) >> 15) as i32;

        let releasing = self.envelope.stage == Stage::Release;
        if self.envelope.tick(r) {
            self.stop();
            return true;
        }
        let released = !releasing && self.envelope.stage == Stage::Release;
        self.filter.tick(r);
        self.advance(r, wave);
        self.lfo.tick(r[0x1c / 2]);
        released || !self.active
    }

    fn advance(&mut self, r: &[u16], wave: &[u8]) {
        let pitch = r[0x18 / 2];
        let octave = (pitch >> 11) & 15;
        let rate = 1024 + i32::from(pitch & 1023);
        let rate = if octave < 8 {
            rate << octave
        } else {
            rate >> (16 - octave)
        };
        self.fraction += (rate * self.lfo.pitch(r[0x1c / 2])) >> 10;
        let steps = self.fraction >> 10;
        self.fraction &= 1023;
        let start = usize::from(r[4]);
        let end = end_position(r);
        for n in 0..steps {
            self.at += 1;
            if self.at >= start && r[10] & 0x4000 != 0 && self.envelope.stage == Stage::Attack {
                self.envelope.stage = Stage::Decay;
            }
            if self.at >= end.max(start) {
                self.looped = true;
                if start > end || r[0] & 0x200 == 0 {
                    self.stop();
                    break;
                }
                self.at = start;
            }
            self.fetch(r, wave, n + 1 == steps);
        }
    }

    fn fetch(&mut self, r: &[u16], wave: &[u8], last: bool) {
        let format = (r[0] >> 7) & 3;
        if r[0] & 0x400 != 0 {
            if last {
                self.noise = random(self.noise);
                self.current = self.noise as i32 >> 16;
                self.noise = random(self.noise);
                self.next = self.noise as i32 >> 16;
            }
            return;
        }
        if !last && format < 2 {
            return;
        }
        let start = usize::from(r[4]);
        let end = end_position(r);
        let ahead = if self.at + 1 >= end && start < end {
            start
        } else {
            self.at + 1
        };
        let base = (usize::from(r[0] & 127) << 16) | usize::from(r[2]);
        let byte = |index: usize| wave[(base + index) & (wave.len() - 1)];
        match format {
            0 => {
                let pcm = |i: usize| {
                    let addr = ((base & !1) + 2 * i) & (wave.len() - 1);
                    i32::from(i16::from_le_bytes([wave[addr], wave[addr + 1]]))
                };
                self.current = pcm(self.at);
                self.next = pcm(ahead);
            }
            1 => {
                self.current = i32::from(byte(self.at) as i8) << 8;
                self.next = i32::from(byte(ahead) as i8) << 8;
            }
            _ => {
                let code = |i: usize| byte(i / 2) >> (4 * (i & 1)) & 15;
                let mut state = Predictor {
                    value: self.current,
                    width: self.width,
                };
                if self.at == start {
                    let saved = self.restart.get_or_insert(state);
                    if format == 2 {
                        state = *saved;
                    }
                }
                state = state.decode(code(self.at));
                self.current = state.value;
                self.width = state.width;
                if last {
                    if format == 2 && ahead == start {
                        state = self.restart.unwrap_or(state);
                    }
                    self.next = state.decode(code(ahead)).value;
                }
            }
        }
    }
}

fn end_position(r: &[u16]) -> usize {
    let end = usize::from(r[6]);
    if r[0] & 0x580 == 0x180 {
        end.next_multiple_of(4)
    } else {
        end
    }
}

fn random(seed: u32) -> u32 {
    seed.wrapping_mul(1103515245).wrapping_add(12345)
}

#[derive(Clone, Copy, Default)]
struct Lfo {
    phase: u8,
    left: u16,
}

impl Lfo {
    fn period(control: u16) -> u16 {
        if control & 0x318 == 0x318 {
            return 1;
        }
        let rate = control >> 10 & 31;
        ((128 >> (rate >> 2)) * (8 - (rate & 3))) - 4
    }
    fn tick(&mut self, control: u16) {
        if self.left == 0 {
            self.left = Self::period(control);
        }
        self.left -= 1;
        if self.left == 0 {
            self.phase = self.phase.wrapping_add(1);
        }
    }
    fn wave(&self, shape: u16) -> u8 {
        match shape & 3 {
            0 => self.phase,
            1 => {
                if self.phase < 128 {
                    0
                } else {
                    255
                }
            }
            2 => self.phase.min(!self.phase) * 2,
            _ => random(self.phase.into()) as u8,
        }
    }
    fn amplitude(&self, control: u16) -> u16 {
        u16::from(self.wave(control >> 3)) >> (8 - (control & 7))
    }
    fn pitch(&self, control: u16) -> i32 {
        static SCALES: LazyLock<[[i32; 256]; 8]> = LazyLock::new(|| {
            [0.0_f32, 3.61, 7.22, 14.44, 28.88, 57.75, 115.5, 231.0].map(|cents| {
                std::array::from_fn(|i| {
                    (1024.0 * (cents * (i as f32 - 128.0) / 153600.0).exp2()) as i32
                })
            })
        });
        let depth = usize::from(control >> 5 & 7);
        if depth == 0 {
            return 1024;
        }
        SCALES[depth][usize::from(self.wave(control >> 8))]
    }
}
