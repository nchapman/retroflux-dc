//! Exercise the SDK's full-path route without a BIOS or commercial software.
use native_retroflux_dc::{Core, Dreamcast};
use retroflux_sdk::{
    AnalogAxis, AnalogStick, Button, Content, Control, Emulator, Load, NativeSession, PixelFormat,
};
use retroflux_test_host::TestHost;
use std::{
    fs,
    io::{Seek, Write},
    path::Path,
};

#[path = "probes/chd.rs"]
mod chd;
use chd::disc;

fn load(path: &Path) -> TestHost<Core> {
    TestHost::<Core>::load(Load::path(path)).unwrap()
}

#[cfg(feature = "timing-controls")]
#[test]
fn timing_override_requires_interpreter_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timing.chd");
    fs::write(&path, disc()).unwrap();
    let load = Load::path(&path);
    let timing = ("retroflux_dc_timing", "render-95");
    let cpu = "retroflux_dc_cpu";
    assert!(load.options(&[timing]).build::<Core>().is_err());
    let mut host = TestHost::<Core>::load(load.options(&[timing, (cpu, "interpreter")])).unwrap();
    assert!(host.session_mut().set_option(cpu, "recompiler").is_err());
    assert!(host.session_mut().set_option(timing.0, "exact").is_err());
    host.run_frames(1).unwrap();
}

#[test]
fn display_enable_alone_does_not_present_a_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idle.chd");
    fs::write(&path, chd::display_disc(false)).unwrap();
    let mut host = load(&path);
    host.run_frames(2).unwrap();
    assert!(host.video.last_frame().is_none());
    assert!(!host.audio.samples().is_empty());
}

#[test]
fn sdk_boot_replay_and_independent_a1_persistence() {
    assert_eq!(Core::INFO.extensions, ["chd"]);
    assert!(NativeSession::<Core>::load(Content::Bytes(&disc())).is_err());
    let path = std::env::temp_dir().join(format!("retroflux-dc-{}.CHD", std::process::id()));
    let mut file = fs::File::create_new(&path).unwrap();
    file.write_all(b"invalid").unwrap();
    assert!(NativeSession::<Core>::load(Load::path(&path)).is_err());
    file.rewind().unwrap();
    file.write_all(&disc()).unwrap();
    drop(file);
    let mut direct = Dreamcast::from_chd(&path).unwrap();
    let mut host = load(&path);
    assert_eq!(
        host.session().av_info().frames_per_second,
        200_000_000. / (263. * 12711.)
    );
    fs::remove_file(path).unwrap();
    assert_eq!(host.session().system_ram().len(), 16 << 20);
    assert_eq!(host.session().video_ram().len(), 8 << 20);
    let mut save = host.save_ram().unwrap();
    assert_eq!(save.len(), 128 << 10);
    assert!(save.iter().any(|&x| x != 0));
    save[0] = 42;
    host.restore_save_ram(&save).unwrap();
    host.input.push(
        [
            ((0, Button::A.control()), 1),
            ((0, Button::R2.control()), 1),
            (
                (0, Control::analog(AnalogStick::Left, AnalogAxis::X)),
                20000,
            ),
            ((0, Control::analog_button(Button::L2)), 123),
        ]
        .into(),
    );
    host.run_frames(1).unwrap();
    let frame = host.video.last_frame().unwrap();
    assert_eq!(
        (frame.width, frame.height, frame.format),
        (32, 8, PixelFormat::Xrgb8888)
    );
    assert_eq!(&frame.data[..4], &0xff000000u32.to_ne_bytes());
    assert_eq!(host.session().av_info().sample_rate_hz, 44100.0);
    assert_eq!(host.audio.samples().len(), 737);
    assert_eq!(host.session().state_bytes(), 64 << 20);
    let mut state = vec![0xaa; 64 << 20];
    host.session().serialize(&mut state).unwrap();
    let n = u32::from_le_bytes(state[..4].try_into().unwrap()) as usize;
    // Check actual input delivered to Maple, imported storage, audio drain and
    // scheduler phase, not just two adapters agreeing on the same bug.
    assert!(direct.load_vmu(&save));
    direct.set_input(2, 17747, 0, 246, 65534);
    direct.run_cycles(3_343_424).unwrap();
    assert_eq!(direct.drain_audio().count(), 737);
    assert!(direct.save_state().unwrap() == state[4..4 + n]);
    drop(direct);
    assert!(state[4 + n..].iter().all(|b| *b == 0));
    host.run_frames(1).unwrap();
    let expected = host.capture_state().unwrap();
    host.restore_state(&state).unwrap();
    host.run_frames(1).unwrap();
    assert!(host.capture_state().unwrap() == expected);
    state[4] ^= 1;
    assert!(host.restore_state(&state).is_err());
    state[4] ^= 1;
    state[4 + n] = 1;
    assert!(host.restore_state(&state).is_err());
    state[4 + n] = 0;
    state[0..4].fill(255);
    assert!(host.restore_state(&state).is_err());
    assert!(host.capture_state().unwrap() == expected);
    save[1] = 23;
    host.restore_save_ram(&save).unwrap();
    host.restore_state(&expected).unwrap();
    host.run_frames(1).unwrap();
    assert!(host.save_ram().unwrap() == save);
    host.reset().unwrap();
    host.run_frames(1).unwrap();
    assert!(host.save_ram().unwrap() == save);
}

