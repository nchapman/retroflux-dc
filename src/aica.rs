//! Dreamcast sound ASIC. Source scope, timing and notices: docs/aica.md.

mod dsp;
mod envelope;
mod regs;
#[cfg(test)]
mod tests;
mod voice;

use crate::snapshot::{Field, invalid, record};
use crate::sound::WaveRam;
use dsp::Effects;
use regs::Regs;
use retroflux_dsp::{StereoQueue, floor_pcm};
use voice::{Voice, gain, send};

const SC_ENABLE: usize = 0x289c / 2;
const MC_ENABLE: usize = 0x28b4 / 2;
const SC_PENDING: usize = SC_ENABLE + 2;
const MC_PENDING: usize = MC_ENABLE + 2;
const TIMER: usize = 0x2890 / 2;
const DMA: usize = 0x288c / 2;
const SLOT: usize = 0x80 / 2;
const AUDIO_CAPACITY: usize = 4096;

#[derive(Clone)]
pub(crate) struct Aica {
    regs: Regs,
    voices: Box<[Voice]>,
    effects: Effects,
    remaining: [u8; 3],
    /// The level that the sound CPU's sources asked for when last looked at,
    /// if any did. Its interrupt pin latches this.
    request: Option<u8>,
    fiq_latched: bool,
    level: u8,
    reset_control: u16,
    reset: bool,
    transferring: bool,
    output: StereoQueue<AUDIO_CAPACITY>,
}

record!(Aica {
    regs, voices, effects, remaining, request, fiq_latched, level, reset_control, reset, transferring, output
} check |chip| chip.valid_state() => invalid("AICA registers or timing"));

impl Field for StereoQueue<AUDIO_CAPACITY> {
    fn size(&self) -> usize {
        4 + self.len() * 4
    }

    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&(self.len() as u32))?;
        self.iter().try_for_each(|frame| frame.save(w))
    }

    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        let count = r.read::<u32>()?;
        if count > AUDIO_CAPACITY as u32 {
            return Err(invalid("AICA audio queue length"));
        }
        self.clear();
        for _ in 0..count {
            let mut frame = [0_i16; 2];
            frame.load(r)?;
            self.push_latest(frame);
        }
        Ok(())
    }
}

impl Default for Aica {
    fn default() -> Self {
        Self {
            regs: Regs::default(),
            voices: vec![Voice::default(); 64].into_boxed_slice(),
            effects: Effects::default(),
            remaining: [1; 3],
            request: None,
            fiq_latched: false,
            level: 0,
            reset_control: 0,
            reset: true,
            transferring: false,
            output: StereoQueue::default(),
        }
    }
}

impl Aica {
    /// Copy everything but the audio waiting to be drained. This names every
    /// field so that a new one cannot be forgotten.
    pub(crate) fn copy_state(&mut self, from: &Self) {
        let Self {
            regs,
            voices,
            effects,
            remaining,
            request,
            fiq_latched,
            level,
            reset_control,
            reset,
            transferring,
            output: _,
        } = from;
        self.regs.copy_from(regs);
        self.voices.copy_from_slice(voices);
        self.effects.copy_state(effects);
        self.remaining = *remaining;
        self.request = *request;
        self.fiq_latched = *fiq_latched;
        self.level = *level;
        self.reset_control = *reset_control;
        self.reset = *reset;
        self.transferring = *transferring;
    }

    /// Audio frames waiting to be drained.
    pub(crate) fn queued(&self) -> usize {
        self.output.len()
    }

    /// Frames that can still be queued without losing the oldest.
    pub(crate) fn queue_room(&self) -> usize {
        AUDIO_CAPACITY - self.output.len()
    }

    /// Drop all but the `count` oldest frames.
    pub(crate) fn keep_queued(&mut self, count: usize) {
        self.output.truncate(count);
    }

    fn valid_state(&self) -> bool {
        // DMA is synchronous. A snapshot cannot be taken inside a transfer.
        !self.transferring
            && self.regs[DMA] & 1 == 0
            && self.level <= 7
            && self.request.is_none_or(|level| level <= 7)
            && self.reset_control & !0xff01 == 0
            && (self.reset || self.reset_control & 1 == 0)
            && [SC_ENABLE, MC_ENABLE, SC_PENDING, MC_PENDING]
                .iter()
                .all(|&i| self.regs[i] & !0x7ff == 0)
            && self
                .remaining
                .iter()
                .enumerate()
                .all(|(i, left)| (1..=period(self.regs[TIMER + i * 2])).contains(left))
            && self.effects.valid_state(&self.regs)
    }

    /// Effective halt, including power-on before the first ARMRST write.
    pub(crate) fn arm_reset(&self) -> bool {
        self.reset
    }

    /// ARM interrupt pin, held until M is acknowledged.
    pub(crate) fn fiq(&self) -> bool {
        self.fiq_latched
    }

    /// Holly SPU external interrupt, not the separate G2 DMA event.
    pub(crate) fn irq(&self) -> bool {
        self.regs[MC_ENABLE] & self.regs[MC_PENDING] != 0
    }

