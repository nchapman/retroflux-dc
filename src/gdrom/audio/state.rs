use super::{Audio, Playback};
use crate::snapshot::{Field, invalid, record};

retroflux_state::state_tags!(Field, retroflux_state::Error, fn size, save, load;
    Playback { Playing = 0x11, Paused = 0x12, Ended = 0x13, None = 0x15 }
);
record!(Audio { state, start, current, end, repeats }
    check |a| a.start <= 0xff_ffff && a.current <= 0xff_ffff && a.end <= 0xff_ffff
        && a.repeats <= 15 => invalid("CD-DA transport"));
