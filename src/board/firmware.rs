//! Route BIOS accesses through the same bus as guest instructions. The packet
//! engine and BIOS share the underlying immutable disc, not their seek state.
use super::Board;
use crate::gdrom::Drive;
use crate::sh4::{
    Cpu, Fault,
    reios::{Disc, Reios},
};

#[derive(Clone)]
pub(super) struct Firmware {
    bios: Reios,
    media: Media,
}

#[derive(Clone)]
struct Media {
    reader: Drive,
    irq: Option<bool>,
}

impl Disc for Media {
    fn read_sector(&mut self, fad: u32, data: &mut [u8; 2048]) -> Result<(), Fault> {
        self.reader.read_sector(fad, data).map_err(|_| Fault::Read)
    }
    fn toc(&self, high: bool) -> [u8; 408] {
        self.reader.toc(high)
    }
    fn dma_irq(&mut self, raised: bool) {
        self.irq = Some(raised);
    }
}

crate::snapshot::record!(Firmware {bios} skip {media});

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
            media: Media {
                reader: drive.clone(),
                irq: None,
            },
        });
        board.drive = drive;
        board
    }

    fn with_bios(
        &mut self,
        call: impl FnOnce(&mut Reios, &mut Board, &mut Media) -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        let mut fw = self.firmware.take().ok_or(Fault::Unsupported)?;
        let result = call(&mut fw.bios, self, &mut fw.media);
        if let Some(raised) = fw.media.irq.take() {
            let normal = self.holly.reg(0x6900) & !(1 << 14);
            self.holly.set(0x6900, normal | (u32::from(raised) << 14));
        }
        self.firmware = Some(fw);
        result
    }
    pub(super) fn dispatch_bios(&mut self, cpu: &mut Cpu) -> Result<(), Fault> {
        self.with_bios(|bios, bus, disc| bios.trap(cpu, bus, disc))
    }
    pub(crate) fn clock_bios(&mut self, cycles: u32) -> Result<(), Fault> {
        if self.firmware.is_none() {
            return Ok(());
        }
        self.with_bios(|bios, bus, disc| bios.advance(cycles, bus, disc))
    }
}
