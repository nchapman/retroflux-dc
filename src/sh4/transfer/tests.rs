use super::{Bus, Cpu, Fault};
use Access::{Read, Write};

#[derive(Debug, PartialEq)]
enum Access {
    Read(u8, u32),
    Write(u8, u32, u32),
}

#[derive(Default)]
struct Trace<'a> {
    accesses: Vec<Access>,
    data: &'a [u32],
    fail_at: Option<usize>,
}

impl Trace<'_> {
    fn access(&mut self, access: Access) -> Result<(), Fault> {
        let fault = match access {
            Read(..) => Fault::Read,
            Write(..) => Fault::Write,
        };
        self.accesses.push(access);
        if self.fail_at == Some(self.accesses.len()) {
            return Err(fault);
        }
        Ok(())
    }

    fn read(&mut self, size: u8, addr: u32) -> Result<u32, Fault> {
        self.access(Read(size, addr))?;
        Ok(*self.data.split_off_first().expect("unexpected read"))
    }
}

impl Bus for Trace<'_> {
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        Ok(self.read(1, addr)? as u8)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        Ok(self.read(2, addr)? as u16)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        self.read(4, addr)
    }
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault> {
        self.access(Write(1, addr, value.into()))
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault> {
        self.access(Write(2, addr, value.into()))
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        self.access(Write(4, addr, value))
    }
}

fn run(cpu: &mut Cpu, op: u16, data: &[u32]) -> Vec<Access> {
    let mut bus = Trace {
        data,
        ..Trace::default()
    };
    assert!(cpu.transfer(op, &mut bus).unwrap(), "{op:04x}");
    assert_eq!(bus.data.len(), 0);
    bus.accesses
}

#[test]
fn only_memory_transfers_claim_their_words() {
    let mut cpu = Cpu::default();
    let mut bus = Trace::default();
    for op in 0..=u16::MAX {
        let expected = match op >> 12 {
            0 => matches!(op & 15, 4..=6 | 12..=15),
            1 | 5 | 9 | 13 => true,
            2 | 6 => matches!(op & 15, 0..=2 | 4..=6),
            4 => op & 15 == 15 || op & 255 == 0x1b,
            8 => matches!(op >> 8, 0x80 | 0x81 | 0x84 | 0x85),
            12 => matches!(op >> 8, 0xc0..=0xc2 | 0xc4..=0xc7 | 0xcc..=0xcf),
            _ => false,
        };
        assert_eq!(Cpu::transfer_name(op).is_some(), expected, "{op:04x}");
        if expected {
            bus.data = &[0, 0];
        }
        assert_eq!(cpu.transfer(op, &mut bus).unwrap(), expected, "{op:04x}");
        if !expected {
            assert!(bus.accesses.is_empty());
        }
        bus.accesses.clear();
    }
}

#[test]
fn loads_scale_unsigned_offsets_and_sign_extend_narrow_data() {
    for (op, size, addr, dest) in [
        (0x6230, 1, 64, 2),
        (0x6231, 2, 64, 2),
        (0x6232, 4, 64, 2),
        (0x023c, 1, 80, 2),
        (0x023d, 2, 80, 2),
        (0x023e, 4, 80, 2),
        (0x843f, 1, 79, 0),
        (0x853f, 2, 94, 0),
        (0x523f, 4, 124, 2),
        (0xc4ff, 1, 127, 0),
        (0xc5ff, 2, 382, 0),
        (0xc6ff, 4, 892, 0),
        (0x92ff, 2, 768, 2),
        (0xd2ff, 4, 1276, 2),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            gbr: 0xffff_ff80,
            pc: 256,
            ..crate::sh4::Registers::default()
        });
        cpu.r[0] = 16;
        cpu.r[3] = 64;
        assert_eq!(
            run(&mut cpu, op, &[0x1234_ab80]),
            [Read(size, addr)],
            "{op:04x}"
        );
        let value = match size {
            1 => 0xffff_ff80,
            2 => 0xffff_ab80,
            _ => 0x1234_ab80,
        };
        assert_eq!(cpu.r[dest], value, "{op:04x}");
        assert_eq!(cpu.r[3], 64);
    }
}

#[test]
fn stores_truncate_at_the_bus_and_do_not_change_base_registers() {
    for (op, size, addr) in [
        (0x2320, 1, 64),
        (0x2321, 2, 64),
        (0x2322, 4, 64),
        (0x0324, 1, 80),
        (0x0325, 2, 80),
        (0x0326, 4, 80),
        (0x803f, 1, 79),
        (0x813f, 2, 94),
        (0x132f, 4, 124),
        (0xc0ff, 1, 127),
        (0xc1ff, 2, 382),
        (0xc2ff, 4, 892),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            gbr: 0xffff_ff80,
            ..crate::sh4::Registers::default()
        });
        cpu.r[0] = if op < 0x1000 { 16 } else { 0x1234_ab80 };
        cpu.r[2] = 0x1234_ab80;
        cpu.r[3] = 64;
        let value = match size {
            1 => 0x80,
            2 => 0xab80,
            _ => 0x1234_ab80,
        };
        let before = cpu.r;
        assert_eq!(
            run(&mut cpu, op, &[]),
            [Write(size, addr, value)],
            "{op:04x}"
        );
        assert_eq!(cpu.r, before);
    }
}

