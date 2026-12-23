//! Exercise the SDK's full-path route without a BIOS or commercial software.
use native_retroflux_dc::{Core, Dreamcast};
use retroflux_core::PixelFormat;
use retroflux_sdk::{Button, Content, Control, Device, Emulator, NativeSession};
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
    let session = NativeSession::<Core>::load_path(path, &[], &[]).unwrap();
    TestHost::from_session(
        session,
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

#[test]
fn sdk_boot_replay_and_independent_a1_persistence() {
    assert_eq!(Core::INFO.extensions, ["chd"]);
    assert!(NativeSession::<Core>::load(Content::Bytes(&disc())).is_err());
    let path = std::env::temp_dir().join(format!("retroflux-dc-{}.CHD", std::process::id()));
    let mut file = fs::File::create_new(&path).unwrap();
    file.write_all(b"invalid").unwrap();
    assert!(NativeSession::<Core>::load_path(&path, &[], &[]).is_err());
    file.rewind().unwrap();
    file.write_all(&disc()).unwrap();
    drop(file);
    let mut direct = Dreamcast::from_chd(&path).unwrap();
    let mut host = load(&path);
    fs::remove_file(path).unwrap();
    assert_eq!(host.session().system_ram().len(), 16 << 20);
    assert_eq!(host.session().video_ram().len(), 8 << 20);
    let mut save = host.save_ram().unwrap();
    assert_eq!(save.len(), 128 << 10);
    assert!(save.iter().any(|&x| x != 0));
    save[0] = 42;
    host.restore_save_ram(&save).unwrap();
    let analog = |index, id| Control {
        device: Device::Analog,
        index,
        id,
    };
    host.input.push(
        [
            ((0, Button::A.control()), 1),
            ((0, Button::R2.control()), 1),
            ((0, analog(0, 0)), 20000),
            ((0, analog(2, Button::L2 as u32)), 123),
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
    assert_eq!(host.audio.samples().len(), 735);
    assert_eq!(host.session().state_bytes(), 64 << 20);
    let mut state = vec![0xaa; 64 << 20];
    host.session().serialize(&mut state).unwrap();
    let n = u32::from_le_bytes(state[..4].try_into().unwrap()) as usize;
    // Check actual input delivered to Maple, imported storage, audio drain and
    // scheduler phase, not just two adapters agreeing on the same bug.
    assert!(direct.load_vmu(&save));
    direct.set_input(2, 17747, 0, 246, 65534);
    direct.run_cycles(3_336_375).unwrap();
    assert_eq!(direct.drain_audio().count(), 735);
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
#[ignore = "set RETROFLUX_DC_CHD to an authorized local image"]
fn local_chd_matches_direct_execution() {
    let path = std::path::PathBuf::from(std::env::var_os("RETROFLUX_DC_CHD").unwrap())
        .canonicalize()
        .unwrap();
    let mut host = load(&path);
    let mut direct = Dreamcast::from_chd(&path).unwrap();
    host.run_frames(1).unwrap();
    direct.run_cycles(3_336_375).unwrap();
    let (width, height, pixels) = direct.scanout();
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
    assert!(
        direct
            .drain_audio()
            .eq(host.audio.samples().iter().map(|s| [s.left, s.right]))
    );
    assert!(host.session().system_ram() == direct.ram());
    assert!(host.save_ram().unwrap() == direct.vmu());
}
