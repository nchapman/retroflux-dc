//! System bus, interrupt masks and AICA timebase.
use super::CLOCK;

#[derive(Clone)]
pub(super) struct Holly {
    regs: Box<[u32]>,
    seconds: u32,
    rtc_phase: u32,
    rtc_enabled: bool,
    /// One more than the cycles until sound DMA ends, or zero without any.
    pub(super) sound_delay: u32,
    sound_poll: bool,
}

crate::snapshot::record!(Holly {regs,seconds,rtc_phase,rtc_enabled,sound_delay,sound_poll}
 check |h| h.rtc_phase<CLOCK && h.valid_dma() => crate::snapshot::invalid("RTC phase or DMA registers"));

impl Default for Holly {
    fn default() -> Self {
        let mut h = Self {
            regs: vec![0; (0x8000 - 0x6800) / 4].into_boxed_slice(),
            seconds: 0,
            rtc_phase: 0,
            rtc_enabled: false,
            sound_delay: 0,
            sound_poll: false,
        };
        for (addr, value) in [
            (0x6880, 8),
            (0x689c, 11),
            (0x6c80, 0x3a980000),
            (0x6ce8, 1),
            (0x74b0, 1),
            (0x7880, 0x12),
        ] {
            h.set(addr, value);
        }

        h
    }
}

impl Holly {
    // Restores bypass MMIO masks. Preserve packet alignment and bounded DMA
    // lengths before any address arithmetic or direct RAM slice access.
    fn valid_dma(&self) -> bool {
        [0x6800, 0x6810, 0x6814, 0x7800, 0x7804, 0x7c00, 0x7c04]
            .into_iter()
            .all(|reg| {
                self.reg(reg) & !0x1fff_ffe0 == 0
                    || (reg == 0x6800 && self.reg(reg) & !0x1fff_ffe0 == 0xa000_0000)
            })
            && self.reg(0x6804) & !0xff_ffe0 == 0
            && self.reg(0x7c08) & !0xff_ffe0 == 0
            && self.reg(0x7808) & !0x81ff_ffe0 == 0
            && self.reg(0x6884) <= 1
            && self.reg(0x6888) <= 1
    }

    pub(super) fn reg(&self, addr: u32) -> u32 {
        self.regs[((addr - 0x6800) / 4) as usize]
    }
    pub(super) fn set(&mut self, addr: u32, value: u32) {
        self.regs[((addr - 0x6800) / 4) as usize] = value;
    }
    pub(super) fn read(&mut self, addr: u32) -> u32 {
        // ADST reports busy on the first poll with an unacknowledged
        // completion. The next poll exposes the underlying start latch.
        if addr == 0x7818 {
            self.sound_poll = !self.sound_poll && self.reg(0x6900) & (1 << 15) != 0;
            if self.sound_poll {
                return 1;
            }
        }
        self.look(addr)
    }
    /// What `read` returns where that changes nothing.
    pub(super) fn look(&self, addr: u32) -> u32 {
        if addr == 0x6900 {
            self.reg(addr)
                | (u32::from(self.reg(0x6904) != 0) << 30)
                | (u32::from(self.reg(0x6908) != 0) << 31)
        } else {
            self.reg(addr)
        }
    }
    pub(super) fn raise(&mut self, bits: u32) {
        self.set(0x6900, self.reg(0x6900) | bits);
    }
    pub(super) fn sound_irq_enabled(&self) -> bool {
        (self.reg(0x6914) | self.reg(0x6924) | self.reg(0x6934)) & 2 != 0
    }
    pub(super) fn interrupt(&self) -> Option<(u8, u32)> {
        let normal = self.reg(0x6900);
        let external = self.reg(0x6904);
        let errors = self.reg(0x6908);
        if normal | external | errors == 0 {
            return None;
        }
        for (base, level, event) in [(0x6930, 6, 0x320), (0x6920, 4, 0x360), (0x6910, 2, 0x3a0)] {
            if normal & self.reg(base) != 0
                || external & self.reg(base + 4) != 0
                || errors & self.reg(base + 8) != 0
            {
                return Some((level, event));
            }
        }
        None
    }
    pub(super) fn read_rtc(&self, offset: u32) -> u32 {
        match offset {
            0 => self.seconds >> 16,
            4 => self.seconds & 65535,
            _ => 0,
        }
    }
    pub(super) fn write_rtc(&mut self, offset: u32, value: u32) {
        match offset {
            8 => self.rtc_enabled = value & 1 != 0,
            4 if self.rtc_enabled => self.seconds = (self.seconds & 0xffff0000) | (value & 65535),
            0 if self.rtc_enabled => {
                self.seconds = (self.seconds & 65535) | (value << 16);
                self.rtc_enabled = false;
            }
            _ => (),
        }
    }
    pub(super) fn cycles_to_sound_end(&self) -> u32 {
        self.sound_delay.checked_sub(1).unwrap_or(u32::MAX)
    }
    pub(super) fn advance(&mut self, cycles: u32, dispatch: bool) {
        let left = self.cycles_to_sound_end();
        if left < cycles || left == cycles && dispatch {
            self.sound_delay = 0;
            self.finish_sound();
        } else if self.sound_delay != 0 {
            self.sound_delay -= cycles;
        }
        let elapsed = u64::from(self.rtc_phase) + u64::from(cycles);
        if elapsed >= u64::from(CLOCK) {
            self.seconds = self
                .seconds
                .wrapping_add((elapsed / u64::from(CLOCK)) as u32);
            self.rtc_phase = (elapsed % u64::from(CLOCK)) as u32;
        } else {
            self.rtc_phase = elapsed as u32;
        }
    }
}
