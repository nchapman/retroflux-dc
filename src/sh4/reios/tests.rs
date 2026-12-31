use super::*;
use crate::board::Board;

mod cdda;
mod polling;

#[derive(Default, Clone)]
struct Image {
    board: Board,
    wince: bool,
    malformed: bool,
    irq: bool,
}

fn record(bytes: &mut [u8], fad: u32, size: u32, name: &[u8]) {
    bytes[0] = (33 + name.len()) as u8;
    bytes[6..10].copy_from_slice(&(fad - 150).to_be_bytes());
    bytes[14..18].copy_from_slice(&size.to_be_bytes());
    bytes[32] = name.len() as u8;
    bytes[33..33 + name.len()].copy_from_slice(name);
}

impl Bus for Image {
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        self.board.read8(addr)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        self.board.read16(addr)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        self.board.read32(addr)
    }
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault> {
        self.board.write8(addr, value)
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault> {
        self.board.write16(addr, value)
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        self.board.write32(addr, value)
    }
    fn gd_start(&mut self, value: u32) -> Result<(), Fault> {
        self.board.gd_start(value)
    }
}

impl GdBus for Image {
    fn drive(&mut self) -> &mut crate::gdrom::Drive {
        &mut self.board.drive
    }
    fn read_sector(&mut self, fad: u32, data: &mut [u8; 2048]) -> Result<(), Fault> {
        data.fill(0);
        match fad {
            45150 => {
                data[0x60..0x70].copy_from_slice(b"GAME.BIN        ");
                // mov.l @(1,pc),r0; jmp @r0; nop; padding; .long entry
                data[0x300..0x30c]
                    .copy_from_slice(&[1, 0xd0, 0x2b, 0x40, 9, 0, 0, 0, 0, 0, 1, 0x8c]);
                if self.wince {
                    data[62] = b'1';
                }
            }
            45166 => {
                data[..7].copy_from_slice(b"\x01CD001\x01");
                record(&mut data[156..], 45170, 4096, &[0]);
            }
            45170 => record(data, 45170, 4096, &[0]),
            45171 if self.malformed => data[0] = 2,
            45171 => record(data, 45200, 2051, b"GAME.BIN;1"),
            _ => data.fill(fad as u8),
        }
        Ok(())
    }
    fn dma_write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), Fault> {
        self.board.dma_write(addr, bytes)
    }
    fn dma_irq(&mut self, raised: bool) {
        self.irq = raised;
    }
}

#[derive(Default)]
struct Rig {
    bios: Reios,
    cpu: Cpu,
    bus: Image,
}

const DATA: u32 = 0x8c02_0000;
const PARAM: u32 = 0x8c03_0000;
const RESULT: u32 = PARAM + 16;
impl Rig {
    fn call(&mut self, addr: u32) -> Result<(), Fault> {
        self.cpu.pc = addr + 2;
        self.bios.trap(&mut self.cpu, &mut self.bus)
    }
    fn gd(&mut self, op: u32, a: u32, b: u32) -> u32 {
        self.cpu.r[4..8].copy_from_slice(&[a, b, 0, op]);
        self.call(0xac00_10f0).unwrap();
        self.cpu.r[0]
    }
    fn request(&mut self, code: u32, params: [u32; 4]) -> u32 {
        for (i, v) in params.into_iter().enumerate() {
            self.bus.write32(PARAM + 4 * i as u32, v).unwrap();
        }
        self.gd(0, code, PARAM)
    }
}

