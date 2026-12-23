use super::{Bus, Cpu, ERROR, Fault, RAM, crc16, store};

const FLASH: u32 = 0xa020_0000;
const PARTITIONS: [(u32, u32); 5] = [
    (0x1a000, 0x2000),
    (0x18000, 0x2000),
    (0x1c000, 0x4000),
    (0x10000, 0x8000),
    (0, 0x10000),
];

fn read(bus: &mut impl Bus, offset: u32, out: &mut [u8]) -> Result<(), Fault> {
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = bus.read8(FLASH + offset + i as u32)?;
    }
    Ok(())
}

// The user partition has a header, 254 sequential records and one bitmap.
// A torn write must not shadow the last valid system settings record.
fn settings(bus: &mut impl Bus, out: &mut [u8]) -> Result<(), Fault> {
    let mut block = [0; 64];
    read(bus, 0x1c000, &mut block)?;
    if !block.starts_with(b"KATANA_FLASH____\x02") {
        return Ok(());
    }
    let mut bitmap = [0; 32];
    read(bus, 0x1ffc0, &mut bitmap)?;
    for i in 0..254 {
        if bitmap[i / 8] & (0x80 >> (i % 8)) != 0 {
            break;
        }
        read(bus, 0x1c040 + i as u32 * 64, &mut block)?;
        if block[..2] == [5, 0] && crc16(0xffff, &block[..62]).to_le_bytes() == block[62..] {
            out.copy_from_slice(&block[2..10]);
        }
    }
    Ok(())
}

pub(super) fn sysinfo(bus: &mut impl Bus, boot: bool) -> Result<(), Fault> {
    let mut data = [0; 24];
    read(bus, 0x1a056, &mut data[..8])?;
    read(bus, 0x1a000, &mut data[8..13])?;
    if boot {
        settings(bus, &mut data[16..])?;
    }
    store(bus, RAM + 0x68, &data)
}

pub(super) fn system(cpu: &mut Cpu, bus: &mut impl Bus) -> Result<(), Fault> {
    cpu.r[0] = match cpu.r[7] {
        0 => {
            sysinfo(bus, false)?;
            0
        }
        2 if cpu.r[4] < 10 => 704,
        3 => RAM + 0x68,
        _ => ERROR,
    };
    Ok(())
}

fn unlock(bus: &mut impl Bus) -> Result<(), Fault> {
    bus.write8(FLASH + 0x5555, 0xaa)?;
    bus.write8(FLASH + 0x2aaa, 0x55)
}

pub(super) fn call(cpu: &mut Cpu, bus: &mut impl Bus) -> Result<(), Fault> {
    let (offset, addr, len) = (cpu.r[4], cpu.r[5], cpu.r[6]);
    cpu.r[0] = match cpu.r[7] {
        0 => {
            if let Some(&(start, size)) = PARTITIONS.get(offset as usize) {
                bus.write32(addr, start)?;
                bus.write32(addr.wrapping_add(4), size)?;
                0
            } else {
                ERROR
            }
        }
        1 | 2 if offset.checked_add(len).is_none_or(|end| end > 0x20000) => ERROR,
        1 => {
            for i in 0..len {
                let byte = bus.read8(FLASH + offset + i)?;
                bus.write8(addr.wrapping_add(i), byte)?;
            }
            0
        }
        2 => {
            for i in 0..len {
                let byte = bus.read8(addr.wrapping_add(i))?;
                unlock(bus)?;
                bus.write8(FLASH + 0x5555, 0xa0)?;
                bus.write8(FLASH + offset + i, byte)?;
            }
            len
        }
        3 if PARTITIONS.iter().any(|&(start, _)| start == offset) => {
            unlock(bus)?;
            bus.write8(FLASH + 0x5555, 0x80)?;
            unlock(bus)?;
            bus.write8(FLASH + offset, 0x30)?;
            0
        }
        3 => ERROR,
        _ => cpu.r[0],
    };
    Ok(())
}
