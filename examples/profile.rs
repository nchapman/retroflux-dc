//! Capture one synthetic route for offline Lab analysis. Not a hardware benchmark.
use native_retroflux_dc::Core;
use retroflux_sdk::{Content, CoreError, Step};
use retroflux_test_host::{TestHost, bench};
use serde_json::{Value, json};
use std::io::Read;

const FRAMES: usize = 120;

fn main() -> Result<(), CoreError> {
    let mut args = std::env::args_os().skip(1);
    let mut host = TestHost::<Core>::load_counting(Content::None)?;
    // The public SDK pin provides the verification replay through bench::run.
    // Discard its aggregate timing; only the separate timing build supplies trials.
    let digest = bench::run::<Core>(
        "bar",
        Content::None,
        bench::Inputs::Synthetic {
            warmup: 0,
            frames: FRAMES,
        },
    )?
    .digest;
    let mut capture = json!({
        "schema": "retroflux.profile.v1",
        "project": env!("CARGO_PKG_NAME"),
        "revision": env!("CARGO_PKG_VERSION"),
        "toolchain": "synthetic demo",
        "cases": [{
            "name": "synthetic/bar",
            "content_id": "0".repeat(64), // No cartridge.
            "recording_checksum": "0".repeat(64), // No recording.
            "digest": digest,
            "first": 1,
        }],
    });
    if cfg!(feature = "profile") {
        let path = args
            .next()
            .ok_or("expected the uninstrumented timing capture path")?;
        if args.next().is_some() {
            return Err("expected only the timing capture path".into());
        }
        const MAX_TIMING_BYTES: u64 = 16 * 1024;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_TIMING_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_TIMING_BYTES {
            return Err("synthetic timing capture exceeds 16 KiB".into());
        }
        let mut timing: Value = serde_json::from_slice(&bytes)?;
        let trials = timing
            .get_mut("cases")
            .and_then(|cases| cases.get_mut(0))
            .and_then(Value::as_object_mut)
            .and_then(|case| case.remove("trials"))
            .ok_or("missing timing trials")?;
        // Verify the replay and fixed fixture metadata before mixing the passes.
        if timing != capture || trials[0].as_array().map(Vec::len) != Some(FRAMES) {
            return Err("timing capture does not match the synthetic replay".into());
        }
        capture["cases"][0]["trials"] = trials;
    } else if args.next().is_some() {
        return Err("the timing build takes no arguments".into());
    }

    #[cfg(feature = "profile")]
    let mut counters = std::collections::BTreeMap::<_, Vec<_>>::new();
    #[cfg(feature = "profile")]
    native_retroflux_dc::profile::take(); // Discard the benchmark and verification passes.
    #[cfg(not(feature = "profile"))]
    let mut times = Vec::new();
    for _ in 0..FRAMES {
        #[cfg(not(feature = "profile"))]
        let start = std::time::Instant::now();
        let step = host.run_frames(1)?;
        #[cfg(not(feature = "profile"))]
        times.push(start.elapsed().as_nanos().max(1));
        if step != Step::Continue {
            return Err("unexpected shutdown in synthetic replay".into());
        }
        #[cfg(feature = "profile")]
        for (name, count) in native_retroflux_dc::profile::take() {
            counters.entry(name).or_default().push(count);
        }
    }
    #[cfg(feature = "profile")]
    {
        capture["cases"][0]["counters"] = json!(counters);
    }
    #[cfg(not(feature = "profile"))]
    {
        capture["cases"][0]["trials"] = json!([times]);
    }
    println!("{capture}");
    Ok(())
}
