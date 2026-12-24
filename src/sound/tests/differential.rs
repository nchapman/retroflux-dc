use super::{Field, Sound, TICK, program};
use std::fmt::Write;

const DRIVER: &str = include_str!("../../../tools/sound-probe/driver.hex");
const TICKS: u32 = 384;
const SAVE: u32 = 49;

fn start() -> Sound {
    let words: Vec<_> = DRIVER
        .lines()
        .map(|line| u32::from_str_radix(line.split_whitespace().next().unwrap(), 16).unwrap())
        .collect();
    let mut sound = program(&words);
    for (i, byte) in sound.wave[0x800..0x840].iter_mut().enumerate() {
        *byte = (i * 73 + 19) as u8;
    }
    sound
}

fn step<const BLOCK: bool>(s: &mut Sound, tick: u32) {
    if tick == 2 {
        s.write(0x2c00, 1, 0);
    }
    match tick % 16 {
        1 => {
            let commands = [
                (tick * 13) & 1023,
                0xf00 | ((tick / 16 * 7) & 31),
                tick.wrapping_mul(0x31be_8023),
            ];
            for (word, dst) in commands
                .into_iter()
                .zip(s.wave[0x400..].as_chunks_mut::<4>().0)
            {
                dst.copy_from_slice(&word.to_le_bytes());
            }
        }
        3 => s.write(0x28bc, 2, 64), // timer A
        5 => s.write(0x28bc, 2, 32), // ARM notification
        _ => {}
    }
    s.advance_mode::<BLOCK>(TICK, || [0; 2]);
}

fn checkpoint(mut s: Sound) -> Sound {
    // The next tick has no host transactions. Cross its boundary by just
    // one clock on the restored path, keeping this sample queued for now.
    s.advance(TICK - 1, || panic!("early PCM"));
    assert!(s.aica.fiq() && s.irq() && s.overshoot > 0);
    let mut bytes = vec![0; s.size()];
    let mut writer = retroflux_state::Writer::new(&mut bytes);
    s.save(&mut writer).unwrap();
    writer.finish().unwrap();
    let mut resumed = Sound::default();
    let mut reader = retroflux_state::Reader::new(&bytes);
    resumed.load(&mut reader).unwrap();
    reader.finish().unwrap();
    resumed
}

fn observe(s: &mut Sound, tick: u32) -> String {
    let [left, right] = {
        let mut pairs = s.drain_audio(usize::MAX);
        let pair = pairs
            .next()
            .unwrap_or_else(|| panic!("tick {tick}: missing PCM"));
        assert_eq!(pairs.next(), None, "tick {tick}: extra PCM");
        pair
    };
    let debt = s.overshoot;
    let fiq = u8::from(s.aica.fiq());
    let irq = u8::from(s.irq());
    let mut row = format!("{tick} {left} {right} {debt} {fiq} {irq}");
    for addr in [0x2890, 0x28a0, 0x28b8, 0x18, 0x24, 0x2810, 0x2814] {
        write!(row, " {}", s.read(addr, 2)).unwrap();
    }
    for addr in [0x40c, 0x410, 0x414, 0x418, 0x80c] {
        let word = u32::from_le_bytes(s.wave[addr..addr + 4].try_into().unwrap());
        write!(row, " {word}").unwrap();
    }
    row.push('\n');
    row
}

#[test]
fn timer_driver() {
    compare::<false>("bbf1862ab461f766e87c2759e80fb03763b68bbc0cfd44e79ff5a47ea3ff54e2");
}

#[test]
fn block_driver() {
    compare::<true>("c49606571d9b278b63acc1b69ffb25f4b95b1c3833e72299e250ae4e0eda0337");
}

fn compare<const BLOCK: bool>(digest: &str) {
    let reference =
        std::env::var_os("SOUND_REFERENCE").map(|path| std::fs::read_to_string(path).unwrap());
    let mut rows = reference.as_ref().map(|trace| {
        println!("Flycast {}", blake3::hash(trace.as_bytes()));
        trace.split_inclusive('\n')
    });
    let mut sound = start();
    let mut resumed: Option<Sound> = None;
    let mut trace = String::new();
    for tick in 0..TICKS {
        step::<BLOCK>(&mut sound, tick);
        if tick == SAVE {
            resumed = Some(checkpoint(sound.clone()));
        } else if let Some(copy) = &mut resumed {
            if tick == SAVE + 1 {
                copy.advance_mode::<BLOCK>(1, || [0; 2]);
            } else {
                step::<BLOCK>(copy, tick);
            }
        }
        let row = observe(&mut sound, tick);
        if let Some(expected) = &mut rows {
            assert_eq!(
                row,
                expected
                    .next()
                    .unwrap_or_else(|| panic!("tick {tick}: missing Flycast row")),
                "tick {tick}: Sound vs Flycast"
            );
        }
        if let Some(copy) = &mut resumed {
            assert_eq!(observe(copy, tick), row, "restored tick {tick}");
        }
        trace.push_str(&row);
    }
    assert!(rows.is_none_or(|mut r| r.next().is_none()));
    assert_eq!(blake3::hash(trace.as_bytes()).to_string(), digest);
}
