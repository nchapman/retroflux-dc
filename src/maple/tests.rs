mod state;

use super::Maple;

const RAM: u32 = 0x0c00_0000;
const CARD: u32 = 0x0200_0000;
const SCREEN: u32 = 0x0400_0000;
const TIME: u32 = 0x0800_0000;

fn words(data: &[u32]) -> Vec<u8> {
    data.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn transact(m: &mut Maple, target: u8, cmd: u8, payload: &[u32]) -> Vec<u8> {
    let mut ram = [0; 2048];
    ram[..8].copy_from_slice(&words(&[0x8000_0000 | payload.len() as u32, RAM + 1280]));
    ram[8..12].copy_from_slice(&[cmd, target, 0x80, payload.len() as u8]);
    ram[12..12 + payload.len() * 4].copy_from_slice(&words(payload));
    m.start_dma(&ram, RAM, false).unwrap();
    assert!(!m.finish_dma(&mut ram));
    let end = 1284 + 4 * ram[1283] as usize;
    ram[1280..end].to_vec()
}

#[test]
fn vibration_and_pad_share_one_dma_deadline() {
    let mut m = Maple::default();
    let mut ram = [0; 128];
    let table = words(&[
        2,
        RAM + 64,
        0x0200_020e,
        0x10000,
        0x0008_0701,
        0x8000_0001,
        RAM + 96,
        0x0100_2009,
        0x0100_0000,
    ]);
    ram[..table.len()].copy_from_slice(&table);
    assert_eq!(m.start_dma(&ram, RAM, false), Some(77_016));
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[64..68], [7, 0, 2, 0]);
    assert_eq!(ram[96..100], [8, 0, 35, 3]);
    assert_eq!(
        transact(&mut m, 2, 9, &[])[4..],
        words(&[0x10000, 0x0008_0701])
    );
}

#[test]
fn vibration_pulse_fades_and_truncated_commands_preserve_the_timer() {
    let mut m = Maple::default();
    transact(&mut m, 2, 14, &[0x10000, 0x0107_0f01]);
    assert_eq!(m.rumble(), 65535);
    m.advance_motor(100_000_000);
    assert_eq!(m.rumble(), 32767);
    assert_eq!(transact(&mut m, 2, 14, &[0x10000])[0], 0xfc);
    assert_eq!(transact(&mut m, 2, 12, &[0x10000])[0], 0xfc);
    assert_eq!(m.rumble(), 32767);
    m.advance_motor(100_000_000);
    assert_eq!(m.rumble(), 0);
}

#[test]
fn vibration_device_reports_motor_and_retains_auto_stop() {
    let mut m = Maple::default();
    let reply = transact(&mut m, 2, 2, &[]);
    assert_eq!(reply[..12], words(&[0x3002_8006, 0x10000, 0x101]));
    assert_eq!(&reply[22..36], b"Puru Puru Pack");
    assert_eq!(&reply[112..116], &0x0640_00c8u32.to_le_bytes());
    assert_eq!(
        transact(&mut m, 2, 10, &[])[4..],
        words(&[0x10000, 0x3b07_e010])
    );
    assert_eq!(
        transact(&mut m, 2, 11, &[])[4..],
        words(&[0x10000, 0, 0x130002])
    );
    assert_eq!(transact(&mut m, 2, 12, &[0x10000, 0, 0x70002])[0], 7);
    assert_eq!(
        transact(&mut m, 2, 11, &[])[4..],
        words(&[0x10000, 0, 0x70002])
    );
}

