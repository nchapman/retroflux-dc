//! What Flycast 6c97987 does for guests that run Windows CE:
//! core/hw/sh4/modules/wince.h, Copyright 2019 flyinghead, GPL-2.0-or-later,
//! and core/hw/sh4/dyna/blockmanager.cpp, flyinghead and contributors.
use super::ram::{self, RAM_AREA};
use super::{Board, CLOCK, get};

impl Board {
    /// Whether the kernel of Windows CE is in RAM, where Flycast looks for it.
    pub(super) fn runs_windows_ce(&self) -> bool {
        let name = "SH-4 Kernel".encode_utf16().flat_map(u16::to_le_bytes);
        [0x1_10a8, 0x1_1118]
            .into_iter()
            .any(|at| self.ram[at..].iter().copied().take(22).eq(name.clone()))
    }

    /// What the tables of Windows CE have for a page, in the format of PTEL.
    pub(super) fn windows_ce_page(&self, addr: u32, thread: u32) -> Option<u32> {
        if addr >> 26 == 0x38 {
            // Store queues, by the megabyte.
            return Some(0x0e00_01f4 + (addr & 0x03f0_0000));
        }
        if addr >> 31 != 0 {
            return None;
        }
        let long = |at: u32| get(&self.ram[..], at as usize & (ram::RAM_SIZE - 4), 4);
        let section = long(self.mmu.read(8).wrapping_add(addr >> 25 << 2));
        let block = long(section.wrapping_add((addr >> 16 & 0x1ff) << 2));
        if block >> 31 == 0 || long(thread.wrapping_add(0x14)) == long(block) {
            return None;
        }
        let entry = long(block.wrapping_add(12 + (addr >> 10 & 0x3c)));
        entry.checked_sub(1)
    }

    /// Where RAM is mapped, and what it costs to find that out. Nothing is
    /// raised if it is not.
    fn look_up_ram(&mut self, addr: u32, thread: u32) -> (Option<u32>, u32) {
        let mut cost = 0;
        let mut phys = self.mmu.find(addr);
        if phys.is_none()
            && let Some(data) = self.windows_ce_page(addr, thread)
        {
            self.mmu.fill(addr, data);
            cost = crate::sh4::TABLE_WALK;
            phys = self.mmu.find(addr);
        }
        (phys.filter(|phys| phys >> 26 == RAM_AREA >> 26), cost)
    }

    /// The system calls that Flycast answers itself: two for the time, and the
    /// one that looks up a function, for one that authenticates a modem.
    /// Returns the result, if it did, and what that cost.
    pub(super) fn answer_windows_ce(
        &mut self,
        call: u32,
        args: [u32; 2],
        thread: u32,
    ) -> (Option<u32>, u32) {
        const QUICK: u32 = 100;
        const STAND_IN: u32 = 0xffff_0001;
        let (result, cost) = match call {
            // GetTickCount
            0xffff_fde7 => {
                let time = self.clock.wrapping_mul(1000) / u64::from(CLOCK);
                (time as u32, QUICK)
            }
            // QueryPerformanceCounter
            0xffff_fd05 => {
                let to = args[0];
                let (phys, cost) = match to >> 29 {
                    4 | 5 => (Some(to & 0x1fff_ffff), 0),
                    _ if to & 3 != 0 => (None, 0),
                    _ => self.look_up_ram(to, thread),
                };
                let phys = phys.filter(|phys| phys >> 26 == RAM_AREA >> 26);
                let Some(phys) = phys else {
                    return (None, cost);
                };
                self.store_ram_all(phys, &(self.clock >> 4).to_le_bytes());
                (1, cost + QUICK)
            }
            // GetProcAddressW, with a name rather than a number.
            0xffff_fded => {
                let (found, cost) = self.is_named(args[1], "UA_QueryD\0", thread);
                if !found {
                    return (None, cost);
                }
                (STAND_IN, cost)
            }
            STAND_IN => (0, 0),
            _ => return (None, 0),
        };
        (Some(result), cost)
    }

    /// Whether a text in the guest's memory is this one, and what it costs to
    /// find that out. Numbers below 64 Ki are none.
    fn is_named(&mut self, mut addr: u32, name: &str, thread: u32) -> (bool, u32) {
        let mut cost = 0;
        if addr >> 16 == 0 {
            return (false, 0);
        }
        let mut page = None;
        for unit in name.encode_utf16() {
            if page.is_none() || addr & 0xfff == 0 {
                let (phys, walk) = self.look_up_ram(addr, thread);
                cost += walk;
                page = phys.map(|phys| phys & !0xfff);
            }
            let Some(page) = page.filter(|_| addr & 1 == 0) else {
                return (false, cost);
            };
            if self.ram_opcode(page | (addr & 0xfff)) != unit {
                return (false, cost);
            }
            addr = addr.wrapping_add(2);
        }
        (true, cost)
    }
}
