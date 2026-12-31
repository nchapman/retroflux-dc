//! Route BIOS accesses through the same bus as guest instructions. The packet
//! engine and BIOS operate on the same mounted drive and CD-DA transport.
use super::{Board, ram::RAM_AREA};
use crate::gdrom::Drive;
use crate::sh4::{
    Cpu, Fault,
    reios::{Answer, GdBus, Reios},
};

#[derive(Clone)]
pub(super) struct Firmware {
    bios: Reios,
}

impl GdBus for Board {
    fn drive(&mut self) -> &mut Drive {
        &mut self.drive
    }
    fn dma_write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), Fault> {
        let addr = addr & 0x1fff_ffff;
        let last = addr as usize + bytes.len().saturating_sub(1);
        if addr >> 26 == RAM_AREA >> 26 && last >> 26 == RAM_AREA as usize >> 26 {
            self.store_ram_all(addr, bytes);
            return Ok(());
        }
        crate::sh4::store_each(addr, bytes, |addr, size, value| {
            self.sync(addr, Some(value))?;
            self.store(addr, size, value);
            Ok(())
        })
    }
    fn dma_irq(&mut self, raised: bool) {
        let normal = self.holly.reg(0x6900) & !(1 << 14);
        self.holly.set(0x6900, normal | (u32::from(raised) << 14));
    }
}

crate::snapshot::record!(Firmware { bios });

// Availability is determined by the loaded content, never by the state.
impl crate::snapshot::Field for Option<Firmware> {
    fn size(&self) -> usize {
        1 + self.as_ref().map_or(0, crate::snapshot::Field::size)
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&self.is_some())?;
        if let Some(fw) = self {
            fw.save(w)?;
        }
        Ok(())
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        if self.is_some() != r.read::<bool>()? {
            return Err(crate::snapshot::invalid("BIOS mode"));
        }
        if let Some(fw) = self {
            fw.load(r)?;
        }
        Ok(())
    }
}

impl Board {
    pub(crate) fn retail(mut drive: Drive) -> Self {
        drive.reset(true);
        let mut board = Self::with_boot_rom(Reios::boot_rom());
        board.flash.format_retail();
        board.firmware = Some(Firmware {
            bios: Reios::default(),
        });
        board.drive = drive;
        board
    }

    fn with_bios(
        &mut self,
        call: impl FnOnce(&mut Reios, &mut Board) -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        let mut fw = self.firmware.take().ok_or(Fault::Unsupported)?;
        let result = call(&mut fw.bios, self);
        self.firmware = Some(fw);
        result
    }
    pub(super) fn dispatch_bios(&mut self, cpu: &mut Cpu) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BiosTraps, 1);
        self.mmu.interprets = true;
        self.bios_thread = Some(cpu.kernel_thread());
        let result = self.with_bios(|bios, bus| bios.trap(cpu, bus));
        self.mmu.interprets = false;
        self.bios_thread = None;
        result
    }
    pub(super) fn bios_answer(&self, cpu: &Cpu) -> Option<Answer> {
        self.firmware.as_ref()?.bios.answer(cpu)
    }
    /// The same for a call at `cpu.pc` that has not been fetched yet.
    pub(super) fn next_bios_answer(&self, cpu: &Cpu) -> Option<Answer> {
        self.firmware.as_ref()?.bios.answer_at(cpu.pc, cpu)
    }
    pub(super) fn cycles_to_bios(&self) -> u32 {
        self.firmware
            .as_ref()
            .map_or(u32::MAX, |fw| fw.bios.cycles_to_dma())
    }
    pub(crate) fn clock_bios(&mut self, cycles: u32, dispatch: bool) -> Result<(), Fault> {
        if self.firmware.is_none() {
            return Ok(());
        }
        self.with_bios(|bios, bus| bios.advance(cycles, dispatch, bus))
    }
}
