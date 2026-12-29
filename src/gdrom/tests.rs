mod state;

use super::*;
use std::{fs, path::PathBuf};

pub(crate) struct Image(PathBuf);
impl Drop for Image {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Image {
    pub(crate) fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "retroflux-gd-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(crate) fn gdi(&self) -> Drive {
        fs::write(self.0.join("disc.gdi"), "3\n1 0 4 2048 low.bin 0\n2 1 0 2352 sound.raw 0\n3 45000 4 2352 \"high density.bin\" 16\n").unwrap();
        fs::write(self.0.join("low.bin"), [1; 2048]).unwrap();
        fs::write(self.0.join("sound.raw"), [2; 2352]).unwrap();
        let mut raw = vec![0; 16];
        for n in 1..=33 {
            let mut sector = [0; 2352];
            sector[15] = if n == 1 { 1 } else { 2 };
            let start = if n == 1 { 16 } else { 24 };
            sector[start..start + 2048].fill(n);
            raw.extend(sector);
        }
        fs::write(self.0.join("high density.bin"), raw).unwrap();
        Drive::open(self.0.join("disc.gdi")).unwrap()
    }
}
pub(crate) fn packet(d: &mut Drive, bytes: &[u8]) {
    d.write(0x709c, 1, 0xa0);
    assert_eq!(d.read(0x7088, 1), 1);
    let mut p = [0; 12];
    p[..bytes.len()].copy_from_slice(bytes);
    for w in p.as_chunks::<2>().0 {
        d.write(0x7080, 2, u16::from_le_bytes(*w) as u32);
    }
}
fn data(d: &mut Drive, len: usize) -> Vec<u8> {
    (0..len / 2)
        .flat_map(|_| (d.read(0x7080, 2) as u16).to_le_bytes())
        .collect()
}
#[test]
fn areas_and_pio_phases() {
    let image = Image::new();
    let mut d = image.gdi();
    assert_eq!(d.base_fad(), 45150);
    assert_eq!(&d.toc(false)[404..], &[0x41, 0, 0, 152]);
    assert_eq!(&d.toc(true)[8..12], &[0x41, 0, 0xb0, 0x5e]);
    packet(&mut d, &[0x30, 0x20, 0, 0xb0, 0x5e, 0, 0, 0, 0, 0, 33]);
    assert_eq!(d.read(0x7094, 1), 0xf8);
    assert_eq!(d.read(0x7018, 1), 8);
    assert!(d.command_irq());
    assert_eq!(d.read(0x709c, 1), 8);
    assert!(!d.command_irq());
    for n in 1..=31 {
        assert_eq!(data(&mut d, 2048), vec![n; 2048]);
    }
    assert!(d.command_irq());
    assert_eq!(d.read(0x7094, 1), 16);
    let mut restored = d.clone();
    assert_eq!(data(&mut d, 4096), data(&mut restored, 4096));
    assert_eq!(d.read(0x709c, 1), 0x40);
    assert_eq!(d.read(0x7088, 1), 3);
}
#[test]
fn dma_is_timed_and_packet_can_span_bus_transfers() {
    let image = Image::new();
    let mut d = image.gdi();
    let mut ram = vec![0; 4096];
    d.write(0x7084, 1, 1);
    packet(&mut d, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 2]);
    for (reg, v) in [
        (0x7404, 0x0c000000),
        (0x7408, 2048),
        (0x740c, 1),
        (0x7414, 1),
        (0x7418, 1),
    ] {
        d.write(reg, 4, v);
    }
    assert!(!d.advance(16383, &mut ram));
    assert_eq!(ram[0], 0);
    assert!(d.advance(1, &mut ram));
    assert_eq!(&ram[..2048], &[1; 2048]);
    assert!(!d.command_irq());
    assert_eq!(d.read(0x74f4, 4), 0x0c000800);
    d.write(0x7404, 4, 0x0c000800);
    d.write(0x7418, 4, 1);
    assert!(d.advance(16384, &mut ram));
    assert_eq!(&ram[2048..], &[2; 2048]);
    assert!(d.command_irq());
    assert_eq!(d.read(0x7418, 4), 0);
}