    /// Look at the sound CPU's sources, some of which may have changed.
    fn update_request(&mut self) {
        let sources = self.regs[SC_ENABLE] & self.regs[SC_PENDING];
        self.request = (sources != 0).then(|| {
            let bit = sources.trailing_zeros().min(7);
            (0..3).fold(0, |level, i| {
                let plane = self.regs[0x28a8 / 2 + 2 * i];
                level | (((plane >> bit) & 1) as u8) << i
            })
        });
        self.latch();
    }

    fn latch(&mut self) {
        if let Some(level) = self.request
            && !self.fiq_latched
        {
            self.level = level;
            self.fiq_latched = true;
        }
    }

    fn raise(&mut self, sources: u16) {
        self.regs[SC_PENDING] |= sources;
        self.regs[MC_PENDING] |= sources;
        self.update_request();
    }

    pub(crate) fn arm_read(&mut self, addr: u32, size: usize) -> u32 {
        match addr & 0x7fff {
            0x2d00 => self.level.into(),
            0x2d04 => 0,
            _ => self.read_internal(addr, size, false),
        }
    }

    /// SH-4 port. Byte addresses mirror every 32 KiB. Longword transactions
    /// transfer only the low halfword; reads can consume the loop flag.
    pub(crate) fn read(&mut self, addr: u32, size: usize) -> u32 {
        self.read_internal(addr, size, true)
    }

    fn read_internal(&mut self, addr: u32, size: usize, main: bool) -> u32 {
        let a = addr as usize & 0x7fff;
        let slot = (self.regs[0x280c / 2] >> 8 & 63) as usize;
        let value = match a & !1 {
            0x2808 => self.regs[a / 2] & 0xe0ff | 0x900, // MIDI FIFOs empty
            0x2810 => self.voices[slot].monitor(size != 1 || a & 1 != 0),
            0x2814 => self.voices[slot].position(&self.regs[slot * SLOT..]),
            0x2c00 if main => self.reset_control,
            0x4000..=0x457f => self.effects.read(a),
            _ => self.regs[a / 2],
        };
        if size == 1 {
            (value >> (8 * (a & 1))) as u8 as u32
        } else {
            value.into()
        }
    }

    pub(crate) fn arm_write(
        &mut self,
        addr: u32,
        size: usize,
        value: u32,
        wave: &mut impl WaveRam,
    ) {
        match addr & 0x7fff {
            0x2d00 => (),
            0x2d04 => {
                if value & 1 != 0 {
                    self.fiq_latched = false;
                    self.latch();
                }
            }
            _ => self.write_internal(addr, size, value, wave, false),
        }
    }

    /// A key scan reads wave RAM immediately; internal DMA can also write it.
    pub(crate) fn write(&mut self, addr: u32, size: usize, value: u32, wave: &mut impl WaveRam) {
        self.write_internal(addr, size, value, wave, true);
    }

    fn write_internal(
        &mut self,
        addr: u32,
        size: usize,
        value: u32,
        wave: &mut impl WaveRam,
        main: bool,
    ) {
        check_wave(wave);
        let a = addr as usize & 0x7fff;
        let index = a / 2;
        let shift = if size == 1 { (a & 1) * 8 } else { 0 };
        let mask = if size == 1 { 0xff << shift } else { 0xffff };
        let bits = (value as u16) << shift & mask;
        let old = self.regs[index];
        let new = old & !mask | bits;
        match a & !1 {
            0x2c00 if main => {
                self.reset_control = (self.reset_control & !mask | bits) & 0xff01;
                if mask & 1 != 0 {
                    let reset = bits & 1 != 0;
                    if self.reset && !reset {
                        self.request = None;
                        self.fiq_latched = false;
                        self.level = 0;
                    }
                    self.reset = reset;
                }
            }
            // Every write to these works the level out again, even one that
            // changes no source. Only the one source can be set by hand.
            0x289c => {
                self.regs[index] = new & 0x7ff;
                self.update_request();
            }
            0x28a0 => {
                if bits & 32 != 0 {
                    self.regs[index] |= 32;
                    self.update_request();
                }
            }
            0x28a4 => {
                self.regs[index - 2] &= !bits;
                self.update_request();
            }
            0x28b4 => self.regs[index] = new & 0x7ff,
            0x28b8 => self.regs[index] |= bits & 32,
            0x28bc => self.regs[index - 2] &= !bits,
            0x4000..=0x457f => self.effects.write(a, mask, bits),
            0x3000.. if a & 2 != 0 => (),
            _ => {
                self.regs[index] = new;
                match a & !1 {
                    0..=0x1fff => self.slot_write(index, new, wave),
                    0x2804 => self.effects.ring(new),
                    0x288c if new & 1 != 0 && !self.transferring => self.transfer(wave),
                    0x2890 | 0x2894 | 0x2898 if (new ^ old) & 0x700 != 0 => {
                        self.remaining[(index - TIMER) / 2] = period(new);
                    }
                    0x3000..0x3400 if new != old => self.effects.forget_program(),
                    0x3400..0x3c00 => self.effects.program_write(old, new),
                    _ => (),
                }
            }
        }
    }

