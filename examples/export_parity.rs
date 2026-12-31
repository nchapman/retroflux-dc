//! Compare the SDK directly with this workspace's trusted release export.
use native_retroflux_dc::{Core, Dreamcast, EXPORT_GEOMETRY};
use retroflux_compare::{
    Channel,
    parity::{Parity, buttons},
};
use retroflux_libretro::{Directories, LibretroCore, LibretroSession, MemoryRegion};
use retroflux_sdk::{Button, Load, NativeSession};
use std::{env, fs, path::Path};

#[path = "../tests/probes/chd.rs"]
mod chd;
#[path = "../tests/probes/tile.rs"]
mod tile;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Pair = Parity<Core, LibretroSession>;

#[allow(
    unsafe_code,
    reason = "Open only our freshly built sibling SDK export in this ABI test"
)]
fn start(path: &Path, root: &Path) -> Result<Pair> {
    let library = env::current_exe()?
        .parent()
        .and_then(Path::parent)
        .ok_or("missing build directory")?
        .join(format!(
            "{}retroflux_dc_libretro{}",
            env::consts::DLL_PREFIX,
            env::consts::DLL_SUFFIX
        ));
    let native = NativeSession::<Core>::load(Load::path(path))?;
    // SAFETY: The build task produces this trusted synchronous ABI implementation.
    // Only one session is live, on this thread, and close deinitializes callbacks.
    let plugin = unsafe { LibretroCore::open_reusable(library)? };
    Ok(Parity::start_with_geometry(
        native,
        EXPORT_GEOMETRY,
        |host| {
            let mut session = plugin.start_with_options(
                host,
                Some(path),
                Directories {
                    system: root.join("system"),
                    save: root.join("save"),
                },
                Default::default(),
            )?;
            let ports: Vec<_> = session
                .controllers()
                .iter()
                .map(|c| (c.port, c.id, c.description.as_str()))
                .collect();
            assert_eq!(
                ports,
                [
                    (0, 1, "Dreamcast Controller"),
                    (1, 0, "Disconnected"),
                    (2, 0, "Disconnected"),
                    (3, 0, "Disconnected"),
                ]
            );
            // Apply the same explicit A–D layout required by the pilot recording.
            for (port, device) in [(0, 1), (1, 0), (2, 0), (3, 0)] {
                session.set_controller(host, port, device)?;
            }
            Ok(session)
        },
    )?)
}

// Original IP program: submit a Maple poll repeatedly, wait for each DMA
// completion and publish active-low buttons to the first RGB565 pixel.
fn controller_disc() -> Vec<u8> {
    let mut image = chd::disc();
    let ip = &mut image[3 * 4 * 2448..];
    let mut words = Vec::<u16>::new();
    let mut literal = 0x380;
    let mut constant = |words: &mut Vec<u16>, reg: u16, value: u32| {
        let base = (0x304 + words.len() * 2) & !3;
        words.push(0xd000 | reg << 8 | ((literal - base) / 4) as u16);
        ip[literal..literal + 4].copy_from_slice(&value.to_le_bytes());
        literal += 4;
    };
    for (address, value) in [
        (0xa05f805c, 0x101c0f),
        (0xa05f8044, 5),
        (0xa05f80e8, 0),
        (0xa05f6c04, 0x0c008540),
        (0xa05f6c14, 1),
    ] {
        constant(&mut words, 1, address);
        constant(&mut words, 2, value);
        words.push(0x2122);
    }
    constant(&mut words, 1, 0xa05f6c18);
    // One read-before-write transaction at boot. Switch MDSTAR to the
    // controller-only loop after both VMU replies have reached guest RAM.
    words.extend([0x2122, 0x6012, 0x2008, 0x8bfc]);
    constant(&mut words, 5, 0xa05f6c04);
    constant(&mut words, 6, 0x0c008500);
    words.push(0x2562);
    constant(&mut words, 3, 0xac008608);
    constant(&mut words, 4, 0xa5000000);
    words.extend([
        0x2122, 0x6012, 0x2008, 0x8bfc, 0x6032, 0x2402, 0xaff8, 0x0009,
    ]);
    for (dst, word) in ip[0x300..].as_chunks_mut::<2>().0.iter_mut().zip(words) {
        *dst = word.to_le_bytes();
    }
    let command: [u32; 4] = [0x80000001, 0x0c008600, 0x01002009, 0x01000000];
    ip[0x500..0x510].copy_from_slice(&command.map(u32::to_le_bytes).concat());
    let card: [u32; 11] = [
        2, 0x0c008800, 0x0200010b, 0x02000000, 0x07000000, 0x80000003, 0x0c008640, 0x0300010c,
        0x02000000, 0x07000200, 0xdeadbeef,
    ];
    ip[0x540..0x56c].copy_from_slice(&card.map(u32::to_le_bytes).concat());
    image
}