fn metadata(bytes: &mut [u8], offset: usize, tag: &[u8; 4], tracks: &[&str]) {
    let mut pos = offset;
    for (i, track) in tracks.iter().enumerate() {
        let end = pos + 16 + track.len() + 1;
        bytes[pos..pos + 4].copy_from_slice(tag);
        bytes[pos + 4..pos + 8].copy_from_slice(&(track.len() as u32 + 1).to_be_bytes());
        if i + 1 < tracks.len() {
            bytes[pos + 8..pos + 16].copy_from_slice(&(end as u64).to_be_bytes());
        }
        bytes[pos + 16..end - 1].copy_from_slice(track.as_bytes());
        pos = end;
    }
}
// Original small uncompressed V5 image: four frames per hunk, map starts
// immediately after the header; the reserved first hunk holds the metadata.
fn v5(tag: &[u8; 4], tracks: &[&str]) -> Vec<u8> {
    const HUNK: usize = 2448 * 4;
    let mut bytes = vec![0; HUNK * 5];
    bytes[..8].copy_from_slice(b"MComprHD");
    for (i, v) in [
        (8, 124u32),
        (12, 5),
        (36, (4 * HUNK) as u32),
        (44, 124),
        (52, 160),
        (56, HUNK as u32),
        (60, 2448),
    ] {
        bytes[i..i + 4].copy_from_slice(&v.to_be_bytes());
    }
    for i in 0..4 {
        bytes[127 + i * 4] = i as u8 + 1;
    }
    metadata(&mut bytes, 160, tag, tracks);
    for (i, frame) in bytes[HUNK..]
        .as_chunks_mut::<2448>()
        .0
        .iter_mut()
        .enumerate()
    {
        frame[0] = i as u8 + 1;
        frame[1] = 42;
        frame[8] = 123;
        frame[15] = 1;
        frame[16] = i as u8 + 17;
    }
    bytes
}
#[test]
fn gd_chd_distinguishes_physical_padding_pregaps_and_stored_frames() {
    let image = Image::new();
    let path = image.0.join("test.CHD");
    let raw = v5(
        b"CHGD",
        &[
            "TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:3 PAD:0 PREGAP:0 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:4 PAD:2 PREGAP:1 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0",
            "TRACK:3 TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:5 PAD:0 PREGAP:44993 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
        ],
    );
    let id = *blake3::hash(&raw[..124]).as_bytes();
    fs::write(&path, raw).unwrap();
    let d = Drive::open(&path).unwrap();
    assert_eq!(d.chd_id(), Some(id));
    assert_eq!(d.tracks()[1].start_fad, 154);
    assert_eq!(d.tracks()[1].end_fad, 154);
    assert_eq!(d.session(2), [1, 0, 3, 0, 0xb0, 0x5e]);
    let mut data = [0; 2048];
    let mut audio = [0; 2352];
    d.read_sector(150, &mut data).unwrap();
    assert_eq!(data[0], 1);
    d.read_sector(154, &mut audio).unwrap();
    assert_eq!(&audio[..2], &[42, 6]);
    assert!(d.read_sector(155, &mut audio).is_err());
    for (addr, first) in [(45150, 25), (45154, 29), (45150, 25)] {
        d.read_sector(addr, &mut data).unwrap();
        assert_eq!(data[0], first);
    }
    assert!(d.read_sector(45155, &mut data).is_err());
}
#[test]
fn an_unreadable_chd_hunk_fails_only_its_own_sectors() {
    let image = Image::new();
    let path = image.0.join("damaged.chd");
    let raw = v5(
        b"CHGD",
        &[
            "TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:4 PAD:0 PREGAP:0 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:4 PAD:0 PREGAP:0 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
            "TRACK:3 TYPE:MODE1 SUBTYPE:NONE FRAMES:8 PAD:0 PREGAP:44992 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
        ],
    );
    fs::write(&path, &raw).unwrap();
    let d = Drive::open(&path).unwrap();
    // Simulate a read failure *after* the map passed preflight.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len((raw.len() - 2448 * 4) as u64)
        .unwrap();
    d.begin_field();
    let base = d.tracks()[2].start_fad;
    let mut data = [0; 2048];
    // Sequential reads up to it, twice into it, then back and elsewhere.
    for (addr, first) in [
        (base, Some(9)),
        (base + 3, Some(12)),
        (base + 4, None),
        (base + 4, None),
        (base + 3, Some(12)),
        (150, Some(1)),
        (base + 7, None),
        (base, Some(9)),
        // The bad hunk is read ahead here, then not wanted.
        (150, Some(1)),
    ] {
        let result = d.read_sector(addr, &mut data);
        assert_eq!(result.is_ok(), first.is_some(), "sector {addr}");
        if let Some(first) = first {
            assert_eq!(data[0], first, "sector {addr}");
        }
    }
    d.end_field();
}

