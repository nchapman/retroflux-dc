mod differential;

use super::*;

#[derive(Default)]
struct Rig {
    chip: Aica,
    wave: Vec<u8>,
}

impl Rig {
    fn new() -> Self {
        Self {
            wave: vec![0; 1 << 21],
            ..Self::default()
        }
    }
    fn set(&mut self, reg: u32, value: u32) {
        self.chip.write(reg, 4, value, &mut self.wave);
    }
    fn get(&mut self, reg: u32) -> u32 {
        self.chip.read(reg, 4)
    }
    fn render(&mut self, count: usize) -> Vec<[i16; 2]> {
        self.chip.advance(count, &mut self.wave);
        self.chip.drain_audio(usize::MAX).collect()
    }
    fn start(&mut self, flags: u32, end: u32) {
        self.set(0x2800, 15);
        self.set(12, end);
        self.set(0x24, 0xf00);
        self.set(0x28, 0x60);
        self.set(0, 0xc000 | flags);
    }
}

#[test]
fn reset_and_bus_lanes() {
    let mut r = Rig::new();
    assert!(r.chip.arm_reset());
    assert_eq!(r.get(0x2c00), 0);
    r.set(0x702c00, 0xdeadbeff);
    assert_eq!(r.get(0x2c00), 0xbe01);
    r.chip.write(0x2c00, 1, 0, &mut r.wave);
    assert!(!r.chip.arm_reset());
    assert_eq!(r.chip.read(0x2c01, 1), 0xbe);
    r.set(0x8004, 0x1234abcd);
    assert_eq!(r.chip.arm_read(4, 4), 0xabcd);
    assert_eq!(r.get(0x2808), 0x900);
}

#[test]
fn interrupt_latch_needs_both_pending_clear_and_accept() {
    let mut r = Rig::new();
    r.set(0x28a8, 0x80);
    r.set(0x28b0, 0x80);
    r.set(0x289c, 0x100);
    r.set(0x28b4, 0x100);
    r.set(0x2898, 0x2ff);
    r.render(3);
    assert!(!r.chip.fiq() && !r.chip.irq());
    assert_eq!(r.get(0x28a0), 0x400);
    r.render(1);
    assert!(r.chip.fiq() && r.chip.irq());
    assert_eq!(r.chip.arm_read(0x2d00, 4), 5);
    r.set(0x28bc, 0x100);
    assert!(!r.chip.irq());
    r.chip.arm_write(0x2d04, 4, 1, &mut r.wave);
    assert!(r.chip.fiq());
    r.set(0x28a4, 0x100);
    assert!(r.chip.fiq());
    r.chip.arm_write(0x2d04, 4, 1, &mut r.wave);
    assert!(!r.chip.fiq());
}

#[test]
fn interpolation_key_scan_and_loop_read_to_clear() {
    let mut r = Rig::new();
    r.wave[..4].copy_from_slice(&[0, 2, 0xfc, 0xff]);
    r.set(0x18, 15 << 11);
    r.start(0x200, 2);
    assert_eq!(r.get(0), 0x4200);
    assert_eq!(r.render(4), [[512; 2], [254; 2], [-4; 2], [254; 2]]);
    r.chip.read(0x2810, 1);
    assert_ne!(r.chip.read(0x2811, 1) & 128, 0);
    assert_eq!(r.get(0x2810) & 0x8000, 0);
    r.set(0x24, 0xf1f);
    assert_eq!(r.render(1), [[512, 0]]);
    r.set(0x2800, 0x810f);
    assert_eq!(r.render(1), [[31; 2]]);
}

#[test]
fn adpcm_loop_predictor_and_stream_alignment() {
    let mut r = Rig::new();
    r.start(0x300, 2);
    assert_eq!(r.render(4), [[15; 2], [30; 2], [15; 2], [30; 2]]);
    r.set(0, 0x8000);
    r.start(0x380, 2);
    assert_eq!(r.render(5), [[15; 2], [30; 2], [45; 2], [60; 2], [75; 2]]);
}

