//! Holly side of Flycast 6c97987 core/hw/maple/maple_if.cpp (non-strict mode).
use super::Board;

// The Dreamcast RTC epoch is 1950-01-01. Its u32 range ends before 2100,
// so every fourth year in the representable interval is a leap year.
fn calendar(seconds: u32) -> [u8; 8] {
    let mut days = seconds / 86_400;
    let mut year = 1950 + (days / 1461) * 4;
    days %= 1461;
    loop {
        let length = 365 + u32::from(year.is_multiple_of(4));
        if days < length {
            break;
        }
        days -= length;
        year += 1;
    }
    let feb = 28 + u32::from(year.is_multiple_of(4));
    let mut month = 1;
    for length in [31, feb, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    [
        year as u8,
        (year >> 8) as u8,
        month,
        days as u8 + 1,
        (seconds / 3600 % 24) as u8,
        (seconds / 60 % 60) as u8,
        (seconds % 60) as u8,
        0,
    ]
}

#[test]
fn leap_day_rollover_uses_guest_seconds() {
    let last = (365 * 50 + 12 + 60) * 86400 - 1;
    assert_eq!(calendar(last), [208, 7, 2, 29, 23, 59, 59, 0]);
    assert_eq!(calendar(last + 1), [208, 7, 3, 1, 0, 0, 0, 0]);
}

impl Board {
    pub(super) fn write_maple(&mut self, addr: u32, value: u32) {
        match addr {
            0x6c04 => self.holly.set(addr, value & 0x1fff_ffe0),
            0x6c10 | 0x6c14 | 0x6ce8 => self.holly.set(addr, value & 1),
            0x6c18 if value & 1 != 0 && self.holly.reg(0x6c14) != 0 => self.start_maple(),
            0x6c80 => self.holly.set(addr, value & 0xffff130f),
            0x6c88 if value & 1 != 0 => self.maple_wait = false,
            _ => (),
        }
    }

    pub(super) fn maple_vblank(&mut self) {
        if self.holly.reg(0x6c14) == 0 {
            return;
        }
        if self.holly.reg(0x6c10) == 0 {
            self.maple_wait = false;
        } else if !self.maple_wait {
            self.start_maple();
            self.maple_wait = self.holly.reg(0x6c80) & 0x1000 != 0;
        }
    }

    fn start_maple(&mut self) {
        let addr = self.holly.reg(0x6c04);
        let swap = self.holly.reg(0x6ce8) == 0;
        let seconds = self.holly.read_rtc(0) << 16 | self.holly.read_rtc(4);
        self.maple.set_clock(calendar(seconds));
        let delay = self.maple.start_dma(&self.ram[..], addr, swap);
        self.holly.set(0x6c18, u32::from(delay.is_some()));
        self.maple_delay = delay.unwrap_or_default();
    }

    pub(super) fn cycles_to_maple(&self) -> u32 {
        if self.holly.reg(0x6c18) == 0 {
            u32::MAX
        } else {
            self.maple_delay
        }
    }

    pub(super) fn advance_maple(&mut self, cycles: u32) {
        if self.holly.reg(0x6c18) == 0 {
            return;
        }
        self.maple_delay = self.maple_delay.saturating_sub(cycles);
        if self.maple_delay != 0 {
            return;
        }
        self.holly.set(0x6c18, 0);
        if self.holly.reg(0x6c14) == 0 {
            self.maple.abort_dma();
            return;
        }
        if self
            .maple
            .replies()
            .any(|(addr, len)| self.code.covers(addr, len))
        {
            self.code.invalidate();
        }
        if self.maple.finish_dma(&mut self.ram[..]) {
            self.holly.set(0x6908, self.holly.reg(0x6908) | 1 << 9);
        }
        self.holly.raise(1 << 12);
    }
}