#[test]
fn flycast_selection_uses_lowest_bit_or_defaults_to_main_device() {
    let mut m = Maple::default();
    for target in 0..=255u8 {
        let mut ram = [0u8; 256];
        ram[..12].copy_from_slice(&words(&[0x8000_0000, RAM + 64, 1 | u32::from(target) << 8]));
        m.start_dma(&ram, RAM, false).unwrap();
        assert!(!m.finish_dma(&mut ram));
        // maple_if.cpp getPort falls through to port 5 even for an empty mask.
        match (0..6).find(|bit| target & (1 << bit) != 0).unwrap_or(5) {
            0 => assert_eq!(ram[71], 14, "VMU target {target}"),
            1 => assert_eq!(
                &ram[68..72],
                &0x10000u32.to_le_bytes(),
                "pack target {target}"
            ),
            5 => assert_eq!(ram[71], 1, "pad target {target}"),
            _ => assert_eq!(ram[64..68], [0xff; 4], "missing target {target}"),
        }
    }
}

#[test]
fn discovery_and_command_classes() {
    let mut m = Maple::default();
    for (id, source, functions, name, power) in [
        (32, 35, 1, "Dreamcast Controller", 0x01f4_01aeu32),
        (1, 1, 14, "Visual Memory", 0x0082_007c),
    ] {
        let reply = transact(&mut m, id, 1, &[]);
        assert_eq!(reply[..8], [5, 128, source, 28, 0, 0, 0, functions]);
        assert_eq!(&reply[22..22 + name.len()], name.as_bytes());
        assert_eq!(reply[112..], power.to_le_bytes());
        let all = transact(&mut m, id, 2, &[]);
        assert_eq!(all[..4], [6, 128, source, 48]);
        assert_eq!(all[4..116], reply[4..]);
        assert!(all[116..].starts_with(b"Version "));
        for cmd in [3, 4] {
            assert_eq!(transact(&mut m, id, cmd, &[]), [7, 128, source, 0]);
        }
        assert_eq!(transact(&mut m, id, 0xaa, &[])[0], 0xfd);
    }
}

#[test]
fn polling_samples_at_submission_and_clamps_magnitude() {
    let mut m = Maple::default();
    let mut ram = [0; 128];
    ram[..16].copy_from_slice(&words(&[0x8000_0001, RAM + 95, 0x0100_2009, 0x0100_0000]));
    assert_eq!(
        m.start_dma(&ram, RAM + 7, false),
        Some(11 * 800 + 19 * 200_000_000u32 / 92_500)
    );
    assert_eq!(ram[64..80], [0; 16]);
    m.set_input(0xffff, i16::MIN, i16::MIN, 0x8123, 0xfeff);
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(
        ram[64..80],
        [8, 0, 35, 3, 0, 0, 0, 1, 255, 255, 0, 0, 128, 128, 128, 128]
    );
    assert_eq!(
        transact(&mut m, 32, 9, &[])[8..],
        [0xf1, 0xf9, 254, 129, 37, 37, 128, 128]
    );
    m.set_input(0x84, -1, 32767, 0, 65535);
    assert_eq!(
        transact(&mut m, 32, 9, &[])[8..],
        [0x7b, 255, 255, 0, 127, 255, 128, 128]
    );
}

#[test]
fn chain_stages_before_writing_routes_missing_ports_and_swaps_only_frames() {
    let mut m = Maple::default();
    let mut ram = [0; 256];
    let table = words(&[
        0x200,
        0x300,
        0x400,
        0x700,
        0,
        RAM + 32,
        0x0920_4000,
        1 << 16,
        RAM + 96,
        0x0120_0000,
        0,
        RAM + 128,
        0x0104_0000,
        0x8000_0000,
        0x0400_0000,
        0x0301_0000,
    ]);
    ram[..table.len()].copy_from_slice(&table);
    assert_eq!(
        m.start_dma(&ram, RAM, true),
        Some(16 * 800 + (26 * 200_000_000u64 / 92_500) as u32)
    );
    let mut checkpoint = m.clone();
    m.abort_dma();
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[..table.len()], table);
    assert!(checkpoint.finish_dma(&mut ram));
    assert_eq!(ram[32..36], [3, 35, 64, 8]);
    assert_eq!(ram[96..100], [255; 4]);
    assert_eq!(ram[128..132], [255; 4]);
}

