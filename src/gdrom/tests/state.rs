use super::{Drive, Image, Phase, packet};
use crate::snapshot::Field;
use retroflux_state::{Reader, Writer};

fn save(drive: &Drive) -> Vec<u8> {
    let mut bytes = vec![0; drive.size()];
    let mut w = Writer::new(bytes.as_mut_slice());
    drive.save(&mut w).unwrap();
    w.finish().unwrap();
    bytes
}

fn restore(drive: &Drive) -> Drive {
    let bytes = save(drive);
    let mut restored = drive.clone();
    restored.reset(true);
    let mut r = Reader::new(bytes.as_slice());
    restored.load(&mut r).unwrap();
    r.finish().unwrap();
    assert_eq!(save(&restored), bytes);
    restored
}

#[test]
fn resumes_partial_packet_mode_and_odd_pio() {
    let mut d = Drive::default();
    d.write(0x709c, 1, 0xa0);
    d.write(0x7080, 2, 0x12);
    d = restore(&d);
    for word in [4, 3, 0, 0, 0, 0x2211] {
        d.write(0x7080, 2, word);
    }
    d = restore(&d);
    d.write(0x7080, 2, 0x4433);
    assert_eq!(d.mode[4..7], [0x11, 0x22, 0x33]);
    d.write(0x709c, 1, 0xa0);
    for word in [0x11, 4, 3, 0, 0, 0] {
        d.write(0x7080, 2, word);
    }
    assert_eq!(d.read(0x7080, 2), 0x2211);
    d = restore(&d);
    assert_eq!(d.read(0x7080, 2), 0x31);
    assert!(restore(&d).command_irq());
}

#[test]
fn resumes_dma_at_exact_cycle_and_byte() {
    let image = Image::new();
    let mut d = image.gdi();
    d.write(0x7084, 1, 1);
    packet(&mut d, &[0x31, 0x20, 0, 0xb0, 0x5e, 0, 0, 6]);
    for (addr, value) in [
        (0x7404, 0x0c00_0000),
        (0x7408, 12288),
        (0x740c, 1),
        (0x7414, 1),
        (0x7418, 1),
    ] {
        d.write(addr, 4, value);
    }
    let mut ram = [0; 12288];
    assert!(!d.advance(1_137_777 + 16383, &mut ram));
    assert_eq!(d.pos, 10240);
    d = restore(&d);
    assert!(d.advance(1, &mut ram));
    assert_eq!(&ram[10240..], &[6; 2048]);
    assert!(d.command_irq());
}

#[test]
fn rejects_bad_lengths_phases_and_sector_ranges() {
    let mut d = Drive::default();
    assert!(d.phase.load(&mut Reader::new(&[255][..])).is_err());
    for (phase, pos, width, next_fad, len) in [
        (Phase::Packet, 0, 2048, 0, 12),
        (Phase::Mode(usize::MAX), 0, 2048, 0, 4),
        (Phase::Pio, 4, 2048, 0, 4),
        (Phase::Dma, 2049, 2048, 1, 2048),
        (Phase::Dma, 0, 0, 1, 2048),
        (Phase::Dma, 0, 2048, u32::MAX, 2048),
        (Phase::Idle, 0, 2048, 0, 65536),
    ] {
        d.phase = phase;
        d.pos = pos;
        d.width = width;
        d.next_fad = next_fad;
        d.buffer.resize(len, 0);
        let bytes = save(&d);
        assert!(
            Drive::default()
                .load(&mut Reader::new(bytes.as_slice()))
                .is_err()
        );
    }
}

#[test]
fn retains_mounted_media_and_resumes_audio_repeats() {
    let image = Image::new();
    let mut d = image.gdi();
    packet(&mut d, &[0x20, 2, 0, 2, 1, 0, 1, 0, 0, 2, 2]);
    let bytes = save(&d);
    assert!(
        Drive::default()
            .load(&mut Reader::new(bytes.as_slice()))
            .is_err()
    );
    let mut restored = restore(&d);
    let mut samples = [0; 1176];
    for status in [0x11, 0x13] {
        restored.cdda_sector(&mut samples);
        assert_eq!(samples, [0x202; 1176]);
        assert_eq!(restored.subcode(1)[1], status);
    }
}
