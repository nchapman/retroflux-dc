//! Original bootable CHD shared by the SDK and ABI probes.
pub fn disc() -> Vec<u8> {
    display_disc(true)
}

pub fn display_disc(write: bool) -> Vec<u8> {
    // Uncompressed V5 CHD. One metadata hunk, two low-density tracks and
    // twenty high-density sectors containing an original IP program.
    const SECTOR: usize = 2448;
    const HUNK: usize = 4 * SECTOR;
    let mut image = vec![0; 8 * HUNK];
    image[..8].copy_from_slice(b"MComprHD");
    for (offset, value) in [
        (8, 124),
        (12, 5),
        (36, 7 * HUNK),
        (44, 124),
        (52, 160),
        (56, HUNK),
        (60, SECTOR),
    ] {
        image[offset..offset + 4].copy_from_slice(&(value as u32).to_be_bytes());
    }
    for i in 1..=7 {
        image[123 + 4 * i] = i as u8;
    }
    let mut pos = 160;
    for track in [
        "TRACK:1 TYPE:MODE1 FRAMES:4",
        "TRACK:2 TYPE:AUDIO FRAMES:4",
        "TRACK:3 TYPE:MODE1 FRAMES:20 PREGAP:44992",
    ] {
        let end = pos + 16 + track.len();
        image[pos..pos + 4].copy_from_slice(b"CHGD");
        image[pos + 4..pos + 8].copy_from_slice(&(track.len() as u32).to_be_bytes());
        if !track.starts_with("TRACK:3") {
            image[pos + 8..pos + 16].copy_from_slice(&(end as u64).to_be_bytes());
        }
        image[pos + 16..end].copy_from_slice(track.as_bytes());
        pos = end;
    }
    let ip = &mut image[3 * HUNK..];
    ip[0x60..0x64].copy_from_slice(b"TEST");
    // Set FB_R_SIZE to 32 by 8, enable FB_R_CTRL, then SLEEP.
    let words: [u16; 16] = [
        0xd104,
        0xd205,
        0x2122,
        0x71e8,
        0xe205,
        0x2122,
        0xd103,
        if write { 0x2112 } else { 9 },
        0x001b,
        9,
        0x805c,
        0xa05f,
        0x1c0f,
        0,
        0,
        0xa500,
    ];
    ip[0x300..0x320].copy_from_slice(&words.map(u16::to_le_bytes).concat());
    let pvd = &mut ip[16 * SECTOR..];
    pvd[..7].copy_from_slice(b"\x01CD001\x01");
    pvd[162..166].copy_from_slice(&45017u32.to_be_bytes());
    pvd[170..174].copy_from_slice(&2048u32.to_be_bytes());
    let entry = &mut pvd[SECTOR..];
    entry[0] = 39;
    entry[6..10].copy_from_slice(&45018u32.to_be_bytes());
    entry[14..18].copy_from_slice(&2048u32.to_be_bytes());
    entry[32] = 6;
    entry[33..39].copy_from_slice(b"TEST;1");
    image
}
