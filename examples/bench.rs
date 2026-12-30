//! Synthetic SDK throughput, not a hardware correctness test.
use native_retroflux_dc::Core;
use retroflux_sdk::{Content, CoreError};
use retroflux_test_host::bench::{self, Inputs};

fn main() -> Result<(), CoreError> {
    if std::env::args_os().len() != 1 {
        return Err(
            "the bar benchmark accepts no content; use profile_replay for CHD captures".into(),
        );
    }
    let inputs = Inputs::Synthetic {
        warmup: 30,
        frames: 600,
    };
    bench::run::<Core>("bar", Content::None, inputs)?.print()
}