fn retail(path: &Path, root: &Path, frames: usize) -> Result<()> {
    let mut pair = start(path, root)?;
    let mut audible = 0;
    let mut changes = 0;
    let mut previous = None;
    for i in 0..frames {
        let out = pair.step(buttons(&[]))?;
        if out.audio.iter().any(|&b| b != 0) {
            audible += 1;
        }
        let hash = blake3::hash(out.screen);
        if previous.replace(hash).is_some_and(|h| h != hash) {
            changes += 1;
        }
        if i == frames / 2 {
            let state = pair.checkpoint()?;
            pair.restore(&state)?;
            assert!(state == pair.checkpoint()?);
        }
    }
    pair.memory(Channel::System, |s, h| {
        s.read_memory(h, MemoryRegion::SystemRam)
    })?;
    pair.memory(Channel::Vram, |s, h| {
        s.read_memory(h, MemoryRegion::VideoRam)
    })?;
    let battery = pair.battery()?;
    pair.checkpoint()?;
    pair.reset(LibretroSession::reset)?;
    pair.step(buttons(&[]))?;
    assert!(pair.battery()? == battery);
    pair.close(LibretroSession::close)?;
    println!(
        "retail SDK/export matched: {frames} neutral frames, {changes} screen changes, {audible} audible frames, RAM, VRAM, state, cross-restore, reset and A1"
    );
    Ok(())
}

// Diagnostic only. No prefix extension, state loads, save import or new inputs.
fn replay(path: &Path, root: &Path, recording: &Path) -> Result<()> {
    use retroflux_recording::{ControllerLayout, Frame, Replay, content_id};
    let mut inputs = Replay::open(recording)?;
    inputs.check_content(content_id(Some(fs::File::open(path)?))?)?;
    let ports = vec![(0, 1), (1, 0), (2, 0), (3, 0)];
    inputs.check_layout(
        false,
        &ControllerLayout {
            reference: ports.clone(),
            candidate: ports,
        },
    )?;
    let frames = inputs.remaining_frames();
    if frames == 0 {
        return Err("empty replay".into());
    }
    let mut pair = start(path, root)?;
    let mut active = 0;
    let mut audible = 0;
    let mut changes = 0;
    let mut last = None;
    let mut times = Vec::new();
    for frame in 1..=frames {
        let input = Frame(inputs.read_frame()?);
        active += usize::from(input != Frame::default());
        let start = std::time::Instant::now();
        let out = pair.step(input)?;
        times.push(start.elapsed());
        audible += usize::from(out.audio.iter().any(|&v| v != 0));
        let hash = blake3::hash(out.screen);
        changes += usize::from(last.replace(hash).is_some_and(|prev| prev != hash));
        if frame % 300 == 0 || frame == frames {
            println!(
                "SDK/export {frame}/{frames}: {active} active inputs, {audible} audible frames, {changes} image changes"
            );
        }
    }
    pair.memory(Channel::System, |s, h| {
        s.read_memory(h, MemoryRegion::SystemRam)
    })?;
    pair.memory(Channel::Vram, |s, h| {
        s.read_memory(h, MemoryRegion::VideoRam)
    })?;
    pair.battery()?;
    pair.checkpoint()?;
    pair.close(LibretroSession::close)?;
    times.sort_unstable();
    let percentile = |p| times[(times.len() - 1) * p / 100];
    println!(
        "diagnostic SDK/export match, paired step p50={:?} p95={:?} p99={:?}; no Flycast comparison",
        percentile(50usize),
        percentile(95),
        percentile(99)
    );
    Ok(())
}

