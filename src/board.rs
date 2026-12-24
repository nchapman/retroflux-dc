//! Dreamcast motherboard, in SH-4 clock cycles. Source-guided Rust port from
//! Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247 (flyinghead and contributors,
//! derived from Reicast, GPL v2; see PLAN.md). Sources under core/hw:
//! sh4/{sh4_mem,sh4_mmr,sh4_interrupts,storeq}.cpp and sh4/modules/{bsc,ccn,
//! dmac,intc,mmu,rtc,serial,tmu}.cpp, holly/{sb,sb_mem,holly_intc}.cpp,
//! pvr/{pvr_mem,pvr_regs,pvr_sb_regs,spg,ta}.cpp, aica/aica_if.cpp and
//! flashrom/flashrom.{h,cpp}, including corresponding register declarations.
//! storeq.cpp and flashrom.{h,cpp} carry Flycast GPL-2.0-or-later notices.

pub(crate) mod ahead;
mod cache;
#[cfg(test)]
mod differential;
mod dma;
mod firmware;
mod flash;
mod holly;
mod maple_bus;
mod mmu;
mod onchip;
mod poll;
#[cfg(test)]
mod tests;

use crate::sh4::{Bus, Fault};
use flash::Flash;
use holly::Holly;
use mmu::{Access, Mmu};
use onchip::OnChip;

const CLOCK: u32 = 200_000_000;
const MIB: usize = 1 << 20;

#[derive(Clone)]
pub(crate) struct Board {
    boot: Box<[u8]>,
    firmware: Option<firmware::Firmware>,
    flash: Flash,
    ram: Box<[u8]>,
    vram: crate::pvr::Vram,
    pub(crate) sound: crate::sound::Deferred,
    cdda: [i16; 1176],
    cdda_pos: usize,
    queues: [u8; 64],
    ocr: Box<[u8]>,
    fetch_line: cache::FetchLine,
    caches: cache::Caches,
    mmu: Mmu,
    chip: OnChip,
    holly: Holly,
    pub(crate) pvr: crate::pvr::Pvr,
    pub(crate) drive: crate::gdrom::Drive,
    pub(crate) maple: crate::maple::Maple,
    maple_delay: u32,
    maple_wait: bool,
    // The CPU has passed deadlines that the devices have not.
    ahead: bool,
}

crate::snapshot::record!(Board {firmware,flash,ram,vram,sound,cdda,cdda_pos,queues,ocr,caches,mmu,chip,holly,pvr,drive,maple,maple_delay,maple_wait}
 skip {boot,fetch_line,ahead}
 check |b| b.cdda_pos<=b.cdda.len() && b.cdda_pos.is_multiple_of(2) && b.maple_delay<=CLOCK
 => crate::snapshot::invalid("board DMA or audio cursor"));

impl Default for Board {
    fn default() -> Self {
        Self::with_boot_rom(vec![0; 2 * MIB].into_boxed_slice())
    }
}

impl Board {
    pub(crate) fn with_boot_rom(boot: Box<[u8]>) -> Self {
        assert_eq!(boot.len(), 2 * MIB, "expected 2 MiB boot ROM");
        Self {
            boot,
            fetch_line: cache::FetchLine::default(),
            firmware: None,
            flash: Flash::default(),
            ram: vec![0; 16 * MIB].into_boxed_slice(),
            vram: Default::default(),
            sound: crate::sound::Deferred::default(),
            cdda: [0; 1176],
            cdda_pos: 1176,
            queues: [0; 64],
            ocr: vec![0; 8192].into_boxed_slice(),
            caches: cache::Caches::default(),
            mmu: Mmu::default(),
            chip: OnChip::default(),
            holly: Holly::default(),
            pvr: crate::pvr::Pvr::default(),
            drive: crate::gdrom::Drive::default(),
            maple: crate::maple::Maple::default(),
            maple_delay: 0,
            maple_wait: false,
            ahead: false,
        }
    }

    pub(crate) fn ram(&self) -> &[u8] {
        &self.ram
    }
    pub(crate) fn vram(&self) -> &[u8] {
        &self.vram
    }

    /// ISTEXT carries the sound line as of the last slice. Within a field,
    /// leave it stale while no mask can deliver it: every register read and
    /// the end of the field refresh it first.
    fn sample_sound_irq(&mut self) {
        if self.holly.sound_irq_enabled() || !self.sound.may_lag() {
            self.update_sound_irq();
        }
    }

    pub(crate) fn begin_field(&mut self) {
        self.pvr.begin_field();
        self.sound.begin_field();
    }

