//! Port A with a VMU and vibration pack. Source-guided port of Flycast 6c97987
//! by flyinghead and contributors (GPL v2); see docs/maple.md for notices.

mod dma;
mod state;
#[cfg(test)]
mod tests;
mod vibration;
mod vmu;

use dma::Pending;
use vmu::Vmu;

const INPUT: u32 = 1 << 24;
const STORAGE: u32 = 2 << 24;
const LCD: u32 = 4 << 24;
const CLOCK: u32 = 8 << 24;

const ACK: u8 = 7;
const DATA: u8 = 8;
const UNKNOWN_FUNCTION: u8 = 0xfe;
const UNKNOWN_COMMAND: u8 = 0xfd;
const RETRY: u8 = 0xfc;

#[derive(Default, Clone)]
pub(crate) struct Maple {
    pad: Pad,
    card: Vmu,
    pack: vibration::Pack,
    pending: Pending,
}

#[derive(Default, Clone)]
struct Pad {
    buttons: u16,
    stick: [i16; 2],
    triggers: [u16; 2],
}

impl Maple {
    /// Pressed bits in Dreamcast order (B=1, A=2, Start=3, UDLR=4..7,
    /// Y=9, X=10). Signed stick, positive down; triggers span 0..=65535.
    pub(crate) fn set_input(&mut self, pressed: u16, x: i16, y: i16, left: u16, right: u16) {
        self.pad = Pad {
            buttons: pressed,
            stick: [x, y],
            triggers: [right, left],
        };
    }

    /// Append a wire reply, or a timeout word if there is no responder.
    fn respond(&mut self, bus: u32, frame: &[u8]) -> bool {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::MapleCommands, 1);
        let [cmd, target, sender, _] = frame[..4].try_into().unwrap();
        let slot = (target & 0x3f).trailing_zeros();
        let out = &mut self.pending.bytes;
        if bus != 0 || (2..5).contains(&slot) {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::MapleTimeouts, 1);
            out.extend([0xff; 4]);
            return false;
        }
        let source = if target & 32 != 0 { target | 3 } else { target };
        let start = out.len();
        out.extend([0, sender, source, 0]);
        let code = match cmd {
            1 | 2 => {
                status(out, slot, cmd == 2);
                cmd + 4
            }
            _ if slot == 1 => self.pack.command(cmd, &frame[4..], out),
            _ if slot == 0 => self.card.command(cmd, &frame[4..], out),
            3 | 4 => ACK,
            9 => {
                self.pad.poll(out);
                DATA
            }
            _ => UNKNOWN_COMMAND,
        };
        let len = out.len() - start - 4;
        debug_assert_eq!(len % 4, 0);
        out[start] = code;
        out[start + 3] = (len / 4) as u8;
        true
    }
}

impl Pad {
    fn poll(&self, out: &mut Vec<u8>) {
        let mut pressed = self.buttons & 0x06fe;
        for pair in [0x30, 0xc0] {
            if pressed & pair == pair {
                pressed &= !pair;
            }
        }
        out.extend(INPUT.to_le_bytes());
        out.extend((!pressed).to_le_bytes());
        out.extend(self.triggers.map(|t| (t >> 8) as u8));
        // Quantization happens before the controller's circular gate.
        let [x, y] = self.stick.map(|v| f32::from(v >> 8));
        let scale = ((x * x + y * y).sqrt() / 128.0).max(1.0);
        out.extend([x, y].map(|v| ((v / scale).round() + 128.0) as u8));
        out.extend([128; 2]);
    }
}

fn status(out: &mut Vec<u8>, slot: u32, extended: bool) {
    let (functions, model, current, version) = if slot == 1 {
        (
            [vibration::FUNCTION, 0x101, 0, 0],
            "Puru Puru Pack",
            [200, 1600],
            "Version 1.000,1998/11/10,315-6211-AH   ,Vibration Motor:1,Fm:4 - 30Hz,Pow:7     ",
        )
    } else if slot == 0 {
        (
            [STORAGE | LCD | CLOCK, 0x403f_7e7e, 0x0010_0500, 0x0041_0f00],
            "Visual Memory",
            [124u16, 130],
            "Version 1.005,1999/04/15,315-6208-03,SEGA Visual Memory System BIOS Produced by ",
        )
    } else {
        (
            [INPUT, 0xfe06_0f00, 0, 0],
            "Dreamcast Controller",
            [430, 500],
            "Version 1.010,1998/09/28,315-6211-AB   ,Analog Module : The 4th Edition.5/8  +DF",
        )
    };
    out.extend(functions.into_iter().flat_map(u32::to_le_bytes));
    out.extend([0xff, 0]);
    for (field, width) in [
        (model, 30),
        (
            "Produced By or Under License From SEGA ENTERPRISES,LTD.",
            60,
        ),
    ] {
        out.extend_from_slice(field.as_bytes());
        out.resize(out.len() + width - field.len(), b' ');
    }
    out.extend(current.into_iter().flat_map(u16::to_le_bytes));
    if extended {
        out.extend_from_slice(version.as_bytes());
    }
}
