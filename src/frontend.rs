//! Port A mapping, default deadzones and NTSC timing guided by Flycast
//! 6c97987589022eb883dcdc02c02ed69f1c44d247, shell/libretro/libretro.cpp
//! and libretro_core_options.h (flyinghead and contributors, GPL-2.0-or-later,
//! without warranty). See docs/maple.md for the device-side contract.
use crate::{
    Dreamcast,
    machine::{HEIGHT, Machine, WIDTH},
};
use display::{DISPLAY, Guest, Lender};
use retroflux_dc_gpu::Picture;
use retroflux_sdk::{
    AvInfo, Button, Content, Control, CoreError, CoreInfo, CoreOption, Device, Emulator, Firmware,
    FrameContext, Geometry, InputDescriptor, Joypad, Output, PathContent, Step, StereoSample,
    Video,
};

use std::cell::Cell;

mod display;

// Flycast reports reset SPG timing at load, before IP reprograms it.
const RESET_FIELD_CYCLES: u32 = 263 * (858 * 400 / 27);
const STATE_SIZE: usize = 64 << 20;

/// Joypad B reverses the no-content bar.
pub const REVERSE: Control = Button::B.control();

/// Shared adapter for native hosts and the libretro export.
pub struct Core(Mode);

enum Mode {
    Fixture(Machine),
    Console(Box<Console>),
}

struct Console {
    dc: Guest,
    /// Runs the machine while this thread draws on the host's device.
    lender: Option<Lender>,
    /// It draws on a device of its own.
    opened: bool,
    av: AvInfo,
    last_rumble: u16,
    audio: Vec<[i16; 2]>,
    /// Which part of the memory card to compare next. `None`: all of it.
    card_part: Option<usize>,
}

/// The parts that a memory card is compared in, one for each frame. Both cards
/// together are as large as the cache of a small host, so comparing them for
/// every frame slows down everything else.
const CARD_PARTS: usize = 16;

const fn button(key: Button, description: &'static str) -> InputDescriptor {
    InputDescriptor {
        port: 0,
        control: key.control(),
        description,
    }
}

const fn analog(index: u32, id: u32) -> Control {
    Control {
        device: Device::Analog,
        index,
        id,
    }
}

fn stick(x: i16, y: i16) -> [i16; 2] {
    // Default 15% radial deadzone. Maple handles the circular gate.
    const DEAD: f64 = 4915.;
    let radius = f64::from(x).hypot(f64::from(y));
    if radius <= DEAD {
        return [0, 0];
    }
    let scale = (radius - DEAD) * f64::from(32768f32 / (32768. - DEAD as f32)) / radius;
    [x, y].map(|v| (f64::from(v) * scale).round().clamp(-32767., 32767.) as i16)
}

fn trigger(value: i16, digital: bool) -> u16 {
    if value > 0 {
        value as u16 * 2
    } else if digital {
        65534
    } else {
        0
    }
}

fn buttons(pad: Joypad) -> u16 {
    use Button::*;
    let mut pressed = 0;
    for (key, bit) in [
        (A, 1),
        (B, 2),
        (Start, 3),
        (Up, 4),
        (Down, 5),
        (Left, 6),
        (Right, 7),
        (X, 9),
        (Y, 10),
    ] {
        if pad.pressed(key) {
            pressed |= 1 << bit;
        }
    }
    pressed
}

/// Whether shared memory has these bytes, compared many at a time.
fn holds(shared: &[Cell<u8>], bytes: &[u8]) -> bool {
    let same = |(a, b): (&[Cell<u8>], &[u8])| {
        let differ = |all, (a, b): (&Cell<u8>, &u8)| all | (a.get() ^ b);
        a.iter().zip(b).fold(0, differ) == 0
    };
    shared.chunks(256).zip(bytes.chunks(256)).all(same)
}

impl Console {
    fn new(dc: Dreamcast) -> Self {
        Self {
            last_rumble: 0,
            dc: Guest::new(dc),
            lender: None,
            opened: false,
            audio: Vec::new(),
            card_part: None,
            av: AvInfo {
                geometry: Geometry {
                    width: 640,
                    height: 480,
                    aspect_ratio: Some(4. / 3.),
                },
                frames_per_second: 200_000_000. / f64::from(RESET_FIELD_CYCLES),
                sample_rate_hz: 44_100.,
            },
        }
    }