#[test]
fn chd_field_boundaries_and_clones_do_not_change_sector_data() {
    let image = Image::new();
    let path = image.0.join("fields.chd");
    fs::write(&path, v5(b"CHTR", &["TRACK:1 TYPE:MODE1 FRAMES:16"])).unwrap();
    let drive = Drive::open(path).unwrap();
    let mut clone = drive.clone();
    let mut bytes = [0; 2048];
    for index in [0, 1, 4, 11, 5, 15, 14, 9, 0] {
        drive.begin_field();
        drive.read_sector(150 + index, &mut bytes).unwrap();
        assert_eq!(bytes[0], index as u8 + 1);
        drive.end_field();
        clone.reset(true);
        clone.read_sector(165 - index, &mut bytes).unwrap();
        assert_eq!(bytes[0], 16 - index as u8);
    }
}

#[test]
fn invalid_chd_map_is_rejected_before_mount() {
    let image = Image::new();
    let path = image.0.join("bad.chd");
    let mut raw = v5(b"CHTR", &["TRACK:1 TYPE:MODE1 FRAMES:16"]);
    // The last hunk lies outside the file.
    raw[136..140].copy_from_slice(&1000u32.to_be_bytes());
    fs::write(&path, raw).unwrap();
    assert!(Drive::open(&path).is_err());
}

#[test]
fn raw_q_keeps_drive_control_and_bcd_for_unmapped_frames() {
    let image = Image::new();
    let d = image.gdi();
    for (mut fad, q) in [
        (45150, [0x40, 3, 1, 0, 0, 0, 0, 0x10, 2, 0, 0xc2, 0x73]),
        (152, [0, 0x10, 1, 0, 0, 0, 0, 0, 2, 2, 0xad, 0xf2]),
    ] {
        let raw = d.hle_subcode(&mut fad, 0);
        for (i, &byte) in raw[4..].iter().enumerate() {
            assert_eq!(byte, (q[i / 8] >> (7 - i % 8) & 1) << 6);
        }
    }
}

#[test]
fn mil_cd_last_track_and_mode_two() {
    let image = Image::new();
    let path = image.0.join("mil.chd");
    fs::write(&path,v5(b"CHT2",&[
        "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:3 PREGAP:0 PGTYPE:NONE PGSUB:NONE POSTGAP:0",
        "TRACK:2 TYPE:MODE2 SUBTYPE:NONE FRAMES:4 PREGAP:2 PGTYPE:VMODE2 PGSUB:NONE POSTGAP:0",
    ])).unwrap();
    let d = Drive::open(path).unwrap();
    assert_eq!(d.disc_type(), 0x20);
    assert_eq!(d.base_fad(), 11553);
    assert_eq!(d.toc(true), [0xff; 408]);
    let mut data = [0; 2048];
    d.read_sector(11553, &mut data).unwrap();
    assert_eq!(data[0], 123);
}
fn legacy() -> Vec<u8> {
    let mut bytes = vec![0; 1024];
    bytes[..8].copy_from_slice(b"MComprHD");
    for (i, v) in [
        (8, 108u32),
        (12, 4),
        (20, 1),
        (24, 1),
        (32, 29376),
        (40, 256),
        (44, 29376),
        (112, 160),
        (116, 0x7fae29c4),
    ] {
        bytes[i..i + 4].copy_from_slice(&v.to_be_bytes());
    }
    bytes[121] = 48;
    bytes[123] = 1;
    bytes[124..140].copy_from_slice(b"EndOfListCookie\0");
    // Raw DEFLATE of [0x34,0x12] repeated 14688 times, generated with zlib.
    bytes[160..178].copy_from_slice(&[
        237, 194, 1, 9, 0, 0, 0, 2, 160, 15, 109, 233, 255, 182, 126, 132, 104, 83,
    ]);
    bytes[206..208].copy_from_slice(&[142, 13]);
    metadata(
        &mut bytes,
        256,
        b"CHGT",
        &[
            "TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:4 PAD:0",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:4 PAD:0",
            "TRACK:3 TYPE:MODE1 SUBTYPE:NONE FRAMES:4 PAD:0",
        ],
    );
    bytes
}

