//! The modem of a US console, up to a call that nobody answers. Ported from
//! Flycast 6c97987, core/hw/modem/{modem.cpp,modem_regs.h}, originally based on
//! nullDC nullExtDev, Copyright 2018 skmp, flyinghead, Reicast,
//! GPL-2.0-or-later, without warranty.
//!
//! A connection is left out: handshakes, V.8 bis, V.42 and data.
use super::{Board, CLOCK};

const MS: u32 = CLOCK / 1000;
const REGS: usize = 0x21;

// Registers with more than one use here, and their bits.
const VOLUME: usize = 0x01;
const DATA: u8 = 1 << 2;
const TONES: usize = 0x0b;
const FIFO: usize = 0x0d;
const LINE: usize = 0x0f;
const RING: u8 = 1 << 3;
const CONF: usize = 0x12;
const ABCODE: usize = 0x14;
const SECRXB: usize = 0x16;
const SECTXB: usize = 0x17;
const MEDAL: usize = 0x18;
const MEDAM: usize = 0x19;
const SOFT_RESET: u8 = 1 << 7;
const MEADDL: usize = 0x1c;
const MEADDH: usize = 0x1d;
const MEMW: u8 = 1 << 5;
const MEACC: u8 = 1 << 7;
const BUFFERS: usize = 0x1e;
const TDBE: u8 = 1 << 3;
const STATUS: usize = 0x1f;
const NEWC: u8 = 1;
const NCIE: u8 = 1 << 2;
const NEWS: u8 = 1 << 3;
const NSIE: u8 = 1 << 4;
const NCIA: u8 = 1 << 6;
const NSIA: u8 = 1 << 7;

/// The bits that the console can write.
const WRITABLE: [u8; REGS] = [
    0xff, 0xe0, 0xef, 0xf3, 0x95, 0x3a, 0x7f, 0xeb, 0xff, 0xff, 0x08, 0x03, 0x01, 0x00, 0x20, 0x03,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf7, 0x00, 0xff, 0xbf, 0x24, 0x1d,
    0xff,
];

