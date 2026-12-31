//! Dreamcast motherboard, in SH-4 clock cycles. Source-guided Rust port from
//! Flycast 6c97987589022eb883dcdc02c02ed69f1c44d247 (flyinghead and contributors,
//! derived from Reicast, GPL v2; see PLAN.md). Sources under core/hw:
//! sh4/{sh4_mem,sh4_mmr,sh4_interrupts,storeq}.cpp and sh4/modules/{bsc,ccn,
//! dmac,intc,mmu,rtc,serial,tmu}.cpp, holly/{sb,sb_mem,holly_intc}.cpp,
//! pvr/{pvr_mem,pvr_regs,pvr_sb_regs,spg,ta}.cpp, aica/aica_if.cpp and
//! flashrom/flashrom.{h,cpp}, including corresponding register declarations.
//! storeq.cpp and flashrom.{h,cpp} carry Flycast GPL-2.0-or-later notices.

pub(crate) mod ahead;
mod compiled;
#[cfg(test)]
mod differential;
mod dma;
mod firmware;
mod flash;
mod holly;
mod maple_bus;
mod mmu;
mod modem;
mod onchip;
mod poll;
mod ram;
mod slots;
#[cfg(test)]
mod tests;
mod windows_ce;

use crate::sh4::{Bus, Fault};
pub(crate) use compiled::Horizon;
use flash::Flash;
use holly::Holly;
pub(crate) use mmu::Access;
use mmu::Mmu;
use onchip::OnChip;
use ram::RAM_AREA;

const CLOCK: u32 = 200_000_000;
const MIB: usize = 1 << 20;

#[derive(Clone)]
pub(crate) struct Board {
    boot: Box<[u8]>,
    firmware: Option<firmware::Firmware>,
    flash: Flash,
    ram: Box<[u8; ram::RAM_SIZE]>,
    vram: crate::pvr::Vram,
    pub(crate) sound: crate::sound::Deferred,
    cdda: [i16; 1176],
    cdda_pos: usize,
    queues: [u8; 64],
    ocr: Box<[u8]>,
    code: ram::CodeMap,
    // All zero, except between loading an older state and draining it.
    caches: Box<[ram::CacheLine]>,
    mmu: Mmu,
    slots: slots::Slots,
    /// While the BIOS runs, what the kernel of Windows CE keeps in R4 of the
    /// other bank.
    walks_for: Option<u32>,
    /// What table walks for the BIOS cost. Never kept between instructions.
    walks: u32,
    chip: OnChip,
    holly: Holly,
    pub(crate) pvr: crate::pvr::Pvr,
    pub(crate) drive: crate::gdrom::Drive,
    pub(crate) maple: crate::maple::Maple,
    maple_delay: u32,
    maple_wait: bool,
    modem: modem::Modem,
    /// The cycles that the devices have seen since power-on.
    clock: u64,
    // The CPU has passed deadlines that the devices have not.
    ahead: bool,
    timer: ahead::Timer,
}