fn draw_tile(root: &Path) -> Result<()> {
    let path = root.join("tile.chd");
    fs::write(&path, tile::disc())?;
    let mut direct = Dreamcast::from_chd(&path)?;
    for _ in 0..2 {
        direct.run_cycles(3_333_333)?;
        let (w, h, pixels) = direct.scanout();
        assert_eq!((w, h), (64, 32));
        assert_eq!(pixels[0], 0xff000000);
        assert_eq!(pixels[31 * 64 + 63], 0xffe0e070);
        // RGB565 (28,56,14) of a planar texture is widened by repeating bits;
        // only guest readback drops the low bits of the RGBA8 target.
        let (_, _, image, _) = direct.displayed_frame().unwrap();
        assert_eq!(image[31 * 64 + 63], 0xffe7e373);
        direct.reset();
    }
    let mut pair = start(&path, root)?;
    let initial = pair.checkpoint()?;
    for i in 0..3 {
        if i == 1 {
            pair.reset(LibretroSession::reset)?;
        }
        if i == 2 {
            pair.restore(&initial)?;
        }
        let first = pair.step(buttons(&[]))?.screen.to_vec();
        assert_eq!(first.len(), 12 + 64 * 32 * 4);
        assert_eq!(&first[first.len() - 4..], &[231, 227, 115, 255]);
        assert_eq!(pair.step(buttons(&[]))?.screen, first);
        pair.memory(Channel::Vram, |s, h| {
            s.read_memory(h, MemoryRegion::VideoRam)
        })?;
        pair.checkpoint()?;
    }
    pair.close(LibretroSession::close)?;
    println!(
        "SH-4 SQ texture: SDK and export matched video, repeats, VRAM and state across reset and restore"
    );
    Ok(())
}

fn main() -> Result<()> {
    let temp = tempfile::tempdir()?;
    if let Some(path) = env::args_os().nth(1) {
        if env::args_os().nth(2).as_deref() == Some("--replay".as_ref()) {
            let recording = env::args_os()
                .nth(3)
                .ok_or("--replay requires an RFR file")?;
            return replay(&fs::canonicalize(path)?, temp.path(), Path::new(&recording));
        }
        let frames = env::args()
            .nth(2)
            .map(|n| n.parse())
            .transpose()?
            .unwrap_or(420);
        return retail(&fs::canonicalize(path)?, temp.path(), frames);
    }
    draw_tile(temp.path())?;
    let path = temp.path().join("pad.chd");
    fs::write(&path, controller_disc())?;
    let mut pair = start(&path, temp.path())?;
    let mut save = pair.battery()?;
    assert_eq!(save.len(), 128 << 10);
    save[0] ^= 0x55;
    pair.restore_battery(&save)?;
    let mut state = Vec::new();
    for (i, (key, mask)) in [
        (Button::A, 2u16),
        (Button::B, 4),
        (Button::Start, 8),
        (Button::A, 2),
    ]
    .into_iter()
    .enumerate()
    {
        if i == 2 {
            pair.restore(&state)?;
        }
        if i == 3 {
            pair.reset(LibretroSession::reset)?;
        }
        let before = save[7 * 512..8 * 512].to_vec();
        let output = pair.step(buttons(&[(0, key)]))?;
        assert!(!output.video.is_empty() && !output.audio.is_empty());
        let vram = pair.memory(Channel::Vram, |s, h| {
            s.read_memory(h, MemoryRegion::VideoRam)
        })?;
        assert_eq!(&vram[..2], &(!mask).to_le_bytes(), "pad frame {i}");
        let ram = pair.memory(Channel::System, |s, h| {
            s.read_memory(h, MemoryRegion::SystemRam)
        })?;
        if i == 0 || i == 3 {
            assert_eq!(&ram[0x880c..0x8a0c], before, "guest A1 read");
            assert_eq!(&ram[0x8640..0x8644], &[7, 0, 1, 0], "guest A1 write ACK");
            save[7 * 512 + 256..7 * 512 + 260].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        }
        assert!(pair.battery()? == save);
        let checkpoint = pair.checkpoint()?;
        if i == 0 {
            state = checkpoint;
        }
    }
    pair.close(LibretroSession::close)?;
    let mut fresh = start(&path, temp.path())?;
    fresh.restore_battery(&save)?;
    // Cold boot must see the guest's write before importing any checkpoint.
    fresh.step(buttons(&[]))?;
    let ram = fresh.memory(Channel::System, |s, h| {
        s.read_memory(h, MemoryRegion::SystemRam)
    })?;
    assert_eq!(&ram[0x880c..0x8a0c], &save[7 * 512..8 * 512]);
    fresh.restore(&state)?;
    fresh.step(buttons(&[]))?;
    assert!(fresh.battery()? == save);
    fresh.checkpoint()?;
    fresh.close(LibretroSession::close)?;
    println!(
        "SDK/export matched: controller DMA, video, audio, AV, RAM, VRAM, guest A1 read/write, reset, cold boot and fresh-session cross-restore"
    );
    Ok(())
}
