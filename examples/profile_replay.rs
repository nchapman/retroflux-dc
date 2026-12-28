//! Private CHD/RFR capture for Lab. See docs/profiling.md. The SDK's
//! bench::replay_digest accepts in-memory content, not path-backed discs.
#[cfg(all(feature = "timeline", any(test, not(feature = "profile"))))]
#[path = "profile_replay/timeline.rs"]
#[cfg_attr(
    feature = "profile",
    allow(dead_code, reason = "tests alone use it in a build that counts work")
)]
mod timeline;
#[path = "profile_replay/window.rs"]
mod window;
use native_retroflux_dc::Core;
use retroflux_compare::capture::Capture;
use retroflux_core::Session;
use retroflux_recording::{ControllerLayout, Frame, Replay, content_id};
use retroflux_sdk::{NativeSession, Step};
use serde_json::{Value, json};
use std::{env, fs, path::Path};

type Result<T> = std::result::Result<T, retroflux_sdk::CoreError>;

fn inputs(disc: &Path, recording: &Path) -> Result<(Vec<Frame>, Value)> {
    let mut replay = Replay::open(recording)?;
    let id = content_id(Some(fs::File::open(disc)?))?;
    replay.check_content(id)?;
    let ports = vec![(0, 1), (1, 0), (2, 0), (3, 0)];
    replay.check_layout(
        false,
        &ControllerLayout {
            reference: ports.clone(),
            candidate: ports,
        },
    )?;
    let n = replay.remaining_frames();
    if !(1..=100_000).contains(&n) {
        return Err("expected 1..=100000 frames".into());
    }
    let mut frames = Vec::with_capacity(n as usize);
    for _ in 0..n {
        frames.push(Frame(replay.read_frame()?));
    }
    let case = json!({
        "name":"ntsc/replay", "first":1,
        "content_id":blake3::Hash::from(id).to_string(),
        "recording_checksum":blake3::Hash::from(replay.checksum()).to_string()
    });
    Ok((frames, case))
}

fn region(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes())
        .update(bytes);
}

// Hash normalized Lab observations, including repeat/skip behavior, on a
// fresh session. This is a regression gate, not Flycast acceptance.
fn verify(mut session: NativeSession<Core>, frames: &[Frame], case: &mut Value) -> Result<()> {
    let mut capture = Capture::default();
    let mut hash = blake3::Hasher::new();
    hash.update(b"retroflux.dc.profile.v1");
    region(&mut hash, format!("{:?}", session.av_info()).as_bytes());
    #[cfg(feature = "profile")]
    let mut series = std::collections::BTreeMap::<_, Vec<_>>::new();
    #[cfg(feature = "profile")]
    native_retroflux_dc::profile::take();
    for (i, mut frame) in frames.iter().copied().enumerate() {
        capture.begin();
        if session.step(&mut capture.host(&mut frame))? != Step::Continue {
            return Err(format!("shutdown verifying frame {}", i + 1).into());
        }
        #[cfg(feature = "profile")]
        for (key, value) in native_retroflux_dc::profile::take() {
            series.entry(key).or_default().push(value);
        }
        let out = capture.finish()?;
        for bytes in [out.video, out.audio, out.av.unwrap_or_default()] {
            region(&mut hash, bytes);
        }
        hash.update(&(out.configurations as u64).to_le_bytes());
    }
    let mut state = vec![0; session.state_bytes()];
    session.serialize(&mut state)?;
    region(&mut hash, &state);
    region(&mut hash, session.system_ram());
    for cells in [session.battery(), session.rtc()] {
        state.clear();
        state.extend(cells.iter().map(std::cell::Cell::get));
        region(&mut hash, &state);
    }
    case["digest"] = json!(hash.finalize().to_string());
    #[cfg(feature = "profile")]
    {
        case["counters"] = json!(series);
    }
    Ok(())
}

#[cfg(not(feature = "profile"))]
#[inline(never)]
fn profile_window(session: &mut NativeSession<Core>, frames: &[Frame]) -> Result<Vec<u64>> {
    use retroflux_test_host::{AudioCount, LatestAv, VideoCount};
    let mut video = VideoCount::default();
    let mut audio = AudioCount::default();
    let mut av = LatestAv::default();
    let mut times = Vec::with_capacity(frames.len());
    for (i, mut frame) in frames.iter().copied().enumerate() {
        let mut host = std::hint::black_box(retroflux_core::Host {
            input: &mut frame,
            video: &mut video,
            audio: &mut audio,
            av: &mut av,
        });
        let start = std::time::Instant::now();
        let step = session.step(&mut host)?;
        times.push(start.elapsed().as_nanos().max(1).try_into()?);
        #[cfg(feature = "timeline")]
        timeline::record(times[i], &native_retroflux_dc::timeline::take());
        if step != Step::Continue {
            return Err(format!("shutdown timing frame {}", i + 1).into());
        }
    }
    Ok(times)
}