crate::snapshot::record!(Board {firmware,flash,ram,vram,sound,cdda,cdda_pos,queues,ocr,code,caches,mmu,slots,chip,holly,pvr,drive,maple,maple_delay,maple_wait,modem,clock}
 skip {boot,ahead,timer,walks_for,walks}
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
            code: ram::CodeMap::default(),
            firmware: None,
            flash: Flash::default(),
            ram: vec![0; ram::RAM_SIZE].try_into().unwrap(),
            vram: Default::default(),
            sound: crate::sound::Deferred::default(),
            cdda: [0; 1176],
            cdda_pos: 1176,
            queues: [0; 64],
            ocr: vec![0; 8192].into_boxed_slice(),
            caches: vec![ram::CacheLine::default(); ram::CACHE_LINES].into_boxed_slice(),
            mmu: Mmu::default(),
            slots: slots::Slots::default(),
            walks_for: None,
            walks: 0,
            chip: OnChip::default(),
            holly: Holly::default(),
            pvr: crate::pvr::Pvr::default(),
            drive: crate::gdrom::Drive::default(),
            maple: crate::maple::Maple::default(),
            maple_delay: 0,
            maple_wait: false,
            modem: modem::Modem::default(),
            clock: 0,
            ahead: false,
            timer: ahead::Timer::default(),
        }
    }

    pub(crate) fn ram(&self) -> &[u8] {
        &self.ram[..]
    }
    pub(crate) fn vram(&self) -> &[u8] {
        &self.vram
    }
    #[cfg(test)]
    pub(crate) fn kept(&self) -> Vec<[u8; 32]> {
        self.pvr.kept()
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
        self.drive.begin_field();
        self.pvr.begin_field();
        self.sound.begin_field(self.pvr.cycles_to_field_end());
    }

    /// Leave every worker at rest.
    pub(crate) fn end_field(&mut self) {
        self.drive.end_field();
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
        self.holly
            .set(0x6904, external | (u32::from(self.sound.irq()) << 1));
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

    #[cfg(test)]
    pub(crate) fn drive_dma_active(&self) -> bool {
        self.drive.dma_active()
    }

    /// Whether a device is due before the end of a slice. As in Flycast's
    /// UpdateSystem_INTC and sh4_sched_tick, those due just at the end only get
    /// their turn if so, and otherwise wait for the next slice.
    pub(crate) fn dispatches(&self, cycles: u32) -> bool {
        self.sound.cycles_to_sample() < cycles
            || self.pvr.cycles_to_callback() < cycles
            || self.cycles_to_maple() < cycles
            || self.holly.cycles_to_sound_end() < cycles
            || self.modem.cycles_to_callback() < cycles
            || self.chip.cycles_to_timer() < cycles
            || self.cycles_to_bios() < cycles
    }

    /// The CPU has issued so many cycles beyond the deadline of the next
    /// update. In Flycast only the timers know.
    pub(crate) fn set_overshoot(&mut self, cycles: u32) {
        self.chip.set_late(cycles);
    }

    pub(crate) fn advance_slice(&mut self, cycles: u32) -> bool {
        let dispatch = self.dispatches(cycles);
        let field = dispatch && self.pvr.cycles_to_field_end() <= cycles;
        self.advance_devices(cycles, dispatch);
        field
    }

    fn advance_devices(&mut self, cycles: u32, dispatch: bool) {
        self.clock = self.clock.wrapping_add(cycles.into());
        let start = self.drive.dma_address();
        let complete = self.drive.advance(cycles, &mut self.ram[..]);
        let written = self.drive.dma_address().wrapping_sub(start);
        if written != 0 {
            self.code.device_wrote(start, written);
        }
        if complete {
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
        self.chip.advance(cycles, dispatch);
        self.maple.advance_motor(cycles);
        self.advance_maple(cycles, dispatch);
        self.modem.advance(cycles, dispatch, self.clock);
        self.update_modem_irq();
        self.holly.advance(cycles, dispatch);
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

    /// Store where `video_offset` says, after `Pvr::land_at`.
    #[inline(always)]
    fn store_video(&mut self, addr: u32, place: (usize, bool), size: usize, value: u32) {
        let (index, banked) = place;
        // The narrow bus takes no single bytes.
        if banked && size == 1 {
            return;
        }
        if banked {
            self.pvr.framebuffer_write(addr);
        }
        self.vram.put(index, size, value);
    }

    // Physical transfers are at most one longword; DMA bypasses the CPU's
    // address translation, but not the device's own bus-width rules.
    fn load(&mut self, addr: u32, size: usize) -> u32 {
        let off = addr as usize;
        match addr >> 24 {
            0x0c..=0x0f => get(&self.ram[..], off & 0xff_ffff, size),
            0x04..=0x07 | 0x11 | 0x13 => {
                let index = self.video_offset(addr).0;
                self.pvr.land_at(index, &mut self.vram);
                self.vram.get(index, size)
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
                0x600000..=0x6007ff => self.modem.read(addr),
                0x700000..=0x707fff => self.sound.settle().read(addr, size),
                0x710000..=0x71000b => self.holly.read_rtc(addr & 15),
                0x800000..=0xffffff => get(&self.sound.settle().wave, off & 0x1f_ffff, size),
                _ => 0,
            },
            0x7c..=0x7f if self.mmu.ocr_enabled() => {
                get(&self.ocr, self.mmu.ocr_offset(addr), size)
            }
            0xe0..=0xe3 => get(&self.queues, off & 63, size),
            0xf2 | 0xf3 | 0xf6 | 0xf7 => self.mmu.array(addr),
            0xff if addr < 0xff01_0000 => self.mmu.read(addr & 0xffff),
            0xff => self.chip.read(addr),
            _ => 0,
        }
    }

    fn store(&mut self, addr: u32, size: usize, value: u32) {
        let off = addr as usize;
        match addr >> 24 {
            0x0c..=0x0f => self.store_ram(addr, size, value),
            0x04..=0x07 | 0x11 | 0x13 => {
                let place = self.video_offset(addr);
                self.pvr.land_at(place.0, &mut self.vram);
                self.store_video(addr, place, size, value);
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
                0x600000..=0x6007ff => {
                    self.modem.write(addr, value);
                    self.update_modem_irq();
                }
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
            0xf2 | 0xf3 | 0xf6 | 0xf7 => self.map_with(|mmu| mmu.write_array(addr, value)),
            0xff if addr < 0xff01_0000 => {
                let translating = self.mmu.translating();
                self.mmu.write(addr & 0xffff, value);
                if self.mmu.translating() != translating {
                    if !translating && self.runs_windows_ce() {
                        self.mmu.set_mapped();
                    }
                    self.code.invalidate();
                    self.refresh_direct_ram();
                }
            }
            0xff if addr >> 16 == 0xffa0 => self.write_dmac(addr & 0xffff, value),
            0xff => self.chip.write(addr, value),
            _ => (),
        }
    }

    /// Change what is mapped. With the first ordinary page, decoded code costs
    /// something else.
    fn map_with<T>(&mut self, change: impl FnOnce(&mut Mmu) -> T) -> T {
        let mapped = self.mmu.mapped();
        let result = change(&mut self.mmu);
        if self.mmu.mapped() != mapped {
            self.code.invalidate();
        }
        result
    }

    /// Store longwords from an aligned physical address on.
    fn store_all(&mut self, addr: u32, bytes: &[u8]) {
        let len = bytes.len();
        match addr >> 24 {
            0x0c..=0x0f => return self.store_ram_all(addr, bytes),
            0x04..=0x07 | 0x11 | 0x13 if !self.vram.is_awaiting() => {
                let (index, banked) = self.video_offset(addr);
                if !banked && index + len <= 0x80_0000 {
                    let memory = self.vram.written(index, len);
                    memory[index..index + len].copy_from_slice(bytes);
                    return;
                }
            }
            0x00 | 0x02 if addr & 0x80_0000 != 0 => {
                let wave = &mut self.sound.settle().wave;
                let at = addr as usize & 0x1f_ffff;
                if let Some(memory) = wave.get_mut(at..at + len) {
                    memory.copy_from_slice(bytes);
                    return;
                }
            }
            _ => {}
        }
        for (to, word) in (addr..).step_by(4).zip(bytes.as_chunks().0) {
            self.store(to, 4, u32::from_le_bytes(*word));
        }
    }

    // P1 and P2 bypass translation even with AT set. Ordinary P0 accesses
    // bypass it only with AT clear; leave on-chip RAM, queues, faults and
    // translated pages to the MMU, including all exception bookkeeping.
    #[inline]
    fn direct_mapping(&self, addr: u32) -> bool {
        match addr >> 29 {
            4 | 5 => self.mmu.privileged,
            0..=3 => addr < 0x7c00_0000 && !self.mmu.translating(),
            _ => false,
        }
    }

    /// Where code at an address is, if a fetch there would find it.
    fn code_phys(&self, addr: u32) -> Option<u32> {
        if self.direct_mapping(addr) {
            Some(addr & 0x1fff_ffff)
        } else {
            self.mmu.code_page(addr)
        }
    }

    #[inline]
    fn map_data(&mut self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        if addr as usize & (size - 1) == 0 && self.direct_mapping(addr) {
            return Ok(addr & 0x1fff_ffff);
        }
        self.translate_or_walk(addr, size, access)
    }

    /// Translate an address. The BIOS and decoded blocks go on after a miss that
    /// the guest's tables resolve: they could not start again.
    fn translate_or_walk(&mut self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let found = self.mmu.translate(addr, size, access);
        if let (Err(Fault::TlbRead | Fault::TlbWrite), Some(thread)) = (&found, self.walks_for)
            && self.resolve_miss(thread).is_some()
        {
            self.walks += crate::sh4::TABLE_WALK;
            return self.mmu.translate(addr, size, access);
        }
        found
    }

    fn read(&mut self, addr: u32, size: usize, access: Access) -> Result<u32, Fault> {
        let phys = if access == Access::Read {
            self.map_data(addr, size, access)?
        } else {
            self.mmu.translate(addr, size, access)?
        };
        if onchip::is_count(phys) {
            return self.read_count(phys);
        }
        self.sync(phys, None)?;
        Ok(self.load(phys, size))
    }
    fn write(&mut self, addr: u32, size: usize, value: u32) -> Result<(), Fault> {
        let phys = self.map_data(addr, size, Access::Write)?;
        self.sync(phys, Some(value))?;
        if phys >> 16 == 0xffd8 {
            self.sync_timers(phys, value)?;
        }
        self.store(phys, size, value);
        Ok(())
    }

    /// Send the store queue that `dst` selects there.
    #[inline]
    fn flush_queue(&mut self, dst: u32) -> Result<(), Fault> {
        let queue = (dst & 32) as usize;
        self.sync_burst(dst, queue)?;
        if matches!(dst >> 24, 0x10 | 0x12) {
            let burst = &self.queues[queue..queue + 32];
            self.holly.raise(self.pvr.ta(dst, burst, &mut self.vram));
            return Ok(());
        }
        if dst >> 26 == RAM_AREA >> 26 {
            self.store_burst(dst, queue);
            return Ok(());
        }
        for offset in (0..32).step_by(4) {
            let word = get(&self.queues, queue + offset as usize, 4);
            self.store(dst + offset, 4, word);
        }
        Ok(())
    }
}

#[inline(always)]
pub(crate) fn get(mem: &[u8], i: usize, size: usize) -> u32 {
    match size {
        1 => u32::from(mem[i]),
        2 => u32::from(u16::from_le_bytes([mem[i], mem[i + 1]])),
        _ => u32::from_le_bytes([mem[i], mem[i + 1], mem[i + 2], mem[i + 3]]),
    }
}
#[inline(always)]
pub(crate) fn put(mem: &mut [u8], i: usize, size: usize, value: u32) {
    // A copy of a length that is not known takes a call.
    let bytes = value.to_le_bytes();
    match size {
        1 => mem[i] = bytes[0],
        2 => mem[i..i + 2].copy_from_slice(&bytes[..2]),
        _ => mem[i..i + 4].copy_from_slice(&bytes),
    }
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
    // beats. Check each beat against its own device bank.
    fn read64(&mut self, addr: u32) -> Result<u64, Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusReads, 1);
        let phys = self.map_data(addr, 4, Access::Read)?;
        self.sync(phys, None)?;
        let lo = self.load(phys, 4);
        let hi = self.load(phys.wrapping_add(4), 4);
        Ok(u64::from(lo) | (u64::from(hi) << 32))
    }
    fn write64(&mut self, addr: u32, value: u64) -> Result<(), Fault> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, 1);
        let phys = self.map_data(addr, 4, Access::Write)?;
        self.sync(phys, Some(value as u32))?;
        self.sync(phys.wrapping_add(4), Some((value >> 32) as u32))?;
        self.store(phys, 4, value as u32);
        self.store(phys.wrapping_add(4), 4, (value >> 32) as u32);
        Ok(())
    }
    fn write_all(&mut self, addr: u32, bytes: &[u8]) -> Result<(), Fault> {
        let len = bytes.len() as u32;
        let is_ram = |at: u32| self.direct_mapping(at) && at << 3 >> 29 == 3;
        let last = addr.wrapping_add(len.saturating_sub(1));
        if len == 0 || len > 1 << 24 || !is_ram(addr) || !is_ram(last) {
            return crate::sh4::write_each(self, addr, bytes);
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::BusWrites, u64::from(len / 4));
        self.store_ram_all(addr & 0x1fff_ffff, bytes);
        Ok(())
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
    #[inline(always)]
    fn mapped(&self) -> bool {
        self.mmu.mapped()
    }
    fn peek_code(&self, addr: u32) -> Option<u16> {
        // Never speculate through an MMIO read, nor leave a trace in the TLB.
        let phys = self.code_phys(addr)?;
        if phys & 0x1c00_0001 != 0x0c00_0000
            || phys >> 16 == 0x0c00 // boot RAM isn't write-protected
            || self.is_rewritten(phys)
        {
            return None;
        }
        Some(self.ram_opcode(phys))
    }
    fn code_word(&self, addr: u32) -> Option<u16> {
        let phys = self.code_phys(addr)?;
        (phys & 0x1c00_0001 == RAM_AREA).then(|| self.ram_opcode(phys))
    }
    fn resolve_miss(&mut self, thread: u32) -> Option<u32> {
        if !self.mmu.mapped() {
            return None;
        }
        let addr = self.mmu.missed();
        let data = self.windows_ce_page(addr, thread)?;
        self.mmu.fill_missed(data);
        Some(addr)
    }
    fn take_walks(&mut self) -> u32 {
        std::mem::take(&mut self.walks)
    }
    fn compiled_slot(&self) -> Option<u16> {
        self.slot()
    }
    fn find_code(&mut self, pc: u32) -> Result<(), Fault> {
        let phys = match self.mmu.in_last_page(pc) {
            Some(phys) if pc & 1 == 0 => phys,
            _ => self.mmu.translate(pc, 2, Access::Fetch)?,
        };
        self.find_slot(pc, phys)
    }
    fn windows_ce_call(&mut self, call: u32, args: [u32; 2], thread: u32) -> (Option<u32>, u32) {
        self.answer_windows_ce(call, args, thread)
    }
    fn starts_block(&mut self, pc: u32) {
        self.note_block(pc);
    }
    #[inline(always)]
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        if self.direct_ram(addr, 2).is_some() {
            return Ok(self.ram_opcode(addr));
        }
        // Flycast has fetched all of a block that it runs. Only looking for the
        // block counts as finding its page.
        if self.mmu.mapped()
            && let Some(phys) = self.code_ram_phys(addr)
        {
            return Ok(self.ram_opcode(phys));
        }
        Ok(self.read(addr, 2, Access::Fetch)? as u16)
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
            self.mmu.privileged = priv_now;
            self.refresh_direct_ram();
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
            0x38 if op == 0x38 => self.map_with(Mmu::ldtlb)?,
            0x83 if addr >> 26 == 0x38 => {
                let dst = self.translate_or_walk(addr & !31, 4, Access::Flush)?;
                self.flush_queue(dst)?;
            }
            // Fetching a line has no effect without a cache. Maintaining one
            // still checks its address, as hardware does and Flycast does not.
            // With pages in use, that could cost a walk through the tables.
            0x83 => (),
            0x93 | 0xa3 | 0xb3 if self.mmu.mapped() => (),
            0x93 | 0xa3 | 0xb3 => _ = self.mmu.translate(addr, 1, Access::Write)?,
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
