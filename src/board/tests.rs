use super::*;

const RAM: u32 = 0x8c00_0000;
const CCN: u32 = 0xff00_0000;
const DMA: u32 = 0xffa0_0000;
const TMU: u32 = 0xffd8_0000;
const SB: u32 = 0xa05f_0000;

#[test]
fn channel_two_and_store_queue_share_yuv_assembly() {
    let mut b = Board::default();
    b.write32(SB + 0x814c, 0).unwrap();
    b.write32(DMA + 0x20, RAM).unwrap();
    b.write32(DMA + 0x40, 0x8201).unwrap();
    b.write32(SB + 0x6800, 0x10800000).unwrap();
    b.write32(SB + 0x6804, 352).unwrap();
    b.write32(SB + 0x6808, 1).unwrap();
    assert_eq!(b.read32(SB + 0x8150).unwrap(), 0);
    b.write32(CCN + 0x38, 16).unwrap();
    b.cache(0x0083, 0xe0800000).unwrap();
    assert_eq!(b.read32(SB + 0x8150).unwrap(), 1);
    assert_ne!(b.read32(SB + 0x6900).unwrap() & 64, 0);
}

#[test]
fn gdrom_irq_follows_command_status_not_alternate_status() {
    let mut b = Board::default();
    b.write32(SB + 0x6924, 1).unwrap();
    b.write8(SB + 0x709c, 0x90).unwrap();
    assert_eq!(b.interrupt(), Some((4, 0x360)));
    assert_eq!(b.read32(SB + 0x6904).unwrap(), 1);
    let status = b.read8(SB + 0x7018).unwrap();
    assert_eq!(b.interrupt(), Some((4, 0x360)));
    assert_eq!(b.read8(SB + 0x709c).unwrap(), status);
    assert_eq!(b.interrupt(), None);
    b.write32(SB + 0x7404, RAM + 63).unwrap();
    assert_eq!(b.read32(SB + 0x7404).unwrap(), 0x0c00_0020);
}

#[test]
fn aica_timer_and_gdrom_command_share_external_interrupt_lines() {
    let mut b = Board::default();
    b.write32(SB + 0x6924, 3).unwrap();
    b.write8(SB + 0x709c, 0x90).unwrap();
    b.write16(0xa07028b4, 64).unwrap();
    b.write16(0xa0702890, 255).unwrap();
    b.advance(4534);
    assert_eq!(b.read32(SB + 0x6904).unwrap(), 1);
    b.advance(1);
    assert_eq!(b.read32(SB + 0x6904).unwrap(), 3);
    b.read8(SB + 0x709c).unwrap();
    assert_eq!(b.read32(SB + 0x6904).unwrap(), 2);
    b.write16(0xa07028bc, 64).unwrap();
    assert_eq!(b.interrupt(), None);
}

#[test]
fn us_modem_identification_repeats_only_in_the_read_only_id_window() {
    let mut board = Board::default();
    for base in [0x0060_0000, 0xa060_0000, 0x0260_03f8] {
        for lane in 0..4 {
            assert_eq!(board.read8(base + lane).unwrap(), 2);
            assert_eq!(board.read8(base + 4 + lane).unwrap(), 0x10);
        }
        board.write32(base, u32::MAX).unwrap();
        assert_eq!(board.read16(base + 2).unwrap(), 2);
        assert_eq!(board.read32(base + 4).unwrap(), 0x10);
    }
    assert_eq!(board.read32(0x0060_0800).unwrap(), 0);
}

#[test]
fn retail_power_on_has_valid_us_factory_and_partition_records() {
    let mut b = Board::retail(crate::gdrom::Drive::default());
    let mut read = |offset: u32, n: u32| {
        (0..n)
            .map(|i| b.read8(0xa0200000 + offset + i).unwrap())
            .collect::<Vec<_>>()
    };
    for offset in [0x1a000, 0x1a0a0] {
        assert_eq!(read(offset, 16), b"00110Dreamcast  ");
        let id = read(offset + 0x56, 10);
        let check = id[2..8].iter().copied().fold(0u8, u8::wrapping_add);
        assert_eq!(id[..2], [!check, check]);
        assert_eq!(id[9], 0xfe);
    }
    for (offset, part) in [(0, 4), (0x10000, 3), (0x1c000, 2)] {
        assert_eq!(read(offset, 16), b"KATANA_FLASH____");
        assert_eq!(read(offset + 16, 2), [part, 0]);
    }
    let settings = read(0x1c040, 64);
    assert_eq!(&settings[..10], &[5, 0, 0, 0, 0, 0, 0, 1, 0, 1]);
    assert_eq!(read(0x1ffc0, 1)[0] & 128, 0);
}

#[test]
fn retail_flash_contains_the_complete_offline_browser_profile() {
    let mut board = Board::retail(crate::gdrom::Drive::default());
    // FNV-1a over Flycast ReadBlock results, including each block ID and CRC.
    let mut hash = 2_166_136_261u32;
    for id in 0x80u32..=0xea {
        let base = 0xa021_c080 + (id - 0x80) * 64;
        assert_eq!(board.read16(base).unwrap(), id as u16);
        for i in 0..64 {
            let byte = board.read8(base + i).unwrap();
            hash = (hash ^ u32::from(byte)).wrapping_mul(16_777_619);
        }
    }
    assert_eq!(hash, 0x2758_481a);
    // 108 allocated records, including the system settings block.
    assert_eq!(board.read32(0xa021_ffcc).unwrap(), 0xffff_0f00);
}

fn maple_poll() -> Board {
    let mut b = Board::default();
    for (i, word) in [0x80000001, RAM + 64, 0x01002009, 0x01000000]
        .into_iter()
        .enumerate()
    {
        b.write32(RAM + i as u32 * 4, word).unwrap();
    }
    b.write32(SB + 0x6c04, RAM).unwrap();
    b.write32(SB + 0x6c14, 1).unwrap();
    b.write32(SB + 0x6930, 1 << 12).unwrap();
    b
}

#[test]
fn maple_reply_and_irq_arrive_together_unless_disabled() {
    let mut b = maple_poll();
    b.write32(SB + 0x6c18, 1).unwrap();
    b.advance(11 * 800 + 19 * CLOCK / 92_500 - 1);
    assert_eq!(b.read32(SB + 0x6c18).unwrap(), 1);
    assert_eq!(b.interrupt(), None);
    assert_eq!(b.read32(RAM + 64).unwrap(), 0);
    let mut aborted = b.clone();
    aborted.write32(SB + 0x6c14, 0).unwrap();
    aborted.advance(1);
    assert_eq!(aborted.read32(RAM + 64).unwrap(), 0);
    assert_eq!(aborted.interrupt(), None);
    b.advance(1);
    assert_eq!(b.read32(RAM + 64).unwrap(), 0x03230008);
    assert_eq!(b.read32(SB + 0x6c18).unwrap(), 0);
    assert_eq!(b.interrupt(), Some((6, 0x320)));
}

#[test]
fn a_maple_reply_drops_only_the_decoded_code_it_overwrites() {
    let reply = |code: u32| {
        let mut b = maple_poll();
        b.mark_code_word(code);
        let epoch = b.global_code_epoch();
        b.write32(SB + 0x6c14, 1).unwrap();
        b.write32(SB + 0x6c18, 1).unwrap();
        b.advance(CLOCK);
        assert_ne!(b.read32(RAM + 64).unwrap(), 0);
        b.global_code_epoch() != epoch
    };
    assert!(reply(RAM + 64));
    assert!(!reply(RAM + 60));
}

/// Generate code for a loop in RAM. False if this host cannot.
fn generate(b: &mut Board, at: u32) -> bool {
    let mut cpu = crate::sh4::Cpu::default();
    let Some(mut recompiler) = crate::sh4::Recompiler::new() else {
        return false;
    };
    // BRA to itself; NOP.
    b.write32(at, 0x0009_affe).unwrap();
    b.refresh_direct_ram();
    cpu.pc = at;
    let mut horizon = super::Horizon {
        next: u64::MAX,
        quiet: 0,
        slice: 448,
        timed: 0,
    };
    let (_, result) = recompiler.run(&mut cpu, b, &mut horizon, 0, 1000);
    result.unwrap();
    assert!(recompiler.stats().blocks > 0);
    assert!(!b.parts().2.is_stale());
    true
}

