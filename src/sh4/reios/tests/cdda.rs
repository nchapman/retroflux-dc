use crate::board::Board;
use crate::gdrom::tests::{Image, packet};
use crate::sh4::{Bus, Cpu};
use crate::snapshot::Field;
use retroflux_state::{Reader, Writer};

const PARAM: u32 = 0x8c03_0000;
const OUT: u32 = PARAM + 32;
const TICK: u32 = 4535;

fn gd(board: &mut Board, op: u32, a: u32, b: u32) -> u32 {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        pc: 0xac00_10f2,
        ..crate::sh4::Registers::default()
    });
    cpu.r[4..8].copy_from_slice(&[a, b, 0, op]);
    board.bios(&mut cpu).unwrap();
    cpu.r[0]
}

fn command(board: &mut Board, code: u32, args: [u32; 4]) {
    for (i, arg) in args.into_iter().enumerate() {
        board.write32(PARAM + 4 * i as u32, arg).unwrap();
    }
    let id = gd(board, 0, code, PARAM);
    assert_ne!(id, 0);
    gd(board, 2, 0, 0);
    assert_eq!(gd(board, 1, id, PARAM + 16), 2);
}

fn status(board: &mut Board) -> [u32; 4] {
    command(board, 0x24, [OUT, OUT + 4, OUT + 8, OUT + 12]);
    std::array::from_fn(|i| board.read32(OUT + 4 * i as u32).unwrap())
}

#[test]
fn bios_play_feeds_aica_and_restores_mid_sector() {
    let image = Image::new();
    let mut b = Board::retail(image.gdi());
    b.sound.settle().write(0x2800, 4, 15);
    b.sound.settle().write(0x2040, 4, 0xf1f);
    b.sound.settle().write(0x2044, 4, 0xf0f);
    command(&mut b, 0x15, [151, 152, 0x12346, 0]);
    b.advance(TICK);
    assert_eq!(b.sound.drain_audio().next(), Some([0x202; 2]));
    b.clock_bios(200_000_000, true).unwrap();
    assert_eq!(status(&mut b), [0x1234503, 2, 0x1000_0097, 1]);
    let mut bytes = vec![0; b.size()];
    let mut w = Writer::new(bytes.as_mut_slice());
    b.save(&mut w).unwrap();
    w.finish().unwrap();
    command(&mut b, 0x21, [0; 4]);
    b.advance(588 * TICK);
    let mut r = Reader::new(bytes.as_slice());
    b.load(&mut r).unwrap();
    r.finish().unwrap();
    b.advance(587 * TICK);
    assert_eq!(
        b.sound.drain_audio().collect::<Vec<_>>(),
        vec![[0x202; 2]; 587]
    );
    assert_eq!(status(&mut b)[0], 0x1234503);
    b.advance(TICK);
    assert_eq!(b.sound.drain_audio().next(), Some([0x202; 2]));
    assert_eq!(status(&mut b)[0], 0x1234403);
}

#[test]
fn packet_and_bios_control_one_transport() {
    let image = Image::new();
    let mut b = Board::retail(image.gdi());
    command(&mut b, 0x14, [2, 2, 0, 0]);
    assert_eq!(b.drive.subcode(1)[1], 0x11);
    packet(&mut b.drive, &[0x21, 4]);
    assert_eq!(status(&mut b), [1, 2, 0x1000_0097, 1]);
    command(&mut b, 0x17, [0; 4]);
    let mut pcm = [0; 1176];
    b.drive.cdda_sector(&mut pcm);
    assert_eq!(pcm, [0x202; 1176]);
    assert_eq!(b.drive.subcode(1)[1], 0x13);
    packet(&mut b.drive, &[0x20, 1, 0, 0, 150, 0, 2, 0, 0, 0, 152]);
    command(&mut b, 0x16, [0; 4]);
    assert_eq!(b.drive.subcode(1)[1], 0x12);
    command(&mut b, 0x1b, [151, 0, 0, 0]);
    packet(&mut b.drive, &[0x20, 7]);
    b.drive.cdda_sector(&mut pcm);
    assert_eq!(pcm, [0x202; 1176]);
    assert_eq!(status(&mut b), [0x103, 2, 0x1000_0097, 1]);
    command(&mut b, 0x21, [0; 4]);
    assert_eq!(b.drive.subcode(1)[1], 0x15);
    b.drive.cdda_sector(&mut pcm);
    assert_eq!(pcm, [0; 1176]);
}

#[test]
fn only_fifteen_is_the_repeat_sentinel() {
    let image = Image::new();
    let mut b = Board::retail(image.gdi());
    let mut pcm = [0; 1176];
    // The top byte is shifted out of REQ_STAT, but must survive until decrement.
    for (repeats, expected) in [(0x0100_0000, 0xffff_ff03), (15, 0xf03), (0x10f, 0x10e03)] {
        command(&mut b, 0x15, [151, 152, repeats, 0]);
        b.drive.cdda_sector(&mut pcm);
        assert_eq!(status(&mut b)[0], expected);
        assert_eq!(b.drive.subcode(1)[1], 0x11);
    }
}

#[test]
fn reads_cancel_playback_across_interfaces() {
    let image = Image::new();
    let mut b = Board::retail(image.gdi());
    packet(&mut b.drive, &[0x20, 1, 0, 0, 151, 0, 0, 0, 0, 0, 152]);
    gd(&mut b, 4, OUT, 0);
    assert_eq!(b.read32(OUT).unwrap(), 3);
    command(&mut b, 0x10, [150, 1, OUT, 0]);
    assert_eq!(b.drive.subcode(1)[1], 0x15);
    assert_eq!(b.drive.read(0x708c, 1), 0x81);
    assert_eq!(status(&mut b), [1, 1, 0x0400_0096, 1]);
    command(&mut b, 0x15, [151, 152, 0, 0]);
    packet(&mut b.drive, &[0x30, 0x20, 0, 0, 150, 0, 0, 0, 0, 0, 1]);
    command(&mut b, 0x22, [1, 14, OUT, 0]);
    assert_eq!(b.read8(OUT + 1).unwrap(), 0x15);
    assert_eq!(b.read8(OUT + 13).unwrap(), 150);
    // BIOS queries must not consume the pending packet reply.
    assert_eq!(b.drive.read(0x7080, 2), 0x101);
}
