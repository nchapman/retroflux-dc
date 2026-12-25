//! Retail Dreamcast REIOS. Flycast 6c97987; sources and notices in docs/reios.md.
mod boot;
mod flash;
mod gd;
#[cfg(test)]
mod tests;

use super::{Bus, Cpu, Fault};
pub(crate) use gd::Answer;

/// Mounted retail GD. Addresses are absolute frame addresses, not LBAs.
pub(crate) trait GdBus: Bus {
    fn drive(&mut self) -> &mut crate::gdrom::Drive;
    fn read_sector(&mut self, fad: u32, data: &mut [u8; 2048]) -> Result<(), Fault> {
        self.drive().read_sector(fad, data).map_err(|_| Fault::Read)
    }
    fn dma_irq(&mut self, _raised: bool) {}
}

#[derive(Default, Clone)]
pub(crate) struct Reios {
    boot_sectors: u32,
    gd: gd::Server,
}

const RAM: u32 = 0x8c00_0000;
const BASE: u32 = 45150;
const ERROR: u32 = u32::MAX;
pub(crate) const OPCODE: u16 = 0x085b;

crate::snapshot::record!(Reios {boot_sectors,gd}
 check |b| b.boot_sectors<=0xff0000/2048 => crate::snapshot::invalid("boot sector count"));

impl Reios {
    /// The answer to a call that changes nothing here, if this is one.
    pub(crate) fn answer(&self, cpu: &Cpu) -> Option<Answer> {
        self.answer_at(cpu.pc.wrapping_sub(2), cpu)
    }

    /// The same for a call that has not been fetched yet.
    pub(crate) fn answer_at(&self, call: u32, cpu: &Cpu) -> Option<Answer> {
        match call & 0x1fff_ffff {
            0x0c00_1006 | 0x0c00_10f0 => self.gd.answer(cpu),
            _ => None,
        }
    }

    /// Call with PC pointing just past the HLE opcode, including on reset.
    pub(crate) fn trap(&mut self, cpu: &mut Cpu, bus: &mut impl GdBus) -> Result<(), Fault> {
        let next = cpu.pc;
        match next.wrapping_sub(2) & 0x1fff_ffff {
            0 => self.boot(cpu, bus)?,
            0x0c00_1000 => flash::system(cpu, bus)?,
            0x0c00_1002 => match cpu.r[1] {
                0 => cpu.r[0] = 0xa010_0020,
                1 | 2 => cpu.r[0] = 0,
                _ => (),
            },
            0x0c00_1004 => flash::call(cpu, bus)?,
            0x0c00_1006 | 0x0c00_10f0 => self.gd.call(cpu, bus)?,
            0x0c00_1008 => match cpu.r[4] {
                0 => {
                    bus.gd_start(0x0c01_0000 + self.boot_sectors * 2048)?;
                    bus.write32(0xa05f_6910, 0)?;
                    cpu.r[0] = 0xc0bebc;
                    bus.write32(0xa05f_8040, cpu.r[0])?;
                }
                1 => cpu.pc = 0xa000_0000,
                2 => {
                    sectors(bus, BASE, 7 * 2048, RAM + 0x8100)?;
                    cpu.r[0] = 0;
                }
                _ => (),
            },
            _ => return Ok(()),
        }
        if cpu.pc == next {
            cpu.pc = cpu.pr;
        }
        Ok(())
    }

    pub(crate) fn cycles_to_dma(&self) -> u32 {
        self.gd.cycles_to_dma()
    }

    /// Clock the regular DMA command independently of guest server polling.
    pub(crate) fn advance(&mut self, cycles: u32, bus: &mut impl GdBus) -> Result<(), Fault> {
        self.gd.advance(cycles, bus)
    }
}

fn store(bus: &mut impl Bus, mut addr: u32, mut bytes: &[u8]) -> Result<(), Fault> {
    while !bytes.is_empty() {
        let n = if addr & 3 == 0 && bytes.len() >= 4 {
            bus.write32(addr, u32::from_le_bytes(bytes.as_chunks::<4>().0[0]))?;
            4
        } else if addr & 1 == 0 && bytes.len() >= 2 {
            bus.write16(addr, u16::from_le_bytes([bytes[0], bytes[1]]))?;
            2
        } else {
            bus.write8(addr, bytes[0])?;
            1
        };
        bytes = &bytes[n..];
        addr = addr.wrapping_add(n as u32);
    }
    Ok(())
}

fn sectors(bus: &mut impl GdBus, fad: u32, size: u32, dest: u32) -> Result<(), Fault> {
    let mut sector = [0; 2048];
    for offset in (0..size).step_by(2048) {
        bus.read_sector(
            fad.checked_add(offset / 2048).ok_or(Fault::Read)?,
            &mut sector,
        )?;
        store(
            bus,
            dest.wrapping_add(offset),
            &sector[..(size - offset).min(2048) as usize],
        )?;
    }
    Ok(())
}

pub(crate) fn crc16(mut crc: u16, bytes: &[u8]) -> u16 {
    for &byte in bytes {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    !crc
}
