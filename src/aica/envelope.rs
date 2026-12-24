//! Independent amplitude and filter generators, both with Q16 fractional state.

use crate::snapshot::{Field, invalid, record};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Stage {
    Attack,
    Decay,
    Sustain,
    #[default]
    Release,
}

retroflux_state::state_tags!(Field, retroflux_state::Error, fn size, save, load;
    Stage { Attack = 0, Decay = 1, Sustain = 2, Release = 3 }
);

record!(Envelope { stage, attenuation }
    check |env| (0..=1023 << 16).contains(&env.attenuation) => invalid("AICA attenuation")
);
record!(Filter { stage, cutoff, history, residue }
    check |filter| (0..=8191 << 16).contains(&filter.cutoff)
        && filter.history.iter().all(|v| (-524288..524288).contains(v))
        && (0..1 << 30).contains(&filter.residue) => invalid("AICA filter state")
);

fn rate(r: &[u16], field: u16) -> usize {
    let krs = (r[0x14 / 2] >> 10) & 15;
    let pitch = r[0x18 / 2];
    let octave = ((pitch << 1) as i16) >> 12;
    let offset = if krs == 15 {
        0
    } else {
        2 * (krs as i16 + octave).max(0) as u16 + (pitch >> 9 & 1)
    };
    usize::from((2 * (field & 31) + offset).min(63))
}

// 44.1 samples per ms. Attack is a divisor chosen so the initial 640
// falls to 1 in the attack interval. Decay is a linear increment across
// the 1024-code range. Pre-quantized here so keying needs no host libm.
const ATTACK: [u32; 64] = [
    0, 0, 3623066098, 3086320419, 2683761160, 2147015482, 1789185030, 1520812190, 1341896964,
    1073524125, 894608899, 760422480, 670964867, 536778447, 447320834, 384700505, 339971699,
    268405609, 223676802, 192366638, 170002235, 134219190, 111854788, 98436146, 85017505, 67125983,
    58180223, 49234462, 42525143, 34026671, 28211929, 24633626, 21055324, 17029736, 13898724,
    12109575, 10767715, 8531283, 6742142, 5847574, 5400291, 4237361, 3566445, 3074445, 2716630,
    2135192, 1732673, 1553783, 1374899, 1106593, 927744, 838331, 748929, 614858, 525512, 449606,
    413904, 324735, 271339, 231390, 213679, 191598, 65536, 65536,
];
const LINEAR: [i32; 64] = [
    0, 0, 13, 15, 17, 21, 26, 30, 34, 43, 51, 60, 69, 86, 103, 120, 137, 171, 206, 242, 277, 346,
    411, 476, 543, 692, 845, 951, 1087, 1383, 1654, 1926, 2205, 2767, 3308, 3902, 4476, 5636, 6616,
    7609, 8951, 10870, 13834, 15528, 17903, 22379, 26697, 31056, 35389, 44757, 54348, 60870, 69170,
    84541, 108696, 126812, 138340, 179029, 214330, 249466, 281804, 353894, 422706, 490885,
];

#[derive(Clone, Copy)]
pub(super) struct Envelope {
    pub(super) stage: Stage,
    attenuation: i32,
}

impl Default for Envelope {
    fn default() -> Self {
        Self {
            stage: Stage::Release,
            attenuation: 1023 << 16,
        }
    }
}

impl Envelope {
    pub(super) fn level(&self) -> u16 {
        (self.attenuation >> 16) as u16
    }
    pub(super) fn attack(&mut self) {
        self.stage = Stage::Attack;
        self.attenuation = 640 << 16;
    }
    pub(super) fn tick(&mut self, r: &[u16]) -> bool {
        let rates = r[0x10 / 2];
        let release = r[0x14 / 2];
        match self.stage {
            Stage::Attack => {
                let divisor = ATTACK[rate(r, rates)];
                if divisor != 0 {
                    self.attenuation -=
                        ((i64::from(self.attenuation) << 16) / i64::from(divisor)) as i32 + 1;
                    if self.attenuation < 65536 {
                        self.attenuation = 0;
                        if release & 0x4000 == 0 {
                            self.stage = Stage::Decay;
                        }
                    }
                }
            }
            Stage::Decay => {
                self.attenuation += LINEAR[rate(r, rates >> 6)];
                if self.level() >= release & 0x3e0 {
                    self.stage = Stage::Sustain;
                }
            }
            Stage::Sustain => {
                self.attenuation += LINEAR[rate(r, rates >> 11)];
                if self.level() >= 1023 {
                    *self = Self::default();
                }
            }
            Stage::Release => {
                self.attenuation += LINEAR[rate(r, release)];
                return self.level() >= 1023;
            }
        }
        false
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Filter {
    stage: Stage,
    cutoff: i32,
    history: [i64; 2],
    residue: i64,
}

fn target(r: &[u16], i: usize) -> i32 {
    i32::from(r[0x2c / 2 + 2 * i] & 8191) << 16
}

fn bypass(r: &[u16]) -> bool {
    let config = r[0x28 / 2];
    config & 32 != 0 || (config & 31 == 4 && (0..5).all(|i| target(r, i) >= 0x1ff8 << 16))
}

impl Filter {
    pub(super) fn attack(&mut self, r: &[u16]) {
        *self = Self {
            stage: Stage::Attack,
            cutoff: target(r, 0),
            ..Self::default()
        };
    }
    pub(super) fn release(&mut self) {
        self.stage = Stage::Release;
    }

    pub(super) fn tick(&mut self, r: &[u16]) {
        if bypass(r) {
            return;
        }
        let next = target(r, self.stage as usize + 1);
        if next == self.cutoff {
            self.stage = match self.stage {
                Stage::Attack => Stage::Decay,
                Stage::Decay => Stage::Sustain,
                s => s,
            };
        } else {
            let rates = r[0x40 / 2 + (self.stage as usize / 2) * 2];
            let field = if self.stage as usize & 1 == 0 {
                rates >> 8
            } else {
                rates
            };
            let speed = LINEAR[rate(r, field)];
            self.cutoff += (next - self.cutoff).clamp(-speed, speed);
        }
    }

    pub(super) fn apply(&mut self, input: i32, r: &[u16]) -> i32 {
        if bypass(r) {
            return input;
        }
        let resonance = i64::from(r[0x28 / 2] & 31);
        let q = match resonance {
            0..4 => 2048 - 512 * resonance,
            4..12 => -256 * (resonance - 4),
            12..20 => -2048 - 128 * (resonance - 12),
            _ => -3072 - 64 * (resonance - 20),
        };
        let exp = self.cutoff >> 25;
        let mant = 512 + i64::from(self.cutoff >> 16 & 511);
        let feed = ((mant << (2 * exp)) * ((mant - 1) / 8)) >> 17;
        let frequency = mant << (exp + 5);
        let damping = frequency + frequency * q / 4096;
        // Q30 second-order feedback. Retain the discarded fraction until
        // cutoff reaches its bottom octave, then shed any residual signal.
        let [last, older] = self.history;
        let mac = last * ((2 << 30) - damping - feed)
            - older * ((1 << 30) - damping)
            - feed * i64::from(input)
            + if exp == 0 { 0 } else { self.residue };
        self.residue = mac & ((1 << 30) - 1);
        let out = (mac >> 30).clamp(-524288, 524287);
        self.history = [out, last];
        out as i32
    }
}