#[cfg(any(feature = "profile", test))]
fn merge(mut timing: Value, mut counted: Value, n: usize) -> Result<Value> {
    let counters = counted["cases"][0]
        .as_object_mut()
        .and_then(|c| c.remove("counters"))
        .ok_or("missing counters")?;
    let trials = timing["cases"][0]
        .as_object_mut()
        .and_then(|c| c.remove("trials"))
        .ok_or("missing trials")?;
    let valid = trials.as_array().is_some_and(|rows| {
        !rows.is_empty()
            && rows.iter().all(|row| {
                row.as_array().is_some_and(|r| {
                    r.len() == n && r.iter().all(|v| v.as_u64().is_some_and(|ns| ns > 0))
                })
            })
    });
    if !valid || counted != timing {
        return Err("timing build, route or verification digest mismatch".into());
    }
    counted["cases"][0]["trials"] = trials;
    counted["cases"][0]["counters"] = counters;
    Ok(counted)
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or("expected CHD or mode")?;
    let windowed = mode == "--window";
    let disc = fs::canonicalize(if windowed || mode == "--prepare" {
        args.next().ok_or("expected CHD")?
    } else {
        mode.clone()
    })?;
    if mode == "--prepare" {
        #[cfg(not(feature = "profile"))]
        return window::prepare(&disc, args);
        #[cfg(feature = "profile")]
        return Err("prepare with an uninstrumented release".into());
    }
    let recording = args.next().ok_or("expected RFR")?;
    #[cfg(feature = "profile")]
    let timing: Value = {
        use std::io::Read;
        let file = fs::File::open(args.next().ok_or("expected timing capture")?)?;
        if file.metadata()?.len() > 32 << 20 {
            return Err("oversized timing capture".into());
        }
        serde_json::from_reader(file.take(32 << 20))?
    };
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    // Which CPU to run, as the option has it.
    let cpu = env::var("DC_CPU").unwrap_or_default();
    let options = [("retroflux_dc_cpu", cpu.as_str())];
    let options = &options[..usize::from(!cpu.is_empty())];
    let mut session = NativeSession::load_path(&disc, options, &[])?;
    let mut window = None;
    let (frames, case) = if windowed {
        let mut loaded = window::Window::load(Path::new(&recording), &session)?;
        loaded.restore(&mut session)?;
        let data = (std::mem::take(&mut loaded.frames), loaded.case.take());
        window = Some(loaded);
        data
    } else {
        inputs(&disc, Path::new(&recording))?
    };
    let mut capture = json!({"schema":"retroflux.profile.v1", "project":env!("CARGO_PKG_NAME"),
        "revision":env::var("DC_REVISION")?, "toolchain":env::var("DC_TOOLCHAIN")?, "cases":[case]});
    let case = &mut capture["cases"][0];
    #[cfg(not(feature = "profile"))]
    {
        #[cfg(feature = "timeline")]
        native_retroflux_dc::timeline::take();
        case["trials"] = json!([profile_window(&mut session, &frames)?]);
        #[cfg(feature = "timeline")]
        {
            case["counters"] = json!(timeline::finish());
        }
        drop(session);
        session = NativeSession::load_path(&disc, options, &[])?;
        if let Some(w) = &window {
            w.restore(&mut session)?;
        }
    }
    drop(window);
    verify(session, &frames, case)?;
    #[cfg(feature = "profile")]
    let capture = merge(timing, capture, frames.len())?;
    println!("{capture}");
    Ok(())
}

#[cfg(test)]
#[test]
fn cannot_attach_counts_to_a_different_replay_or_partial_trial() {
    let timing = json!({"cases":[{"digest":"a","trials":[[1,2]]}]});
    let mut counts = json!({"cases":[{"digest":"a","counters":{"work":[1,1]}}]});
    assert!(merge(timing.clone(), counts.clone(), 2).is_ok());
    assert!(merge(timing.clone(), counts.clone(), 3).is_err());
    counts["cases"][0]["digest"] = json!("b");
    assert!(merge(timing, counts, 2).is_err());
}
