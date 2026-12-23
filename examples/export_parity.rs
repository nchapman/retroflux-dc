//! Compare the SDK directly with this workspace's trusted release export.
use native_retroflux_dc::Core;
use retroflux_compare::{
    Channel,
    parity::{Parity, buttons},
};
use retroflux_core::Button;
use retroflux_libretro::{Directories, LibretroCore, LibretroSession, MemoryRegion};
use retroflux_sdk::NativeSession;
use std::{env, fs, path::Path};

#[path = "../tests/probes/chd.rs"]
mod chd;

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
    let native = NativeSession::<Core>::load_path(path, &[], &[])?;
    // SAFETY: The build task produces this trusted synchronous ABI implementation.
    // Only one session is live, on this thread, and close deinitializes callbacks.
    let plugin = unsafe { LibretroCore::open_reusable(library)? };
    Ok(Parity::start(native, |host| {
        plugin.start(
            host,
            Some(path),
            Directories {
                system: root.join("system"),
                save: root.join("save"),
            },
        )
    })?)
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
        (0xa05f6c04, 0x0c008500),
        (0xa05f6c14, 1),
    ] {
        constant(&mut words, 1, address);
        constant(&mut words, 2, value);
        words.push(0x2122);
    }
    constant(&mut words, 1, 0xa05f6c18);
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

fn main() -> Result<()> {
    let temp = tempfile::tempdir()?;
    if let Some(path) = env::args_os().nth(1) {
        let frames = env::args()
            .nth(2)
            .map(|n| n.parse())
            .transpose()?
            .unwrap_or(420);
        return retail(&fs::canonicalize(path)?, temp.path(), frames);
    }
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
        let output = pair.step(buttons(&[(0, key)]))?;
        assert!(!output.video.is_empty() && !output.audio.is_empty());
        let vram = pair.memory(Channel::Vram, |s, h| {
            s.read_memory(h, MemoryRegion::VideoRam)
        })?;
        assert_eq!(&vram[..2], &(!mask).to_le_bytes(), "pad frame {i}");
        pair.memory(Channel::System, |s, h| {
            s.read_memory(h, MemoryRegion::SystemRam)
        })?;
        assert!(pair.battery()? == save);
        let checkpoint = pair.checkpoint()?;
        if i == 0 {
            state = checkpoint;
        }
    }
    pair.close(LibretroSession::close)?;
    let mut fresh = start(&path, temp.path())?;
    fresh.restore_battery(&save)?;
    fresh.restore(&state)?;
    fresh.step(buttons(&[]))?;
    assert!(fresh.battery()? == save);
    fresh.checkpoint()?;
    fresh.close(LibretroSession::close)?;
    println!(
        "SDK/export matched: controller DMA, video, audio, AV, RAM, VRAM, A1, reset, fresh-session cross-restore"
    );
    Ok(())
}