#[test]
fn boot_loads_exact_file_and_vectors_before_entering_ip() {
    for wince in [false, true] {
        let mut r = Rig::default();
        r.bus.wince = wince;
        r.call(0xa000_0000).unwrap();
        assert_eq!(
            (r.cpu.pc, r.cpu.sr, r.cpu.r[15]),
            (0xac00_8300, 0x4000_00f1, 0x8d00_0000)
        );
        assert_eq!(r.bus.read32(0x8c00_00bc).unwrap(), 0x8c00_1006);
        assert_eq!(r.bus.read16(0xac00_10f0).unwrap(), 0x085b);
        assert_eq!(r.bus.read32(0x8080_0000).unwrap(), 0xeaff_fffe);
        assert_eq!(
            r.bus
                .read8(if wince { 0x8ce0_1000 } else { 0x8c01_0000 })
                .unwrap(),
            45200u32 as u8
        );
        let tail = if wince { 0x8c01_0000 } else { 0x8c01_0800 };
        assert_eq!(
            r.bus.read32(tail).unwrap(),
            u32::from(45201u32 as u8) * 0x10101
        );
        r.cpu.r[7] = 3;
        r.call(0x0c00_1000).unwrap();
        assert_eq!((r.cpu.r[0], r.cpu.pc), (0x8c00_0068, 0xac00_043c));
    }
}

#[test]
fn malformed_directory_does_not_jump_to_ip() {
    let mut r = Rig::default();
    r.bus.malformed = true;
    assert_eq!(r.call(0xa000_0000), Err(Fault::Read));
}

#[test]
fn flash_calls_program_bits_and_erase_only_on_partition_boundaries() {
    let mut r = Rig::default();
    for (op, offset, value, expected) in [
        (0, 3, 0, 0),
        (3, 0x10000, 0, 0),
        (2, 0x10000, 0x55, 1),
        (2, 0x10000, 0xf0, 1),
        (3, 0x10001, 0, u32::MAX),
        (1, 0x10000, 0, 0),
    ] {
        r.bus.write32(DATA, value).unwrap();
        r.cpu.r[4..8].copy_from_slice(&[offset, DATA, 1, op]);
        r.call(0x8c00_1004).unwrap();
        assert_eq!(r.cpu.r[0], expected);
        if op == 0 {
            assert_eq!(r.bus.read32(DATA + 4).unwrap(), 0x8000);
        }
    }
    assert_eq!(r.bus.read8(DATA).unwrap(), 0x50);
    assert_eq!(r.bus.read8(0x0021_0000).unwrap(), 0x50);
}

#[test]
fn pio_snapshots_args_and_only_owner_consumes_completion() {
    let mut r = Rig::default();
    assert_eq!(r.request(16, [0xab00_012c, 2, DATA, 0]), 2);
    assert_eq!(r.request(24, [0; 4]), 0);
    assert_eq!(r.gd(1, 2, RESULT), 1);
    r.gd(2, 0, 0);
    assert_eq!(r.gd(1, 3, RESULT), 0);
    assert_eq!(r.gd(1, 2, RESULT), 2);
    assert_eq!(r.bus.read32(RESULT + 8).unwrap(), 4096);
    assert_eq!(r.bus.read8(DATA).unwrap(), 44);
    assert_eq!(r.bus.read8(DATA + 2049).unwrap(), 45);
    assert_eq!(r.gd(1, 2, RESULT), 0);
}

#[test]
fn dma_deadlines_and_progress_survive_clone() {
    let mut r = Rig::default();
    assert_eq!(r.request(17, [300, 6, DATA, 0]), 2);
    assert_eq!(r.gd(1, 2, RESULT), 1);
    r.gd(2, 0, 0);
    r.bios.advance(999999, true, &mut r.bus).unwrap();
    assert_eq!(r.bus.read8(DATA).unwrap(), 0);
    let restored = Rig {
        bios: r.bios.clone(),
        cpu: r.cpu.clone(),
        bus: r.bus.clone(),
    };
    for mut r in [r, restored] {
        r.bios.advance(1, true, &mut r.bus).unwrap();
        assert_eq!(r.gd(1, 2, RESULT), 1);
        assert_eq!(r.bus.read32(RESULT + 8).unwrap(), 10240);
        r.bios.advance(4096, true, &mut r.bus).unwrap();
        assert_eq!(r.gd(1, 3, RESULT), 0);
        assert_eq!(r.gd(1, 2, RESULT), 2);
        assert_eq!(r.bus.read32(RESULT + 8).unwrap(), 12288);
        assert_eq!(r.gd(1, 2, RESULT), 0);
        assert_eq!(r.bus.read8(DATA + 10240).unwrap(), 49);
    }
}