    pub(crate) fn end_field(&mut self) {
        // Join the sound worker even if the renderer reports a panic.
        struct Sound<'a>(&'a mut Board);
        impl Drop for Sound<'_> {
            fn drop(&mut self) {
                if self.0.sound.end_field() {
                    self.0.update_sound_irq();
                }
            }
        }
        let board = Sound(self);
        board.0.pvr.end_field(&mut board.0.vram);
    }

    pub(super) fn update_sound_irq(&mut self) {
        let external = self.holly.reg(0x6904) & !2;
        self.holly.set(
            0x6904,
            external | (u32::from(self.sound.settle().irq()) << 1),
        );
    }

    fn update_drive_irq(&mut self) {
        let external = self.holly.reg(0x6904) & !1;
        self.holly
            .set(0x6904, external | u32::from(self.drive.command_irq()));
    }

    #[cfg(test)]
    pub(crate) fn advance(&mut self, cycles: u32) {
        self.advance_devices(cycles, true);
    }

    /// UpdateSystem_INTC dispatches only after the first deadline goes
    /// negative. Once awake, sh4_sched_tick includes ties at the endpoint.
    pub(crate) fn drive_dma_active(&self) -> bool {
        self.drive.dma_active()
    }

    pub(crate) fn advance_slice(&mut self, cycles: u32) -> bool {
        let dispatch =
            self.sound.cycles_to_sample() < cycles || self.pvr.cycles_to_callback() < cycles;
        let field = dispatch && self.pvr.cycles_to_field_end() <= cycles;
        self.advance_devices(cycles, dispatch);
        field
    }

    fn advance_devices(&mut self, cycles: u32, dispatch: bool) {
        let start = self.drive.dma_address();
        let complete = self.drive.advance(cycles, &mut self.ram);
        let written = self.drive.dma_address().wrapping_sub(start);
        if written != 0 {
            self.device_wrote(start, written);
        }
        if complete {
            self.fetch_line.invalidate();
            self.holly.raise(1 << 14);
        }
        self.update_drive_irq();
        self.sound.advance_scheduled(cycles, dispatch, || {
            if self.cdda_pos == self.cdda.len() {
                self.drive.cdda_sector(&mut self.cdda);
                self.cdda_pos = 0;
            }
            let i = self.cdda_pos;
            self.cdda_pos += 2;
            [self.cdda[i], self.cdda[i + 1]]
        });
        self.sample_sound_irq();
        self.chip.advance(cycles);
        self.maple.advance_motor(cycles);
        self.advance_maple(cycles);
        self.holly.advance(cycles);
        let edges = self.pvr.advance_scheduled(cycles, dispatch, &mut self.vram);
        if edges & 16 != 0 {
            self.maple_vblank();
        }
        self.holly.raise(edges);
    }

    pub(crate) fn scanout(&self) -> crate::pvr::Scanout {
        self.pvr.scanout(&self.vram)
    }

    fn video_offset(&self, addr: u32) -> (usize, bool) {
        let banked = match addr >> 24 {
            0x11 => self.holly.reg(0x6884) != 0,
            0x13 => self.holly.reg(0x6888) != 0,
            _ => addr & 0x0100_0000 != 0,
        };
        let off = addr as usize & 0x7f_ffff;
        // The narrow bus selects a bank with bit 22; the wide bus stripes
        // consecutive longwords across banks instead.
        let index = if banked {
            ((off & 0x3f_fffc) << 1) | ((off >> 20) & 4) | (off & 3)
        } else {
            off
        };
        (index, banked)
    }

    // Physical transfers are at most one longword; DMA bypasses the CPU's
    // address translation, but not the device's own bus-width rules.
    fn load(&mut self, addr: u32, size: usize) -> u32 {
        let off = addr as usize;
        match addr >> 24 {
            0x0c..=0x0f => get(&self.ram, off & 0xff_ffff, size),
            0x04..=0x07 | 0x11 | 0x13 => {
                let index = self.video_offset(addr).0;
                self.pvr.land_at(index, &mut self.vram);
                get(&self.vram, index, size)
            }
            0x00 | 0x02 => match addr & 0xff_ffff {
                0..=0x1f_ffff if addr < 0x20_0000 => get(&self.boot, off, size),
                0x20_0000..=0x21_ffff if addr < 0x22_0000 => self.flash.read(off & 0x1ffff, size),
                0x5f7018 | 0x5f7080..=0x5f709f | 0x5f7404..=0x5f741b | 0x5f74f4..=0x5f74fb => {
                    let data = self.drive.read(addr, size);
                    self.update_drive_irq();
                    data
                }
                0x5f6800..=0x5f7cff => {
                    // ISTNRM summarizes ISTEXT in bit 30.
                    if matches!(addr & 0xffff, 0x6900 | 0x6904) {
                        self.update_sound_irq();
                    }
                    self.holly.read(addr & 0xffff)
                }
                0x5f8000..=0x5f9fff if size == 4 => self.pvr.read(addr),
                // The offline US modem exposes one ID byte per 32-bit slot:
                // country, then Rockwell 33.6k. Register accesses start at +0x400.
                0x600000..=0x6003ff => [2, 0x10][(off >> 2) & 1],
                0x700000..=0x707fff => self.sound.settle().read(addr, size),
                0x710000..=0x71000b => self.holly.read_rtc(addr & 15),
                0x800000..=0xffffff => get(&self.sound.settle().wave, off & 0x1f_ffff, size),
                _ => 0,
            },
            0x7c..=0x7f if self.mmu.ocr_enabled() => {
                get(&self.ocr, self.mmu.ocr_offset(addr), size)
            }
            0xe0..=0xe3 => get(&self.queues, off & 63, size),
            0xf0 | 0xf1 | 0xf4 | 0xf5 => self.caches.array(addr),
            0xf2 | 0xf3 | 0xf6 | 0xf7 => self.mmu.array(addr),
            0xff if addr < 0xff01_0000 => self.mmu.read(addr & 0xffff),
            0xff => self.chip.read(addr),
            _ => 0,
        }
    }

    fn store(&mut self, addr: u32, size: usize, value: u32) {
        let off = addr as usize;
        match addr >> 24 {
            0x0c..=0x0f => {
                let ram_off = off & 0xff_ffff;
                put(&mut self.ram, ram_off, size, value);
                if self.is_code_word(ram_off) {
                    self.fetch_line.invalidate();
                }
            }
            0x04..=0x07 | 0x11 | 0x13 => {
                let (index, banked) = self.video_offset(addr);
                self.pvr.land_at(index, &mut self.vram);
                if !banked || size > 1 {
                    if banked {
                        self.pvr.framebuffer_write(addr);
                    }
                    self.vram.put(index, size, value);
                }
            }
            0x00 | 0x02 => match addr & 0xff_ffff {
                0x20_0000..=0x21_ffff if addr < 0x22_0000 => {
                    self.flash.write(off & 0x1ffff, value as u8)
                }
                0x5f6c00..=0x5f6cff => self.write_maple(addr & 0xffff, value),
                0x5f7018 | 0x5f7080..=0x5f709f | 0x5f7404..=0x5f741b | 0x5f74f4..=0x5f74fb => {
                    self.drive.write(addr, size, value);
                    self.update_drive_irq();
                }
                0x5f6800..=0x5f7cff => self.write_system(addr & 0xffff, value),
                0x5f8000..=0x5f9fff if size == 4 => self.pvr.write(addr, value, &mut self.vram),
                0x700000..=0x707fff => {
                    self.sound.settle().write(addr, size, value);
                    self.update_sound_irq();
                }
                0x710000..=0x71000b => self.holly.write_rtc(addr & 15, value),
                0x800000..=0xffffff => {
                    put(&mut self.sound.settle().wave, off & 0x1f_ffff, size, value)
                }
                _ => (),
            },
            0x7c..=0x7f if self.mmu.ocr_enabled() => {
                put(&mut self.ocr, self.mmu.ocr_offset(addr), size, value)
            }
            0xe0..=0xe3 => put(&mut self.queues, off & 63, size, value),
            0xf2 | 0xf3 | 0xf6 | 0xf7 => self.mmu.write_array(addr, value),
            0xff if addr < 0xff01_0000 => {
                if addr == 0xff00_001c {
                    self.caches.invalidate(value);
                }
                if matches!(addr, 0xff00_0010 | 0xff00_001c) {
                    self.fetch_line.invalidate();
                } else {
                    self.fetch_line.clear_last();
                }
                // Games set QACR before most store queue bursts, so forget the
                // operand lines only when how they are found changes.
                let before = self.operand_control();
                self.mmu.write(addr & 0xffff, value);
                let invalidated = addr == 0xff00_001c && value & 8 != 0;
                if invalidated || self.operand_control() != before {
                    self.refresh_fast_ocache();
                }
            }
            0xff if addr >> 16 == 0xffa0 => self.write_dmac(addr & 0xffff, value),
            0xff => self.chip.write(addr, value),
            _ => (),
        }
    }

    // P1 and P2 bypass translation even with AT set. Ordinary P0 accesses
    // bypass it only with AT clear; leave on-chip RAM, queues, faults and
    // translated pages to the MMU, including all exception bookkeeping.
    #[inline]
    fn direct_mapping(&self, addr: u32) -> bool {
        match addr >> 29 {
            4 | 5 => self.mmu.privileged,
            0..=3 => addr < 0x7c00_0000 && self.mmu.read(0x10) & 1 == 0,
            _ => false,
        }
    }

    fn ram_opcode(&self, phys: u32) -> u16 {
        debug_assert_eq!(phys & 1, 0);
        let words = self.ram.as_chunks::<2>().0;
        u16::from_le_bytes(words[(phys as usize & 0xff_ffff) >> 1])
    }

    #[inline]
    fn map_data(&mut self, addr: u32, size: usize, access: Access) -> Result<(u32, u32), Fault> {
        if addr as usize & (size - 1) == 0 && self.direct_mapping(addr) {
            return Ok((addr & 0x1fff_ffff, 8));
        }
        self.mmu.translate(addr, size, access)
    }

    fn read(&mut self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let mapped = if access == Access::Read {
            self.map_data(addr, size, access)?
        } else {
            self.mmu.translate(addr, size, access)?
        };
        self.sync(mapped.0, None)?;
        Ok(self.read_mapped(addr, size, access, mapped))
    }
    fn read_mapped(
        &mut self,
        addr: u32,
        size: usize,
        access: Access,
        (phys, policy): (u32, u32),
    ) -> u32 {
        if let Some(index) = self.caches.index(self.mmu.ccr(), addr, policy, access) {
            let value = self.read_cached(index, phys, size);
            if access == Access::Read {
                self.remember_line(index, addr, false);
            }
            return value;
        }
        self.load(phys, size)
    }
    fn write(&mut self, addr: u32, size: usize, value: u32) -> Result<(), Fault> {
        let mapped = self.map_data(addr, size, Access::Write)?;
        self.sync(mapped.0, Some(value))?;
        self.write_mapped(addr, size, value, mapped)
    }
    fn write_mapped(
        &mut self,
        addr: u32,
        size: usize,
        value: u32,
        (phys, policy): (u32, u32),
    ) -> Result<(), Fault> {
        if matches!(phys >> 24, 0xf0 | 0xf1 | 0xf4 | 0xf5) {
            return self.write_cache_array(phys, value);
        }
        let ccr = self.mmu.ccr();
        if let Some(index) = self.caches.index(ccr, addr, policy, Access::Write) {
            let copy_back = policy & 1 == 0
                && if addr >> 29 == 4 {
                    ccr & 4 != 0
                } else {
                    ccr & 2 == 0
                };
            if copy_back {
                self.fill(index, phys);
                self.caches.write(index, phys, size, value, true);
                self.remember_line(index, addr, true);
                return Ok(());
            }
            if self.caches.hit(index, phys) {
                self.caches.write(index, phys, size, value, false);
            }
        }
        self.store(phys, size, value);
        Ok(())
    }
    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_read32(&self, addr: u32) -> Option<u32> {
        let line = self.fetch_line.operand_line(addr);
        let at = self.fetch_line.reads.find(line, addr, 4)?;
        let bytes = self.caches.data[line][at..at + 4].try_into();
        Some(u32::from_le_bytes(bytes.unwrap()))
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_write32(&mut self, addr: u32, value: u32) -> bool {
        let line = self.fetch_line.operand_line(addr);
        if let Some(at) = self.fetch_line.writes.find(line, addr, 4) {
            self.caches.data[line][at..at + 4].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        if addr >> 26 == 0x38 && addr & 3 == 0 && self.fetch_line.fast_ocache != 0 {
            let off = (addr & 63) as usize;
            self.queues[off..off + 4].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        false
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_read16(&self, addr: u32) -> Option<u16> {
        let line = self.fetch_line.operand_line(addr);
        let at = self.fetch_line.reads.find(line, addr, 2)?;
        let bytes = self.caches.data[line][at..at + 2].try_into();
        Some(u16::from_le_bytes(bytes.unwrap()))
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_write16(&mut self, addr: u32, value: u16) -> bool {
        let line = self.fetch_line.operand_line(addr);
        if let Some(at) = self.fetch_line.writes.find(line, addr, 2) {
            self.caches.data[line][at..at + 2].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        false
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_read8(&self, addr: u32) -> Option<u8> {
        let line = self.fetch_line.operand_line(addr);
        let at = self.fetch_line.reads.find(line, addr, 1)?;
        Some(self.caches.data[line][at])
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_write8(&mut self, addr: u32, value: u8) -> bool {
        let line = self.fetch_line.operand_line(addr);
        if let Some(at) = self.fetch_line.writes.find(line, addr, 1) {
            self.caches.data[line][at..at + 1].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        false
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_read64(&self, addr: u32) -> Option<u64> {
        let line = self.fetch_line.operand_line(addr);
        let at = self.fetch_line.reads.find(line, addr, 8)?;
        let bytes = self.caches.data[line][at..at + 8].try_into();
        Some(u64::from_le_bytes(bytes.unwrap()))
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn pref_fast(&mut self, addr: u32) -> Result<(), Fault> {
        if addr >> 26 == 0x38 {
            if self.fetch_line.fast_ocache != 0 {
                // MMU off & privileged: SQ destination comes from QACR0/QACR1!
                let qacr = if addr & 32 == 0 {
                    self.mmu.read(0x38)
                } else {
                    self.mmu.read(0x3c)
                };
                let dst = ((qacr & 0x1c) << 24) | (addr & 0x03ff_ffe0);
                self.sync_burst(dst, (addr & 32) as usize)?;
                if matches!(dst >> 24, 0x10 | 0x12) {
                    let i = (addr & 32) as usize;
                    self.holly
                        .raise(self.pvr.ta(dst, &self.queues[i..i + 32], &mut self.vram));
                    return Ok(());
                }
                for offset in (0..32).step_by(4) {
                    let word = get(&self.queues, ((addr & 32) + offset) as usize, 4);
                    self.store(dst + offset, 4, word);
                }
                return Ok(());
            }
            return self.cache(0x0083, addr);
        }
        self.prefetch(addr)
    }

    #[inline(always)]
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "used by threaded SH-4 fast paths")
    )]
    pub(crate) fn try_write64(&mut self, addr: u32, value: u64) -> bool {
        let line = self.fetch_line.operand_line(addr);
        if let Some(at) = self.fetch_line.writes.find(line, addr, 8) {
            self.caches.data[line][at..at + 8].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        if addr >> 26 == 0x38 && addr & 7 == 0 && self.fetch_line.fast_ocache != 0 {
            let off = (addr & 63) as usize;
            self.queues[off..off + 8].copy_from_slice(&value.to_le_bytes());
            return true;
        }
        false
    }
}

fn get(mem: &[u8], i: usize, size: usize) -> u32 {
    match size {
        1 => u32::from(mem[i]),
        2 => u32::from(u16::from_le_bytes([mem[i], mem[i + 1]])),
        _ => u32::from_le_bytes([mem[i], mem[i + 1], mem[i + 2], mem[i + 3]]),
    }
}
fn put(mem: &mut [u8], i: usize, size: usize, value: u32) {
    mem[i..i + size].copy_from_slice(&value.to_le_bytes()[..size]);
}

impl Bus for Board {
    fn read8(&mut self, addr: u32) -> Result<u8, Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusReads, 1);
        Ok(self.read(addr, 1, Access::Read)? as u8)
    }
    fn read16(&mut self, addr: u32) -> Result<u16, Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusReads, 1);
        Ok(self.read(addr, 2, Access::Read)? as u16)
    }
    fn read32(&mut self, addr: u32) -> Result<u32, Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusReads, 1);
        self.read(addr, 4, Access::Read)
    }
    // An SH-4 doubleword performs one translation, followed by two bus
    // beats. Check each beat against its own cache line and device bank.
    fn read64(&mut self, addr: u32) -> Result<u64, Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusReads, 1);
        let (phys, policy) = self.map_data(addr, 4, Access::Read)?;
        self.sync(phys, None)?;
        let lo = self.read_mapped(addr, 4, Access::Read, (phys, policy));
        let hi = self.read_mapped(
            addr.wrapping_add(4),
            4,
            Access::Read,
            (phys.wrapping_add(4), policy),
        );
        Ok(u64::from(lo) | (u64::from(hi) << 32))
    }
    fn write64(&mut self, addr: u32, value: u64) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, 1);
        let (phys, policy) = self.map_data(addr, 4, Access::Write)?;
        self.sync(phys, Some(value as u32))?;
        self.sync(phys.wrapping_add(4), Some((value >> 32) as u32))?;
        self.write_mapped(addr, 4, value as u32, (phys, policy))?;
        self.write_mapped(
            addr.wrapping_add(4),
            4,
            (value >> 32) as u32,
            (phys.wrapping_add(4), policy),
        )
    }
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, 1);
        self.write(addr, 1, value.into())
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, 1);
        self.write(addr, 2, value.into())
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, 1);
        self.write(addr, 4, value)
    }
    fn peek_code(&self, addr: u32) -> Option<u16> {
        // Never speculate through an MMIO read or a TLB walk.
        let phys = addr & 0x1fff_ffff;
        if phys & 0x1c00_0001 != 0x0c00_0000
            || phys >> 16 == 0x0c00 // boot RAM isn't write-protected
            || self.mmu.read(0x10) & 1 != 0
            || addr >> 29 >= 6
        {
            return None;
        }
        if let Some(index) = self.caches.index(self.mmu.ccr(), addr, 8, Access::Fetch)
            && self.caches.hit(index, phys)
        {
            return Some(self.caches.read(index, phys, 2) as u16);
        }
        Some(self.ram_opcode(phys))
    }
    #[inline(always)]
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        if let Some(op) = self.fetch_line.get(addr) {
            return Ok(op);
        }
        // Before the instruction cache is enabled, privileged P1 RAM
        // fetches need neither translation nor a line lookup.
        if addr & 0xfc00_0001 == 0x8c00_0000 && self.mmu.privileged && self.mmu.ccr() & 0x100 == 0 {
            return Ok(self.ram_opcode(addr));
        }
        self.fetch_miss(addr)
    }
    fn bios(&mut self, cpu: &mut crate::sh4::Cpu) -> Result<(), Fault> {
        self.dispatch_bios(cpu)
    }
    fn gd_start(&mut self, value: u32) -> Result<(), Fault> {
        self.drive.latch_start(value);
        Ok(())
    }
    fn status(&mut self, sr: u32) {
        let priv_now = sr & (1 << 30) != 0;
        if priv_now != self.mmu.privileged {
            self.fetch_line.invalidate();
            self.mmu.privileged = priv_now;
            self.refresh_fast_ocache();
        } else {
            self.fetch_line.clear_last();
        }
    }
    fn event(&mut self, offset: u32, value: u32) {
        self.mmu.write(offset, value);
    }
    fn interrupt(&self) -> Option<(u8, u32)> {
        self.chip.interrupt(self.holly.interrupt())
    }
    fn cache(&mut self, op: u16, addr: u32) -> Result<(), Fault> {
        match op & 0xf0ff {
            0x38 if op == 0x38 => self.mmu.ldtlb()?,
            0x83 if addr >> 26 == 0x38 => {
                let (dst, _) = self.mmu.translate(addr & !31, 4, Access::Flush)?;
                self.sync_burst(dst, (addr & 32) as usize)?;
                if matches!(dst >> 24, 0x10 | 0x12) {
                    let i = (addr & 32) as usize;
                    self.holly
                        .raise(self.pvr.ta(dst, &self.queues[i..i + 32], &mut self.vram));
                    return Ok(());
                }
                for offset in (0..32).step_by(4) {
                    let word = get(&self.queues, ((addr & 32) + offset) as usize, 4);
                    self.store(dst + offset, 4, word);
                }
            }
            0x83 => self.prefetch(addr)?,
            0x93 | 0xa3 | 0xb3 => self.maintain(op as u8, addr)?,
            _ => return Err(Fault::Illegal),
        }
        Ok(())
    }
}

#[cfg(test)]
mod mapping_tests {
    use super::*;

    #[test]
    fn direct_data_translation_matches_mmu_on_segment_and_alignment_boundaries() {
        let mut board = Board::default();
        for privileged in [true, false] {
            board.mmu.privileged = privileged;
            for at in [0, 1] {
                board.mmu.write(0x10, at);
                for area in 0..8 {
                    for offset in [0, 1, 2, 0x0c00_0000, 0x1bff_fffc, 0x1c00_0000, 0x1fff_fffc] {
                        let addr = area << 29 | offset;
                        for size in [1, 2, 4] {
                            for access in [Access::Read, Access::Write] {
                                let mut reference = board.mmu.clone();
                                assert_eq!(
                                    board.map_data(addr, size, access),
                                    reference.translate(addr, size, access)
                                );
                                for reg in [0, 12, 16] {
                                    assert_eq!(board.mmu.read(reg), reference.read(reg));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