    /// Draw where the host shows the result, if it can lend us its device.
    fn run_field(&mut self, frame: &mut FrameContext<'_>) -> Result<(), CoreError> {
        match frame.output() {
            Output::Pixels => {
                if !self.opened {
                    self.dc.open_gpu()?;
                    self.opened = true;
                }
                self.dc.run_field()?;
            }
            Output::Hardware => {
                let lender = match &mut self.lender {
                    Some(lender) => lender,
                    None => self.lender.insert(Lender::new()?),
                };
                lender.run_field(&mut self.dc, frame)?;
            }
        }
        Ok(())
    }

    fn step(&mut self, frame: &mut FrameContext<'_>) -> Result<(), CoreError> {
        // SDK save RAM, not the checkpoint, owns persistence. Hosts normally
        // replace the card before the machine starts or goes on from a state.
        // One that does so at another time is noticed a few frames later.
        let (shared, card) = (frame.save_ram(), self.dc.vmu());
        let part = self.card_part.map_or(0..card.len(), |part| {
            let size = card.len() / CARD_PARTS;
            part * size..(part + 1) * size
        });
        self.card_part = Some(self.card_part.map_or(0, |part| (part + 1) % CARD_PARTS));
        let same = shared.len() == card.len() && holds(&shared[part.clone()], &card[part]);
        if !same {
            let card: Vec<u8> = frame.save_ram().iter().map(Cell::get).collect();
            if !self.dc.load_vmu(&card) {
                return Err("invalid A1 VMU size".into());
            }
        }
        let pad = frame.joypad(0);
        let [x, y] = stick(frame.input(0, analog(0, 0)), frame.input(0, analog(0, 1)));
        let axis = |key: Button| trigger(frame.input(0, analog(2, key as u32)), pad.pressed(key));
        self.dc
            .set_input(buttons(pad), x, y, axis(Button::L2), axis(Button::R2));
        #[cfg(feature = "profile")]
        let start = self.dc.ticks();
        self.run_field(frame)?;
        let strength = self.dc.rumble();
        if strength != self.last_rumble {
            frame.set_rumble(0, retroflux_sdk::RumbleMotor::Strong, strength);
            self.last_rumble = strength;
        }
        if self.dc.take_saved() {
            frame.copy_save_ram_from(self.dc.vmu())?;
        }
        self.audio.clear();
        self.audio.extend(self.dc.drain_audio());
        frame.write_audio_pairs(&self.audio)?;
        #[cfg(feature = "profile")]
        crate::profile::console_frame((self.dc.ticks() - start) as u32, self.audio.len());
        let Some((picture, rate)) = self.dc.picture() else {
            // Nor does Flycast show anything before the first picture.
            return Ok(());
        };
        let mut mode = self.av;
        if rate < 100. {
            mode.frames_per_second = rate;
        }
        // Preserve the reference renderer's f32 screen stretch rounding.
        mode.geometry.aspect_ratio = Some((4.0_f32 / 3.0) * 100.0 / 100.0);
        mode.geometry.width = picture.width;
        mode.geometry.height = picture.height;
        // A host declining a viewport change still requires a fresh frame in
        // the last accepted geometry, including after reset.
        if mode != self.av && frame.configure(mode) {
            self.av = mode;
        }
        present(frame, &picture, self.av.geometry)
    }
}

/// RGB565 as XRGB8888.
fn widen(pixel: u16) -> u32 {
    let [r, g, b] = [pixel >> 11, pixel >> 5 & 63, pixel & 31].map(u32::from);
    (r << 3 | r >> 2) << 16 | (g << 2 | g >> 4) << 8 | b << 3 | b >> 2
}

/// Show a picture, stretched to the size that the host expects.
fn present(
    frame: &mut FrameContext<'_>,
    picture: &Picture,
    size: Geometry,
) -> Result<(), CoreError> {
    if frame.output() == Output::Hardware {
        return frame.render(&DISPLAY, picture);
    }
    let [w, h] = [picture.width, picture.height].map(|n| n as usize);
    let [width, height] = [size.width, size.height].map(|n| n as usize);
    if (w, h) == (width, height) {
        return frame.present_xrgb8888(&picture.pixels, size.width, size.height, w);
    }
    let mut scaled = vec![0; width * height];
    for (y, row) in scaled.chunks_exact_mut(width).enumerate() {
        for (x, pixel) in row.iter_mut().enumerate() {
            *pixel = picture.pixels[(y * h / height) * w + x * w / width];
        }
    }
    frame.present_xrgb8888(&scaled, size.width, size.height, width)
}