#[test]
fn the_host_gets_an_empty_card_back_formatted() {
    let mut host = load_disc("card");
    let formatted = host.save_ram().unwrap();
    host.restore_save_ram(&vec![0; formatted.len()]).unwrap();
    host.run_frames(1).unwrap();
    assert!(host.save_ram().unwrap() == formatted);
}

fn load_disc(name: &str) -> TestHost<Core> {
    let name = format!("retroflux-dc-{name}-{}.chd", std::process::id());
    let path = std::env::temp_dir().join(name);
    fs::write(&path, disc()).unwrap();
    let host = load(&path);
    fs::remove_file(path).unwrap();
    host
}

#[test]
fn a_card_that_the_host_replaces_while_a_game_runs_arrives_soon() {
    let mut host = load_disc("swap");
    host.run_frames(5).unwrap();
    let original = host.save_ram().unwrap();
    // Wherever the first difference is.
    for at in [0, original.len() / 2, original.len() - 1] {
        let mut other = original.clone();
        other[at] ^= 1;
        host.restore_save_ram(&other).unwrap();
        host.run_frames(16).unwrap();
        assert!(contains(&host.capture_state().unwrap(), &other), "{at}");
    }
}

#[test]
fn a_card_that_the_host_replaces_before_going_on_arrives_at_once() {
    let mut host = load_disc("replace");
    host.run_frames(5).unwrap();
    let state = host.capture_state().unwrap();
    let mut card = host.save_ram().unwrap();
    for resets in [false, true] {
        *card.last_mut().unwrap() ^= 1;
        host.restore_save_ram(&card).unwrap();
        if resets {
            host.reset().unwrap();
        } else {
            host.restore_state(&state).unwrap();
        }
        host.run_frames(1).unwrap();
        assert!(contains(&host.capture_state().unwrap(), &card), "{resets}");
    }
}

fn contains(state: &[u8], card: &[u8]) -> bool {
    let first = &card[..64];
    let mut starts = state.windows(64).enumerate().filter(|(_, w)| *w == first);
    starts.any(|(i, _)| state[i..].starts_with(card))
}

#[test]
#[ignore = "set RETROFLUX_DC_CHD to an authorized local image"]
fn local_chd_matches_direct_execution() {
    let path = std::path::PathBuf::from(std::env::var_os("RETROFLUX_DC_CHD").unwrap())
        .canonicalize()
        .unwrap();
    let mut host = load(&path);
    let mut direct = Dreamcast::from_chd(&path).unwrap();
    // Boot can leave the first field blank. Compare every field until an
    // image arrives, and fail if both paths silently stop presenting.
    for _ in 0..10 {
        let start = host.audio.samples().len();
        host.run_frames(1).unwrap();
        let display = direct.run_field().unwrap();
        assert_eq!(host.video.last_frame().is_some(), display);
        assert!(
            direct.drain_audio().eq(host.audio.samples()[start..]
                .iter()
                .map(|s| [s.left, s.right]))
        );
        assert!(host.session().system_ram() == direct.ram());
        assert!(host.save_ram().unwrap() == direct.vmu());
        if !display {
            continue;
        }
        let (width, height, pixels, _) = direct.displayed_frame().unwrap();
        let frame = host.video.last_frame().unwrap();
        assert_eq!(
            (width, height),
            (frame.width as usize, frame.height as usize)
        );
        assert!(
            frame
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .eq(pixels.iter().map(|p| p.to_ne_bytes()))
        );
        return;
    }
    panic!("no image in first ten boot fields");
}
