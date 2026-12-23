use super::{Maple, Pad};
use crate::snapshot::record;

record!(Maple {
    pad,
    card,
    pack,
    pending
});
record!(Pad {
    buttons,
    stick,
    triggers
});
