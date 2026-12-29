//! A host that lends its device sees what one that takes pixels does. Either
//! way that is Vulkan's, or OpenGL ES's if `RETROFLUX_DC_GPU` is `gles`.
use native_retroflux_dc::{Core, REVERSE};
use retroflux_audio::AudioRecorder;
use retroflux_core::{AvInfo, AvSink, VideoSink};
use retroflux_libretro::{HardwareApi, OffscreenVideo};
use retroflux_sdk::{Api, Content, NativeSession};
use retroflux_test_host::{LatestAv, TestHost};
use retroflux_video::FrameRecorder;
use std::fs;

#[path = "probes/chd.rs"]
mod chd;
#[path = "probes/tile.rs"]
mod tile;

type Lent = OffscreenVideo<FrameRecorder>;
type Host<V, A = LatestAv> = TestHost<Core, V, AudioRecorder, A>;

fn uses_gles() -> bool {
    std::env::var("RETROFLUX_DC_GPU").is_ok_and(|kind| kind == "gles")
}

fn lent() -> Lent {
    #[cfg(target_os = "linux")]
    if uses_gles() {
        return OffscreenVideo::with_api(FrameRecorder::default(), HardwareApi::OffscreenGles);
    }
    OffscreenVideo::with_api(FrameRecorder::default(), HardwareApi::Vulkan)
}

fn load<V: VideoSink, A: AvSink>(disc: &[u8], video: V, av: A) -> Host<V, A> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disc.chd");
    fs::write(&path, disc).unwrap();
    let session = NativeSession::<Core>::load_path(&path, &[], &[]).unwrap();
    TestHost::from_session(session, video, AudioRecorder::default(), av)
}

/// The size of the last frame, and its pixels without their unused byte.
fn shown(video: &FrameRecorder) -> (u32, u32, Vec<u32>) {
    let frame = video.last_frame().expect("a frame");
    let pixels = frame.data.as_chunks::<4>().0.iter();
    let pixels = pixels.map(|p| u32::from_ne_bytes(*p) & 0xff_ffff);
    (frame.width, frame.height, pixels.collect())
}

fn assert_same<A: AvSink>(pixels: &mut Host<FrameRecorder, A>, device: &mut Host<Lent, A>) {
    let same_kind = match device.video.backend() {
        Some(Api::Gles(_)) => uses_gles(),
        Some(Api::Vulkan(_)) => !uses_gles(),
        _ => false,
    };
    assert!(same_kind);
    assert!(shown(&pixels.video) == shown(device.video.inner()));
    assert!(pixels.audio.samples() == device.audio.samples());
    assert!(pixels.session().system_ram() == device.session().system_ram());
    assert!(pixels.session().video_ram() == device.session().video_ram());
    assert!(pixels.capture_state().unwrap() == device.capture_state().unwrap());
}

#[test]
fn a_lent_device_gives_the_same_frames_sound_and_state() {
    let disc = tile::disc();
    let mut pixels = load(&disc, FrameRecorder::default(), LatestAv::default());
    let mut device = load(&disc, lent(), LatestAv::default());
    let start = pixels.capture_state().unwrap();
    let mut state = Vec::new();
    for i in 0..14 {
        match i {
            3 => state = pixels.capture_state().unwrap(),
            6 => {
                pixels.restore_state(&state).unwrap();
                device.restore_state(&state).unwrap();
            }
            8 => {
                pixels.reset().unwrap();
                device.reset().unwrap();
            }
            // As when the host lost the device, and got another one. The
            // guest draws its picture again.
            10 => {
                device.video = lent();
                pixels.restore_state(&start).unwrap();
                device.restore_state(&start).unwrap();
            }
            _ => (),
        }
        pixels.run_frames(1).unwrap();
        device.run_frames(1).unwrap();
        assert_same(&mut pixels, &mut device);
    }
    let (width, height, colors) = shown(device.video.inner());
    assert_eq!((width, height), (64, 32));
    assert!(colors.iter().any(|&c| c != colors[0]));
}

#[test]
fn neither_host_is_shown_anything_until_there_is_a_picture() {
    let disc = chd::display_disc(false);
    let mut pixels = load(&disc, FrameRecorder::default(), LatestAv::default());
    let mut device = load(&disc, lent(), LatestAv::default());
    pixels.run_frames(2).unwrap();
    device.run_frames(2).unwrap();
    assert_eq!(pixels.video.presentations(), 0);
    assert_eq!(device.video.inner().presentations(), 0);
}

#[test]
fn a_host_that_keeps_its_size_gets_the_picture_stretched() {
    #[derive(Default)]
    struct Fixed;
    impl AvSink for Fixed {
        fn configure(&mut self, mode: AvInfo) -> bool {
            (mode.geometry.width, mode.geometry.height) == (640, 480)
        }
    }
    let disc = tile::disc();
    let mut pixels = load(&disc, FrameRecorder::default(), Fixed);
    let mut device = load(&disc, lent(), Fixed);
    pixels.run_frames(2).unwrap();
    device.run_frames(2).unwrap();
    assert_same(&mut pixels, &mut device);
    let (width, height, colors) = shown(device.video.inner());
    assert_eq!((width, height), (640, 480));
    assert!(colors.iter().any(|&c| c != colors[0]));
}

#[test]
fn a_lent_device_shows_the_bar_without_a_disc() {
    let audio = AudioRecorder::default;
    let mut pixels: Host<_> =
        TestHost::<Core>::load_streaming(Content::None, FrameRecorder::default(), audio()).unwrap();
    let mut device: Host<_> =
        TestHost::<Core>::load_streaming(Content::None, lent(), audio()).unwrap();
    for i in 0..4 {
        pixels.input.push([((0, REVERSE), i & 1)].into());
        device.input.push([((0, REVERSE), i & 1)].into());
        pixels.run_frames(1).unwrap();
        device.run_frames(1).unwrap();
        assert_same(&mut pixels, &mut device);
    }
}
