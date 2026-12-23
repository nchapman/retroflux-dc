//! GD audio transport state as reported to BIOS callers. No PCM synthesis.
use super::{BASE, Disc, crc16};

#[derive(Clone, Copy, Default, PartialEq)]
#[repr(u8)]
enum State {
    Playing = 0x11,
    Paused = 0x12,
    Ended = 0x13,
    #[default]
    Stopped = 0x15,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Audio {
    state: State,
    first: u32,
    last: u32,
    fad: u32,
    repeats: u32,
    phase: u32,
}

fn entry(toc: &[u8; 408], slot: usize) -> u32 {
    u32::from_be_bytes(toc.as_chunks::<4>().0[slot]) & 0xffffff
}

fn track(disc: &impl Disc, number: u32, end: bool) -> u32 {
    if !(1..=99).contains(&number) {
        return 0;
    }
    let toc = disc.toc(number >= 3);
    let slot = number as usize - 1;
    if !end {
        return entry(&toc, slot);
    }
    let next = if slot == 98 || toc[4 * slot + 4] == 0xff {
        101
    } else {
        slot + 1
    };
    entry(&toc, next).saturating_sub(1)
}

fn location(disc: &impl Disc, fad: u32) -> (u8, u8, u32) {
    let toc = disc.toc(fad >= BASE);
    if fad < entry(&toc, 101) {
        for slot in (0..99).rev() {
            let start = entry(&toc, slot);
            if toc[slot * 4] != 0xff && fad >= start {
                // The TOC forces ADR=1, but CHD/GDI data tracks have ADR=0 in Q.
                let control = toc[slot * 4] & 0xf0;
                return (
                    slot as u8 + 1,
                    control | u8::from(control & 0x40 == 0),
                    fad - start,
                );
            }
        }
    }
    (0xaa, 0, 0)
}

fn bcd(n: u32) -> u8 {
    ((n / 10) * 16 + n % 10) as u8
}
fn msf(fad: u32) -> [u8; 3] {
    [bcd(fad / 4500), bcd(fad / 75 % 60), bcd(fad % 75)]
}

retroflux_state::state_tags!(crate::snapshot::Field,retroflux_state::Error,fn size, save,load;
 State {Playing=0x11,Paused=0x12,Ended=0x13,Stopped=0x15});
crate::snapshot::record!(Audio {
    state,
    first,
    last,
    fad,
    repeats,
    phase
});

impl Audio {
    pub(super) fn playing(&self) -> bool {
        self.state == State::Playing
    }
    pub(super) fn stop(&mut self) {
        self.state = State::Stopped;
    }
    pub(super) fn position(&self, data: u32) -> u32 {
        match self.state {
            State::Playing | State::Paused => self.fad,
            _ => data,
        }
    }
    pub(super) fn command(&mut self, code: u32, [a, b, repeats, _]: [u32; 4], disc: &impl Disc) {
        match code {
            0x14 | 0x15 => {
                (self.first, self.last) = if code == 0x14 {
                    (track(disc, a, false), track(disc, b, true))
                } else {
                    (a & 0xffffff, b & 0xffffff)
                };
                self.repeats = repeats;
                self.fad = self.first;
                self.phase = 0;
                self.state = State::Playing;
            }
            0x16 if self.playing() => self.state = State::Paused,
            0x17 if self.state == State::Paused => self.state = State::Playing,
            0x1b => {
                self.fad = a & 0xffffff;
                self.first = self.fad;
                self.state = State::Paused;
            }
            0x21 => self.stop(),
            _ => (),
        }
    }
    pub(super) fn advance(&mut self, cycles: u32) {
        if !self.playing() {
            return;
        }
        let ticks = u64::from(self.phase) + 75 * u64::from(cycles);
        self.phase = (ticks % 200_000_000) as u32;
        for _ in 0..ticks / 200_000_000 {
            self.fad += 1;
            if self.fad >= self.last {
                if self.repeats == 0 {
                    self.state = State::Ended;
                    break;
                }
                if self.repeats != 15 {
                    self.repeats -= 1;
                }
                self.fad = self.first;
            }
        }
    }
    pub(super) fn status(&self, disc: &impl Disc, data: u32) -> [u32; 4] {
        let fad = self.position(data);
        let (number, ctrl, _) = location(disc, fad);
        let state = if self.playing() { 3 } else { 1 };
        [
            self.repeats << 8 | state,
            number.into(),
            u32::from(ctrl.rotate_left(4)) << 24 | (fad & 0xffffff),
            1,
        ]
    }
    pub(super) fn subcode(&self, disc: &impl Disc, data: u32, format: u32) -> [u8; 100] {
        let mut out = [0; 100];
        out[1] = self.state as u8;
        let fad = self.position(data);
        let (number, ctrl, elapsed) = location(disc, fad);
        match format {
            0 => {
                out[3] = 100;
                let mut q = [0; 12];
                q[..3].copy_from_slice(&[ctrl, bcd(number.into()), 1]);
                q[3..6].copy_from_slice(&msf(elapsed));
                q[7..10].copy_from_slice(&msf(fad));
                let crc = crc16(0, &q[..10]);
                q[10..].copy_from_slice(&crc.to_be_bytes());
                for (byte, bits) in q.into_iter().zip(out[4..].as_chunks_mut::<8>().0) {
                    for (i, bit) in bits.iter_mut().enumerate() {
                        if byte & (128 >> i) != 0 {
                            *bit = 0x40;
                        }
                    }
                }
            }
            2 => {
                out[3] = 24;
                out[4] = 2;
                out[9..22].fill(b'0');
            }
            _ => {
                out[3..7].copy_from_slice(&[14, ctrl, number, 1]);
                out[7..10].copy_from_slice(&elapsed.to_be_bytes()[1..]);
                out[11..14].copy_from_slice(&fad.to_be_bytes()[1..]);
            }
        }
        out
    }
}
