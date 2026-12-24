//! Dreamcast GD-ROM. Source-guided port of Flycast 6c97987 by flyinghead and
//! contributors (GPL v2); see docs/gdrom.md for sources, notices and interface.
mod audio;
mod dma;
mod media;
mod state;
#[cfg(test)]
pub(crate) mod tests;

use audio::Audio;
use dma::Dma;
use media::Disc;
pub(crate) use media::Track;
use std::{io, path::Path, sync::Arc};

const CHECK: u8 = 1;
const DRQ: u8 = 8;
const DSC: u8 = 16;
const READY: u8 = 64;
const BUSY: u8 = 128;
const PAUSE: u8 = 1;
const STANDBY: u8 = 2;
const PLAY: u8 = 3;
const OPEN: u8 = 6;
const NO_DISC: u8 = 7;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Packet,
    Mode(usize),
    Pio,
    Dma,
}

/// All guest state, including partially transferred words and timing, is private
/// to the checkpoint. Only immutable media and its host read cache are shared.
#[derive(Clone)]
pub(crate) struct Drive {
    disc: Option<Arc<Disc>>,
    spin_up: u32,
    phase: Phase,
    status: u8,
    unit: u8,
    select: u8,
    features: u8,
    error: u8,
    sense: [u8; 3],
    reason: u8,
    count: u16,
    irq: bool,
    mode: [u8; 32],
    // Keep the byte cursor separate: snapshots bound the FIFO length before loading it.
    buffer: Vec<u8>,
    pos: usize,
    next_fad: u32,
    remaining: u32,
    width: usize,
    dma: Dma,
    audio: Audio,
}
impl Default for Drive {
    fn default() -> Self {
        let mut mode = [0; 32];
        mode[5] = 0xb4;
        mode[6] = 0x19;
        mode[9] = 8;
        mode[10..].copy_from_slice(b"SE      Rev 6.43990408");
        Self {
            disc: None,
            spin_up: 0,
            phase: Phase::Idle,
            status: 0,
            unit: NO_DISC,
            select: 0xa0,
            features: 0,
            error: 0,
            sense: [0; 3],
            reason: 0,
            count: 0,
            irq: false,
            mode,
            buffer: Vec::new(),
            pos: 0,
            next_fad: 0,
            remaining: 0,
            width: 2048,
            dma: Dma::default(),
            audio: Audio::default(),
        }
    }
}
fn fad(bytes: &[u8], msf: bool) -> u32 {
    if msf {
        u32::from(bytes[0]) * 4500 + u32::from(bytes[1]) * 75 + u32::from(bytes[2])
    } else {
        u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
    }
}
impl Drive {
    pub(crate) fn from_chd_file(file: std::fs::File) -> io::Result<Self> {
        Ok(Self {
            disc: Some(Arc::new(Disc::chd(file)?)),
            unit: PAUSE,
            ..Self::default()
        })
    }
    pub(crate) fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let disc = Arc::new(Disc::open(path.as_ref())?);
        Ok(Self {
            disc: Some(disc),
            unit: PAUSE,
            ..Self::default()
        })
    }
    /// Power-on mount. Failed replacement leaves the active drive untouched.
    #[cfg(test)]
    pub(crate) fn mount(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        *self = Self::open(path)?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn eject(&mut self) {
        *self = Self {
            unit: OPEN,
            mode: self.mode,
            ..Self::default()
        };
    }
    /// Lid close at runtime, unlike a power-on mount, takes one guest second.
    #[cfg(test)]
    pub(crate) fn insert(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        let mode = self.mode;
        self.mount(path)?;
        self.mode = mode;
        self.unit = 0;
        self.sense = [2, 4, 1];
        self.spin_up = 200_000_000;
        Ok(())
    }
    pub(crate) fn reset(&mut self, hard: bool) {
        let mut fresh = Self::default();
        if !hard {
            fresh.mode = self.mode;
        }
        fresh.disc = self.disc.take();
        if fresh.disc.is_some() {
            fresh.unit = PAUSE;
        }
        *self = fresh;
    }
    pub(crate) fn begin_field(&self) {
        if let Some(disc) = &self.disc {
            disc.begin_field();
        }
    }
    pub(crate) fn end_field(&self) {
        if let Some(disc) = &self.disc {
            disc.end_field();
        }
    }
    fn media(&self) -> Option<&Disc> {
        self.disc.as_deref().filter(|_| self.spin_up == 0)
    }
    pub(crate) fn chd_id(&self) -> Option<[u8; 32]> {
        self.media()?.chd_id
    }
    pub(crate) fn disc_type(&self) -> u8 {
        self.media()
            .map_or(if self.unit == OPEN { 2 } else { 1 }, |d| d.format)
    }
    pub(crate) fn tracks(&self) -> &[Track] {
        self.media().map_or(&[], |d| d.tracks.as_slice())
    }
    pub(crate) fn base_fad(&self) -> u32 {
        self.media().map_or(0, |d| {
            if d.format == 0x80 {
                45150
            } else {
                d.session(d.session(0).0).1
            }
        })
    }
    pub(crate) fn toc(&self, high: bool) -> [u8; 408] {
        self.media().map_or([0xff; 408], |d| d.toc(high))
    }
    pub(crate) fn session(&self, index: u8) -> [u8; 6] {
        let (n, address) = self.media().map_or((0, 0), |d| d.session(index));
        let [_, a, b, c] = address.to_be_bytes();
        [self.unit, 0, n, a, b, c]
    }
    /// The destination length selects the sector view (2048 for user data).
    pub(crate) fn read_sector(&self, fad: u32, out: &mut [u8]) -> io::Result<()> {
        self.media()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "GD-ROM not ready"))?
            .sector(fad, out)
    }
    pub(crate) fn latch_start(&mut self, value: u32) {
        self.dma.latch(value);
    }
    pub(crate) fn command_irq(&self) -> bool {
        self.irq
    }
    pub(crate) fn read(&mut self, addr: u32, _size: usize) -> u32 {
        u32::from(match addr & 0xffff {
            0x7018 => self.status,
            0x7080 => return u32::from(self.read_word()),
            0x7084 => self.sense[0] << 4 | self.error,
            0x7088 => self.reason,
            0x708c => self.disc_type() & 0xf0 | self.unit,
            0x7090 => self.count as u8,
            0x7094 => (self.count >> 8) as u8,
            0x7098 => self.select,
            0x709c => {
                self.irq = false;
                if self.select & 16 == 0 {
                    self.status
                } else {
                    0
                }
            }
            reg => return self.dma.read(reg),
        })
    }
    pub(crate) fn write(&mut self, addr: u32, size: usize, value: u32) {
        let byte = value as u8;
        match addr & 0xffff {
            0x7080 => self.write_word(value as u16),
            0x7084 => self.features = byte,
            0x7090 => self.count = self.count & 0xff00 | u16::from(byte),
            0x7094 => self.count = self.count & 0xff | u16::from(byte) << 8,
            0x7098 => self.select = 0xa0 | byte & 31,
            0x709c
                if size == 1
                    && self.select & 16 == 0
                    && (self.phase == Phase::Idle || matches!(byte, 0 | 8)) =>
            {
                self.ata(byte)
            }
            reg => self.dma.write(reg, value),
        }
    }
    fn finish(&mut self) {
        self.buffer.clear();
        self.pos = 0;
        self.remaining = 0;
        self.phase = Phase::Idle;
        self.status = self.status & (DSC | CHECK) | READY;
        self.reason = 3;
        self.irq = true;
    }
    fn fail(&mut self, key: u8, asc: u8) {
        self.sense = [key, asc, 0];
        self.status |= CHECK;
        self.finish();
    }
    fn ata(&mut self, command: u8) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GdromAtaCommands, 1);
        self.error &= !4;
        self.status &= DSC;
        if !matches!(self.sense[0], 0 | 6 | 11) {
            self.status |= CHECK;
        }
        self.buffer.clear();
        self.pos = 0;
        self.remaining = 0;
        self.phase = Phase::Idle;
        match command {
            8 => {
                self.dma.stop();
                self.audio = Audio::default();
                self.unit = PAUSE;
                self.status = 0;
                self.error = 1;
                self.sense = [0; 3];
                self.reason = 1;
                self.count = 0xeb14;
                return;
            }
            0x90 => {
                self.error = 1;
                self.sense = [0; 3];
                self.status |= CHECK;
            }
            0xa0 => {
                self.reason = 1;
                self.status |= DRQ;
                self.phase = Phase::Packet;
                return;
            }
            0xa1 => {
                let mut id = [0; 80];
                id[..3].fill(b' ');
                id[16..32].fill(b' ');
                id[16..18].copy_from_slice(b"SE");
                id[32..52].copy_from_slice(b"CD-ROM DRIVE    6.43");
                self.reply(&id);
                return;
            }
            0xec => {
                self.select = 0xa0;
                self.unit = 1;
                self.count = 0xeb14;
                self.error = 4;
                self.status = CHECK;
            }
            0xef => self.status &= !DSC,
            _ => {
                self.dma.stop();
                self.error |= 4;
                self.status |= CHECK;
            }
        }
        self.status |= READY;
        self.irq = true;
    }
    fn write_word(&mut self, value: u16) {
        match self.phase {
            Phase::Packet => {
                self.buffer.extend(value.to_le_bytes());
                if self.buffer.len() == 12 {
                    let packet = self.buffer[..].try_into().unwrap();
                    self.buffer.clear();
                    self.status &= DSC;
                    if !matches!(self.sense[0], 0 | 11) {
                        self.status |= CHECK;
                    }
                    self.packet(packet);
                }
            }
            Phase::Mode(offset) => {
                for byte in value.to_le_bytes() {
                    if self.pos == self.buffer.len() {
                        break;
                    }
                    self.buffer[self.pos] = byte;
                    self.pos += 1;
                }
                if self.pos == self.buffer.len() {
                    self.mode[offset..offset + self.pos].copy_from_slice(&self.buffer);
                    self.finish();
                }
            }
            _ => {}
        }
    }
    fn read_word(&mut self) -> u16 {
        if self.phase != Phase::Pio {
            return 0;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GdromPioWords, 1);
        let bytes = &self.buffer[self.pos..];
        let word = u16::from_le_bytes([bytes[0], bytes.get(1).copied().unwrap_or(0)]);
        self.pos += 2;
        self.count = self.count.saturating_sub(2);
        if self.pos >= self.buffer.len() {
            if self.remaining > 0 {
                self.fill_sectors(false)
            } else {
                self.finish()
            }
        }
        word
    }
    fn begin_pio(&mut self, phase: Phase) {
        self.count = self.buffer.len() as u16;
        if self.count == 0 {
            self.finish();
            return;
        }
        self.phase = phase;
        self.pos = 0;
        self.irq = true;
        self.status = self.status & (DSC | CHECK) | DRQ;
        self.reason = 2;
    }
    fn reply(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        self.begin_pio(Phase::Pio);
    }
    fn slice_reply(&mut self, data: &[u8], offset: usize, len: usize) {
        if let Some(part) = data.get(offset..offset + len) {
            self.reply(part)
        } else {
            self.fail(5, 0x24)
        }
    }
    fn packet(&mut self, p: [u8; 12]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GdromPackets, 1);
        let offset = p[2] as usize;
        let len = p[4] as usize;
        let allocation = u16::from_be_bytes([p[3], p[4]]) as usize;
        match p[0] {
            0 => {
                self.status = self.status & DSC | u8::from(self.unit == 0);
                self.finish();
            }
            0x10 => self.slice_reply(&self.position(), offset, len),
            0x11 => {
                self.mode[..4].fill(0);
                self.mode[6] &= 0x39;
                self.mode[7..9].fill(0);
                let mode = self.mode;
                self.slice_reply(&mode, offset, len);
            }
            0x12 if offset <= 10 => {
                self.buffer.resize(len.min(10 - offset), 0);
                self.begin_pio(Phase::Mode(offset));
            }
            0x13 => {
                let [key, asc, ascq] = self.sense;
                self.sense = [0; 3];
                self.status &= !CHECK;
                self.slice_reply(&[0xf0, 0, key, 0, 0, 0, 0, 0, asc, ascq], 0, len.min(10));
            }
            0x14 => self.reply(&self.toc(p[1] & 1 != 0)[..allocation.min(408)]),
            0x15 => self.reply(&self.session(p[2])[..len.min(6)]),
            0x16 | 0x22 | 0x70 => self.finish(),
            0x20 | 0x21 => self.audio_command(p),
            0x30 | 0x31 => {
                self.audio.stop();
                self.next_fad = fad(&p[2..], p[1] & 1 != 0);
                self.remaining = if p[0] == 0x30 {
                    fad(&p[8..], false)
                } else {
                    u32::from(u16::from_be_bytes([p[6], p[7]]))
                };
                self.width = if p[1] & 0xfe == 0xe6 {
                    2340
                } else if p[1] & 16 != 0 || p[1] & 14 == 2 {
                    2352
                } else {
                    2048
                };
                if self.remaining == 0 {
                    self.finish()
                } else {
                    self.fill_sectors(self.features & 1 != 0)
                }
            }
            0x40 => {
                let reply = self.subcode(p[1] & 15);
                self.reply(&reply[..allocation.min(reply[3] as usize)]);
            }
            0x71 => {
                self.unit = if matches!(self.disc_type(), 0x80 | 0x20) {
                    PAUSE
                } else {
                    STANDBY
                };
                self.finish();
            }
            _ => self.fail(5, 0x20),
        }
    }
    fn fill_sectors(&mut self, dma: bool) {
        let capacity = if dma { 16 } else { 65535 / self.width };
        let sectors = capacity.min(self.remaining as usize);
        self.buffer.resize(sectors * self.width, 0);
        self.pos = 0;
        let media = self.disc.as_deref().filter(|_| self.spin_up == 0);
        for sector in self.buffer.chunks_exact_mut(self.width) {
            // Missing areas (pregaps, padding) read as silence on the command path.
            if let Some(d) = media
                && let Some(track) = d.track(self.next_fad)
            {
                if d.track_sector(track, self.next_fad, sector).is_err() {
                    self.remaining = 0;
                    self.dma.stop();
                    self.fail(3, 0x11);
                    return;
                }
            } else {
                sector.fill(0);
            }
            self.next_fad += 1;
            self.remaining -= 1;
        }
        if dma {
            self.phase = Phase::Dma;
            self.status |= BUSY;
        } else {
            self.begin_pio(Phase::Pio);
        }
    }
}