pub(crate) const CPU: &str = "retroflux_dc_cpu";

impl Emulator for Core {
    const VIDEO: Video = DISPLAY.video();
    const INFO: CoreInfo = CoreInfo {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        extensions: &["chd"],
        supports_no_content: true,
    };
    const NEED_FULLPATH: bool = true;
    const STATE_BYTES: usize = STATE_SIZE;
    const OPTIONS: &'static [CoreOption] = &[
        CoreOption {
            key: CPU,
            description: "CPU (interpreter = slower, exact timing, reload required)",
            default: "recompiler",
            values: &["recompiler", "interpreter"],
        },
        #[cfg(feature = "timing-controls")]
        crate::system::controls::OPTION,
    ];
    const STARTUP_ONLY_OPTIONS: &'static [&'static str] = &[
        CPU,
        #[cfg(feature = "timing-controls")]
        crate::system::controls::OPTION.key,
    ];
    const ATOMIC_RESTORE: bool = true;
    const INPUT_DESCRIPTORS: &'static [InputDescriptor] = &[
        button(Button::B, "A"),
        button(Button::A, "B"),
        button(Button::Y, "X"),
        button(Button::X, "Y"),
        button(Button::Start, "Start"),
        button(Button::Up, "Up"),
        button(Button::Down, "Down"),
        button(Button::Left, "Left"),
        button(Button::Right, "Right"),
        button(Button::L2, "L Trigger"),
        button(Button::R2, "R Trigger"),
        InputDescriptor {
            port: 0,
            control: analog(0, 0),
            description: "Stick X",
        },
        InputDescriptor {
            port: 0,
            control: analog(0, 1),
            description: "Stick Y",
        },
    ];

    fn load(content: Content<'_>) -> Result<Self, CoreError> {
        match content {
            Content::None => Ok(Self(Mode::Fixture(Machine::default()))),
            Content::Bytes(_) => Err("Dreamcast needs a CHD path".into()),
        }
    }
    // The program that runs without a disc has no CPU to choose.
    fn load_configured(content: Content<'_>, _: &[(&str, &str)]) -> Result<Self, CoreError> {
        Self::load(content)
    }
    fn load_path(
        content: PathContent,
        options: &[(&str, &str)],
        _: Firmware<'_>,
    ) -> Result<Self, CoreError> {
        let mut dc = Dreamcast::from_chd_file(content.file)?;
        // Hosts that forbid generated code get the interpreter anyway.
        dc.recompile(options.contains(&(CPU, "recompiler")));
        #[cfg(feature = "timing-controls")]
        dc.configure_timing(options)?;
        Ok(Self(Mode::Console(Box::new(Console::new(dc)))))
    }
    fn system_ram(&self) -> &[u8] {
        match &self.0 {
            Mode::Console(c) => c.dc.ram(),
            _ => &[],
        }
    }
    fn video_ram(&self) -> &[u8] {
        match &self.0 {
            Mode::Console(c) => c.dc.vram(),
            _ => &[],
        }
    }
    fn save_ram_bytes(&self) -> usize {
        match &self.0 {
            Mode::Console(c) => c.dc.vmu().len(),
            _ => 0,
        }
    }
    fn init_save_ram(&self, bytes: &mut [u8]) {
        if let Mode::Console(c) = &self.0 {
            bytes.copy_from_slice(c.dc.vmu());
        }
    }
    fn state_bytes(&self) -> usize {
        match self.0 {
            Mode::Console(_) => Self::STATE_BYTES,
            Mode::Fixture(_) => 1,
        }
    }
    fn serialize(&self, bytes: &mut [u8]) -> Result<(), CoreError> {
        match &self.0 {
            Mode::Fixture(m) => Ok(retroflux_state::encode(&m.column, bytes)?),
            Mode::Console(c) => {
                let state = c.dc.save_state()?;
                if bytes.len() != STATE_SIZE || state.len() > STATE_SIZE - 4 {
                    return Err("invalid Dreamcast state size".into());
                }
                bytes[..4].copy_from_slice(&(state.len() as u32).to_le_bytes());
                bytes[4..4 + state.len()].copy_from_slice(&state);
                bytes[4 + state.len()..].fill(0);
                Ok(())
            }
        }
    }
    fn unserialize(&mut self, bytes: &[u8]) -> Result<(), CoreError> {
        match &mut self.0 {
            Mode::Fixture(m) => {
                let column: u8 = retroflux_state::decode(bytes)?;
                if usize::from(column) >= WIDTH {
                    return Err("invalid column".into());
                }
                m.column = column;
            }
            Mode::Console(c) => {
                if bytes.len() != STATE_SIZE {
                    return Err("invalid Dreamcast envelope".into());
                }
                let n = u32::from_le_bytes(bytes[..4].try_into()?) as usize;
                let (state, padding) = bytes[4..]
                    .split_at_checked(n)
                    .ok_or("invalid Dreamcast state length")?;
                if padding.iter().any(|&b| b != 0) {
                    return Err("invalid Dreamcast padding".into());
                }
                c.dc.restore_state(state)?;
                c.card_part = None;
            }
        }
        Ok(())
    }
    fn reset(&mut self) {
        match &mut self.0 {
            Mode::Console(c) => {
                c.dc.reset();
                c.card_part = None;
            }
            Mode::Fixture(m) => *m = Machine::default(),
        }
    }
    fn av_info(&self) -> AvInfo {
        match &self.0 {
            Mode::Console(c) => c.av,
            Mode::Fixture(_) => AvInfo {
                geometry: Geometry {
                    width: WIDTH as u32,
                    height: HEIGHT as u32,
                    aspect_ratio: None,
                },
                frames_per_second: 60.,
                sample_rate_hz: 48000.,
            },
        }
    }
    fn run_frame(&mut self, frame: &mut FrameContext<'_>) -> Result<Step, CoreError> {
        match &mut self.0 {
            Mode::Console(c) => c.step(frame)?,
            Mode::Fixture(m) => {
                let pixels = m.step(frame.input(0, REVERSE) != 0);
                let pixels = pixels.as_flattened().iter().map(|&p| widen(p));
                let picture = Picture {
                    width: WIDTH as u32,
                    height: HEIGHT as u32,
                    pixels: pixels.collect::<Vec<_>>().into(),
                };
                present(frame, &picture, self.av_info().geometry)?;
                let samples: [_; 800] = std::array::from_fn(|i| {
                    let left = if i % 100 < 50 { 2048 } else { -2048 };
                    StereoSample { left, right: -left }
                });
                frame.write_audio(&samples)?;
            }
        }
        Ok(Step::Continue)
    }
}

