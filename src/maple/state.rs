use super::{Maple, Pad};
use crate::snapshot::record;

record!(Maple { pad, card, pending });
record!(Pad {
    buttons,
    stick,
    triggers
});
