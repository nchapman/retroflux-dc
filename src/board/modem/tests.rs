use crate::board::Board;
use crate::sh4::Bus;

const SB: u32 = 0xa05f_0000;
const MS: u32 = super::MS;

fn reg(n: u32) -> u32 {
    0xa060_0400 + 4 * n
}
fn wait(b: &mut Board, cycles: u32) {
    for _ in 0..cycles.div_ceil(448) {
        b.advance(448);
    }
}
/// A modem that has been through its self-test.
fn ready() -> Board {
    let mut b = Board::default();
    b.write8(reg(0x20), 0).unwrap();
    b.write8(reg(0x20), 1).unwrap();
    wait(&mut b, 101 * MS);
    b
}
fn irq(b: &mut Board) -> bool {
    b.read32(SB + 0x6904).unwrap() & 4 != 0
}

#[test]
fn reset_runs_both_self_tests_and_leaves_the_default_configuration() {
    let mut b = Board::default();
    b.write8(reg(0x20), 1).unwrap();
    wait(&mut b, 101 * MS);
    assert_eq!(b.read8(reg(0x12)).unwrap(), 0, "it was never held in reset");

    b.write8(reg(0x20), 0).unwrap();
    assert_eq!(b.read8(reg(0x1d)).unwrap(), 0);
    b.write8(reg(0x20), 1).unwrap();
    assert_eq!(b.read8(reg(0x1d)).unwrap(), 0xea);
    assert_eq!(b.read8(reg(0x1c)).unwrap(), 0x3c);
    assert_eq!(b.read8(reg(0x1e)).unwrap(), 8);
    b.write8(reg(0x12), 0x55).unwrap();
    assert_eq!(
        b.read8(reg(0x12)).unwrap(),
        0x30,
        "it takes no settings yet"
    );

    wait(&mut b, 51 * MS);
    assert_eq!(b.read8(reg(0x1b)).unwrap(), 0xf0);
    assert_eq!(b.read8(reg(0x12)).unwrap(), 0x30);
    wait(&mut b, 50 * MS);
    assert_eq!(b.read8(reg(0x12)).unwrap(), 0x76);
    assert_eq!(b.read32(reg(0x12)).unwrap(), 0x76);
    assert_eq!(b.read8(reg(0x12) + 0x0200_0000).unwrap(), 0x76);
    assert_eq!(b.read8(reg(0x0b)).unwrap() & 0xe0, 0xe0, "dial tone");
}

#[test]
fn only_some_bits_of_a_register_can_be_written() {
    let mut b = ready();
    b.write8(reg(0x07), 0xff).unwrap();
    assert_eq!(b.read8(reg(0x07)).unwrap(), 0xeb);
    b.write8(reg(0x1b), 0xff).unwrap();
    assert_eq!(b.read8(reg(0x1b)).unwrap(), 0);
}

#[test]
fn memory_of_the_dsp_is_reached_through_an_address_and_a_data_register() {
    let mut b = ready();
    // The power-on configuration of a mode change: 0x30b holds V.32 bis.
    b.write8(reg(0x1c), 0x0b).unwrap();
    b.write8(reg(0x1d), 0x83).unwrap();
    assert_eq!(b.read8(reg(0x18)).unwrap(), 0x76);
    assert_eq!(b.read8(reg(0x19)).unwrap(), 0x84);
    assert_eq!(b.read8(reg(0x1d)).unwrap(), 3, "the access is over");
    assert_eq!(b.read8(reg(0x1f)).unwrap() & 8, 8);

    // One byte, unless the upper one was written since MEMW was set.
    b.write8(reg(0x1d), 0x23).unwrap();
    b.write8(reg(0x18), 0x11).unwrap();
    b.write8(reg(0x1d), 0xa3).unwrap();
    b.write8(reg(0x1d), 0x83).unwrap();
    assert_eq!(b.read8(reg(0x18)).unwrap(), 0x11);
    assert_eq!(b.read8(reg(0x19)).unwrap(), 0x84);
    b.write8(reg(0x1d), 0x23).unwrap();
    b.write8(reg(0x19), 0x22).unwrap();
    b.write8(reg(0x1d), 0xa3).unwrap();
    b.write8(reg(0x19), 0).unwrap();
    b.write8(reg(0x1d), 0x83).unwrap();
    assert_eq!(b.read8(reg(0x19)).unwrap(), 0x22);
}