#[test]
fn auto_update_wraps_and_uses_original_operands_when_aliased() {
    for (code, size) in [(4, 1u8), (5, 2), (6, 4)] {
        let mut cpu = Cpu::default();
        let addr = 0u32.wrapping_sub(size.into());
        cpu.r[1] = 0;
        assert_eq!(run(&mut cpu, 0x2110 | code, &[]), [Write(size, addr, 0)]);
        assert_eq!(cpu.r[1], addr);
        assert_eq!(run(&mut cpu, 0x6210 | code, &[7]), [Read(size, addr)]);
        assert_eq!((cpu.r[1], cpu.r[2]), (0, 7));
        assert_eq!(run(&mut cpu, 0x6110 | code, &[9]), [Read(size, 0)]);
        assert_eq!(cpu.r[1], 9);
    }
}

#[test]
fn mova_aligns_after_adding_to_the_advanced_pc_without_reading() {
    for (pc, expected) in [(0x100, 0x10c), (0x102, 0x110), (0xffff_fffe, 12)] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            pc,
            ..crate::sh4::Registers::default()
        });
        assert!(run(&mut cpu, 0xc703, &[]).is_empty());
        assert_eq!(cpu.r[0], expected);
        assert_eq!(run(&mut cpu, 0xd103, &[0]), [Read(4, expected)]);
    }
}

#[test]
fn memory_logic_uses_wrapped_gbr_plus_r0_and_only_test_sets_t() {
    let mut cpu = Cpu::from(crate::sh4::Registers {
        gbr: u32::MAX,
        sr: 0x301,
        ..crate::sh4::Registers::default()
    });
    cpu.r[0] = 8;
    for (op, result) in [(0xcd33, 0x21), (0xce33, 0x96), (0xcf33, 0xb7)] {
        assert_eq!(
            run(&mut cpu, op, &[0xa5]),
            [Read(1, 7), Write(1, 7, result)]
        );
        assert_eq!(cpu.sr, 0x301);
    }
    for (op, sr) in [(0xcc01, 0x300), (0xcc02, 0x301)] {
        assert_eq!(run(&mut cpu, op, &[0xa5]), [Read(1, 7)]);
        assert_eq!(cpu.sr, sr);
    }
    cpu.r[3] = 123;
    for (byte, sr) in [(1, 0x300), (0, 0x301), (128, 0x300)] {
        assert_eq!(
            run(&mut cpu, 0x431b, &[byte]),
            [Read(1, 123), Write(1, 123, byte | 128)]
        );
        assert_eq!(cpu.sr, sr);
    }
}

#[test]
fn mac_reads_in_width_specific_order_and_accumulates_signed_products() {
    for (op, order) in [
        (0x012f, [Read(4, 8), Read(4, 16)]),
        (0x412f, [Read(2, 16), Read(2, 8)]),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            mach: 1,
            macl: 1,
            ..crate::sh4::Registers::default()
        });
        cpu.r[1] = 16;
        cpu.r[2] = 8;
        assert_eq!(run(&mut cpu, op, &[0xffff_fffe, 3]), order);
        assert_eq!((cpu.mach, cpu.macl), (0, 0xffff_fffb));
        let step = if op == 0x012f { 4 } else { 2 };
        assert_eq!((cpu.r[1], cpu.r[2]), (16 + step, 8 + step));
    }
}

#[test]
fn mac_alias_reads_adjacent_elements_and_wraps_the_accumulator() {
    for (op, size) in [(0x011f, 4u8), (0x411f, 2)] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            mach: u32::MAX,
            macl: u32::MAX,
            ..crate::sh4::Registers::default()
        });
        let addr = 0u32.wrapping_sub(size.into());
        cpu.r[1] = addr;
        assert_eq!(
            run(&mut cpu, op, &[2, 3]),
            [Read(size, addr), Read(size, 0)]
        );
        assert_eq!((cpu.mach, cpu.macl, cpu.r[1]), (0, 5, size.into()));
    }
}

#[test]
fn saturation_limits_long_to_signed_48_bits_and_word_to_signed_32() {
    for (op, hi, lo, factor) in [
        (0x012f, 0x7fff, u32::MAX, 1),
        (0x012f, 0xffff_8000, 0, u32::MAX),
        (0x412f, 0x1234, 0x7fff_ffff, 1),
        (0x412f, 0x1234, 0x8000_0000, u32::MAX),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            sr: 3,
            mach: hi,
            macl: lo,
            ..crate::sh4::Registers::default()
        });
        run(&mut cpu, op, &[factor, 1]);
        assert_eq!((cpu.mach, cpu.macl, cpu.sr), (hi, lo, 3));
    }
}

#[test]
fn faults_stop_accesses_without_register_or_flag_writeback() {
    for (op, fail_at, fault) in [
        (0x2126, 1, Fault::Write),
        (0x6216, 1, Fault::Read),
        (0x411b, 1, Fault::Read),
        (0x411b, 2, Fault::Write),
        (0xcd00, 1, Fault::Read),
        (0xcfaa, 2, Fault::Write),
        (0x012f, 2, Fault::Read),
        (0x411f, 2, Fault::Read),
    ] {
        let mut cpu = Cpu::from(crate::sh4::Registers {
            sr: 0,
            mach: 1,
            macl: 2,
            ..crate::sh4::Registers::default()
        });
        cpu.r[1] = 8;
        cpu.r[2] = 12;
        let before = cpu.clone();
        let mut bus = Trace {
            fail_at: Some(fail_at),
            data: &[0],
            ..Trace::default()
        };
        assert_eq!(cpu.transfer(op, &mut bus), Err(fault), "{op:04x}");
        assert_eq!(bus.accesses.len(), fail_at);
        assert_eq!(cpu, before, "{op:04x}");
    }
}