#[cfg(feature = "diagnostics")]
impl retroflux_sdk::ObservedEmulator<retroflux_trace::watch::Watch> for Core {
    fn run_observed(
        &mut self,
        frame: &mut FrameContext<'_>,
        watch: &mut retroflux_trace::watch::Watch,
    ) -> Result<Step, CoreError> {
        let location = retroflux_sdk::Location {
            region: "display",
            offset: 0,
        };
        let Mode::Fixture(m) = &self.0 else {
            return Err("display watch requires no content".into());
        };
        if watch.target() != location {
            return Err("expected display byte zero".into());
        }
        watch.begin_frame();
        // The fixture commits exactly one column store per step.
        let before = m.column;
        let result = self.run_frame(frame)?;
        let Mode::Fixture(m) = &self.0 else {
            unreachable!()
        };
        watch.store(location, 0, None, before, m.column);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_controls_are_startup_only_and_opt_in() {
        let timing = "retroflux_dc_timing";
        let enabled = cfg!(feature = "timing-controls");
        assert_eq!(Core::STARTUP_ONLY_OPTIONS.contains(&timing), enabled);
        assert_eq!(
            Core::OPTIONS
                .iter()
                .find(|o| o.key == timing)
                .map(|o| o.default),
            enabled.then_some("exact")
        );
    }

    #[test]
    fn port_a_uses_dreamcast_labels_and_left_stick_deadzone() {
        for (key, mask) in [
            (Button::A, 2),
            (Button::B, 4),
            (Button::X, 512),
            (Button::Y, 1024),
            (Button::Start, 8),
            (Button::L2, 0),
        ] {
            assert_eq!(buttons(Joypad(1 << key as usize)), mask);
        }
        assert_eq!(buttons(Joypad(u16::MAX)), 0x06fe);
        assert_eq!(stick(3000, -3000), [0, 0]);
        assert_eq!(stick(20000, 0), [17747, 0]);
        assert_eq!(stick(i16::MIN, i16::MAX), [-32767, 32767]);
        assert_eq!(trigger(0, true), 65534);
        assert_eq!(trigger(123, true), 246);
        assert_eq!(trigger(0, false), 0);
    }
}
