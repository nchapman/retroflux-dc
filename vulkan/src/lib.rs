//! Every Vulkan call that the Dreamcast core makes, so that the core itself
//! needs no unsafe code. A [`Painter`] draws on a device that a host lends
//! through the Retroflux SDK, or on one of the core's [`Own`].
//!
//! It draws one [`Frame`] at a time and waits for it, because the guest can
//! read the result. That also means that nothing but the picture a host is
//! still showing is ever in use when a buffer is written.
#![allow(
    unsafe_code,
    reason = "Vulkan has no safe interface, and this crate exists to confine it"
)]

mod memory;
mod own;
mod painter;
mod present;
mod shaders;

pub use own::Own;
pub use painter::Painter;
pub use present::{Picture, Screen};
pub use retroflux_graphics::vulkan::{VkContext, VkFrame};

use retroflux_sdk::GraphicsError;
use std::ops::Range;

type Result<T> = std::result::Result<T, GraphicsError>;

/// Bytes of video memory.
pub const RAM: usize = 8 << 20;
/// Bytes of a [`Frame`]'s vertex: position, two texture coordinates, two base
/// and offset colors, material.
pub const VERTEX: usize = 48;

/// The state that forces a new draw. Everything else travels by material.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct State {
    /// The top byte of the TSP word: source factor, destination factor, then
    /// whether to read from and write to the secondary buffer.
    pub blend: u8,
    /// The guest's comparison, where greater is nearer.
    pub depth: u8,
    /// Whether drawing replaces the depth.
    pub write: bool,
    /// The shader can drop pixels that pass the depth test.
    pub rejects: bool,
    /// Shadow volumes can reach it.
    pub shadowed: bool,
    /// It has a second set of parameters inside of a volume.
    pub two_volume: bool,
}

impl State {
    /// Whether it draws to the secondary buffer.
    #[must_use]
    pub fn writes_secondary(self) -> bool {
        self.blend & 1 != 0
    }
    /// Whether its color comes from the secondary buffer.
    #[must_use]
    pub fn reads_secondary(self) -> bool {
        self.blend & 2 != 0
    }
    /// Each triangle must see what the one before it wrote.
    #[must_use]
    pub fn feeds_itself(self) -> bool {
        self.writes_secondary() && self.reads_secondary()
    }
}

/// What to do next, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Everything is infinitely far away again.
    ClearDepth,
    /// Draw these vertices as separate triangles.
    Draw(State, Range<u32>),
}

/// All that one render needs besides video memory. The layouts are those of
/// the shaders next to this file, which check every index they use.
#[derive(Clone, Copy)]
pub struct Frame<'a> {
    /// Width and height in pixels.
    pub size: [u32; 2],
    /// `Globals`.
    pub globals: &'a [u8],
    /// Fog table, then palette.
    pub tables: &'a [u8],
    /// [`VERTEX`] bytes each.
    pub vertices: &'a [u8],
    /// `Material` each.
    pub materials: &'a [u8],
    /// `Volume` each.
    pub volumes: &'a [u8],
    /// Which volumes reach which tile.
    pub bins: &'a [u8],
    /// The textures to decode first, an `Item` each.
    pub items: &'a [[u32; 6]],
    /// Whether every texture has been decoded, or is about to be.
    pub decoded: bool,
    /// What to draw.
    pub steps: &'a [Step],
}