#[test]
fn compressed_legacy_hunk_and_crc_failure() {
    let image = Image::new();
    let path = image.0.join("legacy.chd");
    let mut bytes = legacy();
    fs::write(&path, &bytes).unwrap();
    let mut raw = [0; 2352];
    let d = Drive::open(&path).unwrap();
    // v4: the 124-byte state key also covers the first map entry.
    assert_eq!(d.chd_id(), Some(*blake3::hash(&bytes[..124]).as_bytes()));
    d.read_sector(154, &mut raw).unwrap();
    drop(d);
    assert_eq!(&raw[..2], &[0x34, 0x12]);
    bytes[116] ^= 1;
    fs::write(&path, bytes).unwrap();
    let mut d = Drive::open(path).unwrap();
    assert!(d.read_sector(154, &mut raw).is_err());
    packet(&mut d, &[0x30, 0x20, 0, 0, 150, 0, 0, 0, 0, 0, 1]);
    assert_eq!(d.read(0x709c, 1), 0x41);
    assert_eq!(d.read(0x7084, 1), 0x30);
    packet(&mut d, &[0x13, 0, 0, 0, 10]);
    assert_eq!(data(&mut d, 10), [0xf0, 0, 3, 0, 0, 0, 0, 0, 0x11, 0]);
}
#[test]
fn failed_mount_preserves_media_and_rejects_impossible_layout() {
    let image = Image::new();
    let path = image.0.join("bad.chd");
    let mut d = image.gdi();
    for entry in [
        "TRACK:1 TYPE:MODE1 FRAMES:4 PAD:4",
        "TRACK:2 TYPE:MODE1 FRAMES:4",
        "TRACK:1 TYPE:AUDIO FRAMES:4 PREGAP:5 PGTYPE:VAUDIO",
        "TRACK:1 TYPE:AUDIO FRAMES:4294967295",
    ] {
        fs::write(&path, v5(b"CHT2", &[entry])).unwrap();
        assert!(d.mount(&path).is_err());
    }
    assert_eq!(d.base_fad(), 45150);
    d.eject();
    assert_eq!(d.read(0x708c, 1), 6);
    assert!(d.tracks().is_empty());
    d.insert(image.0.join("disc.gdi")).unwrap();
    assert_eq!(d.read(0x708c, 1), 0);
    d.advance(199999999, &mut []);
    assert!(d.tracks().is_empty());
    d.advance(1, &mut []);
    assert_eq!(d.read(0x708c, 1), 0x81);
    assert_eq!(d.read(0x7084, 1), 0x60);
}
#[test]
fn reset_identify_mode_bounds_and_sense() {
    let mut d = Drive::default();
    d.write(0x7098, 1, 16);
    d.write(0x709c, 1, 0xa1);
    assert_eq!(d.read(0x709c, 1), 0);
    assert!(!d.command_irq());
    d.write(0x7098, 1, 0);
    d.write(0x709c, 1, 8);
    assert_eq!(d.read(0x7094, 1), 0xeb);
    assert_eq!(d.read(0x7090, 1), 0x14);
    d.write(0x709c, 1, 0xa1);
    assert_eq!(&data(&mut d, 80)[32..52], b"CD-ROM DRIVE    6.43");
    packet(&mut d, &[0x12, 0, 4, 0, 8]);
    d.write(0x7080, 2, 0x1234);
    d.write(0x7080, 2, 0xffff);
    d.write(0x7080, 2, 0x09ff);
    d.reset(false);
    packet(&mut d, &[0x11, 0, 4, 0, 8]);
    assert_eq!(data(&mut d, 8), [0x34, 0x12, 0x39, 0, 0, 9, b'S', b'E']);
    d.reset(true);
    packet(&mut d, &[0x11, 0, 4, 0, 6]);
    assert_eq!(data(&mut d, 6), [0, 0xb4, 0x19, 0, 0, 8]);
    packet(&mut d, &[0x11, 0, 255, 0, 255]);
    assert_eq!(d.read(0x709c, 1), 0x41);
    packet(&mut d, &[0x13, 0, 0, 0, 10]);
    assert_eq!(data(&mut d, 10), [0xf0, 0, 5, 0, 0, 0, 0, 0, 0x24, 0]);
    assert_eq!(d.read(0x7084, 1), 0);
}
#[test]
fn cdda_pause_resume_repeat_and_subcode() {
    let image = Image::new();
    let mut d = image.gdi();
    packet(&mut d, &[0x20, 2, 0, 2, 1, 0, 1, 0, 0, 2, 2]);
    assert_eq!(
        &d.subcode(1)[..14],
        &[0, 0x11, 0, 14, 1, 2, 1, 0, 0, 0, 0, 0, 0, 151]
    );
    let mut samples = [0; 1176];
    d.cdda_sector(&mut samples);
    assert_eq!(samples, [0x202; 1176]);
    packet(&mut d, &[0x21, 4]);
    d.cdda_sector(&mut samples);
    assert_eq!(samples, [0; 1176]);
    assert_eq!(d.subcode(0)[1], 0x12);
    packet(&mut d, &[0x20, 7]);
    d.cdda_sector(&mut samples);
    assert_eq!(samples[0], 0x202);
    assert_eq!(d.subcode(1)[1], 0x13);
    assert_eq!(d.read(0x708c, 1), 0x81);
}

