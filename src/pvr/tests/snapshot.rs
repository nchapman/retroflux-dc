use super::*;
use crate::snapshot::Field;
use retroflux_state::{Reader, Writer};

pub(super) fn encode(p: &Pvr) -> Vec<u8> {
    let mut bytes = vec![0; p.size()];
    let mut writer = Writer::new(&mut bytes[..]);
    p.save(&mut writer).unwrap();
    writer.finish().unwrap();
    bytes
}

pub(super) fn restore(p: &Pvr) -> Pvr {
    let bytes = encode(p);
    let mut reader = Reader::new(&bytes[..]);
    let mut q = Pvr::default();
    q.load(&mut reader).unwrap();
    reader.finish().unwrap();
    assert_eq!(encode(&q), bytes);
    q
}

#[test]
fn display_swap_restores_unpacked_tile_picture_independently_of_vram() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(
        &mut p,
        &mut v,
        &[
            (0xec, 0xa4),
            (0xf0, 0x11),
            (0x50, 0x30000),
            (0x5c, 0x100c03),
        ],
    );
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xff123456,
        1.,
    );
    render(&mut p, &mut v);
    assert!(p.image().is_none());
    assert_ne!(word(&v, 0x10000), 0);
    let mut q = restore(&p);
    // A texture destination does not replace the last display address.
    q.write(0x60, 0x1000800, &mut v);
    q.write(0x54, 0x10000, &mut v);
    let frame = q.image().unwrap();
    assert_eq!((frame.width, frame.height), (64, 32));
    assert_eq!(frame.pixels[0], 0xff123456);
    assert_eq!(*restore(&q).image().unwrap().pixels, *frame.pixels);
}

#[test]
fn list_rewind_retains_old_packets_only_until_the_next_submission() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xffff0000,
        1.,
    );
    p.write(0x144, 1 << 31, &mut v);
    let mut q = restore(&p);
    let mut pass = p.take_passes(&v).remove(0);
    pass.parse();
    assert_eq!(pass.triangles.len(), 2);
    // The first write replaces the old stream instead of appending to it.
    send(&mut q, &mut v, [0; 8]);
    let mut pass = q.take_passes(&v).pop().unwrap();
    pass.parse();
    assert_eq!(pass.bytes, 32);
    assert!(pass.triangles.is_empty());
}

#[test]
fn swap_marks_the_field_but_the_frontend_reads_the_final_render() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
    let draw = |p: &mut Pvr, v: &mut Vram, color| {
        p.write(0x144, 1 << 31, v);
        strip(p, v, [0x80000000, 7 << 29, REPLACE, 0], color, 1.);
        p.write(0x14, 1, v);
        p.advance(500_000, v);
    };
    draw(&mut p, &mut v, 0xffff0000);
    p.write(0x60, 0x20000, &mut v);
    let mut p = restore(&p);
    draw(&mut p, &mut v, 0xff00ff00);
    p.advance(p.cycles_to_field_end(), &mut v);
    assert_eq!(p.image().unwrap().pixels[0], 0xff00ff00);
    draw(&mut p, &mut v, 0xff0000ff);
    p.advance(p.cycles_to_field_end(), &mut v);
    assert_eq!(p.image().unwrap().pixels[0], 0xff00ff00);
    p.write(0x50, 0x20000, &mut v);
    assert_eq!(p.image().unwrap().pixels[0], 0xff0000ff);
}

#[test]
fn partial_strip_then_pending_render_and_yuv_resume() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    send(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0, 0, 0, 0, 0],
    );
    for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
        send(
            &mut p,
            &mut v,
            [
                0xe0000000,
                x.to_bits(),
                y.to_bits(),
                1f32.to_bits(),
                0,
                0,
                0xffff0000,
                0,
            ],
        );
    }
    let last = [
        0xf0000000,
        64f32.to_bits(),
        32f32.to_bits(),
        1f32.to_bits(),
        0,
        0,
        0xffff0000,
        0,
    ]
    .map(u32::to_le_bytes)
    .concat();
    p.ta(0, &last[..13], &mut v);
    let mut q = restore(&p);
    let mut other = v.clone();
    for (dev, ram) in [(&mut p, &mut v), (&mut q, &mut other)] {
        dev.ta(0, &last[13..], ram);
        assert_eq!(send(dev, ram, [0; 8]), 128);
        dev.write(0x14, 1, ram);
        dev.write(0x60, 0x40000, ram);
        dev.advance(12345, ram);
        dev.ta(0x800000, &[77; 239], ram);
    }
    assert_eq!(encode(&q), encode(&p));
    q = restore(&q);
    let wait = p.remaining.unwrap();
    for (dev, ram) in [(&mut p, &mut v), (&mut q, &mut other)] {
        assert_eq!(dev.ta(0x800000, &[3; 145], ram), 64);
        assert_eq!(ram[0], 77);
        assert_eq!(dev.advance(wait - 1, ram) & 7, 0);
        assert_eq!(ram[0x20001], 0);
        assert_eq!(dev.advance(1, ram) & 7, 7);
        assert_eq!(*dev.scanout(ram).pixels, vec![0xfff80000; 2048]);
    }
    assert!(v[..] == other[..]);
    assert_eq!(encode(&p), encode(&q));
}

