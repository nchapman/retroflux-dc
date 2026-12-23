//! 1 Mbit NOR. Writes are command strobes, not stores into an SRAM window.
use super::get;

#[derive(Clone, Copy)]
enum Mode {
    Idle,
    Unlock { erase: bool },
    Command { erase: bool },
    Erase,
    Program,
    Identify,
}

#[derive(Clone)]
pub(super) struct Flash {
    bytes: Box<[u8]>,
    mode: Mode,
}

crate::snapshot::record!(Flash { bytes, mode });

impl crate::snapshot::Field for Mode {
    fn size(&self) -> usize {
        1
    }
    fn save(&self, w: &mut retroflux_state::Writer<'_>) -> retroflux_state::Result<()> {
        let tag: u8 = match self {
            Self::Idle => 0,
            Self::Unlock { erase: false } => 1,
            Self::Command { erase: false } => 2,
            Self::Erase => 3,
            Self::Unlock { erase: true } => 4,
            Self::Command { erase: true } => 5,
            Self::Program => 6,
            Self::Identify => 7,
        };
        w.write(&tag)
    }
    fn load(&mut self, r: &mut retroflux_state::Reader<'_>) -> retroflux_state::Result<()> {
        *self = match r.read::<u8>()? {
            0 => Self::Idle,
            1 => Self::Unlock { erase: false },
            2 => Self::Command { erase: false },
            3 => Self::Erase,
            4 => Self::Unlock { erase: true },
            5 => Self::Command { erase: true },
            6 => Self::Program,
            7 => Self::Identify,
            _ => return Err(crate::snapshot::invalid("NOR command phase")),
        };
        Ok(())
    }
}

impl Default for Flash {
    fn default() -> Self {
        Self {
            bytes: vec![0xff; 0x20000].into_boxed_slice(),
            mode: Mode::Idle,
        }
    }
}

impl Flash {
    // Fresh offline US machine, per Flycast 6c97987 flashrom/{nvmem,flashrom}.cpp.
    // Use a reproducible local console ID rather than host-time-seeded rand().
    pub(super) fn format_retail(&mut self) {
        let id = [0x02u8, 0x44, 0x43, 0x00, 0x00, 0x01];
        let sum = id.into_iter().fold(0u8, u8::wrapping_add);
        for base in [0x1a000, 0x1a0a0] {
            let factory = &mut self.bytes[base..base + 0x60];
            factory[..16].copy_from_slice(b"00110Dreamcast  ");
            factory[0x56..0x58].copy_from_slice(&[!sum, sum]);
            factory[0x58..0x5e].copy_from_slice(&id);
            factory[0x5f] = 0xfe; // VA1
        }
        for (base, partition) in [(0x1c000, 2), (0x10000, 3), (0, 4)] {
            self.bytes[base..base + 16].copy_from_slice(b"KATANA_FLASH____");
            self.bytes[base + 16..base + 18].copy_from_slice(&[partition, 0]);
        }
        // First physical block: system settings at the initial board RTC epoch,
        // English language, stereo sound, automatic game startup.
        let record = &mut self.bytes[0x1c040..0x1c080];
        record[..10].copy_from_slice(&[5, 0, 0, 0, 0, 0, 0, 1, 0, 1]);
        let crc = crate::sh4::reios::crc16(0xffff, &record[..62]);
        record[62..].copy_from_slice(&crc.to_le_bytes());
        self.bytes[0x1ffc0] &= !0x80;
    }

    pub(super) fn read(&mut self, index: usize, size: usize) -> u32 {
        if matches!(self.mode, Mode::Identify) {
            self.mode = Mode::Idle;
            let id = match index & 0x43 {
                0 => 4,
                1 => 0xb0,
                2 => u32::from((0x1a000..0x1c000).contains(&index)),
                _ => 0,
            };
            return (get(&self.bytes, index, size) & !255) | id;
        }
        get(&self.bytes, index, size)
    }
    pub(super) fn write(&mut self, index: usize, value: u8) {
        use Mode::*;
        let first = matches!(index & 0xfff, 0x555 | 0xaaa);
        let second = matches!(index & 0xffff, 0x2aa | 0x2aaa) || index & 0xfff == 0x555;
        let command = matches!(index & 0xffff, 0x0555 | 0x5555) || index & 0xfff == 0xaaa;
        self.mode = match (self.mode, value) {
            (Idle | Erase, 0xaa) if first => Unlock {
                erase: matches!(self.mode, Erase),
            },
            (Unlock { erase }, 0x55) if second => Command { erase },
            (Command { erase: false }, 0xa0) if command => Program,
            (Command { erase: false }, 0x80) if command => Erase,
            (Command { erase: false }, 0x90) if index & 0xffff == 0x5555 => Identify,
            (Program, byte) => {
                if !(0x1a000..0x1c000).contains(&index) {
                    self.bytes[index] &= byte;
                }
                Idle
            }
            (Command { erase: true }, 0x10) if first => {
                self.bytes[..0x1a000].fill(255);
                self.bytes[0x1c000..].fill(255);
                Idle
            }
            (Command { erase: true }, 0x30) => {
                // The pinned chip only decodes the first 8 KiB window
                // of each sector as a valid erase command address.
                let sector = match index & !0x1fff {
                    0 => 0..0x10000,
                    0x10000 => 0x10000..0x18000,
                    0x18000 => 0x18000..0x1a000,
                    0x1c000 => 0x1c000..0x20000,
                    _ => 0..0, // factory area or undecoded address
                };
                self.bytes[sector].fill(255);
                Idle
            }
            _ => Idle,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::Flash;

    #[test]
    fn only_decoded_strobes_select_program_and_erase() {
        let mut f = Flash::default();
        let unlock = |f: &mut Flash| {
            f.write(0x5555, 0xaa);
            f.write(0x2aaa, 0x55);
        };
        unlock(&mut f);
        f.write(0x1555, 0xa0);
        f.write(0, 0);
        assert_eq!(f.read(0, 1), 0xff);
        unlock(&mut f);
        f.write(0x5555, 0xa0);
        f.write(0, 42);
        for (addr, expected) in [(0x2000, 42), (0x1fff, 0xff)] {
            unlock(&mut f);
            f.write(0x5555, 0x80);
            unlock(&mut f);
            f.write(addr, 0x30);
            assert_eq!(f.read(0, 1), expected);
        }
    }
}