#[test]
fn multi_pio_defers_callback_and_dma_signals_completion() {
    let mut r = Rig::default();
    assert_eq!(r.request(39, [300, 2, 0, 0]), 2);
    assert_eq!(r.gd(1, 2, RESULT), 1);
    r.gd(2, 0, 0);
    r.gd(11, 0x8c00_8000, 42);
    r.bus.write32(PARAM, DATA + 1).unwrap();
    r.bus.write32(PARAM + 4, 2049).unwrap();
    assert_eq!(r.gd(12, 2, PARAM), 0);
    assert_eq!(r.gd(1, 2, RESULT), 1);
    r.gd(2, 0, 0);
    assert_eq!((r.cpu.pc, r.cpu.r[4]), (0x8c00_8000, 42));
    assert_eq!(r.bus.read8(DATA + 2049).unwrap(), 45);
    assert_eq!(r.gd(13, 2, RESULT), 0);
    assert_eq!(r.bus.read32(RESULT).unwrap(), 2047);
    assert_eq!(r.gd(6, 2, PARAM), u32::MAX);
    r.bus.write32(PARAM + 4, 2047).unwrap();
    assert_eq!(r.gd(6, 2, PARAM), 0);
    assert!(r.bus.irq);
    r.gd(5, 0x8c00_8002, 77);
    assert!(!r.bus.irq);
    assert_eq!((r.cpu.pc, r.cpu.r[4]), (0x8c00_8002, 77));
    assert_eq!(r.gd(1, 3, RESULT), 0);
    assert_eq!(r.gd(1, 2, RESULT), 2);
    assert_eq!(r.bus.read32(RESULT + 8).unwrap(), 2048);
    assert_eq!(r.gd(1, 2, RESULT), 0);
}

#[test]
fn toc_mode_and_subcode_observe_device_order_and_playback() {
    let image = crate::gdrom::tests::Image::new();
    let mut r = Rig::default();
    r.bus.board.drive = image.gdi();
    for (code, params) in [
        (19, [1, DATA, 0, 0]),
        (31, [3, 450, 0x119, 8]),
        (30, [DATA + 512, 0, 0, 0]),
        (21, [45151, 45320, 1, 0]),
        (34, [1, 14, DATA + 600, 0]),
    ] {
        let id = r.request(code, params);
        r.gd(2, 0, 0);
        assert_eq!(r.gd(1, id, RESULT), 2);
    }
    assert_eq!(r.bus.read32(DATA + 8).unwrap(), 0x4100_b05e);
    assert_eq!(r.bus.read32(DATA + 516).unwrap(), 450);
    assert_eq!(r.bus.read32(DATA + 520).unwrap(), 0x19);
    assert_eq!(r.bus.read32(DATA + 600).unwrap(), 0x0e00_1100);
    assert_eq!(r.bus.read32(DATA + 604).unwrap(), 0x0001_0340);
    assert_eq!(r.bus.read16(DATA + 612).unwrap(), 0x5fb0);
}

#[test]
fn abort_resets_remaining_and_init_restarts_request_ids() {
    let mut r = Rig::default();
    let id = r.request(38, [300, 2, 0, 0]);
    r.gd(2, 0, 0);
    assert_eq!(r.gd(8, id + 1, 0), u32::MAX);
    assert_eq!(r.gd(8, id, 0), 0);
    assert_eq!(r.gd(1, id, RESULT), 3);
    assert_eq!(r.gd(1, id, RESULT), 2);
    assert_eq!(r.request(24, [0; 4]), 3);
    r.gd(9, 0, 0);
    assert_eq!(r.request(24, [0; 4]), 4);
    r.gd(3, 0, 0);
    assert_eq!(r.request(24, [0; 4]), 2);
}