/// What is not zero in the memory of the DSP after its self-test.
#[rustfmt::skip]
const DSP_RAM: [(usize, &[u8]); 29] = [
    (0x09f, &[0x97]), (0x0b3, &[0x01]), (0x133, &[0x30]), (0x209, &[0x20]),
    (0x218, &[0xdd, 0xad, 0x08, 0x07, 0x99, 0x00, 0x23, 0xa0]),
    (0x22c, &[0x56]), (0x285, &[0x20]), (0x287, &[0x20]), (0x28b, &[0x10]),
    (0x28e, &[0x10]), (0x290, &[0x32, 0x2c]), (0x29b, &[0xc0, 0x19, 0x85, 0x20]),
    (0x2da, &[0x01]), (0x2e4, &[0x0d, 0x0e]),
    (0x304, &[0xc0, 0x28, 0x40, 0x03, 0x84, 0xcc]),
    (0x30b, &[0x76, 0x84, 0xb1, 0x14, 0x02, 0x08, 0x08, 0xa4, 0xa4, 0xa0]),
    (0x32c, &[0xcb]),
    (0x3b0, &[0x20, 0x1a, 0x12, 0x0c, 0x0a, 0x09, 0x05, 0x03, 0x02]),
    (0x3ba, &[0x90, 0x28, 0x10, 0x04, 0x01]),
    (0x3db, &[0x40]), (0x409, &[0xce]), (0x6a2, &[0xc0, 0x05]), (0x701, &[0x01, 0x01]),
    (0xaa1, &[0xcf]), (0xaa6, &[0x02, 0xdf]), (0xaad, &[0xcf]), (0xc94, &[0x1b, 0x2d, 0x14]),
    (0xe96, &[0x14]), (0xf20, &[0x7f, 0xf0]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Since power-on. It does nothing before it was held in reset.
    Off,
    Held,
    ControllerTest,
    DspTest,
    Idle,
    Dialing,
    Ringing,
}

impl State {
    const ALL: [Self; 7] = [
        Self::Off,
        Self::Held,
        Self::ControllerTest,
        Self::DspTest,
        Self::Idle,
        Self::Dialing,
        Self::Ringing,
    ];
    /// Whether it takes settings and commands.
    fn works(self) -> bool {
        matches!(self, Self::Idle | Self::Dialing | Self::Ringing)
    }
}

impl crate::snapshot::Field for State {
    fn size(&self) -> usize {
        1
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&(*self as u8))
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        *self = *Self::ALL
            .get(usize::from(r.read::<u8>()?))
            .ok_or_else(|| crate::snapshot::invalid("modem state"))?;
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Modem {
    regs: [u8; REGS],
    dsp: Box<[u8; 0x1000]>,
    state: State,
    /// One more than the cycles until something happens, or zero.
    delay: u32,
    /// When it last found the line still being dialed, or zero.
    dialed: u64,
    /// The upper data byte was written since writes to the DSP were chosen.
    wide: bool,
    /// The checksum of a module that is being sent, and what is to be
    /// in register 1b afterwards.
    download: Option<(u8, u8)>,
    irq: bool,
}

crate::snapshot::record!(Modem {regs,dsp,state,delay,dialed,wide,download,irq}
 check |m| m.delay<=CLOCK+1 => crate::snapshot::invalid("modem delay"));

impl Default for Modem {
    fn default() -> Self {
        Self {
            regs: [0; REGS],
            dsp: Box::new([0; 0x1000]),
            state: State::Off,
            delay: 0,
            dialed: 0,
            wide: false,
            download: None,
            irq: false,
        }
    }
}

impl Modem {
    pub(super) fn cycles_to_callback(&self) -> u32 {
        self.delay.checked_sub(1).unwrap_or(u32::MAX)
    }

    pub(super) fn irq(&self) -> bool {
        self.irq
    }

    fn schedule(&mut self, ms: u32) {
        self.delay = ms * MS + 1;
    }

    fn has(&self, reg: usize, bits: u8) -> bool {
        self.regs[reg] & bits != 0
    }

    fn put(&mut self, reg: usize, bits: u8, on: bool) {
        self.regs[reg] = self.regs[reg] & !bits | if on { bits } else { 0 };
    }

    /// Change bits that may count as a new status, if the DSP is told so.
    fn put_status(&mut self, reg: usize, bits: u8, on: bool) {
        let mask = self.dsp[match reg {
            VOLUME => 0x247,
            _ => 0x250 - reg,
        }];
        let before = self.regs[reg];
        self.put(reg, bits, on);
        if self.has(STATUS, NSIE) && (before ^ self.regs[reg]) & mask != 0 {
            self.regs[STATUS] |= NSIA;
        }
    }

    fn update_irq(&mut self) {
        let buffers = self.regs[BUFFERS];
        self.put(BUFFERS, 1 << 6, buffers & 5 == 5);
        self.put(BUFFERS, 1 << 7, buffers & 0x28 == 0x28);
        self.irq = self.has(STATUS, NCIA | NSIA) || self.has(BUFFERS, 0xc0);
    }

    fn report(&mut self, words: &[(usize, usize, u16)]) {
        for &(high, low, value) in words {
            [self.regs[low], self.regs[high]] = value.to_le_bytes();
        }
    }

    /// Flycast only clears the registers: the interrupt line stays until its next
    /// update, and so do a download and whatever is due.
    fn reset(&mut self, value: u32) {
        if value == 0 {
            self.regs = [0; REGS];
            self.state = State::Held;
            return;
        }
        if self.state == State::Held {
            self.regs = [0; REGS];
            self.regs[BUFFERS] = TDBE;
            // Checksums, part number and revision.
            self.report(&[
                (0x1d, 0x1c, 0xea3c),
                (0x1b, 0x1a, 0x5536),
                (0x19, 0x18, 0x5f4c),
                (0x17, 0x16, 0x3835),
                (0x15, 0x14, 0x0801),
                (0x13, 0x12, 0x3730),
                (0x11, 0x00, 0x4241),
            ]);
            self.state = State::ControllerTest;
            self.schedule(50);
        }
        self.regs[0x20] = value as u8;
    }

    fn start_work(&mut self) {
        self.regs = [0; REGS];
        for (reg, value) in [
            (0x02, 0x40),
            (0x03, 0x10),
            (0x05, 0x08),
            (0x07, 0x80),
            (0x09, 0x20 | DATA),
            (CONF, 0x76), // V.32 bis, 14400 bps
            (0x13, 0x09),
            (0x15, 0x30),
            (BUFFERS, TDBE),
        ] {
            self.regs[reg] = value;
        }
        self.dsp.fill(0);
        for (at, bytes) in DSP_RAM {
            self.dsp[at..at + bytes.len()].copy_from_slice(bytes);
        }
        self.state = State::Idle;
        self.dialed = 0;
    }

    /// `now` is the time at the end of these cycles.
    pub(super) fn advance(&mut self, cycles: u32, dispatch: bool, now: u64) {
        if self.delay == 0 {
            return;
        }
        self.delay = self.delay.saturating_sub(cycles).max(1);
        if self.delay == 1 && dispatch {
            self.delay = 0;
            self.act(now);
        }
    }

    fn act(&mut self, now: u64) {
        match self.state {
            State::Off | State::Held => (),
            State::ControllerTest => {
                self.regs[BUFFERS] |= TDBE;
                self.report(&[
                    (0x1b, 0x1a, 0xf083),
                    (0x19, 0x18, 0x46ee),
                    (0x17, 0x16, 0x00fa),
                    (0x15, 0x14, 0x0a09),
                    (0x13, 0x12, 0x3730),
                    (0x11, 0x00, 0x2041),
                ]);
                self.state = State::DspTest;
                self.schedule(50);
            }
            State::DspTest => self.start_work(),
            State::Idle => self.regs[STATUS] &= !NEWC,
            State::Dialing => {
                self.regs[STATUS] &= !NEWC;
                if self.dialed != 0 && now.wrapping_sub(self.dialed) >= CLOCK.into() {
                    self.state = State::Ringing;
                    self.schedule(100);
                } else {
                    self.dialed = now;
                    self.regs[BUFFERS] |= TDBE;
                    self.schedule(1000);
                }
            }
            State::Ringing => {
                self.regs[STATUS] = self.regs[STATUS] & !NEWC | NEWS;
                self.dialed = 0;
                if !self.has(0x09, DATA) {
                    self.put_status(LINE, RING, true);
                    self.put_status(TONES, 1 << 4, true);
                }
            }
        }
        self.update_irq();
    }

    pub(super) fn read(&mut self, addr: u32) -> u32 {
        let slot = (addr as usize & 0x7ff) >> 2;
        // Country, then maker and type: US, Rockwell 33.6k.
        let Some(reg) = slot.checked_sub(0x100) else {
            return [2, 0x10][slot & 1];
        };
        if reg >= REGS {
            return 0;
        }
        let value = match self.state {
            State::Off | State::Held => 0,
            State::ControllerTest | State::DspTest if reg == 0x10 => 0,
            State::ControllerTest | State::DspTest => self.regs[reg],
            _ => {
                // Clear to send, dial tone, and room to transmit.
                self.put_status(LINE, 1 << 5, false);
                for tone in [7, 6, 5] {
                    self.put_status(TONES, 1 << tone, self.state == State::Idle);
                }
                self.put_status(FIFO, 1 << 1, true);
                self.put_status(VOLUME, 1 << 2, false);
                self.regs[reg]
            }
        };
        value.into()
    }

    pub(super) fn write(&mut self, addr: u32, value: u32) {
        match ((addr as usize & 0x7ff) >> 2).checked_sub(0x100) {
            Some(0x20) => self.reset(value),
            Some(reg) if reg < 0x20 && self.state.works() => {
                self.write_reg(reg, value);
                self.update_irq();
            }
            _ => (),
        }
    }

    fn write_reg(&mut self, reg: usize, value: u32) {
        let old = self.regs[reg];
        self.regs[reg] = old & !WRITABLE[reg] | value as u8 & WRITABLE[reg];
        match reg {
            // Nobody is there to ask for data.
            0x02 => self.put(LINE, 1 << 1, false),
            0x10 => self.transmit(value as u8),
            ABCODE => match (value, self.download) {
                (0x4f | 0x5f, _) => {
                    self.download = Some((0, self.regs[0x1b]));
                    self.regs[0x1b] = value as u8;
                }
                (0, Some((sum, saved))) => {
                    self.regs[SECTXB] = 0xff;
                    self.regs[SECRXB] = sum;
                    self.regs[0x1b] = saved;
                    self.download = None;
                }
                _ => (),
            },
            MEDAM => self.wide = true,
            MEADDH => self.access_dsp(old),
            STATUS => self.write_status(old),
            _ => (),
        }
    }

    fn transmit(&mut self, value: u8) {
        if let Some((sum, _)) = &mut self.download {
            *sum = sum.rotate_left(1).wrapping_add(value);
        } else if self.state != State::Ringing {
            if self.state == State::Idle {
                self.state = State::Dialing;
                self.regs[SECRXB] = 0;
            }
            self.schedule(100);
        }
    }

    fn access_dsp(&mut self, old: u8) {
        let writes = self.has(MEADDH, MEMW);
        if writes && old & MEMW == 0 {
            self.wide = false;
        }
        if !self.has(MEADDH, MEACC) {
            return;
        }
        self.regs[MEADDH] &= !MEACC;
        self.regs[STATUS] |= NEWS;
        let at = usize::from(self.regs[MEADDH] & 15) << 8 | usize::from(self.regs[MEADDL]);
        let next = (at + 1) & 0xfff;
        if !writes {
            self.regs[MEDAL] = self.dsp[at];
            self.regs[MEDAM] = self.dsp[next];
            return;
        }
        self.dsp[at] = self.regs[MEDAL];
        if self.wide {
            self.dsp[next] = self.regs[MEDAM];
        }
        if matches!(at, 0x26b | 0x26c) && self.regs[MEDAL] != 0 {
            // Saved filtered EQM.
            self.dsp[0x26f] = 1;
        }
    }

    fn write_status(&mut self, old: u8) {
        if !self.has(STATUS, NCIE) {
            self.regs[STATUS] &= !NCIA;
        }
        if self.has(STATUS, NEWC) {
            if self.has(0x1a, SOFT_RESET) {
                self.reset(0);
                self.reset(1);
                self.regs[STATUS] |= NEWC;
                self.regs[0x20] = 0;
            } else {
                // Accept the settings.
                self.regs[STATUS] &= !NEWC;
                if self.has(STATUS, NCIE) {
                    self.regs[STATUS] |= NCIA;
                }
            }
        }
        // The console can only clear this.
        if old & NEWS == 0 {
            self.regs[STATUS] &= !NEWS;
        }
        if !self.has(STATUS, NEWS) {
            self.regs[STATUS] &= !NSIA;
        }
    }
}

impl Board {
    pub(super) fn update_modem_irq(&mut self) {
        let external = self.holly.reg(0x6904) & !4;
        let line = u32::from(self.modem.irq()) << 2;
        self.holly.set(0x6904, external | line);
    }
}

#[cfg(test)]
mod tests;
