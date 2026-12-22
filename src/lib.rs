//! Native SDK adapter for the synthetic machine.
#![forbid(unsafe_code)]

mod machine;
#[cfg(feature = "profile")]
pub mod profile;

use machine::{HEIGHT, Machine, WIDTH};
use retroflux_sdk::{
    AvInfo, Content, Control, CoreError, CoreInfo, Device, Emulator, FrameContext, Geometry,
    Pixels, Step, StereoSample,
};

const FPS: usize = 60;
const SAMPLE_RATE: usize = 48_000;

/// Joypad B reverses the bar.
pub const REVERSE: Control = Control {
    device: Device::Joypad,
    index: 0,
    id: 0,
};

/// No-content fixture; replace the machine before claiming system support.
pub struct Core(Machine);

impl Emulator for Core {
    const STATE_BYTES: usize = 1;

    fn serialize(&self, bytes: &mut [u8]) -> Result<(), CoreError> {
        Ok(retroflux_state::encode(&self.0.column, bytes)?)
    }

    fn unserialize(&mut self, bytes: &[u8]) -> Result<(), CoreError> {
        let column: u8 = retroflux_state::decode(bytes)?;
        if usize::from(column) >= WIDTH {
            return Err("invalid column".into());
        }
        self.0.column = column;
        Ok(())
    }

    const INFO: CoreInfo = CoreInfo {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        extensions: &[],
        supports_no_content: true,
    };

    fn load(content: Content<'_>) -> Result<Self, CoreError> {
        match content {
            Content::None => Ok(Self(Machine::default())),
            Content::Bytes(_) => Err("the synthetic fixture takes no content".into()),
        }
    }

    fn av_info(&self) -> AvInfo {
        AvInfo {
            geometry: Geometry {
                width: WIDTH as u32,
                height: HEIGHT as u32,
                aspect_ratio: None,
            },
            frames_per_second: FPS as f64,
            sample_rate_hz: SAMPLE_RATE as f64,
        }
    }

    fn run_frame(&mut self, frame: &mut FrameContext<'_>) -> Result<Step, CoreError> {
        let pixels = self.0.step(frame.input(0, REVERSE) != 0);
        frame.present(Pixels::Rgb565(&pixels));
        let samples: [_; SAMPLE_RATE / FPS] = std::array::from_fn(|i| {
            let left = if i % 100 < 50 { 2048 } else { -2048 };
            StereoSample { left, right: -left }
        });
        frame.write_audio(&samples)?;
        Ok(Step::Continue)
    }

    fn reset(&mut self) {
        self.0 = Machine::default();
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
        if watch.target() != location {
            return Err("expected display byte zero".into());
        }
        watch.begin_frame();
        // This fixture commits exactly one column store per step. For a CPU,
        // instrument the store itself, not a before/after frame comparison.
        let before = self.0.column;
        let result = self.run_frame(frame)?;
        watch.store(location, 0, None, before, self.0.column);
        Ok(result)
    }
}
