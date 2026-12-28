use super::{ACK, CLOCK, DATA, LCD, Maple, RETRY, STORAGE, UNKNOWN_COMMAND, UNKNOWN_FUNCTION};

const BLOCK: usize = 512;
const ROOT: usize = 255 * BLOCK;
const MEDIA: usize = ROOT + 64;
const FILE_ERROR: u8 = 0xfb;

#[derive(Clone)]
pub(super) struct Vmu {
    flash: Box<[u8]>,
    /// See `take_saved`.
    saved: bool,
    pixels: [u8; 48 * 32],
    clock: [u8; 8],
    alarm: [u8; 2],
}

impl Default for Vmu {
    fn default() -> Self {
        let mut flash = vec![0; 256 * BLOCK].into_boxed_slice();
        format(&mut flash);
        Self {
            flash,
            saved: false,
            pixels: [255; 48 * 32],
            clock: [0xd0, 7, 1, 1, 0, 0, 0, 0],
            alarm: [0; 2],
        }
    }
}

impl Maple {
    /// Raw 128 KiB A1 image, without volatile screen or alarm state.
    pub(crate) fn vmu(&self) -> &[u8] {
        &self.card.flash
    }

    /// Mount a save image. As on fresh creation, all-zero storage is formatted.
    pub(crate) fn load_vmu(&mut self, data: &[u8]) -> bool {
        if data.len() != self.card.flash.len() {
            return false;
        }
        self.card.flash.copy_from_slice(data);
        if data.iter().all(|&b| b == 0) {
            format(&mut self.card.flash);
            self.card.saved = true;
        }
        true
    }

    /// Whether the card may differ from what was mounted, or from what it was
    /// at the last call.
    pub(crate) fn take_saved(&mut self) -> bool {
        std::mem::take(&mut self.card.saved)
    }

    /// 48x32 row-major luminance, zero is black.
    pub(crate) fn lcd(&self) -> &[u8] {
        &self.card.pixels
    }

    /// Deterministic board time: LE year, month, day, hour, minute, second, zero.
    pub(crate) fn set_clock(&mut self, clock: [u8; 8]) {
        self.card.clock = clock;
    }

    /// Alarm width and duty for AICA.
    pub(crate) fn beep(&self) -> [u8; 2] {
        self.card.alarm
    }
}

fn geometry(icon: u16, extra: u16) -> [u8; 24] {
    let mut data = [0; 24];
    for (dest, value) in data
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip([255, 0, 255, 254, 1, 253, 13, icon, 200, 31, 0, extra])
    {
        dest.copy_from_slice(&value.to_le_bytes());
    }
    data
}

fn format(flash: &mut [u8]) {
    // The pinned factory image contains residual words in two unallocated blocks.
    for (start, words) in [
        (0, &[0x00a4_00c4u32, 0x0097_4f00][..]),
        (
            0x1788,
            &[
                4,
                0x0006_8c1d,
                0x00a4_0090,
                0x00a4_0090,
                0x0093_0038,
                0x0093_0038,
                0x0098_6000,
                0x000a_a000,
            ][..],
        ),
    ] {
        for (dst, value) in flash[start..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
    }
    // Directory runs down from block 253 to 241; root and FAT each end a chain.
    for (block, entry) in flash[254 * BLOCK..ROOT]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .enumerate()
    {
        let next = match block {
            0..=240 => 0xfffc,
            242..=253 => block as u16 - 1,
            _ => 0xfffa,
        };
        entry.copy_from_slice(&next.to_le_bytes());
    }
    flash[ROOT..ROOT + 16].fill(0x55);
    flash[ROOT + 16..ROOT + 21].copy_from_slice(&[1, 255, 255, 255, 100]);
    flash[ROOT + 48..ROOT + 56].copy_from_slice(&[0x19, 0x98, 0x11, 0x27, 0, 0, 0x59, 4]);
    flash[MEDIA..MEDIA + 24].copy_from_slice(&geometry(5, 128));
}

impl Vmu {
    pub(super) fn command(&mut self, cmd: u8, args: &[u8], out: &mut Vec<u8>) -> u8 {
        match cmd {
            3 | 4 => {
                self.alarm = [0; 2];
                return ACK;
            }
            13 => return ACK,
            10..=12 | 14 => {}
            _ => return UNKNOWN_COMMAND,
        }
        let Some((function, rest)) = args.split_first_chunk::<4>() else {
            return RETRY;
        };
        let function = u32::from_le_bytes(*function);
        if cmd == 10 && function == STORAGE {
            out.extend(STORAGE.to_le_bytes());
            let info = &self.flash[MEDIA..MEDIA + 24];
            if info[..2] == [255, 0] {
                out.extend_from_slice(info);
            } else {
                out.extend(geometry(0, 0));
            }
            return DATA;
        }
        if !matches!(
            (cmd, function),
            (10, LCD) | (11 | 12, STORAGE | LCD | CLOCK) | (14, CLOCK)
        ) {
            return UNKNOWN_FUNCTION;
        }
        let Some((selector, data)) = rest.split_first_chunk::<4>() else {
            return RETRY;
        };
        match (cmd, function) {
            (10, LCD) if *selector != [0; 4] => UNKNOWN_COMMAND,
            (10, LCD) => {
                out.extend(LCD.to_le_bytes());
                out.extend([47, 31, 16, 2]);
                DATA
            }
            (14, CLOCK) => {
                self.alarm.copy_from_slice(&selector[..2]);
                ACK
            }
            (_, CLOCK) if *selector != [0; 4] => RETRY,
            (11, CLOCK) => {
                out.extend(CLOCK.to_le_bytes());
                out.extend(self.clock);
                DATA
            }
            (12, CLOCK) => {
                if data.len() == 8 {
                    ACK
                } else {
                    RETRY
                }
            }
            (11, _) => {
                out.extend_from_slice(&args[..8]);
                // Storage reads wrap the block ID. Flycast LCD reads return
                // the beginning of flash, not the displayed bitplane.
                if function == LCD {
                    out.extend_from_slice(&self.flash[..192]);
                } else {
                    let pos = usize::from(selector[3]) * BLOCK;
                    out.extend_from_slice(&self.flash[pos..pos + BLOCK]);
                }
                DATA
            }
            (12, STORAGE) => {
                let block = u16::from_be_bytes([selector[2], selector[3]]);
                let pos = usize::from(block) * BLOCK + usize::from(selector[1]) * (BLOCK / 4);
                let Some(dst) = self.flash.get_mut(pos..pos + data.len()) else {
                    return FILE_ERROR;
                };
                dst.copy_from_slice(data);
                self.saved = true;
                ACK
            }
            (12, LCD) => {
                let Some(bits) = data.first_chunk::<192>() else {
                    return RETRY;
                };
                for (row, bytes) in self
                    .pixels
                    .as_chunks_mut::<48>()
                    .0
                    .iter_mut()
                    .zip(bits.as_chunks::<6>().0)
                {
                    for (x, pixel) in row.iter_mut().enumerate() {
                        *pixel = if bytes[5 - x / 8] & (1 << (x % 8)) != 0 {
                            0
                        } else {
                            255
                        };
                    }
                }
                ACK
            }
            _ => UNKNOWN_FUNCTION,
        }
    }
}

crate::snapshot::record!(Vmu { flash, pixels, clock, alarm }
    skip { saved }
    check |v| v.pixels.iter().all(|&pixel| matches!(pixel, 0 | 255))
        => crate::snapshot::invalid("VMU LCD luminance"));
