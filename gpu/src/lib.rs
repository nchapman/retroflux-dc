//! Every driver call that the Dreamcast core makes, so that the core itself
//! needs no unsafe code. A [`Painter`] draws on a device that a host lends
//! through the Retroflux SDK, or on one of the core's [`Own`]. The device is
//! Vulkan's where there is one, and otherwise that of OpenGL ES 3.1.
//!
//! It draws one [`Frame`] at a time. The guest can read the result, but hardly
//! ever does, so OpenGL ES leaves it on the device until something looks at
//! the [`Pixels`]. Vulkan waits for every picture and copies it, so nothing but
//! the one that a host is still showing is in use when a buffer is written.
#![allow(
    unsafe_code,
    reason = "graphics drivers have no safe interface, and this crate exists to confine them"
)]

mod gles;
mod painter;
mod pixels;
mod rect;
mod shaders;
mod texture;
mod textures;
mod vulkan;

pub use gles::Screen as GlesScreen;
pub use painter::{Api, Context, Own, Painter};
pub use pixels::{Later, Pixels, View};
pub use retroflux_graphics::{
    gles::{GlesContext, GlesFrame},
    vulkan::{VkContext, VkFrame},
};
pub use texture::Texture;
pub use vulkan::Screen as VkScreen;

use retroflux_graphics::Acceleration;
use retroflux_sdk::GraphicsError;
use std::ops::Range;

type Result<T> = std::result::Result<T, GraphicsError>;

/// Set to accept a driver that draws on the CPU, as in CI. It is far too slow
/// to play on.
const SOFTWARE_GPU: &str = "RETROFLUX_DC_SOFTWARE_GPU";

/// What a Vulkan device can be used for beyond what every one has.
#[derive(Clone, Copy, Default, Debug)]
pub struct Features {
    /// `samplerAnisotropy`.
    pub anisotropy: bool,
}

impl Features {
    /// Those that the host enabled on its device. Drivers without a GPU take
    /// far more than two samples, and blur what has its natural size.
    pub fn of(context: &VkContext) -> Self {
        Self {
            anisotropy: context.sampler_anisotropy()
                && context.acceleration() != Acceleration::Software,
        }
    }
}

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
    /// Whether the volumes drawn after it can shadow it, if any are.
    pub mark: Option<bool>,
    /// The device drops triangles whose corners go counterclockwise. Only for
    /// a painter that [`shares`](Painter::shares).
    pub culls: bool,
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
    /// Whether it has to do with the secondary buffer.
    #[must_use]
    pub fn uses_secondary(self) -> bool {
        self.blend & 3 != 0
    }
    /// Each triangle must see what the one before it wrote.
    #[must_use]
    pub fn feeds_itself(self) -> bool {
        self.writes_secondary() && self.reads_secondary()
    }
}

/// Where the triangles of a material are, all of which come in one go but for
/// what other kinds of [`Step`] have in between.
#[derive(Clone, Copy, Debug)]
pub struct Run {
    /// The first vertex.
    pub start: u32,
    /// The lowest x and y of any vertex, then the highest. All are finite.
    pub bounds: [f32; 4],
}

/// What to do next, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Everything is infinitely far away again.
    ClearDepth,
    /// Draw these vertices as separate triangles.
    Draw(State, Range<u32>),
    /// Have these triangles find out what is inside of their volume. Only a
    /// painter that [`casts`](Painter::casts) does.
    Cast(Cast, Range<u32>),
    /// Darken what is marked and in shadow, with vertices that cover it all.
    Darken(Range<u32>),
}

/// What the triangles of a volume do to the pixels that they pass in front of,
/// or to all that they cover.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cast {
    /// Those in front turn inside to outside and back.
    Toggle,
    /// Those in front are inside.
    Set,
    /// The volume ends. What is inside is in shadow.
    Include,
    /// The volume ends. What is inside is not in shadow.
    Exclude,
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
    /// For each of those, the one to draw in its place, which may be another
    /// triangle's. Flat shading takes the first corner. Empty unless the painter
    /// [`shares`](Painter::shares).
    pub indices: &'a [u32],
    /// `Material` each.
    pub materials: &'a [u8],
    /// Where the triangles of each material are.
    pub runs: &'a [Run],
    /// `Volume` each.
    pub volumes: &'a [u8],
    /// Which volumes reach which tile.
    pub bins: &'a [u8],
    /// What to draw.
    pub steps: &'a [Step],
    /// Leave the picture as Apple's OpenGL driver does in a 565 target: drawn
    /// with more than 8 bits a channel, then dithered. Only a painter that
    /// [`dithers`](Painter::dithers) does.
    pub dithers: bool,
}

/// A finished picture, for whoever shows it.
#[derive(Clone, Default)]
pub struct Picture {
    /// In pixels.
    pub width: u32,
    /// In pixels.
    pub height: u32,
    /// Rows of 0xffRRGGBB words, top first, without gaps.
    pub pixels: Pixels,
}

/// Bytes of a frame's `globals` and `tables`.
const GLOBALS: usize = 112;
const TABLES: usize = (128 + 1024) * 4;

impl Frame<'_> {
    /// The painters index by these.
    fn check(&self) {
        assert!(!self.size.contains(&0));
        assert_eq!(self.globals.len(), GLOBALS);
        assert_eq!(self.tables.len(), TABLES);
        let count = self.vertices.len() / VERTEX;
        assert!(self.indices.iter().all(|&i| (i as usize) < count));
        for step in self.steps {
            if let Step::Draw(_, range) | Step::Cast(_, range) | Step::Darken(range) = step {
                let end = range.end as usize * VERTEX;
                assert!(range.start <= range.end && end <= self.vertices.len());
            }
        }
    }

    /// Whether anything draws to the secondary buffer, or reads it.
    fn uses_secondary(&self) -> bool {
        self.steps.iter().any(|step| match step {
            Step::Draw(state, _) => state.uses_secondary(),
            _ => false,
        })
    }
}