#[test]
fn reset_opcode_reaches_program_via_guest_bootstrap() {
    let mut r = Rig {
        bus: Image {
            board: Board::with_boot_rom(Reios::boot_rom()),
            ..Image::default()
        },
        ..Rig::default()
    };
    assert_eq!(r.cpu.fetch(&mut r.bus).unwrap(), 0x085b);
    r.bios.trap(&mut r.cpu, &mut r.bus).unwrap();
    r.cpu.step(&mut r.bus).unwrap();
    r.cpu.step(&mut r.bus).unwrap();
    assert_eq!(r.cpu.pc, 0x8c01_0000);
    r.cpu.r[4] = 0;
    r.call(0xac00_1008).unwrap();
    assert_eq!(r.bus.read32(0xa05f_8040).unwrap(), 0xc0bebc);
    r.cpu.r[4] = 2;
    r.call(0xac00_1008).unwrap();
    assert_eq!(
        r.bus.read32(0xac00_8160).unwrap(),
        u32::from_le_bytes(*b"GAME")
    );
    r.cpu.r[4] = 1;
    r.call(0xac00_1008).unwrap();
    assert_eq!(r.cpu.pc, 0xa000_0000);
}

#[test]
fn boot_prefers_last_valid_settings_but_sysinfo_init_clears_them() {
    let mut r = Rig::default();
    let mut records = [0; 192];
    records[..17].copy_from_slice(b"KATANA_FLASH____\x02");
    records[64..74].copy_from_slice(&[5, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
    records[127] = 0xf7; // CRC of the first record is 0xf700.
    records[128] = 5; // incomplete second record
    for (offset, bytes) in [(0x1c000, records.as_slice()), (0x1ffc0, &[0x3f])] {
        for (i, &byte) in bytes.iter().enumerate() {
            r.bus.write8(DATA + i as u32, byte).unwrap();
        }
        r.cpu.r[4..8].copy_from_slice(&[offset, DATA, bytes.len() as u32, 2]);
        r.call(0x8c00_1004).unwrap();
    }
    r.call(0xa000_0000).unwrap();
    assert_eq!(r.bus.read64(0x8c00_0078).unwrap(), 0x0807_0605_0403_0201);
    r.cpu.r[7] = 0;
    r.call(0x8c00_1000).unwrap();
    assert_eq!(r.bus.read64(0x8c00_0078).unwrap(), 0);
    for (icon, expected) in [(9, 704), (10, u32::MAX)] {
        r.cpu.r[4] = icon;
        r.cpu.r[7] = 2;
        r.call(0x8c00_1000).unwrap();
        assert_eq!(r.cpu.r[0], expected);
    }
    r.cpu.r[1] = 0;
    r.call(0x8c00_1002).unwrap();
    assert_eq!(r.cpu.r[0], 0xa010_0020);
}

#[cfg(bios_font)]
#[test]
fn the_font_that_the_bios_points_at_has_glyphs() {
    let mut r = Rig::default();
    r.bus.board = Board::with_boot_rom(Reios::boot_rom());
    r.cpu.r[1] = 0;
    r.call(0x8c00_1002).unwrap();
    // 288 narrow glyphs of 36 bytes, an overbar and then ASCII from '!'. Two
    // rows of 12 pixels take three bytes. These are the top four rows of 'A'.
    let glyph = r.cpu.r[0] + 33 * 36 + 3;
    let rows = [0, 1, 2, 3, 4, 5].map(|at| r.bus.read8(glyph + at).unwrap());
    assert_eq!(rows, [0x00, 0x01, 0xf8, 0x3f, 0xc7, 0x0e]);
}

#[test]
fn dma_rejects_unrepresentable_byte_counts_before_scheduling() {
    let mut r = Rig::default();
    r.request(17, [300, u32::MAX, DATA, 0]);
    r.cpu.r[7] = 2;
    assert_eq!(r.call(0x8c00_1006), Err(Fault::Read));
}
