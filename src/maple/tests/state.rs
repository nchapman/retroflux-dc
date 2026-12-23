use super::{Maple, SCREEN, TIME, transact};
use crate::snapshot::Field;
use retroflux_state::{Reader, Writer};

#[test]
fn restores_staged_replies_separately_from_current_inputs_and_vmu() {
    let mut m = Maple::default();
    let mut pixels = [u32::MAX; 50];
    pixels[..2].copy_from_slice(&[SCREEN, 0]);
    transact(&mut m, 1, 12, &pixels);
    transact(&mut m, 1, 14, &[TIME, 0x2345]);
    transact(&mut m, 2, 12, &[0x10000, 0, 0]);
    transact(&mut m, 2, 14, &[0x10000, 0x0701]);
    m.advance_motor(49_999_999);
    let mut ram = [0; 128];
    let list = [0u32, 0x0c00_0040, 0x2009, 0x8000_0000, 0x0c00_0060, 0x010d];
    for (dst, word) in ram.as_chunks_mut::<4>().0.iter_mut().zip(list) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    m.start_dma(&ram, 0x0c00_0000, false).unwrap();
    m.set_input(4, 23, -45, 456, 789);
    m.set_clock([1, 2, 3, 4, 5, 6, 7, 0]);
    assert!(m.load_vmu(&vec![42; 128 * 1024]));
    let mut bytes = vec![0; m.size()];
    let mut w = Writer::new(bytes.as_mut_slice());
    m.save(&mut w).unwrap();
    w.finish().unwrap();
    let mut restored = Maple::default();
    let mut r = Reader::new(bytes.as_slice());
    restored.load(&mut r).unwrap();
    r.finish().unwrap();
    assert_eq!(restored.vmu(), m.vmu());
    assert_eq!(restored.pad.buttons, 4);
    assert_eq!(restored.lcd(), &[0; 48 * 32]);
    assert_eq!(restored.beep(), [0x45, 0x23]);
    let mut again = vec![0; restored.size()];
    restored
        .save(&mut Writer::new(again.as_mut_slice()))
        .unwrap();
    assert_eq!(again, bytes);
    assert!(!restored.finish_dma(&mut ram));
    assert_eq!(ram[72..74], [255, 255]);
    assert_eq!(ram[96], 7);
    assert_eq!(restored.rumble(), u16::MAX);
    restored.advance_motor(1);
    assert_eq!(restored.rumble(), 0);
    assert_eq!(
        &transact(&mut restored, 2, 9, &[])[8..],
        &0x0701u32.to_le_bytes()
    );
    assert_eq!(
        &transact(&mut restored, 1, 11, &[TIME, 0])[8..],
        &[1, 2, 3, 4, 5, 6, 7, 0]
    );
}