#[test]
fn a_timer_reads_the_same_whether_devices_have_caught_up_or_not() {
    const TMU: u32 = 0xffd8_0000;
    let mut b = Board::default();
    b.write32(TMU + 0xc, 1_000_000).unwrap();
    b.write16(TMU + 0x10, 1).unwrap();
    b.write8(TMU + 4, 1).unwrap();
    b.advance(100);
    let horizon = super::Horizon {
        next: 300,
        quiet: 5,
        slice: 448,
        timed: 0,
    };
    let mut seen = std::collections::BTreeSet::new();
    for now in (0..4000).step_by(37).chain([299, 300, 747, 748]) {
        let (mut settled, mut after) = (b.clone(), horizon);
        settled.settle(&mut after, now).unwrap();
        let value = settled.read32(TMU + 0xc).unwrap();
        assert_eq!(b.count_at(&horizon, now, TMU + 0xc), Some(value), "{now}");
        seen.insert(value);
    }
    assert_eq!(seen.len(), 6);
    assert_eq!(b.count_at(&horizon, 0, TMU + 8), None, "not a counter");
}

#[test]
fn a_wrapping_device_write_invalidates_only_the_touched_words() {
    for (offset, hit) in [
        (0xff_ffec, false),
        (0xff_fff0, true),
        (0xff_fffc, true),
        (0, true),
        (12, true),
        (16, false),
    ] {
        let mut b = Board::default();
        if !generate(&mut b, RAM + offset) {
            return;
        }
        b.wrote_past_the_end();
        assert_eq!(b.parts().2.is_stale(), hit, "loop at {offset:x}");
    }
}

#[test]
fn a_maple_reply_drops_generated_code() {
    let mut b = maple_poll();
    b.write32(RAM + 0x200, 0x0009_0009).unwrap();
    b.write32(SB + 0x6c14, 1).unwrap();
    if !generate(&mut b, RAM + 64) {
        return;
    }
    b.write32(SB + 0x6c18, 1).unwrap();
    b.advance(CLOCK);
    assert_eq!(b.read32(RAM + 64).unwrap(), 0x0323_0008);
    assert!(b.parts().2.is_stale());
}

#[test]
fn a_store_queue_drops_generated_code_only_if_that_changes() {
    let mut b = Board::default();
    if !generate(&mut b, RAM + 64) {
        return;
    }
    // Both queues go to RAM.
    b.write32(CCN + 0x38, 0xc).unwrap();
    b.write32(CCN + 0x3c, 0xc).unwrap();
    let mut send = |at: u32, first: u32| {
        b.write32(0xe000_0000 | at & 32, first).unwrap();
        for i in 1..8 {
            b.write32((0xe000_0000 | at & 32) + i * 4, i).unwrap();
        }
        let queue = 0xe000_0000 | at & 0xff_ffe0;
        assert!(b.send_simple_burst(queue));
        assert_eq!(b.read32(at).unwrap(), first);
        assert_eq!(b.read32(at + 28).unwrap(), 7);
        b.parts().2.is_stale()
    };
    assert!(!send(RAM + 32, 1));
    assert!(!send(RAM + 96, 1));
    assert!(!send(RAM + 64, 0x0009_affe), "the same code");
    assert!(send(RAM + 64, 0x0009_0009));
}

#[test]
fn maple_hardware_trigger_requires_manual_rearm_even_with_sticky_scan_irq() {
    let mut b = maple_poll();
    b.write32(SB + 0x6c10, 1).unwrap();
    b.write32(SB + 0x6c80, 1 << 12).unwrap();
    for expected in [1, 0, 1] {
        if expected == 1 {
            b.write32(SB + 0x6c88, 1).unwrap();
        }
        b.advance(12711 * 21);
        assert_eq!(b.read32(SB + 0x6c18).unwrap(), expected);
        b.advance(12711 * (263 - 21));
        assert_eq!(b.read32(SB + 0x6c18).unwrap(), 0);
    }
}

#[test]
fn aliases_and_little_endian_lanes() {
    let mut b = Board::default();
    b.write64(RAM + 4, 0x76543210_fedcba98).unwrap();
    assert_eq!(b.read16(0xaf00_0006).unwrap(), 0xfedc);
    assert_eq!(b.fetch(0x0d00_0004).unwrap(), 0xba98);
    assert_eq!(&b.ram()[8..12], &[16, 50, 84, 118]);
    b.write32(0xa0e0_0004, 0xdeadbeef).unwrap();
    assert_eq!(b.read32(0x0280_0004).unwrap(), 0xdeadbeef);
    assert!(matches!(b.write16(RAM + 1, 1), Err(Fault::Write)));
    assert_eq!(b.read32(CCN + 12).unwrap(), RAM + 1);
    assert!(matches!(b.fetch(1), Err(Fault::Read)));
    b.status(0);
    assert!(matches!(b.read32(RAM), Err(Fault::Read)));
}

#[test]
fn interleaved_framebuffer_paths() {
    let mut b = Board::default();
    b.write64(0xa500_0000, 0x99887766_55443322).unwrap();
    b.write32(0x0740_0000, 0xaabbccdd).unwrap();
    b.write8(0x0500_0004, 1).unwrap();
    assert_eq!(b.read64(0x0680_0000).unwrap(), 0xaabbccdd_55443322);
    assert_eq!(b.vram()[8], 0x66);
    b.write32(SB + 0x6888, 1).unwrap();
    assert_eq!(b.read32(0xb300_0004).unwrap(), 0x99887766);
}

#[test]
fn queue_select_and_writeback_are_independent() {
    let mut b = Board::default();
    b.write32(CCN + 0x38, 12).unwrap();
    b.write32(CCN + 0x3c, 4).unwrap();
    for i in 0..16 {
        b.write32(0xe000_0000 + i * 4, i + 1).unwrap();
    }
    assert_eq!(b.read32(RAM).unwrap(), 0);
    b.cache(0x0283, 0xe000_013c).unwrap();
    assert_eq!(b.read32(0x0400_013c).unwrap(), 16);
    b.cache(0x0083, 0xe000_0100).unwrap();
    assert_eq!(b.read32(RAM + 0x11c).unwrap(), 8);
}

#[test]
fn translation_hits_misses_permissions_and_invalidation() {
    let mut b = Board::default();
    b.write16(RAM + 6, 0x1234).unwrap();
    b.write32(CCN, 0x4005).unwrap();
    b.write32(CCN + 4, 0x0c00_0130).unwrap();
    b.cache(0x38, 0).unwrap();
    b.write32(CCN + 16, 1).unwrap();
    assert_eq!(b.fetch(0x4006).unwrap(), 0x1234);
    assert!(matches!(b.write32(0x4004, 1), Err(Fault::InitialWrite)));
    b.status(0);
    assert!(matches!(b.read8(0x4000), Err(Fault::ProtectionRead)));
    b.status(1 << 30);
    b.write32(0xf600_0080, 0x4305).unwrap();
    b.write32(0x4004, 1).unwrap();
    assert_eq!(b.read32(RAM + 4).unwrap(), 1);
    b.write32(CCN, 6).unwrap();
    assert!(matches!(b.read8(0x4000), Err(Fault::TlbRead)));
    assert_eq!(b.read32(CCN).unwrap(), 0x4006);
    b.write32(CCN + 16, 5).unwrap();
    b.write32(CCN, 5).unwrap();
    assert!(matches!(b.fetch(0x4000), Err(Fault::TlbRead)));
}

#[test]
fn a_page_found_before_is_looked_for_again_once_anything_changes() {
    use crate::snapshot::Field;
    // Store queues, which no guest needs to map any other page for.
    const QUEUE: u32 = 0xe000_0000;
    let map = |b: &mut Board, tag: u32| {
        b.write32(CCN, tag).unwrap();
        b.write32(CCN + 4, 0x0c00_0174).unwrap();
        b.cache(0x38, 0).unwrap();
    };
    let mapped = || {
        let mut b = Board::default();
        b.write32(CCN + 16, 1).unwrap();
        map(&mut b, QUEUE | 1);
        for _ in 0..2 {
            assert_eq!(b.write32(QUEUE, 1), Ok(()));
        }
        b
    };
    // Another address space, a flush, and an entry that is no longer valid.
    let mut b = mapped();
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.write32(QUEUE, 1), Err(Fault::TlbWrite));
    let mut b = mapped();
    b.write32(CCN + 16, 5).unwrap();
    assert_eq!(b.write32(QUEUE, 1), Err(Fault::TlbWrite));
    let mut b = mapped();
    b.write32(0xf600_0000, QUEUE | 1).unwrap();
    assert_eq!(b.write32(QUEUE, 1), Err(Fault::TlbWrite));
    // A second entry for the same page. URC has moved on to another.
    let mut b = mapped();
    map(&mut b, QUEUE | 1);
    assert_eq!(b.write32(QUEUE, 1), Err(Fault::Unsupported));
    // A restored state, which loads over a copy of what is running.
    let mut b = mapped();
    let mut bytes = vec![0; Board::default().mmu.size()];
    let empty = {
        let mut b = Board::default();
        b.write32(CCN + 16, 1).unwrap();
        b.write32(CCN, 1).unwrap();
        b.mmu
    };
    empty
        .save(&mut retroflux_state::Writer::new(&mut bytes[..]))
        .unwrap();
    b.mmu
        .load(&mut retroflux_state::Reader::new(&bytes[..]))
        .unwrap();
    assert_eq!(b.write32(QUEUE, 1), Err(Fault::TlbWrite));
    // Each look still moves on where the next entry goes.
    let mut b = mapped();
    let before = b.read32(CCN + 16).unwrap();
    b.write32(QUEUE, 1).unwrap();
    assert_eq!(b.read32(CCN + 16), Ok(before + (1 << 10)));
}