#[test]
fn invalid_table_discards_pending_writes() {
    let mut ram = [0; 64];
    let mut m = Maple::default();
    ram[..16].copy_from_slice(&words(&[0, RAM + 32, 0x2003, 0x8000_00ff]));
    assert_eq!(m.start_dma(&ram, RAM, false), None);
    assert_eq!(m.start_dma(&ram, 0x0400_0000, false), None);
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[32..36], [0; 4]);
}

#[test]
fn formatted_flash_and_media_fallback() {
    let mut m = Maple::default();
    assert_eq!(m.vmu().len(), 131072);
    let crc = m.vmu().iter().fold(!0u32, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |c, _| {
            (c >> 1) ^ if c & 1 != 0 { 0xedb8_8320 } else { 0 }
        })
    });
    assert_eq!(!crc, 0x7efc7372);
    let info = transact(&mut m, 1, 10, &[CARD]);
    assert_eq!(info[8..], m.vmu()[0x1fe40..0x1fe58]);
    let mut blank = vec![0; 131072];
    blank[0] = 1;
    assert!(m.load_vmu(&blank));
    assert_eq!(
        transact(&mut m, 1, 10, &[CARD])[8..],
        words(&[255, 0x00fe00ff, 0x00fd0001, 13, 0x001f00c8, 0])
    );
    blank[0] = 0;
    assert!(m.load_vmu(&blank));
    assert_eq!(transact(&mut m, 1, 10, &[CARD]), info);
}

#[test]
fn phases_persist_and_overflow_is_atomic() {
    let mut m = Maple::default();
    let mut expected = Vec::new();
    for phase in 0..4 {
        let mut data = vec![CARD, 0xff00_0000 | (phase << 8)];
        data.extend((0..32).map(|i| 0x1122_3300 + phase * 32 + i));
        expected.extend(words(&data[2..]));
        assert_eq!(transact(&mut m, 1, 12, &data)[0], 7);
    }
    assert_eq!(transact(&mut m, 1, 13, &[])[0], 7);
    let mut restored = Maple::default();
    assert!(restored.load_vmu(m.vmu()));
    assert!(!restored.load_vmu(&[42; 3]));
    assert_eq!(
        transact(&mut restored, 1, 12, &[CARD, 0xff00_0400, 42])[0],
        0xfb
    );
    assert_eq!(
        transact(&mut restored, 1, 11, &[CARD, 0xff01_0000])[12..],
        expected
    );
    assert_eq!(restored.vmu(), m.vmu());
}

#[test]
fn lcd_scan_order_and_flash_readback_quirk() {
    let mut m = Maple::default();
    assert_eq!(transact(&mut m, 1, 10, &[SCREEN, 0])[8..], [47, 31, 16, 2]);
    assert_eq!(transact(&mut m, 1, 10, &[SCREEN, 1])[0], 0xfd);
    let mut data = vec![0; 50];
    data[0] = SCREEN;
    data[2] = 0x80;
    data[3] = 0x0100;
    assert_eq!(transact(&mut m, 1, 12, &data)[0], 7);
    assert_eq!(transact(&mut m, 1, 12, &data[..49])[0], 0xfc);
    assert_eq!(m.lcd().len(), 1536);
    for (i, &b) in m.lcd().iter().enumerate() {
        assert_eq!(b, if i == 0 || i == 47 { 0 } else { 255 });
    }
    assert_eq!(transact(&mut m, 1, 11, &[SCREEN, 0])[12..], m.vmu()[..192]);
}