#[test]
fn dma_restore_crosses_read_ahead_and_burst_boundaries() {
    let image = Image::new();
    let mut d = image.gdi();
    d.write(0x7084, 1, 1);
    packet(&mut d, &[0x30, 0x20, 0, 0xb0, 0x5e, 0, 0, 0, 0, 0, 17]);
    let mut ram = vec![0; 17 * 2048];
    for (reg, val) in [
        (0x7404, 0x8c00001f),
        (0x7408, 17 * 2048),
        (0x740c, 1),
        (0x7414, 1),
        (0x7418, 1),
    ] {
        d.write(reg, 4, val);
    }
    // First three chunks are drive limited, the final 4096 bytes bus limited.
    const BURST_CYCLES: u32 = 1_137_777;
    assert!(!d.advance(BURST_CYCLES + 1, &mut ram));
    assert_eq!(d.read(0x74f8, 4), 10240);
    assert_eq!(ram[10239], 5);
    assert_eq!(ram[10240], 0);
    let mut saved = d.clone();
    let mut copy = ram.clone();
    assert!(!d.advance(BURST_CYCLES * 2 + 32766, &mut ram));
    assert_eq!(d.read(0x74f8, 4), 30720);
    assert!(d.advance(1, &mut ram));
    for _ in 0..2 {
        assert!(!saved.advance(BURST_CYCLES, &mut copy));
    }
    assert!(saved.advance(32767, &mut copy));
    assert_eq!(ram, copy);
    for (i, bytes) in ram.as_chunks::<2048>().0.iter().enumerate() {
        assert_eq!(bytes, &[i as u8 + 1; 2048]);
    }
    assert!(saved.command_irq());
    assert!(!saved.advance(u32::MAX, &mut copy));
}

