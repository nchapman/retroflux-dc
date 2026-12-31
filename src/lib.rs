//! Dreamcast emulation and shared native SDK / libretro adapter.
#![deny(unsafe_code)]

mod aica;
mod arm7;
mod board;
mod frontend;
mod gdrom;
mod machine;
mod maple;
mod pvr;
mod sh4;
mod snapshot;
mod sound;
mod system;

pub use system::Dreamcast;
#[cfg(feature = "profile")]
pub mod profile;
#[cfg(feature = "timeline")]
pub mod timeline;
#[cfg(not(feature = "timeline"))]
mod timeline;

pub use frontend::{Core, EXPORT_GEOMETRY, REVERSE};