#[test]
fn time_alarm_and_errors() {
    let mut m = Maple::default();
    let now = [0xd0, 7, 1, 2, 3, 4, 5, 0];
    m.set_clock(now);
    assert_eq!(transact(&mut m, 1, 12, &[TIME, 0, 0, 0])[0], 7);
    assert_eq!(transact(&mut m, 1, 11, &[TIME, 0])[8..], now);
    for cmd in [10, 11, 12, 14] {
        assert_eq!(transact(&mut m, 1, cmd, &[123])[0], 0xfe);
    }
    for cmd in [11, 12] {
        assert_eq!(transact(&mut m, 1, cmd, &[TIME, 1])[0], 0xfc);
    }
    for cmd in [3, 4] {
        assert_eq!(transact(&mut m, 1, 14, &[TIME, 0x1234])[0], 7);
        assert_eq!(m.beep(), [0x34, 0x12]);
        transact(&mut m, 1, cmd, &[]);
        assert_eq!(m.beep(), [0; 2]);
    }
}

#[test]
fn device_writes_precede_completion_and_survive_board_abort() {
    let mut m = Maple::default();
    let mut ram = [0; 256];
    let table = words(&[
        0x8000_0003,
        0x0f00_0080,
        0x0300_010c,
        CARD,
        0x0700_0200,
        0xdead_beef,
    ]);
    ram[..table.len()].copy_from_slice(&table);
    m.start_dma(&ram, 0x8d00_0000, false).unwrap();
    let pos = 7 * 512 + 2 * 128;
    assert_eq!(m.vmu()[pos..pos + 4], 0xdead_beefu32.to_le_bytes());
    let mut restored = m.clone();
    m.abort_dma();
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[128..132], [0; 4]);
    assert!(!restored.finish_dma(&mut ram));
    assert_eq!(ram[128..132], [7, 0, 1, 0]);
    assert_eq!(m.vmu(), restored.vmu());
    transact(&mut m, 1, 12, &[CARD, 0x0700_0200, 0]);
    assert_ne!(m.vmu(), restored.vmu());
}

#[test]
fn missing_device_has_no_wire_cost_and_long_transfers_are_capped() {
    let mut m = Maple::default();
    let mut ram = vec![0; 8192];
    ram[..12].copy_from_slice(&words(&[0x8003_0000, RAM + 32, 0x2001]));
    assert_eq!(m.start_dma(&ram, RAM, false), Some(0));
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[32..36], [255; 4]);
    let read = words(&[2, RAM + 6144, 0x0200_010b, CARD, 0]);
    for frame in ram[..4000].as_chunks_mut::<20>().0 {
        frame.copy_from_slice(&read);
    }
    ram[3983] = 128;
    assert_eq!(m.start_dma(&ram, RAM, false), Some(200_000_000));
    assert!(!m.finish_dma(&mut ram));
    assert_eq!(ram[6156..6668], m.vmu()[..512]);
}

#[cfg(feature = "profile")]
#[test]
fn profile_separates_maple_requests_from_published_replies() {
    let mut m = Maple::default();
    let mut ram = [0; 128];
    ram[..12].copy_from_slice(&words(&[0x8000_0000, RAM + 64, 0x2009]));
    crate::profile::take();
    m.start_dma(&ram, RAM, false).unwrap();
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.maple.descriptors"], 1);
    assert_eq!(counts["dc.maple.commands"], 1);
    assert_eq!(counts["dist.dma.bytes.maple_reply"], 0);
    assert!(!m.finish_dma(&mut ram));
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.maple.commands"], 0);
    assert_eq!(counts["dist.dma.bytes.maple_reply"], 16);
}

#[test]
fn only_what_changes_the_card_asks_for_it_to_be_kept() {
    let mut m = Maple::default();
    let image = m.vmu().to_vec();
    assert!(m.load_vmu(&image));
    transact(&mut m, 1, 11, &[CARD, 0x0500_0000]);
    assert!(!m.take_saved());
    let mut write = vec![CARD, 0x0500_0000];
    write.extend([0x1234_5678; 32]);
    assert_eq!(transact(&mut m, 1, 12, &write)[0], 7);
    assert!(m.vmu() != image);
    assert!(m.take_saved());
    assert!(!m.take_saved());
}
