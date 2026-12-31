use super::{BASE, Bus, Cpu, Fault, GdBus, OPCODE, RAM, Reios, flash, sectors};

impl Reios {
    pub(crate) fn boot_rom() -> Box<[u8]> {
        let mut rom = vec![0; 2 << 20];
        rom[..2].copy_from_slice(&OPCODE.to_le_bytes());
        for (offset, value) in [
            (8, 0x4409_4409u32),
            (0x1c, 0x7129_4118),
            (0x44c, 0xe303_d463),
        ] {
            rom[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        // Where the font call points. See `build.rs`.
        #[cfg(bios_font)]
        {
            let font = include_bytes!(concat!(env!("OUT_DIR"), "/biosfont.bin"));
            rom[0x10_0020..][..font.len()].copy_from_slice(font);
        }
        rom.into_boxed_slice()
    }

    pub(super) fn boot(&mut self, cpu: &mut Cpu, bus: &mut impl GdBus) -> Result<(), Fault> {
        for offset in (0..65536).step_by(4) {
            bus.write32(RAM + offset, u32::MAX)?;
        }
        for (slot, hook) in [
            (0xb0, 0x1000),
            (0xb4, 0x1002),
            (0xb8, 0x1004),
            (0xbc, 0x1006),
            (0xc0, 0x10f0),
            (0xe0, 0x1008),
        ] {
            bus.write32(RAM + slot, RAM + hook)?;
            bus.write16(RAM + hook, OPCODE)?;
        }
        bus.write32(0x8080_0000, 0xeaff_fffe)?;
        let mut header = [0; 2048];
        bus.read_sector(BASE, &mut header)?;
        bus.write_all(RAM + 0x8000, &header)?;
        sectors(bus, BASE + 1, 15 * 2048, RAM + 0x8800)?;
        let name = header[0x60..0x70]
            .split(|&b| b == 0)
            .next()
            .unwrap_or_default()
            .trim_ascii_end();
        let (mut fad, mut size) = locate(bus, name)?;
        if header[62] == b'1' {
            size = size.checked_sub(2048).ok_or(Fault::Read)?;
            sectors(bus, fad, 2048, 0x8ce0_1000)?;
            fad = fad.checked_add(1).ok_or(Fault::Read)?;
        }
        if size > 0xff_0000 {
            return Err(Fault::Read);
        }
        sectors(bus, fad, size, RAM + 0x10000)?;
        self.boot_sectors = size / 2048;
        flash::sysinfo(bus, true)?;
        checksum(bus)?;
        bus.write16(0xa070_289c, 0x48)?;
        for (offset, mask) in [(0xa8, 0x18), (0xac, 0x50), (0xb0, 0x08)] {
            bus.write8(0xa070_2800 + offset, mask)?;
        }
        bus.write32(0xffa0_0040, 0x8201)?;
        bus.write32(0xff80_002c, 0xa03f0)?;
        cpu.r[15] = 0x8d00_0000;
        cpu.gbr = RAM;
        cpu.ssr = 0x4000_0001;
        cpu.spc = RAM + 0x776;
        cpu.sgr = cpu.r[15];
        cpu.dbr = RAM + 16;
        cpu.vbr = RAM;
        cpu.pr = 0xac00_043c;
        cpu.fpul = 0;
        cpu.pc = 0xac00_8300;
        // REIOS installs the active register files directly, not via LDC/ LDS.
        cpu.sr = 0x4000_00f1;
        cpu.fpscr = 0x40001;
        bus.status(cpu.sr);
        Ok(())
    }
}

// Flycast reads the big-endian half of each ISO 733 field. Extents are
// relative to LBA zero, not relative to the high-density session.
fn extent(record: &[u8]) -> Result<(u32, u32), Fault> {
    let lba = u32::from_be_bytes(record[6..10].try_into().map_err(|_| Fault::Read)?);
    let len = u32::from_be_bytes(record[14..18].try_into().map_err(|_| Fault::Read)?);
    Ok((lba.checked_add(150).ok_or(Fault::Read)?, len))
}

fn locate(bus: &mut impl GdBus, name: &[u8]) -> Result<(u32, u32), Fault> {
    let mut sector = [0; 2048];
    bus.read_sector(BASE + 16, &mut sector)?;
    if name.is_empty() || !sector.starts_with(b"\x01CD001\x01") {
        return Err(Fault::Read);
    }
    let (root, len) = extent(&sector[156..])?;
    for i in 0..len.div_ceil(2048) {
        bus.read_sector(root.checked_add(i).ok_or(Fault::Read)?, &mut sector)?;
        if sector[0] == 0 {
            break;
        }
        let mut tail = sector.as_slice();
        while let Some(&length) = tail.first().filter(|&&n| n != 0) {
            let (entry, rest) = tail.split_at_checked(length.into()).ok_or(Fault::Read)?;
            let n = *entry.get(32).ok_or(Fault::Read)? as usize;
            let id = entry.get(33..33 + n).ok_or(Fault::Read)?;
            if id
                .strip_prefix(name)
                .is_some_and(|suffix| suffix.starts_with(b";"))
            {
                if entry[25] & 2 != 0 {
                    return Err(Fault::Read);
                }
                return extent(entry);
            }
            tail = rest;
        }
    }
    Err(Fault::Read)
}

fn checksum(bus: &mut impl Bus) -> Result<(), Fault> {
    let mut balance = 0xfff9_37d1u32 as i32;
    for (start, count, sign) in [(0x10f0, 10, -1), (0x12de, 3, 1), (0x1970, 11, -1)] {
        for i in 0..count {
            balance += sign * i32::from(bus.read16(RAM + start + 2 * i)? as i16);
        }
    }
    for i in 0..98 {
        let word = (-balance).clamp(-32768, 32767);
        bus.write16(RAM + 0x3174 + 2 * i, word as u16)?;
        balance += word;
    }
    Ok(())
}