#[test]
fn a_new_configuration_is_acknowledged_and_can_interrupt() {
    let mut b = ready();
    b.write8(reg(0x1f), 1).unwrap();
    assert_eq!(b.read8(reg(0x1f)).unwrap() & 1, 0);
    assert!(!irq(&mut b));
    b.write8(reg(0x1f), 5).unwrap();
    assert_eq!(b.read8(reg(0x1f)).unwrap() & 0x45, 0x44);
    assert!(irq(&mut b));
    b.write32(SB + 0x6924, 4).unwrap();
    assert_eq!(b.interrupt(), Some((4, 0x360)));
    b.write8(reg(0x1f), 0).unwrap();
    assert!(!irq(&mut b));
    // The transmitter has room.
    b.write8(reg(0x1e), 0x20).unwrap();
    assert!(irq(&mut b));
}

#[test]
fn a_soft_reset_starts_the_self_test_again() {
    let mut b = ready();
    b.write8(reg(0x1a), 0x80).unwrap();
    b.write8(reg(0x1f), 1).unwrap();
    assert_eq!(b.read8(reg(0x1d)).unwrap(), 0xea);
    assert_eq!(b.read8(reg(0x1f)).unwrap() & 1, 1);
    wait(&mut b, 101 * MS);
    assert_eq!(b.read8(reg(0x12)).unwrap(), 0x76);
    assert_eq!(b.read8(reg(0x1f)).unwrap(), 0);
}

#[test]
fn a_downloaded_module_is_answered_with_its_checksum() {
    let mut b = ready();
    b.write8(reg(0x14), 0x4f).unwrap();
    assert_eq!(b.read8(reg(0x1b)).unwrap(), 0x4f);
    b.write8(reg(0x10), 0x81).unwrap();
    b.write8(reg(0x10), 0x02).unwrap();
    b.write8(reg(0x14), 0).unwrap();
    assert_eq!(b.read8(reg(0x16)).unwrap(), 5);
    assert_eq!(b.read8(reg(0x17)).unwrap(), 0xff);
    assert_eq!(b.read8(reg(0x1b)).unwrap(), 0);
}

#[test]
fn dialing_ends_the_dial_tone_and_rings_without_an_answer() {
    let mut b = ready();
    b.write8(reg(0x09), 0).unwrap();
    b.write8(reg(0x10), 5).unwrap();
    assert_eq!(b.read8(reg(0x0b)).unwrap() & 0xe0, 0);
    wait(&mut b, 1300 * MS);
    assert_eq!(b.read8(reg(0x1f)).unwrap() & 8, 8);
    assert_eq!(b.read8(reg(0x0f)).unwrap(), 8);
    assert_eq!(b.read8(reg(0x0b)).unwrap() & 0x10, 0x10);
}

#[test]
fn code_does_not_run_ahead_of_the_modem() {
    let mut b = Board::default();
    b.write8(reg(0x20), 0).unwrap();
    b.write8(reg(0x20), 1).unwrap();
    wait(&mut b, 50 * MS - 448);
    let left = b.modem.cycles_to_callback();
    assert!(left <= 448);
    assert_eq!(b.quiet_slices(448, 1000), 0);
    assert!(b.dispatches(left + 1));
}

#[test]
fn a_restored_modem_goes_on_with_its_self_test() {
    use crate::snapshot::Field;
    let mut b = ready();
    b.write8(reg(0x1a), 0x80).unwrap();
    b.write8(reg(0x1f), 1).unwrap();
    let mut bytes = vec![0; b.modem.size()];
    let mut w = retroflux_state::Writer::new(&mut bytes);
    b.modem.save(&mut w).unwrap();
    w.finish().unwrap();
    let mut b = Board::default();
    b.modem
        .load(&mut retroflux_state::Reader::new(&bytes))
        .unwrap();
    wait(&mut b, 101 * MS);
    assert_eq!(b.read8(reg(0x12)).unwrap(), 0x76);
}