#[test]
fn dma_enable_abort_and_short_immediate_transfer() {
    let image = Image::new();
    let mut d = image.gdi();
    let mut ram = [0; 128];
    d.write(0x7084, 1, 1);
    packet(&mut d, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 1]);
    d.write(0x7404, 4, 0x0c00_0060);
    d.write(0x7408, 4, 64);
    d.write(0x740c, 4, 1);
    d.write(0x7418, 4, 1);
    assert_eq!(d.read(0x7418, 4), 0);
    d.write(0x7414, 4, 1);
    d.write(0x7418, 4, 1);
    assert!(!d.advance(511, &mut ram));
    d.write(0x7414, 4, 0);
    assert!(!d.advance(512, &mut ram));
    assert_eq!(ram, [0; 128]);
    d.write(0x7414, 4, 1);
    d.write(0x7408, 4, 32);
    d.write(0x7418, 4, 1);
    assert!(d.advance(0, &mut ram));
    assert_eq!(&ram[96..], &[1; 32]);
    assert!(!d.command_irq());
    d.write(0x709c, 1, 0);
    assert_eq!(d.read(0x709c, 1), 0x41);
    assert_eq!(d.read(0x7084, 1), 4);
}

#[test]
fn packet_restore_and_reply_lengths() {
    let image = Image::new();
    let mut d = image.gdi();
    d.write(0x709c, 1, 0xa0);
    d.write(0x7080, 2, 0x114);
    let mut saved = d.clone();
    for word in [0x0100, 0x98, 0, 0, 0] {
        d.write(0x7080, 2, word);
    }
    for word in [0, 12, 0, 0, 0] {
        saved.write(0x7080, 2, word);
    }
    assert_eq!(data(&mut d, 408), d.toc(true));
    assert_eq!(data(&mut saved, 12), d.toc(true)[..12]);
    packet(&mut d, &[0x15, 0, 2, 0, 6]);
    assert_eq!(data(&mut d, 6), d.session(2));
    packet(&mut d, &[0x31, 0xe7, 10, 2, 0, 0, 0, 1]);
    let raw = data(&mut d, 2340);
    assert_eq!(&raw[..5], &[0, 0, 0, 1, 1]);
    packet(&mut d, &[0x10, 0, 0, 0, 10]);
    assert_eq!(data(&mut d, 10), [1, 0x80, 0x40, 3, 1, 0, 0xb0, 0x5e, 0, 0]);
    packet(&mut d, &[0x40, 1, 0, 0, 14]);
    assert_eq!(data(&mut d, 14), d.subcode(1)[..14]);
    packet(&mut d, &[0x31, 0x20, 0, 0, 149, 0, 0, 1]);
    assert_eq!(data(&mut d, 2048), [0; 2048]);
    packet(&mut d, &[0x30, 0x20]);
    assert_eq!(d.read(0x709c, 1), 0x40);
}

#[test]
fn pinned_register_and_pio_trace() {
    use std::fmt::Write;
    fn observe(d: &mut Drive, trace: &mut String, bytes: usize) {
        if bytes != 0 {
            let checksum = (0..bytes / 2).fold(0u32, |h, _| {
                h.wrapping_mul(33).wrapping_add(d.read(0x5f7080, 2))
            });
            write!(trace, "{checksum:08x} ").unwrap();
        }
        write!(trace, "{}", u8::from(d.command_irq())).unwrap();
        for reg in [0x7018, 0x7084, 0x7088, 0x708c, 0x7090, 0x7094, 0x709c] {
            write!(trace, " {:02x}", d.read(0x5f0000 + reg, 1)).unwrap();
        }
        trace.push('\n');
    }
    let image = Image::new();
    let mut d = image.gdi();
    let mut trace = String::new();
    observe(&mut d, &mut trace, 0);
    for command in [8, 0xa1] {
        d.write(0x5f709c, 1, command);
        observe(&mut d, &mut trace, 0);
    }
    observe(&mut d, &mut trace, 80);
    for (words, length) in [
        ([0x114, 0x100, 0x98, 0, 0, 0], 408),
        ([0x15, 2, 6, 0, 0, 0], 6),
        ([0x2030, 0xb000, 0x5e, 0, 0, 33], 31 * 2048),
        ([0x10, 0, 10, 0, 0, 0], 10),
        ([0x40, 0, 100, 0, 0, 0], 100),
        ([0xff, 0, 0, 0, 0, 0], 0),
        ([0x13, 0, 10, 0, 0, 0], 10),
    ] {
        d.write(0x5f709c, 1, 0xa0);
        for word in words {
            d.write(0x5f7080, 2, word);
        }
        observe(&mut d, &mut trace, 0);
        if length > 0 {
            observe(&mut d, &mut trace, length);
        }
        if words[0] == 0x2030 {
            observe(&mut d, &mut trace, 2 * 2048);
        }
    }
    assert_eq!(trace, include_str!("trace.txt"));
}