#[test]
fn timer_underflow_priority_clear_and_checkpoint() {
    let mut b = Board::default();
    b.write16(0xffd0_0004, 0x5600).unwrap();
    for ch in [0, 12] {
        b.write32(TMU + 8 + ch, 3).unwrap();
        b.write32(TMU + 12 + ch, 1).unwrap();
        b.write16(TMU + 16 + ch, 32).unwrap();
    }
    b.write8(TMU + 4, 3).unwrap();
    b.advance(31);
    assert_eq!(b.interrupt(), None);
    let mut c = b.clone();
    b.advance(1);
    assert_eq!(b.interrupt(), Some((6, 0x420)));
    b.write16(TMU + 28, 32).unwrap();
    assert_eq!(b.interrupt(), Some((5, 0x400)));
    c.advance(1);
    assert_eq!(c.read32(TMU + 12).unwrap(), 2);
    assert_eq!(c.read32(TMU + 12).unwrap(), b.read32(TMU + 12).unwrap());
    assert_eq!(c.interrupt(), Some((6, 0x420)));
}

#[test]
fn manual_dma_order_and_acknowledgement() {
    let mut b = Board::default();
    b.write32(RAM, 1234).unwrap();
    b.write32(DMA, RAM).unwrap();
    b.write32(DMA + 4, RAM + 4).unwrap();
    b.write32(DMA + 8, 3).unwrap();
    b.write16(0xffd0_000c, 0x900).unwrap();
    b.write32(DMA + 0x40, 1).unwrap();
    b.write32(DMA + 12, 0x5435).unwrap();
    assert_eq!(b.read32(RAM + 12).unwrap(), 1234);
    assert_eq!(b.read32(DMA + 4).unwrap(), RAM + 16);
    assert_eq!(b.read32(DMA + 8).unwrap(), 0);
    assert_eq!(b.interrupt(), Some((9, 0x640)));
    b.write32(DMA + 12, 0).unwrap();
    assert_eq!(b.interrupt(), Some((9, 0x640)));
    b.write32(DMA + 12, 1).unwrap();
    assert_eq!(b.interrupt(), None);
}

#[test]
fn texture_dma_and_holly_masking() {
    let mut b = Board::default();
    b.write32(RAM + 28, 123).unwrap();
    b.write32(DMA + 0x20, RAM).unwrap();
    b.write32(DMA + 0x40, 0x8201).unwrap();
    b.write32(SB + 0x6800, 0x1100_0100).unwrap();
    b.write32(SB + 0x6804, 32).unwrap();
    b.write32(SB + 0x6808, 1).unwrap();
    assert_eq!(b.read32(0x0400_011c).unwrap(), 123);
    assert_eq!(b.read32(SB + 0x6804).unwrap(), 0);
    assert_eq!(b.interrupt(), None);
    b.write32(SB + 0x6930, 1 << 19).unwrap();
    assert_eq!(b.interrupt(), Some((6, 0x320)));
    b.write32(SB + 0x6900, 1 << 19).unwrap();
    assert_eq!(b.interrupt(), None);
}

#[test]
fn sound_dma_completion_deadline() {
    let mut b = Board::default();
    b.write32(RAM, 456).unwrap();
    for (offset, value) in [(0, 0x00800000), (4, RAM), (8, 0x80000100), (20, 1), (24, 1)] {
        b.write32(SB + 0x7800 + offset, value).unwrap();
    }
    b.write32(SB + 0x6910, 1 << 15).unwrap();
    assert_eq!(b.read32(0x00800000).unwrap(), 456);
    b.advance(1023);
    assert_eq!(b.interrupt(), None);
    b.advance(1);
    assert_eq!(b.interrupt(), Some((2, 0x3a0)));
    assert_eq!(b.read32(SB + 0x7814).unwrap(), 0);
}

#[test]
fn sound_state_is_current_after_every_slice_outside_a_field() {
    use crate::snapshot::Field;
    let bytes = |b: &Board| {
        let mut bytes = vec![0; b.size()];
        let mut writer = retroflux_state::Writer::new(&mut bytes[..]);
        b.save(&mut writer).unwrap();
        writer.finish().unwrap();
        bytes
    };
    for mask in [0, 2] {
        let mut b = Board::default();
        b.write32(SB + 0x6924, mask).unwrap();
        // Timer A overflows after a few samples and raises the sound line.
        b.write32(0xa070_28b4, 0x40).unwrap();
        b.write32(0xa070_2890, 0xfc).unwrap();
        for _ in 0..60 {
            b.advance_slice(448);
            let saved = bytes(&b);
            b.update_sound_irq();
            assert!(saved == bytes(&b), "mask {mask}");
        }
        assert_eq!(b.holly.reg(0x6904) & 2, 2);
    }
}

#[test]
fn flash_requires_unlock_and_only_programs_zeroes() {
    let mut b = Board::default();
    let base = 0xa020_0000;
    b.write8(base, 0).unwrap();
    assert_eq!(b.read8(base).unwrap(), 255);
    for (offset, byte) in [(0, 0xa5), (0, 0x3f), (0x1a000, 0)] {
        for (a, v) in [
            (0x5555, 0xaa),
            (0x2aaa, 0x55),
            (0x5555, 0xa0),
            (offset, byte),
        ] {
            b.write8(base + a, v).unwrap();
        }
    }
    assert_eq!(b.read8(base).unwrap(), 0x25);
    assert_eq!(b.read8(base + 0x1a000).unwrap(), 255);
    b.write32(0xa000_0000, 123).unwrap();
    assert_eq!(b.read32(0xa000_0000).unwrap(), 0);
}

#[test]
fn composite_cable_pins_are_independent_of_controller_loopback() {
    let mut b = Board::default();
    assert_eq!(b.read16(0xff80_0030).unwrap(), 0x300);
    b.write32(0xff80_002c, 11).unwrap();
    assert_eq!(b.read16(0xff80_0030).unwrap(), 0x303);
    b.write16(0xff80_0030, 2).unwrap();
    assert_eq!(b.read16(0xff80_0030).unwrap(), 0x300);
}

#[test]
fn rtc_write_gate_and_rollover() {
    let mut b = Board::default();
    let rtc = 0xa071_0000;
    for (o, v) in [(8, 1), (4, 65535), (0, 3), (4, 0)] {
        b.write16(rtc + o, v).unwrap();
    }
    b.advance(199_999_999);
    assert_eq!(b.read16(rtc + 4).unwrap(), 65535);
    b.advance(1);
    assert_eq!(b.read16(rtc).unwrap(), 4);
}

