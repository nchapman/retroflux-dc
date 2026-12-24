use super::{Rig, restore, snapshot, timed_voice};
use std::path::PathBuf;

const TICKS: usize = 768;
const CASES: [(&str, u32, u32); 7] = [
    ("pcm16", 0, 32),
    ("pcm8", 128, 32),
    ("adpcm", 256, 32),
    ("stream", 384, 32),
    ("noise", 1024, 32),
    ("filter", 0, 8),
    ("dsp", 256, 8),
];

fn observe(r: &mut Rig) -> [u16; 4] {
    let [left, right] = {
        let mut audio = r.chip.drain_audio(usize::MAX);
        let pair = audio.next().unwrap();
        assert_eq!(audio.next(), None);
        pair
    };
    [
        left as u16,
        right as u16,
        r.get(0x2810) as u16,
        r.get(0x2814) as u16,
    ]
}

#[test]
fn timed_voices() {
    let reference = std::env::var_os("AICA_REFERENCE").map(PathBuf::from);
    let mut digests = String::new();
    for (name, format, filter) in CASES {
        let trace = reference.as_ref().map(|dir| {
            let bytes = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(bytes.len(), TICKS * 8, "{name}");
            println!("{name} {}", blake3::hash(&bytes));
            bytes
        });
        let mut r = timed_voice(format, filter);
        if name == "dsp" {
            for (addr, value) in [
                (32, 0xf3),
                (36, 0),
                (0x3000, 0x4000),
                (0x3404, 0xb180),
                (0x3408, 2),
                (0x3418, 0x1500),
                (0x2014, 0xf0f),
            ] {
                r.set(addr, value);
            }
        }
        let mut hash = blake3::Hasher::new();
        let mut resumed: Option<Rig> = None;
        for tick in 0..TICKS {
            for rig in std::iter::once(&mut r).chain(&mut resumed) {
                if tick == 512 {
                    rig.set(0, 0x8200 | format);
                }
                rig.chip.sample([0; 2], &mut rig.wave);
            }
            // Save before draining sample 123 or clearing the loop flag.
            if tick == 122 {
                resumed = Some(Rig {
                    chip: restore(&snapshot(&r.chip)),
                    wave: r.wave.clone(),
                });
            }
            let actual = observe(&mut r);
            if let Some(bytes) = &trace {
                let expected: [u16; 4] = std::array::from_fn(|field| {
                    let i = tick * 8 + field * 2;
                    u16::from_le_bytes([bytes[i], bytes[i + 1]])
                });
                assert_eq!(
                    actual, expected,
                    "{name} tick {tick}: L/R/EG/position (bits)"
                );
            }
            if let Some(copy) = &mut resumed {
                assert_eq!(observe(copy), actual, "{name} restored tick {tick}");
            }
            for word in actual {
                hash.update(&word.to_le_bytes());
            }
        }
        digests.push_str(&format!("{name} {}\n", hash.finalize()));
    }
    assert_eq!(
        digests,
        include_str!("../../../tools/aica-probe/digests.txt")
    );
}