#[cfg(feature = "profile")]
#[test]
fn profile_separates_sector_read_ahead_from_pio_consumption() {
    let image = Image::new();
    let mut d = image.gdi();
    crate::profile::take();
    packet(&mut d, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 2]);
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.gdrom.ata_commands"], 1);
    assert_eq!(counts["dc.gdrom.packets"], 1);
    assert_eq!(counts["dc.media.sectors_read"], 2);
    assert_eq!(counts["dc.gdrom.pio_words"], 0);
    assert_eq!(data(&mut d, 8), [1; 8]);
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.media.sectors_read"], 0);
    assert_eq!(counts["dc.gdrom.pio_words"], 4);
}

#[test]
fn each_dma_burst_drops_the_code_it_overwrites() {
    let image = Image::new();
    let mut board = crate::board::Board::retail(image.gdi());
    let d = &mut board.drive;
    d.write(0x7084, 1, 1);
    packet(d, &[0x30, 0x20, 0, 0xb0, 0x5e, 0, 0, 0, 0, 0, 17]);
    for (reg, val) in [
        (0x7404, 0x0c01_0000),
        (0x7408, 17 * 2048),
        (0x740c, 1),
        (0x7414, 1),
        (0x7418, 1),
    ] {
        d.write(reg, 4, val);
    }
    // Four bursts, with code after, in the last and in the second of them.
    const BURST_CYCLES: u32 = 1_137_778;
    for (code, dropped_by) in [(34816, None), (30720, Some(4)), (10240, Some(2))] {
        let mut board = board.clone();
        board.mark_code_word(0x0c01_0000 + code);
        let epoch = board.global_code_epoch();
        let mut bursts = 0;
        while board.drive_dma_active() {
            bursts += 1;
            board.advance_slice(BURST_CYCLES);
            let dropped = board.global_code_epoch() != epoch;
            assert_eq!(dropped, dropped_by.is_some_and(|n| bursts >= n), "{code}");
        }
        assert_eq!(bursts, 4);
    }
}

// Repeat the compressed fixture's map entry, not a self-reference: every
// hunk requires DEFLATE and CRC, without a large test file.
#[test]
#[ignore = "synthetic sequential read benchmark; run in release mode"]
fn stream_chd() {
    const HUNKS: u32 = 8192;
    let image = Image::new();
    let path = image.0.join("stream.chd");
    let fixture = legacy();
    let mut bytes = fixture[..108].to_vec();
    let offset = 108 + (HUNKS + 1) * 16;
    bytes[24..28].copy_from_slice(&HUNKS.to_be_bytes());
    bytes[32..36].copy_from_slice(&(29376 * HUNKS).to_be_bytes());
    bytes[40..44].copy_from_slice(&(offset + 48).to_be_bytes());
    for _ in 0..HUNKS {
        bytes.extend(u64::from(offset).to_be_bytes());
        bytes.extend(&fixture[116..124]);
    }
    bytes.extend(&fixture[124..140]);
    bytes.extend(&fixture[160..208]);
    let meta = bytes.len();
    bytes.resize(meta + 256, 0);
    metadata(
        &mut bytes,
        meta,
        b"CHGT",
        &[
            "TRACK:1 TYPE:MODE1 FRAMES:4",
            "TRACK:2 TYPE:AUDIO FRAMES:4",
            &format!("TRACK:3 TYPE:MODE1 FRAMES:{}", HUNKS * 12 - 8),
        ],
    );
    fs::write(&path, bytes).unwrap();
    let drive = Drive::open(path).unwrap();
    for _ in 0..5 {
        let mut sector = [0; 2048];
        let start = std::time::Instant::now();
        drive.begin_field();
        for fad in 150..150 + HUNKS * 12 {
            drive.read_sector(fad, &mut sector).unwrap();
            assert_eq!(std::hint::black_box(&sector)[0], 0x34);
        }
        drive.end_field();
        eprintln!("{} sectors in {:?}", HUNKS * 12, start.elapsed());
    }
}