#[test]
fn field_render_latches_textures_and_preserves_pending_state_at_each_barrier() {
    for barrier in [None, Some(0x50), Some(0x54), Some(0x60), Some(0x14)] {
        let (mut sync, mut vram) = setup();
        init(&mut sync, &mut vram);
        regs(&mut sync, &mut vram, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for pixel in vram[0x40000..0x41000].as_chunks_mut::<2>().0 {
            pixel.copy_from_slice(&31u16.to_le_bytes());
        }
        strip(
            &mut sync,
            &mut vram,
            [0x80000008, 7 << 29, REPLACE | 26, 0xc008000],
            0,
            1.,
        );
        let mut concurrent = sync.clone();
        let mut other = vram.clone();
        let step = |p: &mut Pvr, v: &mut Vram| {
            #[cfg(feature = "profile")]
            crate::profile::take();
            p.write(0x14, 1, v);
            v[0x40000..0x41000].fill(0);
            p.write(0xec, 1, v);
            if let Some(addr) = barrier {
                p.write(addr, 0x30000, v);
            }
            p.end_field(v);
            assert_eq!(p.image().unwrap().pixels[0], 0xff0000ff);
            assert_eq!(word(v, 0x10000), 0);
            (
                encode(p),
                #[cfg(feature = "profile")]
                crate::profile::take(),
            )
        };
        let expected = step(&mut sync, &mut vram);
        concurrent.begin_field();
        let actual = step(&mut concurrent, &mut other);
        assert_eq!(actual, expected);
        assert_eq!(
            concurrent.advance(1_500_000, &mut other),
            sync.advance(1_500_000, &mut vram)
        );
        assert!(vram[..] == other[..]);
    }
}

#[test]
fn render_deadline_survives_restore_before_dispatch() {
    let (mut p, mut v) = setup();
    p.write(0x14, 1, &mut v);
    assert_eq!(p.advance_scheduled(4096, false, &mut v) & 7, 0);
    let mut restored = restore(&p);
    assert_eq!(restored.cycles_to_callback(), 0);
    assert_eq!(restored.advance(448, &mut v) & 7, 7);
    assert_eq!(restored.advance(448, &mut v) & 7, 0);
}

#[test]
fn rejects_invalid_timing_surface_and_yuv() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    p.write(0x14, 1, &mut v);
    let reject = |p: &Pvr| {
        assert!(
            Pvr::default()
                .load(&mut Reader::new(&encode(p)[..]))
                .is_err()
        )
    };
    p.regs[0x60 / 4] |= 1;
    reject(&p);
    p.regs[0x60 / 4] &= !1;
    p.phase = p.line_cycles();
    reject(&p);
    p.phase = 0;
    p.regs[0x150 / 4] = u32::MAX;
    reject(&p);
    p.regs[0x150 / 4] = 0;
    p.pending.as_mut().unwrap().width = usize::MAX;
    reject(&p);
}

#[test]
fn restoring_many_contexts_replaces_live_state_and_resumes_long_packet() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    send(&mut p, &mut v, [0; 8]);
    regs(&mut p, &mut v, &[(0x124, 0x2000), (0x160, 1)]);
    send(&mut p, &mut v, [0x82000018, 0, 0, 0, 0, 0, 0, 0]);
    let mut packet = [0; 64];
    packet[3] = 0xe0;
    packet[4..8].copy_from_slice(&0x7fc01234u32.to_le_bytes());
    p.ta(0, &packet[..55], &mut v);
    let mut q = restore(&p);
    for dev in [&mut p, &mut q] {
        dev.ta(0, &packet[55..], &mut v);
        assert_eq!(send(dev, &mut v, [0; 8]), 1 << 9);
    }
    assert_eq!(encode(&p), encode(&q));
    let bytes = encode(&Pvr::default());
    q.load(&mut Reader::new(&bytes[..])).unwrap();
    assert_eq!(encode(&q), bytes);
}

#[test]
fn scaled_target_retains_implicit_pitch_larger_than_stride_register() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(
        &mut p,
        &mut v,
        &[(0x13c, 63), (0x48, 6), (0x4c, 0), (0xf4, 512), (0x14, 1)],
    );
    restore(&p);
}