    fn slot_write(&mut self, index: usize, value: u16, wave: &[u8]) {
        match index % SLOT {
            0 if value & 0x8000 != 0 => {
                self.regs[index] &= 0x7fff;
                for (voice, slot) in self.voices.iter_mut().zip(self.regs.as_chunks::<SLOT>().0) {
                    voice.key(slot, wave);
                }
            }
            14 => self.voices[index / SLOT].lfo_write(value),
            _ => (),
        }
    }

    // The internal bus transfers one low halfword per longword. Pin the
    // descriptor before starting, even when the destination overlaps it.
    fn transfer(&mut self, wave: &mut impl WaveRam) {
        self.transferring = true;
        let command = self.regs[DMA];
        let port = self.regs[DMA - 2];
        let base =
            (usize::from(self.regs[DMA - 6] >> 9) << 16) | usize::from(self.regs[DMA - 4] & !3);
        let clear = port & 0x8000 != 0;
        for offset in (0..usize::from(command & 0x7ffc)).step_by(4) {
            let a = (base + offset) & (wave.len() - 1);
            let reg = u32::from(port & 0x7ffc) + offset as u32;
            if command & 0x8000 != 0 {
                let word = if clear { 0 } else { self.read(reg, 4) };
                wave.store(a, word.to_le_bytes());
            } else {
                let word = if clear {
                    0
                } else {
                    u16::from_le_bytes([wave[a], wave[a + 1]])
                };
                self.write(reg, 4, word.into(), wave);
            }
        }
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::DmaAicaBytes,
            u64::from(command & 0x7ffc),
        );
        self.transferring = false;
        self.regs[DMA] &= !1;
        self.raise(16);
    }

    fn timers(&mut self) {
        let mut events = 1 << 10;
        for (i, left) in self.remaining.iter_mut().enumerate() {
            *left -= 1;
            if *left == 0 {
                let timer = &mut self.regs[TIMER + 2 * i];
                *left = period(*timer);
                let count = (*timer as u8).wrapping_add(1);
                *timer = *timer & 0xff00 | u16::from(count);
                if count == 0 {
                    events |= 0x40 << i;
                }
            }
        }
        self.raise(events);
    }

    /// Advance whole 44.1 kHz ticks without external audio input.
    #[cfg(test)]
    pub(crate) fn advance(&mut self, samples: usize, wave: &mut impl WaveRam) {
        for _ in 0..samples {
            self.sample([0; 2], wave);
        }
    }

    /// Run after the ARM budget for one tick. External input is stereo CD-DA.
    pub(crate) fn sample(&mut self, external: [i16; 2], wave: &mut impl WaveRam) {
        check_wave(wave);
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::AicaMixes, 1);
        self.timers();
        let mut mix = [0; 2];
        self.effects.inputs.fill(0);
        for (i, voice) in self.voices.iter_mut().enumerate() {
            let slot = &self.regs[i * SLOT..(i + 1) * SLOT];
            if voice.render(slot, wave, &mut mix, &mut self.effects.inputs) {
                self.regs[i * SLOT] &= !0x4000;
            }
        }
        for (i, s) in external.into_iter().enumerate() {
            self.regs[0x45c0 / 2 + i * 2] = s as u16;
            route(&mut mix, s, self.regs[0x2040 / 2 + i * 2]);
        }
        self.effects.step(self.regs.change(0x4580 / 2), wave);
        for i in 0..16 {
            route(
                &mut mix,
                self.regs[0x4580 / 2 + i * 2] as i16,
                self.regs[0x2000 / 2 + i * 2],
            );
        }
        let control = self.regs[0x2800 / 2];
        if control & 0x8000 != 0 {
            mix = [(mix[0] + mix[1]) >> 1; 2];
        }
        let master = gain(send(control));
        self.output.push_latest(mix.map(|v| {
            let scaled = ((i64::from(v) * master) >> 15) as i32;
            if control & 0x100 != 0 {
                floor_pcm::<2>(scaled)
            } else {
                floor_pcm::<0>(scaled)
            }
        }));
    }

    /// The `count` oldest frames, or all if fewer, oldest to newest, as [left,
    /// right]. Dropping the drain consumes them.
    pub(crate) fn drain_audio(&mut self, count: usize) -> impl Iterator<Item = [i16; 2]> + '_ {
        self.output.drain(count)
    }
}

fn check_wave(wave: &[u8]) {
    assert!(
        wave.len() >= 4 && wave.len().is_power_of_two(),
        "AICA wave RAM must be a power-of-two number of bytes (minimum 4)"
    );
}

fn period(value: u16) -> u8 {
    1 << ((value >> 8) & 7)
}

fn route(mix: &mut [i32; 2], sample: i16, control: u16) {
    if sample == 0 {
        return;
    }
    let loud = (i64::from(sample) * gain(send(control >> 8))) >> 15;
    let quiet = (loud * gain(send(!control))) >> 15;
    let side = usize::from(control & 16 == 0);
    mix[side] += loud as i32;
    mix[side ^ 1] += quiet as i32;
}