#[test]
fn internal_dma_strides_and_interrupt() {
    let mut r = Rig::new();
    r.wave[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    r.set(0x2888, 0x100);
    r.set(0x288c, 9);
    assert_eq!((r.get(0x100), r.get(0x104)), (0x201, 0x605));
    assert_eq!(r.get(0x288c), 8);
    assert_eq!(r.get(0x28b8), 16);
    r.set(0x288c, 0x8009);
    assert_eq!(&r.wave[..8], &[1, 2, 0, 0, 5, 6, 0, 0]);
}

#[test]
fn effect_send_coefficient_and_delayed_output() {
    let mut r = Rig::new();
    r.wave[1] = 64;
    r.start(0x200, 1);
    r.set(0x24, 0);
    r.set(0x20, 0xf3);
    r.set(0x3000, 0x4000);
    r.set(0x3404, 0xa000 | (0x23 << 7));
    r.set(0x3408, 2);
    r.set(0x3418, 0x1500);
    r.set(0x2014, 0xf0f);
    assert_eq!(r.render(1), [[0, 8192]]);
    assert_eq!(r.get(0x4594), 8192);
    assert_eq!(r.get(0x451c), 0x4000);
}

fn timed_voice(format: u32, filter: u32) -> Rig {
    let mut r = Rig::new();
    for (i, byte) in r.wave.iter_mut().enumerate().take(128) {
        *byte = ((i * 57 + 89) ^ (i >> 4)) as u8;
    }
    for (addr, value) in [
        (0x2800, 15),
        (8, 3),
        (12, 41),
        (16, 31 | (22 << 6) | (25 << 11)),
        (20, 31 | (12 << 5)),
        (24, 0x36c),
        (28, 0xfe74),
        (36, 0xf05),
        (40, filter),
        (44, 0x1d83),
        (48, 0x1f00),
        (52, 0x1c00),
        (56, 0x1fff),
        (60, 0x1ffe),
        (64, 0x1c19),
        (68, 0x1e1f),
        (0, 0xc200 | format),
    ] {
        r.set(addr, value);
    }
    r
}

#[test]
fn release_above_maximum_attenuation_does_not_leak_negative_pcm() {
    let mut r = timed_voice(0, 32);
    let attack = r.render(512);
    assert_eq!(&attack[..3], &[[-5, -28], [4522, 25588], [2423, 13713]]);
    assert_eq!(attack[511], [-128, -721]);
    r.set(0, 0x8200);
    let tail = r.render(256);
    assert_eq!(tail[95], [0, -1]);
    assert_eq!(r.get(0x2810) & 0x7fff, 0x7fff);
    assert_eq!(r.get(0x2814), 0);
}

#[test]
fn key_bits_staged_during_release_survive_until_global_execute() {
    let mut r = Rig::new();
    r.wave[0] = 0x80;
    r.start(0x280, 5);
    assert_eq!(r.render(1), [[-32768; 2]]);
    r.set(0, 0x8280);
    r.set(0, 0x4280);
    r.render(2);
    r.set(63 * 0x80, 0x8000);
    assert_eq!(r.render(1), [[-32768; 2]]);
}

#[test]
fn timed_formats_filter_modulation_and_midstream_restore() {
    for (format, filter, expected) in [
        (0, 8, [106, 602]),
        (128, 32, [443, 2511]),
        (256, 32, [324, 1835]),
        (384, 32, [-685, -3872]),
        (1024, 32, [-118, -662]),
    ] {
        let mut r = timed_voice(format, filter);
        r.chip.advance(123, &mut r.wave);
        let mut copy = Rig {
            chip: restore(&snapshot(&r.chip)),
            wave: r.wave.clone(),
        };
        let output = r.render(389);
        assert_eq!(output.len(), 512);
        assert_eq!(output[511], expected);
        copy.chip.advance(224, &mut copy.wave);
        assert_eq!(copy.render(165), output);
        assert_eq!(copy.get(0x2814), r.get(0x2814));
        assert_eq!(copy.get(0x2810), r.get(0x2810));
    }
}

#[test]
fn all_slots_key_together_wrap_wave_ram_clip_and_stop() {
    let mut r = Rig::new();
    r.wave[0x1f_ffff] = 1;
    r.wave[0] = 0xfc;
    for slot in 0..64 {
        let base = slot * 128;
        r.set(base, 0x40ff);
        r.set(base + 4, 0xffff);
        r.set(base + 12, 2);
        r.set(base + 0x24, 0xf00);
        r.set(base + 0x28, 0x60);
    }
    r.set(0x2800, 15);
    r.set(0x280c, 63 << 8);
    assert_eq!(r.render(1), [[0; 2]]);
    r.set(0, 0xc0ff);
    assert_eq!(r.render(3), [[16384; 2], [-32768; 2], [0; 2]]);
    assert_eq!(r.get(0x1f80), 0xff);
    assert_eq!(r.get(0x2810), 0xffff);
}

#[test]
fn late_loop_start_disables_loop_and_linked_attack_waits() {
    let mut r = Rig::new();
    r.set(8, 5);
    r.set(16, 31);
    r.set(20, 0x4000);
    r.start(0x200, 3);
    r.render(4);
    assert_eq!(r.get(0x2814), 4);
    assert_eq!(r.get(0x2810), 0);
    r.render(1);
    assert_eq!(r.get(0x2810), 0xffff);
    assert_eq!(r.get(0x2814), 0);
}

#[test]
fn an_accepted_interrupt_returns_with_the_level_from_when_its_sources_were_last_looked_at() {
    let mut r = Rig::new();
    let level = |r: &mut Rig| {
        r.chip.arm_write(0x2d04, 4, 1, &mut r.wave);
        r.chip.fiq().then(|| r.chip.arm_read(0x2d00, 4))
    };
    r.set(0x28a8, 32);
    r.set(0x289c, 32);
    r.set(0x28a0, 32);
    assert_eq!(level(&mut r), Some(1));
    // Neither the levels themselves nor the main CPU's interrupts count.
    r.set(0x28a8, 0);
    r.set(0x28ac, 32);
    r.set(0x28a0, 0);
    r.set(0x289e, 0);
    r.set(0x28a2, 0);
    r.set(0x28b4, 32);
    r.set(0x28b8, 32);
    r.set(0x28bc, 32);
    assert_eq!(level(&mut r), Some(1));
    // Clearing does, even of nothing.
    r.set(0x28a4, 0);
    assert_eq!(level(&mut r), Some(2));
    // Letting the sound CPU go forgets the request until the next sample.
    r.set(0x2c00, 1);
    r.set(0x2c00, 0);
    assert_eq!(level(&mut r), None);
    r.render(1);
    assert_eq!(level(&mut r), Some(2));
}

#[test]
fn software_interrupt_priority_and_timer_prescaler_phase() {
    let mut r = Rig::new();
    r.set(0x28a0, 0x7ff);
    assert_eq!(r.get(0x28a0), 32);
    r.set(0x28a8, 32);
    r.set(0x28ac, 64);
    r.set(0x2890, 0x1ff);
    r.set(0x2894, 0xff);
    r.render(1);
    r.set(0x2890, 0x1ff);
    assert_eq!(r.get(0x28a0), 0x4a0);
    r.render(1);
    r.set(0x289c, 0xffff);
    assert_eq!(r.get(0x289c), 0x7ff);
    assert_eq!(r.chip.arm_read(0x2d00, 1), 1);
    r.set(0x28a4, 32);
    r.chip.arm_write(0x2d04, 1, 1, &mut r.wave);
    assert_eq!(r.chip.arm_read(0x2d00, 1), 2);
    r.set(0x28b8, 32);
    r.set(0x28b4, 32);
    assert!(r.chip.irq());
    r.set(0x28bc, 32);
    assert!(!r.chip.irq());
}

#[test]
fn effects_delay_memory_ring_and_signed_ports() {
    let mut r = Rig::new();
    r.set(0x2804, 1);
    r.set(0x4008, 0xff);
    r.set(0x400c, 0x4000);
    r.chip.write(0x4009, 1, 0xee, &mut r.wave);
    assert_eq!(r.get(0x4008), 255);
    r.set(0x4500, 0x8b);
    assert_eq!(r.get(0x4500), 11);
    r.set(0x3418, 0x4000); // Store TEMP[1] in ring word 1
    r.set(0x3438, 0x2000); // Request same word two slots later
    r.set(0x3454, 0x46); // Latch delayed read into MEMS[3]
    r.render(1);
    assert_eq!(&r.wave[2050..2052], &[0, 0]);
    assert_eq!(r.get(0x441c), 0x4000);
    assert_eq!(r.get(0x4418), 0);
    r.set(0x4004, 0xc000);
    r.render(1);
    assert_eq!(r.get(0x441c), 0xc000);
    assert_ne!(&r.wave[2048..2050], &[0, 0]);
}

#[test]
fn a_running_effect_program_sees_new_coefficients_and_addresses() {
    let mut r = Rig::new();
    r.wave[1] = 64;
    r.start(0x200, 1);
    r.set(0x24, 0);
    r.set(0x20, 0xf3);
    r.set(0x3000, 0x4000);
    r.set(0x3404, 0xa000 | (0x23 << 7));
    r.set(0x3408, 2);
    r.set(0x3418, 0x1500);
    r.set(0x2014, 0xf0f);
    assert_eq!(r.render(1), [[0, 8192]]);
    r.set(0x3000, 0x2000);
    assert_eq!(r.render(1), [[0, 4096]]);
    r.chip.write(0x3001, 1, 0x40, &mut r.wave);
    assert_eq!(r.render(1), [[0, 8192]]);
    // The internal bus reaches the same registers.
    r.wave[0x100..0x102].copy_from_slice(&0x2000_u16.to_le_bytes());
    r.set(0x2884, 0x100);
    r.set(0x2888, 0x3000);
    r.set(0x288c, 5);
    assert_eq!(r.render(1), [[0, 4096]]);

    let mut r = Rig::new();
    r.set(0x3418, 0x4000); // Store TEMP at the first address constant.
    let mut stored_at = |constant: u32| {
        r.set(0x3200, constant);
        r.wave.fill(0);
        for i in 0..128 {
            r.set(0x4004 + 8 * i, 0xc000);
        }
        r.render(1);
        r.wave.iter().position(|&byte| byte != 0).unwrap() / 2
    };
    // The ring itself moves back a word every sample.
    let first = stored_at(16);
    assert_eq!(stored_at(24), first + 7);
}

#[test]
fn external_input_routing_and_queue_overflow() {
    let mut r = Rig::new();
    r.set(0x2800, 15);
    r.set(0x2040, 0xf1f);
    r.set(0x2044, 0xf0f);
    for i in 0..4099 {
        r.chip.sample([i, -i], &mut r.wave);
    }
    assert_eq!(r.get(0x45c4), (-4098_i16) as u16 as u32);
    let mut restored = restore(&snapshot(&r.chip));
    let out = r.render(0);
    assert_eq!(restored.drain_audio(usize::MAX).collect::<Vec<_>>(), out);
    assert_eq!(out.len(), 4096);
    assert_eq!(out[0], [3, -3]);
    assert_eq!(out[4095], [4098, -4098]);
    assert!(r.render(0).is_empty());
}

#[test]
fn filtered_adpcm_through_effect_program() {
    let mut r = timed_voice(256, 8);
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
    let frames = r.render(512);
    assert_eq!(frames[1], [0, -16]);
    assert_eq!(frames[511], [0, -1301]);
    assert_eq!(r.get(0x2810) & 0x7fff, 8366);
    assert_eq!(r.get(0x2814), 37);
}

#[test]
fn gated_dma_wraps_and_does_not_recurse_into_execute() {
    let mut r = Rig::new();
    r.wave.fill(0xff);
    r.set(0x2880, 31 << 9);
    r.set(0x2884, 0xfffc);
    r.set(0x2888, 0x8000);
    r.set(0x288c, 0x8009);
    assert_eq!(&r.wave[..5], &[0, 0, 0, 0, 255]);
    assert_eq!(&r.wave[0x1f_fffc..], &[0; 4]);
    r.set(0x2884, 16);
    r.set(0x2888, 0x288c);
    r.set(0x288c, 5);
    assert_eq!(r.get(0x288c), 0xfffe);
    r.set(0x2888, 0x8000 | 0x2884);
    r.set(0x288c, 5);
    assert_eq!(r.get(0x2884), 0);
}

#[test]
#[should_panic(expected = "AICA wave RAM")]
fn malformed_wave_size_is_rejected_at_the_device_boundary() {
    Aica::default().advance(1, &mut vec![0; 5]);
}

fn snapshot(chip: &Aica) -> Vec<u8> {
    let mut bytes = vec![0; chip.size()];
    let mut writer = retroflux_state::Writer::new(&mut bytes);
    chip.save(&mut writer).unwrap();
    writer.finish().unwrap();
    bytes
}

fn restore(bytes: &[u8]) -> Aica {
    let mut chip = Aica::default();
    let mut reader = retroflux_state::Reader::new(bytes);
    chip.load(&mut reader).unwrap();
    reader.finish().unwrap();
    chip
}

#[test]
fn snapshot_resumes_looping_adpcm_timers_effects_and_queued_audio() {
    let mut r = Rig::new();
    r.wave[..4].copy_from_slice(&[0x12, 0xf3, 0xa6, 0x57]);
    r.set(0x2890, 0x3ff);
    r.set(0x289c, 0x40);
    r.set(0x3400, 0x100);
    r.set(0x18, 0x200);
    r.set(0x1c, 0x7c27);
    r.start(0x300, 8);
    r.chip.advance(7, &mut r.wave);
    let bytes = snapshot(&r.chip);
    let mut restored = Rig {
        chip: restore(&bytes),
        wave: r.wave.clone(),
    };
    assert_eq!(snapshot(&restored.chip), bytes);
    let expected = r.render(37);
    assert_eq!(expected.len(), 44);
    assert_eq!(restored.render(37), expected);
    assert!(restored.chip.fiq());
    assert_eq!(snapshot(&restored.chip), snapshot(&r.chip));
}

#[test]
fn snapshot_rejects_invalid_prescaler_and_oversized_or_truncated_audio() {
    let mut chip = Aica::default();
    let mut bytes = snapshot(&chip);
    let len = bytes.len();
    bytes[len - 4..].copy_from_slice(&4097_u32.to_le_bytes());
    bytes.resize(len + 4097 * 4, 0);
    assert!(
        chip.load(&mut retroflux_state::Reader::new(&bytes))
            .is_err()
    );
    bytes.truncate(len);
    bytes[len - 4..].copy_from_slice(&1_u32.to_le_bytes());
    assert!(
        chip.load(&mut retroflux_state::Reader::new(&bytes))
            .is_err()
    );
    let mut bad = Aica::default();
    bad.remaining[1] = 0;
    assert!(
        chip.load(&mut retroflux_state::Reader::new(&snapshot(&bad)))
            .is_err()
    );
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_active_voices_and_populated_dsp_only() {
    let mut r = timed_voice(256, 8);
    crate::profile::take();
    r.render(8);
    r.set(0x3404, 0xb180);
    r.render(4);
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.aica.voice_steps"], 12);
    assert_eq!(counts["dc.aica.dsp_steps"], 4);
    assert!(counts["dc.aica.adpcm_decodes"] > 0);
}