#[test]
fn instruction_fetch_matches_bus_across_mapping_and_privilege_changes() {
    let mut fast = Board::default();
    fast.write32(0xacff_fffc, 0x1234_5678).unwrap();
    let mut slow = fast.clone();
    for ccr in [0, 0x100, 0x8100, 0x900, 0] {
        for at in [0, 1] {
            for b in [&mut fast, &mut slow] {
                b.status(1 << 30);
                b.write32(CCN + 0x1c, ccr).unwrap();
                b.write32(CCN + 0x10, at).unwrap();
            }
            for sr in [1 << 30, 0] {
                fast.status(sr);
                slow.status(sr);
                for segment in 0..8 {
                    for low in [
                        0x0bff_fffe,
                        0x0c00_0000,
                        0x0cff_fffe,
                        0x0fff_fffe,
                        0x0fff_ffff,
                        0x1000_0000,
                    ] {
                        let addr = segment << 29 | low;
                        let reference = slow.read(addr, 2, Access::Fetch).map(|v| v as u16);
                        assert_eq!(
                            fast.fetch(addr),
                            reference,
                            "{addr:08x} {ccr:x} {at} {sr:x}"
                        );
                        for offset in [0, 12, 16] {
                            assert_eq!(fast.mmu.read(offset), slow.mmu.read(offset));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn memory_is_coherent_whatever_the_cache_control_register_says() {
    let (cached, uncached) = (RAM, RAM | 0x2000_0000);
    // Off, instructions only, both, write-through, index modes, on-chip RAM.
    for ccr in [0, 0x100, 0x105, 0x103, 0x8185, 0x125] {
        let mut b = Board::default();
        b.write32(CCN + 0x1c, ccr).unwrap();
        b.refresh_direct_ram();
        b.write32(cached, 0x1234_0009).unwrap();
        assert_eq!(b.read32(uncached).unwrap(), 0x1234_0009, "{ccr:x}");
        assert_eq!(b.fetch(cached).unwrap(), 9, "{ccr:x}");
        b.write16(uncached + 2, 0xe012).unwrap();
        assert_eq!(b.fetch(cached + 2).unwrap(), 0xe012, "{ccr:x}");
        assert_eq!(b.read32(cached).unwrap(), 0xe012_0009, "{ccr:x}");
        // Neither invalidating a line, nor all of them, loses anything.
        for op in [0x0083, 0x0093, 0x00a3, 0x00b3] {
            b.cache(op, cached).unwrap();
        }
        b.write32(CCN + 0x1c, ccr | 0x808).unwrap();
        assert_eq!(b.read32(uncached).unwrap(), 0xe012_0009, "{ccr:x}");
    }
}

#[test]
fn cache_arrays_are_empty_and_ignore_writes() {
    let mut b = Board::default();
    b.write32(CCN + 0x1c, 0x105).unwrap();
    b.write32(RAM, 5).unwrap();
    for array in [0xf000_0000, 0xf100_0000, 0xf400_0000, 0xf500_0000] {
        b.write32(array, 0x0c00_0003).unwrap();
        assert_eq!(b.read32(array).unwrap(), 0, "{array:x}");
    }
    assert_eq!(b.read32(RAM).unwrap(), 5);
}

#[test]
fn cache_maintenance_still_checks_its_address() {
    let mut b = Board::default();
    b.status(0);
    for op in [0x0093, 0x00a3, 0x00b3] {
        assert_eq!(b.cache(op, RAM), Err(Fault::Write), "{op:x}");
    }
    // A prefetch never faults.
    assert_eq!(b.cache(0x0083, RAM), Ok(()));
}

#[test]
fn restoring_emulated_caches_writes_dirty_lines_to_ram() {
    const DIRTY: u32 = 3;
    // Index, tag and where the line belongs in RAM, if it does.
    let lines = [
        (0, 0x0c00_0000 | DIRTY, Some(0)),
        // Bits 5 to 9 come from the index, even in the upper half.
        (0x121, 0x0cff_fc00 | DIRTY, Some(0xff_fc20)),
        (2, 0x0f01_0000 | DIRTY, Some(0x01_0040)), // a RAM mirror
        (3, 0x0c00_0000 | 1, None),                // clean
        (4, 0x0c00_0000 | 2, None),                // dirty but invalid
        (5, 0x005f_6800 | DIRTY, None),            // a device
        (6, 0x0500_0000 | DIRTY, None),            // VRAM, checked below
        (0x80, 0x0c00_1000 | DIRTY, Some(0x1000)),
        (512 + 6, 0x0c00_0000 | DIRTY, None), // an instruction line
    ];
    for on_chip_ram in [false, true] {
        let mut b = Board::default();
        b.write32(CCN + 0x1c, if on_chip_ram { 0x25 } else { 5 })
            .unwrap();
        b.ram.fill(0xaa);
        for (n, &(index, tag, _)) in (1..).zip(&lines) {
            b.caches[index] = (tag, [n; 32]);
        }
        let mut expected = b.ram.clone();
        for (n, &(index, _, at)) in (1..).zip(&lines) {
            if let Some(at) = at.filter(|_| !on_chip_ram || index & 128 == 0) {
                expected[at..at + 32].fill(n);
            }
        }
        b.drain_restored_caches();
        assert!(b.ram == expected, "on-chip RAM: {on_chip_ram}");
        assert_eq!(b.read32(0xa500_00dc).unwrap(), 0x0707_0707);
        assert_eq!(b.read32(0xa500_00e0).unwrap(), 0);
        assert!(b.caches.iter().all(|line| *line == Default::default()));
    }
}

#[test]
fn consecutive_fetches_recheck_alignment_privilege_and_translation() {
    let mut b = Board::default();
    b.write32(CCN + 0x1c, 0x100).unwrap();
    b.fetch(RAM).unwrap();
    assert_eq!(b.fetch(RAM + 1), Err(Fault::Read));
    b.fetch(RAM).unwrap();
    b.status(0);
    assert_eq!(b.fetch(RAM + 2), Err(Fault::Read));
    b.status(1 << 30);
    let user = RAM & 0x1fff_ffff;
    b.fetch(user).unwrap();
    b.write32(CCN + 0x10, 1).unwrap();
    assert_eq!(b.fetch(user + 2), Err(Fault::TlbRead));
}

#[test]
fn decoded_code_lasts_until_a_write_changes_it() {
    type Write = fn(&mut Board, u32);
    // Each writes the same bytes first, then 0x55 to every one of them.
    let writes: [(&str, u32, [Write; 2]); 6] = [
        (
            "8",
            1,
            [
                |b, a| b.write8(a, 0).unwrap(),
                |b, a| b.write8(a, 0x55).unwrap(),
            ],
        ),
        (
            "16",
            2,
            [
                |b, a| b.write16(a, 0).unwrap(),
                |b, a| b.write16(a, 0x5555).unwrap(),
            ],
        ),
        (
            "32",
            4,
            [
                |b, a| b.write32(a, 0).unwrap(),
                |b, a| b.write32(a, 0x5555_5555).unwrap(),
            ],
        ),
        (
            "64",
            8,
            [
                |b, a| b.write64(a, 0).unwrap(),
                |b, a| b.write64(a, !0 / 3).unwrap(),
            ],
        ),
        (
            "fast",
            8,
            [
                |b, a| assert!(!b.try_write64(a, 0)),
                |b, a| {
                    if !b.try_write64(a, !0 / 3) {
                        b.write64(a, !0 / 3).unwrap()
                    }
                },
            ],
        ),
        (
            "queue",
            32,
            [|b, a| burst(b, a, 0), |b, a| burst(b, a, 0x5555_5555)],
        ),
    ];
    fn burst(b: &mut Board, addr: u32, value: u32) {
        b.write32(CCN + 0x38, 0xc).unwrap();
        for i in 0..8 {
            b.write32(0xe000_0000 + i * 4, value).unwrap();
        }
        b.pref_fast(0xe000_0000 | addr & 0xff_ffe0).unwrap();
    }
    for (name, size, [same, changed]) in writes {
        for segment in [0, 0x8000_0000, 0xa000_0000, 0x0100_0000] {
            let mut b = Board::default();
            b.write32(CCN + 0x1c, 0x105).unwrap();
            b.refresh_direct_ram();
            // The last word that the write covers.
            let word = RAM + 0x40 + size.max(4) - 4;
            assert_eq!(b.fetch_ram_word(word), Some(0));
            let epoch = b.global_code_epoch();
            let at = ((RAM & 0x1fff_ffff) + 0x40) | segment;
            same(&mut b, at);
            changed(&mut b, at + 32);
            assert_eq!(b.global_code_epoch(), epoch, "{name} {segment:x}");
            changed(&mut b, at);
            assert_ne!(b.global_code_epoch(), epoch, "{name} {segment:x}");
        }
    }
}

#[test]
fn on_chip_ram_banks_and_self_clearing_cache_bits() {
    let mut b = Board::default();
    b.write32(CCN + 0x1c, 0x828).unwrap();
    assert_eq!(b.read32(CCN + 0x1c).unwrap(), 0x20);
    b.write32(0x7c00_0000, 10).unwrap();
    b.write32(0x7c00_2000, 11).unwrap();
    b.write32(CCN + 0x1c, 0xa0).unwrap();
    assert_eq!(b.read32(0x7c00_2000).unwrap(), 10);
    assert_eq!(b.read32(0x7e00_0000).unwrap(), 11);
}

#[test]
fn spg_waits_past_zero_unless_an_earlier_sound_tick_dispatches_the_slice() {
    let mut b = Board::default();
    // 121 pixel clocks -> 1,792 SH-4 cycles, exactly four scheduler slices.
    b.write32(SB + 0x80d8, 0x0001_0078).unwrap();
    b.write32(SB + 0x80cc, 1).unwrap();
    for _ in 0..4 {
        b.advance_slice(448);
    }
    assert_eq!(b.pvr.read(0x10c) & 1023, 0);
    b.advance_slice(448);
    assert_eq!(b.pvr.read(0x10c) & 1023, 1);
    for _ in 0..3 {
        b.advance_slice(448);
    }
    assert_eq!(b.pvr.cycles_to_field_end(), 0);
    b.advance_slice(448);
    assert_eq!(b.pvr.read(0x10c) & 1023, 0);
    assert_eq!(b.pvr.cycles_to_field_end(), 3584 - 448);

    // Put the first sample inside the slice that ends on the first line.
    let mut b = Board::default();
    b.advance(3000);
    b.write32(SB + 0x80d8, 0x0001_0078).unwrap();
    for _ in 0..4 {
        b.advance_slice(448);
    }
    assert_eq!(b.pvr.read(0x10c) & 1023, 1);
}

#[test]
fn sound_dma_ends_with_a_slice_only_if_another_device_is_due() {
    for (samples_due, done) in [(false, false), (true, true)] {
        let mut b = Board::default();
        if samples_due {
            b.advance(4500);
        }
        b.holly.sound_delay = 448 + 1;
        b.advance_slice(448);
        assert_eq!(b.holly.sound_delay == 0, done);
        b.advance_slice(448);
        assert_eq!(b.holly.sound_delay, 0);
    }
}

#[test]
fn controllers_answer_at_the_end_of_a_slice_only_if_another_device_is_due() {
    for (samples_due, done) in [(false, false), (true, true)] {
        let mut b = maple_poll();
        if samples_due {
            b.advance(4500);
        }
        b.write32(SB + 0x6c18, 1).unwrap();
        b.maple_delay = 448;
        b.advance_slice(448);
        assert_eq!(b.holly.reg(0x6c18) == 0, done);
        b.advance_slice(448);
        assert_eq!(b.holly.reg(0x6c18), 0);
    }
}

#[test]
fn line_deadlines_mask_and_acknowledgement() {
    let mut b = Board::default();
    b.write32(SB + 0x80d8, 0x0003_0000).unwrap();
    b.write32(SB + 0x80cc, 0x0002_0001).unwrap();
    b.write32(SB + 0x6920, 8).unwrap();
    b.advance(13);
    assert_eq!(b.interrupt(), None);
    b.advance(1);
    assert_eq!(b.interrupt(), Some((4, 0x360)));
    b.advance(14);
    assert_eq!(b.read32(SB + 0x810c).unwrap() & 1023, 2);
    assert_eq!(b.read32(SB + 0x6900).unwrap(), 24);
    b.write32(SB + 0x6900, 8).unwrap();
    assert_eq!(b.interrupt(), None);
    assert_eq!(b.read32(SB + 0x6900).unwrap(), 16);
}

#[test]
fn flash_identification_consumes_only_first_byte_of_wide_read() {
    let mut b = Board::default();
    let base = 0xa020_0000;
    for (offset, expected) in [(0, 0xff04), (2, 0xff00), (0x1a002, 0xff01)] {
        for (a, v) in [(0x5555, 0xaa), (0x2aaa, 0x55), (0x5555, 0x90)] {
            b.write8(base + a, v).unwrap();
        }
        assert_eq!(b.read16(base + offset).unwrap(), expected);
        assert_eq!(b.read16(base + offset).unwrap(), 0xffff);
    }
}

#[test]
fn tmu_counter_and_underflow_match_sampled_flycast_deadlines() {
    // Pinned modules/tmu.cpp, explicit scheduler callbacks at the ticks below.
    let mut b = Board::default();
    b.write32(TMU + 8, 3).unwrap();
    b.write32(TMU + 12, 1).unwrap();
    b.write16(TMU + 16, 32).unwrap();
    b.write8(TMU + 4, 1).unwrap();
    let mut previous = 0;
    for (tick, count) in [
        (0, 1),
        (15, 1),
        (16, 0),
        (31, 0),
        (32, 2),
        (47, 2),
        (48, 1),
        (64, 0),
        (80, 2),
        (448, 0),
        (896, 0),
    ] {
        b.advance(tick - previous);
        assert_eq!(b.read32(TMU + 12).unwrap(), count, "tick {tick}");
        assert_eq!(
            b.read16(TMU + 16).unwrap(),
            if tick < 32 { 32 } else { 0x120 }
        );
        previous = tick;
    }
}

#[test]
fn a_timer_counts_what_was_issued_beyond_the_deadline() {
    // 29 counts of 16 cycles take 16 more than a slice.
    for (overshoot, underflows) in [(0, false), (15, false), (16, true)] {
        let mut b = Board::default();
        b.write16(0xffd0_0004, 0x4000).unwrap();
        b.write32(TMU + 12, 28).unwrap();
        b.write16(TMU + 16, 32).unwrap();
        b.write8(TMU + 4, 1).unwrap();
        b.set_overshoot(overshoot);
        b.advance(448);
        assert_eq!(b.interrupt().is_some(), underflows, "{overshoot}");
        // It is late once, not from then on.
        b.advance(15);
        assert_eq!(b.interrupt().is_some(), underflows, "{overshoot}");
        b.advance(1);
        assert!(b.interrupt().is_some());
    }
}

#[test]
fn equal_priority_timers_follow_interrupt_source_order() {
    let mut b = Board::default();
    b.write16(0xffd0_0004, 0x4440).unwrap();
    for i in 0..3 {
        b.write32(TMU + 12 + i * 12, 0).unwrap();
        b.write16(TMU + 16 + i * 12, 32).unwrap();
    }
    b.write8(TMU + 4, 7).unwrap();
    b.advance(16);
    for i in (0..3).rev() {
        assert_eq!(b.interrupt(), Some((4, 0x400 + 32 * i)));
        b.write16(TMU + 16 + i * 12, 32).unwrap();
    }
    assert_eq!(b.interrupt(), None);
}

#[test]
fn pages_stay_mapped_until_a_flush_once_translation_is_in_use() {
    use crate::snapshot::Field;
    let mut b = Board::default();
    b.write32(CCN + 16, 1).unwrap();
    let map = |b: &mut Board, page: u32, phys: u32, asid: u32| {
        b.write32(CCN, 0x0040_0000 + (page << 12) + asid).unwrap();
        b.write32(CCN + 4, phys | 0x17c).unwrap();
        b.cache(0x38, 0).unwrap();
    };
    // More than the TLB holds, all in the same entry of it.
    for page in 0..100 {
        b.write32(RAM + (page << 12), page).unwrap();
        map(&mut b, page, 0x0c00_0000 + (page << 12), 1);
    }
    let state = {
        let mut bytes = vec![0; Field::size(&b.mmu)];
        let mut w = retroflux_state::Writer::new(&mut bytes);
        b.mmu.save(&mut w).unwrap();
        w.finish().unwrap();
        bytes
    };
    b.mmu = Mmu::default();
    b.mmu
        .load(&mut retroflux_state::Reader::new(&state))
        .unwrap();
    for page in 0..100 {
        assert_eq!(b.read32(0x0040_0000 + (page << 12)), Ok(page));
    }
    // The last mapping counts, and only for its own address space.
    map(&mut b, 3, 0x0c00_5000, 1);
    assert_eq!(b.fetch(0x0040_3000), Ok(5));
    assert_eq!(b.read32(0x0040_3000), Ok(3), "data was found there before");
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.read32(0x0040_4000), Err(Fault::TlbRead));
    b.write32(CCN, 1).unwrap();
    b.write32(CCN + 16, 5).unwrap();
    assert_eq!(b.read32(0x0040_4000), Err(Fault::TlbRead));
}

#[test]
fn code_is_found_where_its_page_was_mapped_last() {
    let mut b = Board::default();
    b.write32(CCN + 16, 1).unwrap();
    let map = |b: &mut Board, page: u32, phys: u32| {
        b.write32(CCN, page | 1).unwrap();
        b.write32(CCN + 4, phys | 0x17c).unwrap();
        b.cache(0x38, 0).unwrap();
    };
    // As the CPU looks for a block, which is what remembers pages.
    let find = |b: &mut Board, page: u32| {
        b.find_code(page)?;
        b.fetch(page)
    };
    let (one, other) = (0x0040_0000, 0x0050_0000);
    for page in 1..4 {
        b.write32(RAM + (page << 12), page).unwrap();
    }
    map(&mut b, one, 0x0c00_1000);
    map(&mut b, other, 0x0c00_2000);
    // In turns, so that neither is the last page that was found.
    for _ in 0..3 {
        assert_eq!(find(&mut b, one), Ok(1));
        assert_eq!(find(&mut b, other), Ok(2));
    }
    map(&mut b, one, 0x0c00_3000);
    assert_eq!(find(&mut b, other), Ok(2));
    assert_eq!(find(&mut b, one), Ok(3));
    // Another address space, and a flush.
    b.write32(CCN, 2).unwrap();
    assert_eq!(find(&mut b, other), Err(Fault::TlbRead));
    b.write32(CCN, 1).unwrap();
    assert_eq!(find(&mut b, other), Ok(2));
    b.write32(CCN + 16, 5).unwrap();
    assert_eq!(find(&mut b, other), Err(Fault::TlbRead));
}

/// As Flycast does, pages of 1 KiB and mappings beyond the most it holds leave
/// older ones in place. Whatever it remembers must not change what is found.
#[test]
fn remembered_pages_are_those_that_a_restored_machine_finds() {
    use crate::snapshot::Field;
    let forget = |b: &mut Board| {
        let mut bytes = vec![0; Field::size(&b.mmu)];
        let mut w = retroflux_state::Writer::new(&mut bytes);
        b.mmu.save(&mut w).unwrap();
        w.finish().unwrap();
        b.mmu
            .load(&mut retroflux_state::Reader::new(&bytes))
            .unwrap();
    };
    let mut seed = 5u32;
    let mut below = |n: u32| {
        seed = seed.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
        (seed >> 16) % n
    };
    let [mut b, mut fresh] = [Board::default(), Board::default()];
    let mut found = 0;
    for step in 0..20_000 {
        // Nearly all in a few pages, whose sizes overlap.
        let addr = 0x0040_0000 + (below(24) << 10) + (below(2) << 20);
        let asid = 1 + below(2);
        let size = [0, 0x10, 0x10, 0x80, 0x90][below(5) as usize];
        let phys = 0x0c00_0000 + (below(64) << 12);
        let what = below(400);
        for b in [&mut b, &mut fresh] {
            b.write32(CCN, addr | asid).unwrap();
            match what {
                0 => b.write32(CCN + 16, 5).unwrap(),
                1..=40 => {
                    b.write32(CCN + 4, phys | 0x16c | size).unwrap();
                    b.cache(0x38, 0).unwrap();
                }
                _ => (),
            }
        }
        forget(&mut fresh);
        let places = [&mut b, &mut fresh].map(|b| b.mmu.translate(addr, 2, Access::Fetch));
        assert_eq!(places[0], places[1], "{step}: {addr:x}");
        found += u32::from(places[0].is_ok());
    }
    assert!((5_000..19_900).contains(&found), "{found}");
}

#[test]
fn data_stays_reachable_in_another_address_space_above_32_mib() {
    let mut b = Board::default();
    b.write32(CCN + 16, 1).unwrap();
    let (low, high) = (0x0040_0000, 0x0240_0000);
    for (page, phys) in [(low, 0x0c00_1000), (high, 0x0c00_2000)] {
        b.write32(CCN, page | 1).unwrap();
        b.write32(CCN + 4, phys | 0x17c).unwrap();
        b.cache(0x38, 0).unwrap();
        b.write32(page + 8, phys).unwrap();
    }
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.read32(high + 8), Ok(0x0c00_2000));
    assert_eq!(b.read32(low + 8), Err(Fault::TlbRead));
    // Code is looked up anew.
    assert_eq!(b.fetch(high + 8), Err(Fault::TlbRead));
    b.write32(CCN + 16, 5).unwrap();
    assert_eq!(b.read32(high + 8), Err(Fault::TlbRead));
}

#[test]
fn a_guest_that_uses_translation_finds_pages_as_flycast_does() {
    let mut b = Board::default();
    b.write32(CCN + 16, 0x101).unwrap(); // one address space with privilege
    let map = |b: &mut Board, tag: u32, data: u32| {
        b.write32(CCN, tag).unwrap();
        b.write32(CCN + 4, data).unwrap();
        b.cache(0x38, 0).unwrap();
    };
    let page = 0x0040_0000;
    map(&mut b, page | 1, 0x0c00_1110); // neither dirty nor writable
    assert_eq!(b.fetch(page), Ok(0));
    assert_eq!(b.write32(page, 7), Ok(()));
    // The address space always counts, also right after a fetch.
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.fetch(page), Err(Fault::TlbRead));
    // The last page found is there for all if it is shared, others are not.
    map(&mut b, page | 0x1000 | 1, 0x0c00_1112);
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.fetch(page | 0x1000), Ok(7));
    map(&mut b, page | 0x2000 | 1, 0x0c00_1110);
    b.write32(CCN, 2).unwrap();
    assert_eq!(b.fetch(page | 0x1000), Err(Fault::TlbRead));
    // Filling a store queue needs no page.
    assert_eq!(b.write32(0xe000_0000, 1), Ok(()));
    assert_eq!(b.cache(0x83, 0xe000_0000), Err(Fault::TlbRead));
    // Looking for pages does not move on where the next one goes.
    assert_eq!(b.read32(CCN + 16), Ok(0x101));
}

#[test]
fn maintaining_a_cache_line_needs_no_page_once_translation_is_in_use() {
    let mut b = Board::default();
    b.write32(CCN + 16, 1).unwrap();
    assert_eq!(b.cache(0x93, 0x0050_0000), Err(Fault::TlbWrite));
    b.write32(CCN, 0x0040_0000).unwrap();
    b.write32(CCN + 4, 0x0c00_017c).unwrap();
    b.cache(0x38, 0).unwrap();
    for op in [0x93, 0xa3, 0xb3] {
        assert_eq!(b.cache(op, 0x0050_0000), Ok(()));
    }
}

#[test]
fn page_sizes_and_protected_store_queues() {
    let mut b = Board::default();
    for (size, mask) in [(0, 0x3ff), (0x10, 0xfff), (0x80, 0xffff), (0x90, 0xfffff)] {
        b.write32(CCN + 16, 4).unwrap();
        b.write32(CCN, 0x1000_0003).unwrap();
        b.write32(CCN + 4, 0x0c00_0166 | size).unwrap();
        b.cache(0x38, 0).unwrap();
        b.write32(CCN + 16, 1).unwrap();
        b.write8(0x1000_0000 + mask, 0xcc).unwrap();
        assert_eq!(b.read8(RAM + mask).unwrap(), 0xcc);
        assert_eq!(b.write8(0x1000_0001 + mask, 1), Err(Fault::TlbWrite));
    }
    b.write32(CCN + 16, 4).unwrap();
    b.write32(CCN, 0xe000_0000).unwrap();
    b.write32(CCN + 4, 0x0c00_0164).unwrap();
    b.cache(0x38, 0).unwrap();
    b.write32(CCN + 16, 1).unwrap();
    b.status(0);
    b.write32(0xe000_0020, 111).unwrap();
    b.cache(0x0083, 0xe000_0020).unwrap();
    b.status(1 << 30);
    assert_eq!(b.read32(RAM + 32).unwrap(), 111);
    b.write32(CCN + 16, 0x201).unwrap();
    b.status(0);
    assert_eq!(b.write32(0xe000_0020, 222), Err(Fault::Write));
}

#[test]
fn invalid_dma_destination_latches_error_without_device_recursion() {
    let mut b = Board::default();
    b.write32(DMA, RAM).unwrap();
    b.write32(DMA + 4, SB + 0x6808).unwrap();
    b.write32(DMA + 8, 1).unwrap();
    b.write16(0xffd0_000c, 0x700).unwrap();
    b.write32(DMA + 0x40, 1).unwrap();
    b.write32(DMA + 12, 0x5435).unwrap();
    assert_eq!(b.read32(DMA + 8).unwrap(), 1);
    assert_eq!(b.interrupt(), Some((7, 0x6c0)));
    assert_eq!(b.read32(DMA + 0x40).unwrap(), 5);
}

#[test]
fn unaligned_flash_read_faults_before_reaching_device() {
    let mut b = Board::default();
    assert_eq!(b.read32(0xa021ffff), Err(Fault::Read));
    assert_eq!(b.read32(0xa021fffc), Ok(u32::MAX));
}

#[test]
fn restore_rejects_unaligned_dma_registers_that_mmio_would_mask() {
    use crate::snapshot::Field;
    use retroflux_state::{Reader, Writer};
    for reg in [0x6810, 0x6814, 0x7800, 0x7804, 0x7c00, 0x7c04] {
        let mut h = Holly::default();
        h.set(reg, 0x0cff_ffff);
        let mut bytes = vec![0; h.size()];
        h.save(&mut Writer::new(&mut bytes)).unwrap();
        assert!(
            Holly::default().load(&mut Reader::new(&bytes)).is_err(),
            "{reg:x}"
        );
    }
}

#[test]
fn sort_dma_walks_link_table_and_signals_list_end() {
    let mut b = Board::default();
    b.write32(SB + 0x8144, 1 << 31).unwrap();
    b.write16(RAM, 4).unwrap();
    b.write16(RAM + 2, 2).unwrap();
    b.write32(RAM + 0x180, 0x8200_0000).unwrap();
    b.write32(RAM + 0x198, 2).unwrap();
    b.write32(RAM + 0x19c, 1).unwrap();
    for (offset, value) in [
        (0x6810, RAM),
        (0x6814, RAM + 0x100),
        (0x681c, 1),
        (0x6820, 1),
    ] {
        b.write32(SB + offset, value).unwrap();
    }
    assert_eq!(b.read32(SB + 0x6860).unwrap(), 2);
    assert_eq!(b.read32(SB + 0x6810).unwrap(), 0x0c00_0020);
    assert_eq!(b.read32(SB + 0x6900).unwrap(), (1 << 20) | (1 << 9));
}

#[test]
fn sort_dma_invalid_chain_cannot_spin_or_acknowledge_completion() {
    let mut b = Board::default();
    b.write32(SB + 0x6810, RAM).unwrap();
    b.write32(SB + 0x6814, RAM + 0x100).unwrap();
    b.write32(SB + 0x6938, 1 << 7).unwrap();
    b.write32(SB + 0x6820, 1).unwrap();
    assert_eq!(b.read32(SB + 0x6900).unwrap(), 1 << 31);
    assert_eq!(b.interrupt(), Some((6, 0x320)));
    b.write32(SB + 0x6908, 1 << 7).unwrap();
    assert_eq!(b.interrupt(), None);
}

#[test]
fn doubleword_translation_increments_urc_once_per_instruction() {
    let mut b = Board::default();
    b.write32(CCN, 0x4000).unwrap();
    b.write32(CCN + 4, 0x0c00_0164).unwrap();
    b.cache(0x38, 0).unwrap();
    b.write32(CCN + 16, 1).unwrap();
    b.write64(0x4004, 0xaabb_ccdd_eeff_0011).unwrap();
    assert_eq!(b.read32(CCN + 16).unwrap(), 0x401);
    assert_eq!(b.read64(0x4004).unwrap(), 0xaabb_ccdd_eeff_0011);
    assert_eq!(b.read32(CCN + 16).unwrap(), 0x801);
    assert_eq!(b.read32(RAM + 8).unwrap(), 0xaabb_ccdd);
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_only_dma_beats_before_an_address_error() {
    let mut b = Board::default();
    b.write32(DMA, RAM).unwrap();
    b.write32(DMA + 4, 0x0fff_fffc).unwrap();
    b.write32(DMA + 8, 2).unwrap();
    b.write32(DMA + 0x40, 1).unwrap();
    crate::profile::take();
    b.write32(DMA + 12, 0x5435).unwrap();
    assert_eq!(b.read32(DMA + 8).unwrap(), 1);
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dist.dma.bytes.manual"], 4);
    assert_eq!(counts["dist.dma.bytes.channel2"], 0);
}

// A board whose render of one green strip to VRAM offset 0x10000 has just
// raised its interrupt.
fn completed_render(overlap: bool) -> Board {
    let mut board = Board::default();
    let Board { pvr, vram, .. } = &mut board;
    for (addr, value) in [
        (0x13c, 1),
        (0x68, 63 << 16),
        (0x6c, 31 << 16),
        (0x48, 1),
        (0x4c, 16),
        (0x60, 0x10000),
        (0x44, 5),
        (0x5c, 1 << 20 | 31 << 10 | 31),
        (0x148, 0x10000),
        (0x164, 0x10000),
        (0x144, 1 << 31),
    ] {
        pvr.write(addr, value, vram);
    }
    let mut send = |words: [u32; 8]| {
        pvr.ta(0x1000_0000, &words.map(u32::to_le_bytes).concat(), vram);
    };
    let replace = 1 << 29 | 2 << 22 | 1 << 20;
    send([0x8000_0000, 7 << 29, replace, 0, 0, 0, 0, 0]);
    for (code, x, y) in [
        (0xe000_0000, 0f32, 0f32),
        (0xe000_0000, 64., 0.),
        (0xe000_0000, 0., 32.),
        (0xf000_0000, 64., 32.),
    ] {
        let z = 1f32.to_bits();
        send([code, x.to_bits(), y.to_bits(), z, 0, 0, 0xff00_ff00, 0]);
    }
    send([0; 8]);
    if overlap {
        board.begin_field();
    }
    board.pvr.write(0x14, 1, &mut board.vram);
    if overlap {
        board.pvr.slow_render();
    }
    assert_eq!(board.pvr.advance(1_500_000, &mut board.vram) & 7, 7);
    assert_eq!(board.vram.is_awaiting(), overlap);
    board
}

#[test]
fn a_completed_render_is_in_vram_before_anything_can_observe_it() {
    const PIXEL: u32 = 0xa501_0000;
    type Observe = fn(&mut Board) -> u32;
    let observers: [(&str, Observe); 7] = [
        ("read", |b| b.read32(PIXEL).unwrap()),
        ("partial write", |b| {
            b.write16(PIXEL, 0x1234).unwrap();
            b.read32(PIXEL).unwrap()
        }),
        ("list start", |b| {
            b.write32(0xa05f_8144, 1 << 31).unwrap();
            get(b.vram(), 0x2_0000, 4)
        }),
        ("next render", |b| {
            b.write32(0xa05f_8014, 1).unwrap();
            get(b.vram(), 0x2_0000, 4)
        }),
        ("YUV macroblock", |b| {
            b.write32(0xa05f_814c, 1).unwrap();
            b.pvr.ta(0x1080_0000, &[9; 384], &mut b.vram);
            b.read32(PIXEL).unwrap()
        }),
        ("vertical blank", |b| {
            b.pvr.advance(b.pvr.cycles_to_field_end(), &mut b.vram);
            get(b.vram(), 0x2_0000, 4)
        }),
        ("field end", |b| {
            b.end_field();
            get(b.vram(), 0x2_0000, 4)
        }),
    ];
    for (name, observe) in observers {
        let mut expected = completed_render(false);
        let mut actual = completed_render(true);
        let seen = observe(&mut expected);
        assert_ne!(seen, 0, "{name}");
        assert_eq!(observe(&mut actual), seen, "{name}");
        actual.end_field();
        expected.end_field();
        assert!(actual.vram[..] == expected.vram[..], "{name}");
    }
}

#[test]
fn only_accesses_to_the_picture_wait_for_a_completed_render() {
    // Lines of 128 bytes from 0x10000 on the narrow bus, which stripes them
    // across every other longword of the wide bus.
    let accesses = [
        (0xa500_fffc, false),
        (0xa501_0000, true),
        (0xa501_0ffc, true),
        (0xa501_1000, false),
        (0xa541_0000, false),
        (0xa401_fff8, false),
        (0xa402_0000, true),
        (0xa402_0004, false),
        (0xa402_1ff8, true),
        (0xa402_2000, false),
    ];
    for (addr, waits) in accesses {
        for write in [false, true] {
            let mut expected = completed_render(false);
            let mut actual = completed_render(true);
            for board in [&mut expected, &mut actual] {
                if write {
                    board.write32(addr, 0x1234_5678).unwrap();
                }
            }
            assert_eq!(
                actual.read32(addr).unwrap(),
                expected.read32(addr).unwrap(),
                "{addr:x}"
            );
            assert_eq!(actual.vram.is_awaiting(), !waits, "{addr:x}");
            actual.end_field();
            expected.end_field();
            assert!(actual.vram[..] == expected.vram[..], "{addr:x}");
        }
    }
}

#[test]
fn ram_is_direct_only_while_privileged_and_where_untranslated() {
    let mut b = Board::default();
    b.refresh_direct_ram();
    b.write32(RAM, 0x1234_5678).unwrap();
    for segment in [0, 0x2000_0000, 0x8000_0000, 0xa000_0000] {
        let addr = 0x0c00_0000 | segment;
        assert_eq!(b.try_read32(addr), Some(0x1234_5678), "{addr:x}");
        assert_eq!(b.try_read8(addr + 1), Some(0x56), "{addr:x}");
        assert_eq!(b.try_read32(addr + 2), None, "{addr:x}");
        assert_eq!(b.try_read64(addr + 4), None, "{addr:x}");
    }
    // Other areas, translated or on-chip segments, and other devices.
    for addr in [
        0x4c00_0000,
        0x6c00_0000,
        0xcc00_0000,
        0xec00_0000,
        0x7c00_0000,
        0x0800_0000,
    ] {
        assert_eq!(b.try_read32(addr), None, "{addr:x}");
        assert!(!b.try_write32(addr, 1), "{addr:x}");
    }
    // Cache control has no bearing on it.
    b.write32(CCN + 0x1c, 0x105).unwrap();
    assert!(b.try_read32(RAM).is_some());
    b.write32(CCN + 0x10, 1).unwrap();
    for segment in [0, 0x2000_0000, 0x4000_0000, 0x6000_0000, 0xc000_0000] {
        assert_eq!(b.try_read32(0x0c00_0000 | segment), None, "{segment:x}");
    }
    for segment in [0x8000_0000, 0xa000_0000] {
        let addr = 0x0c00_0000 | segment;
        assert_eq!(b.try_read32(addr), Some(0x1234_5678), "{addr:x}");
    }
    assert!(!b.try_write32(0xe000_0000, 1));
    b.write32(CCN + 0x10, 0).unwrap();
    assert!(b.try_read32(RAM).is_some());
    b.status(0);
    assert!(b.try_read32(RAM).is_none() && !b.try_write32(0xe000_0000, 1));
    assert_eq!(b.read32(RAM), Err(Fault::Read));
}

#[test]
fn suspending_sound_dma_needs_no_clock() {
    let mut b = Board::default();
    let suspends = [0xa05f_781c_u32, 0xa05f_783c, 0xa05f_785c, 0xa05f_787c];
    for addr in suspends {
        assert!(!b.is_timed(addr, Some(1)), "{addr:x}");
        for settled in [false, true] {
            assert!(b.simple_store(settled, addr, 4, 1), "{addr:x}");
        }
    }
    for addr in suspends {
        assert_eq!(b.read32(addr), Ok(1), "{addr:x}");
        assert!(b.simple_store(true, addr, 4, 2));
        assert_eq!(b.read32(addr), Ok(0), "{addr:x}");
    }
    // It shows whether a transfer has ended, and others start one.
    assert!(b.is_timed(0xa05f_781c, None));
    for addr in [0xa05f_7808, 0xa05f_7814, 0xa05f_7818] {
        assert!(b.is_timed(addr, Some(1)), "{addr:x}");
        assert!(!b.simple_store(true, addr, 4, 1), "{addr:x}");
    }
}

#[test]
fn a_simple_access_does_what_an_ordinary_one_does() {
    let mut simple = Board::default();
    simple.write32(0xff00_001c, 0x20).unwrap(); // On-chip RAM.
    simple.write32(0xa05f_6884, 1).unwrap(); // One TA path is narrow.
    let memory = [
        0xa400_1230,
        0xa500_1230,
        0xa540_1230,
        0x8600_1230,
        0x0500_1230,
        0x7c00_1230,
        0x7e00_0f70,
        0xa080_1230,
        0x0091_1230,
    ];
    let shown = [0xa05f_688c, 0xa05f_6908, 0xa05f_80d8, 0xa05f_810c];
    // Those that change something, depend on more, or are not there.
    let others = [
        0xa05f_6900,
        0xa05f_7818,
        0xa05f_709c,
        0xa070_28b8,
        0xe000_0000,
        0x8c00_1230,
        0xffd8_000c,
        0xa020_0000,
    ];
    let mut ordinary = simple.clone();
    let mut value = 0x89ab_cdef_u32;
    for &base in &memory {
        for (size, offsets) in [(1, 0..8), (2, 0..8), (4, 0..8)] {
            for addr in offsets.map(|offset| base + offset) {
                value = value.rotate_left(5) ^ addr;
                let aligned = (addr as usize).is_multiple_of(size);
                assert_eq!(
                    simple.simple_store(true, addr, size, value),
                    aligned,
                    "{addr:x}"
                );
                if !aligned {
                    assert_eq!(simple.simple_load(true, addr, size), None);
                    continue;
                }
                match size {
                    1 => ordinary.write8(addr, value as u8).unwrap(),
                    2 => ordinary.write16(addr, value as u16).unwrap(),
                    _ => ordinary.write32(addr, value).unwrap(),
                }
                let expected = match size {
                    1 => ordinary.read8(addr).unwrap().into(),
                    2 => ordinary.read16(addr).unwrap().into(),
                    _ => ordinary.read32(addr).unwrap(),
                };
                assert_eq!(
                    simple.simple_load(true, addr, size),
                    Some(expected),
                    "{addr:x}"
                );
            }
        }
    }
    assert!(simple.vram[..] == ordinary.vram[..]);
    assert!(simple.ocr[..] == ordinary.ocr[..]);
    assert!(simple.sound.settle().wave[..] == ordinary.sound.settle().wave[..]);
    for addr in shown {
        let expected = ordinary.read32(addr).unwrap();
        assert_eq!(
            simple.simple_load(true, addr, 4),
            Some(expected),
            "{addr:x}"
        );
        assert!(!simple.simple_store(true, addr, 4, 0), "{addr:x}");
        // It may show something else once devices have caught up.
        assert_eq!(simple.simple_load(false, addr, 4), None, "{addr:x}");
    }
    assert!(!simple.simple_store(false, 0xa080_0000, 4, 0));
    for addr in others {
        assert_eq!(simple.simple_load(true, addr, 4), None, "{addr:x}");
        assert!(!simple.simple_store(true, addr, 4, 0), "{addr:x}");
    }
    // Without on-chip RAM, there is nothing at its address.
    simple.write32(0xff00_001c, 0).unwrap();
    assert_eq!(simple.simple_load(true, 0x7c00_0000, 4), None);
}

#[test]
fn bytes_in_a_row_are_stored_as_one_by_one() {
    let bytes: Vec<u8> = (0..300u32).map(|i| (i * 7 + 1) as u8).collect();
    // Over the end of RAM too, where its mirror starts.
    for start in [0x1000, 0x1001, 0x101e, 0x101f, 0x00ff_fff1] {
        for len in [0, 1, 31, 32, 33, 64, 300] {
            let [mut all, mut each] = [(); 2].map(|()| {
                let mut board = Board::default();
                board.refresh_direct_ram();
                board.write8(RAM + 0x1060, 5).unwrap();
                board
            });
            all.write_all(RAM + start, &bytes[..len]).unwrap();
            for (at, &byte) in (RAM + start..).zip(&bytes[..len]) {
                each.write8(at, byte).unwrap();
            }
            assert!(all.ram == each.ram, "{len} from {start:x}");
        }
    }
}

#[test]
fn bytes_in_a_row_overwrite_code_only_if_they_differ() {
    let mut board = Board::default();
    for (at, stored, changes) in [(0x1040, 0, false), (0x1044, 9, true), (0x1064, 9, true)] {
        board.mark_code_word(RAM + at);
        let before = board.global_code_epoch();
        let mut bytes = [0; 128];
        bytes[at as usize - 0x1010] = stored;
        board.write_all(RAM + 0x1010, &bytes).unwrap();
        assert_eq!(board.global_code_epoch() != before, changes, "{at:x}");
    }
}

#[test]
fn dma_from_ram_copies_all_of_it() {
    // Longer than what is copied at once, by an odd rest.
    const LENGTH: u32 = 0x0a20;
    let word = |i: u32| i.wrapping_mul(0x0101_0011) ^ 0x5a5a_0000;
    let filled = |start: u32| {
        let mut board = Board::default();
        for i in (0..LENGTH).step_by(4) {
            let at = (start + i) & 0xff_ffff;
            board.write32(RAM + at, word(i)).unwrap();
        }
        board
    };
    // To video memory over both buses, also from the end of RAM.
    for (dst, seen) in [(0x1100_0100, 0x0400_0100), (0x1100_0100, 0x0500_0100)] {
        for start in [0x2000, 0x00ff_fe00] {
            let mut board = filled(start);
            let narrow = u32::from(seen >> 24 == 5);
            board.write32(SB + 0x6884, narrow).unwrap();
            board.write32(DMA + 0x20, RAM + start).unwrap();
            board.write32(DMA + 0x40, 0x8201).unwrap();
            for (offset, value) in [(0x6800, dst), (0x6804, LENGTH), (0x6808, 1)] {
                board.write32(SB + offset, value).unwrap();
            }
            for i in (0..LENGTH).step_by(4) {
                assert_eq!(board.read32(seen + i).unwrap(), word(i), "{seen:x} + {i:x}");
            }
        }
    }
    let mut board = filled(0x2000);
    let sound = [
        (0, 0x0080_0040),
        (4, RAM + 0x2000),
        (8, LENGTH),
        (20, 1),
        (24, 1),
    ];
    for (offset, value) in sound {
        board.write32(SB + 0x7800 + offset, value).unwrap();
    }
    for i in (0..LENGTH).step_by(4) {
        assert_eq!(board.read32(0x0080_0040 + i).unwrap(), word(i), "{i:x}");
    }
    assert_eq!(board.read32(0x0080_0040 + LENGTH).unwrap(), 0);
}
