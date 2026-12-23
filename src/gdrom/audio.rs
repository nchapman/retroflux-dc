//! CD-DA transport and synthesized subchannel Q.
mod state;

use super::{DSC, Drive, PAUSE, PLAY, STANDBY, fad};
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
enum Playback {
    Playing = 0x11,
    Paused = 0x12,
    Ended = 0x13,
    #[default]
    None = 0x15,
}
#[derive(Clone, Default)]
pub(super) struct Audio {
    state: Playback,
    start: u32,
    current: u32,
    end: u32,
    repeats: u8,
}
impl Audio {
    pub fn stop(&mut self) {
        self.state = Playback::None;
    }
}
fn bcd(n: u32) -> u8 {
    (((n / 10) << 4) | (n % 10)) as u8
}
fn msf(fad: u32) -> [u8; 3] {
    [bcd(fad / 4500), bcd(fad / 75 % 60), bcd(fad % 75)]
}
fn crc(bytes: &[u8]) -> u16 {
    let mut value = 0u16;
    for &b in bytes {
        value ^= u16::from(b) << 8;
        for _ in 0..8 {
            value = if value & 0x8000 != 0 {
                value << 1 ^ 0x1021
            } else {
                value << 1
            };
        }
    }
    !value
}
impl Drive {
    pub(super) fn audio_command(&mut self, p: [u8; 12]) {
        let param = p[1] & 7;
        if p[0] == 0x21 {
            self.unit = PAUSE;
            if self.audio.state == Playback::Playing {
                self.audio.state = Playback::Paused;
            }
        }
        match (p[0], param) {
            (0x20 | 0x21, 1 | 2) => {
                let start = fad(&p[2..], param == 2);
                self.audio.start = start;
                self.audio.current = start;
                self.status |= DSC;
                if p[0] == 0x20 {
                    let end = fad(&p[8..], param == 2);
                    self.audio.end = if end == 0 {
                        self.media().map_or(0, |d| d.lead_out)
                    } else {
                        end
                    };
                    self.audio.repeats = p[6] & 15;
                    self.audio.state = Playback::Playing;
                    self.unit = PLAY;
                }
            }
            (0x20, 7) => {
                if self.audio.state == Playback::Paused {
                    if self.audio.current > self.audio.end {
                        self.audio.state = Playback::Ended;
                        self.unit = STANDBY;
                    } else {
                        self.audio.state = Playback::Playing;
                        self.unit = PLAY;
                    }
                }
            }
            (0x21, 3) => {
                self.audio.stop();
                self.audio.start = 150;
                self.audio.current = 150;
                self.unit = STANDBY;
                self.status |= DSC;
            }
            (0x21, 4) => {}
            _ => {
                self.fail(5, 0x24);
                return;
            }
        }
        self.finish();
    }
    /// One sector per 588 stereo frames at 44.1 kHz, interleaved left/right.
    pub(crate) fn cdda_sector(&mut self, samples: &mut [i16; 1176]) {
        samples.fill(0);
        if self.audio.state != Playback::Playing {
            return;
        }
        let mut raw = [0; 2352];
        let address = self.audio.current;
        if let Some(media) = self.media()
            && address < media.lead_out
        {
            if media.sector(address, &mut raw).is_err() {
                raw.fill(0);
            }
            for (sample, pair) in samples.iter_mut().zip(raw.as_chunks::<2>().0) {
                *sample = i16::from_le_bytes(*pair);
            }
            self.audio.current += 1;
            if self.audio.current < self.audio.end {
                return;
            }
            if self.audio.repeats != 0 {
                if self.audio.repeats != 15 {
                    self.audio.repeats -= 1;
                }
                self.audio.current = self.audio.start;
                return;
            }
        } else {
            self.audio.current = address.saturating_sub(1);
        }
        self.audio.state = Playback::Ended;
        self.unit = PAUSE;
    }
    fn location(&self) -> (u32, u8, u8, u32) {
        let address = if matches!(self.audio.state, Playback::Playing | Playback::Paused) {
            self.audio.current
        } else {
            self.next_fad.wrapping_sub(1)
        };
        match self.media().and_then(|disc| disc.track(address)) {
            Some(t) => (
                address,
                t.number,
                t.ctrl << 4 | u8::from(!t.is_data()),
                address - t.start_fad,
            ),
            None => (address, 0xaa, 0, 0),
        }
    }
    pub(super) fn position(&self) -> [u8; 10] {
        let (address, n, control, _) = self.location();
        let [_, a, b, c] = address.to_be_bytes();
        [
            self.unit,
            self.disc_type() & 0xf0 | self.audio.repeats,
            control,
            n,
            1,
            a,
            b,
            c,
            0,
            0,
        ]
    }
    pub(crate) fn subcode(&self, format: u8) -> [u8; 100] {
        let mut result = [0; 100];
        result[1] = self.audio.state as u8;
        let (address, n, control, elapsed) = self.location();
        match format {
            0 => {
                result[3] = 100;
                let mut q = [0; 12];
                q[0] = control;
                q[1] = bcd(u32::from(n));
                q[2] = 1;
                q[3..6].copy_from_slice(&msf(elapsed));
                q[7..10].copy_from_slice(&msf(address));
                let checksum = crc(&q[..10]);
                q[10..].copy_from_slice(&checksum.to_be_bytes());
                for (i, byte) in result[4..].iter_mut().enumerate() {
                    *byte = ((q[i / 8] >> (7 - i % 8)) & 1) << 6;
                }
            }
            2 => {
                result[3] = 24;
                result[4] = 2;
                result[9..22].fill(b'0');
            }
            _ => {
                result[3] = 14;
                result[4] = control;
                result[5] = n;
                result[6] = 1;
                result[7..10].copy_from_slice(&elapsed.to_be_bytes()[1..]);
                result[11..14].copy_from_slice(&address.to_be_bytes()[1..]);
            }
        }
        result
    }
}
