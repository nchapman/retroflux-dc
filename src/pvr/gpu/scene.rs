//! Turn the TA's triangle lists into GPU buffers and as few draws as possible.
use super::super::{
    ta::{Color, Material, Pass, Triangle, Vertex},
    vram::Pages,
};
use std::ops::Range;

/// Far beyond any game, these keep every buffer within the sizes that all GPUs
/// allow and the work per pixel finite, whatever the guest submits.
const MAX_VERTICES: usize = 1 << 22;
const MAX_BINS: usize = 1 << 20;

/// No shadow volumes reach this material.
const NO_BINS: u32 = u32::MAX;
/// Bin entries that end a group of volume triangles.
const INCLUDE: u32 = u32::MAX - 1;
const EXCLUDE: u32 = u32::MAX;
const TEXTURED: u32 = 1 << 3;
const TWO_VOLUME: u32 = 1 << 6;
const SHADOW: u32 = 1 << 7;
/// In a volume's header, the bit that means two volumes in a polygon's.
const VOLUME_LAST: u32 = 1 << 6;

/// The state that forces a new draw. Everything else travels by material.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct State {
    /// The top byte of the TSP word: source factor, destination factor, then
    /// whether to read from and write to the secondary buffer.
    pub blend: u8,
    pub depth: u8,
    pub write: bool,
    /// The shader can drop pixels that pass the depth test.
    pub rejects: bool,
    pub shadowed: bool,
    pub two_volume: bool,
}

impl State {
    pub fn writes_secondary(self) -> bool {
        self.blend & 1 != 0
    }
    pub fn reads_secondary(self) -> bool {
        self.blend & 2 != 0
    }
    /// Each triangle must see what the one before it wrote.
    pub fn feeds_itself(self) -> bool {
        self.writes_secondary() && self.reads_secondary()
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Step {
    ClearDepth,
    Draw(State, Range<u32>),
}

/// Which pixels of a two-volume polygon a draw covers.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Both,
    Lit,
    Shadowed,
}

/// Matches `Material` in the shader.
type Shading = [u32; 8];
/// Position, two texture coordinates, two base and offset colors, material.
type Point = [u32; 12];

#[derive(Default)]
pub(super) struct Scene {
    pub vertices: Vec<Point>,
    pub materials: Vec<Shading>,
    pub volumes: Vec<[f32; 16]>,
    pub bins: Vec<u32>,
    pub steps: Vec<Step>,
    /// Every page of VRAM that a texture in the scene can touch.
    pub textures: Pages,
    order: Vec<(f32, u32)>,
    /// Triangles belong to the first pass of the render.
    first_pass: bool,
    /// A limit was reached.
    full: bool,
}

/// Viewport and thresholds that apply to every pass of a render.
#[derive(Clone, Copy)]
pub(super) struct View {
    pub size: [usize; 2],
    /// Smallest doubled area that culling keeps.
    pub cull: f32,
    /// Texels per row of a texture that takes its stride from a register.
    pub stride: usize,
}

impl Scene {
    pub fn build(&mut self, view: View, background: &[Triangle], passes: &[Pass]) {
        self.vertices.clear();
        self.materials.clear();
        self.volumes.clear();
        self.bins.clear();
        self.steps.clear();
        self.textures.clear();
        self.full = false;
        for (index, pass) in passes.iter().enumerate() {
            self.first_pass = index == 0;
            if index > 0 && !pass.keep_z {
                self.steps.push(Step::ClearDepth);
            }
            self.pass(view, if index == 0 { background } else { &[] }, pass);
        }
        if self.full {
            eprintln!("PVR: scene too large, some triangles were dropped");
        }
    }

    #[cfg(feature = "profile")]
    pub fn count(&self) {
        use crate::profile::{Counter, add};
        add(Counter::PvrTriangles, self.vertices.len() as u64 / 3);
        add(Counter::PvrDraws, self.steps.len() as u64);
        add(Counter::PvrVolumes, self.volumes.len() as u64);
    }

    fn pass(&mut self, view: View, background: &[Triangle], pass: &Pass) {
        let bins = [1, 3].map(|list| self.bin_volumes(view, list, &pass.triangles));
        for t in background {
            self.triangle(view, pass, bins, t);
        }
        for list in [0, 4] {
            for t in pass.triangles.iter().filter(|t| t.m.list == list) {
                self.triangle(view, pass, bins, t);
            }
        }
        let translucent = |t: &Triangle| t.m.list == 2;
        if !pass.autosort {
            for t in pass.triangles.iter().filter(|t| translucent(t)) {
                self.triangle(view, pass, bins, t);
            }
            return;
        }
        let mut order = std::mem::take(&mut self.order);
        order.clear();
        order.extend(
            (0u32..)
                .zip(&pass.triangles)
                .filter(|(_, t)| translucent(t))
                .map(|(i, t)| (t.v.iter().map(|v| v.z).fold(f32::INFINITY, f32::min), i)),
        );
        order.sort_by(|a, b| a.0.total_cmp(&b.0));
        for &(_, i) in &order {
            self.triangle(view, pass, bins, &pass.triangles[i as usize]);
        }
        self.order = order;
    }

    fn triangle(&mut self, view: View, pass: &Pass, bins: [u32; 2], t: &Triangle) {
        if !drawn(&t.m, &t.v, view.cull) {
            return;
        }
        let m = &t.m;
        let bins = if m.pcw & SHADOW == 0 {
            NO_BINS
        } else {
            bins[usize::from(m.list == 2 && !pass.shared)]
        };
        let two_volume = m.pcw & TWO_VOLUME != 0 && bins != NO_BINS;
        if two_volume && m.tsp[0] >> 24 != m.tsp[1] >> 24 {
            // Blending is fixed for a draw, so each side needs its own.
            self.draw(view, pass, bins, Side::Lit, t);
            self.draw(view, pass, bins, Side::Shadowed, t);
        } else {
            self.draw(view, pass, bins, Side::Both, t);
        }
    }

    fn draw(&mut self, view: View, pass: &Pass, bins: u32, side: Side, t: &Triangle) {
        let m = &t.m;
        let (depth, write) = depth_state(m, pass.autosort);
        if depth == 0 {
            return;
        }
        if self.vertices.len() + 3 > MAX_VERTICES {
            self.full = true;
            return;
        }
        let mut blend = (m.tsp[usize::from(side == Side::Shadowed)] >> 24) as u8;
        if self.first_pass && m.list == 0 {
            // Nothing lies behind these, so they replace the picture whatever
            // their factors say. The buffer selection still counts.
            blend = blend & 3 | 1 << 5;
        }
        let state = State {
            blend,
            depth: depth as u8,
            write,
            rejects: m.list == 4 || side != Side::Both || clips(m, view.size),
            shadowed: bins != NO_BINS,
            two_volume: m.pcw & TWO_VOLUME != 0 && bins != NO_BINS,
        };
        let [a, b, c, d] = m.clip;
        let shading = [
            m.pcw,
            m.tsp[0],
            m.tcw[0],
            m.tsp[1],
            m.tcw[1],
            a | b << 8 | c << 16 | d << 24,
            bins,
            m.list | (side as u32) << 3,
        ];
        if self.materials.last() != Some(&shading) {
            self.materials.push(shading);
            if m.pcw & TEXTURED != 0 {
                for side in 0..1 + usize::from(state.two_volume) {
                    let (start, len) = texture(m.tsp[side], m.tcw[side], view.stride);
                    self.textures.cover(start, len);
                }
            }
        }
        let material = self.materials.len() as u32 - 1;
        let start = self.vertices.len() as u32;
        // Flat shading takes the last vertex, whatever the winding.
        let flat = (m.pcw & 2 == 0).then_some(&t.v[2]);
        self.vertices
            .extend(t.v.iter().map(|v| point(v, flat.unwrap_or(v), material)));
        let end = start + 3;
        match self.steps.last_mut() {
            Some(Step::Draw(last, range)) if *last == state && !state.feeds_itself() => {
                range.end = end;
            }
            _ => self.steps.push(Step::Draw(state, start..end)),
        }
    }

    /// List the volume triangles over each tile, in submission order with the
    /// end of each group marked. Returns where the per-tile offsets start.
    fn bin_volumes(&mut self, view: View, list: u32, triangles: &[Triangle]) -> u32 {
        if !triangles.iter().any(|t| t.m.list == list) {
            return NO_BINS;
        }
        let [across, down] = view.size.map(|n| n / 32);
        let mut tiles = vec![Vec::new(); across * down];
        // Tiles the open group reaches. Others would only combine nothing.
        let mut open = vec![false; tiles.len()];
        let mut listed = self.bins.len() + tiles.len();
        let mut faces = triangles.iter().filter(|t| t.m.list == list).peekable();
        while let Some(t) = faces.next() {
            // Small faces still count: without one, its volume is open.
            if drawn(&t.m, &t.v, 0.)
                && let Some(volume) = volume(t)
            {
                let index = self.volumes.len() as u32;
                let span = |axis: fn(&Vertex) -> f32, count: usize| {
                    let low = t.v.iter().map(axis).fold(f32::INFINITY, f32::min);
                    let high = t.v.iter().map(axis).fold(f32::NEG_INFINITY, f32::max);
                    // Saturating casts bound offscreen positions.
                    (low / 32.) as usize..((high / 32.) as usize).saturating_add(1).min(count)
                };
                let before = listed;
                for y in span(|v| v.y, down) {
                    for x in span(|v| v.x, across) {
                        if !in_clip(&t.m, [x, y]) || !reaches(&volume, [x, y]) {
                            continue;
                        }
                        // Leave room for the mark that ends the group.
                        if listed + 2 > MAX_BINS {
                            self.full = true;
                            continue;
                        }
                        listed += 1 + usize::from(!open[y * across + x]);
                        tiles[y * across + x].push(index);
                        open[y * across + x] = true;
                    }
                }
                if listed != before {
                    self.volumes.push(volume);
                }
            }
            // A volume ends with the last triangle of the header that says so.
            let mode = t.m.isp >> 29;
            let continues = faces.peek().is_some_and(|next| next.continues_strip);
            if (mode == 1 || mode == 2) && !continues {
                for (tile, open) in tiles.iter_mut().zip(&mut open) {
                    if std::mem::take(open) {
                        tile.push(if mode == 1 { INCLUDE } else { EXCLUDE });
                    }
                }
            }
        }
        let base = self.bins.len();
        let mut offset = (base + tiles.len() + 1) as u32;
        self.bins.push(offset);
        for tile in &tiles {
            offset += tile.len() as u32;
            self.bins.push(offset);
        }
        self.bins.extend(tiles.into_iter().flatten());
        base as u32
    }
}

fn depth_state(m: &Material, autosort: bool) -> (u32, bool) {
    let sorted = m.list == 2 && autosort;
    let mode = if sorted || m.list == 4 {
        6
    } else {
        m.isp >> 29
    };
    let write = !sorted && (m.list == 4 || m.isp & (1 << 26) == 0);
    (mode, write)
}

/// The user clip of a header leaves a tile visible.
fn in_clip(m: &Material, [x, y]: [usize; 2]) -> bool {
    let [left, top, right, bottom] = m.clip.map(|n| n as usize);
    let inside = (left..=right).contains(&x) && (top..=bottom).contains(&y);
    match m.pcw >> 16 & 3 {
        2 => inside,
        3 => !inside,
        _ => true,
    }
}

/// The user clip rectangle removes something.
fn clips(m: &Material, [width, height]: [usize; 2]) -> bool {
    let [a, b, c, d] = m.clip.map(|n| n as usize);
    m.pcw >> 16 & 3 >= 2 && (a, b) != (0, 0)
        || m.pcw >> 16 & 3 >= 2 && ((c + 1) * 32 < width || (d + 1) * 32 < height)
}

/// The bytes that sampling a texture can read, as a start and a length that
/// may run past the end of memory. Mirrors `level` and `texel` in the shader.
fn texture(tsp: u32, tcw: u32, stride: usize) -> (usize, usize) {
    let bit = |n: u32| tcw >> n & 1 != 0;
    let paletted = matches!(tcw >> 27 & 7, 5 | 6);
    let planar = bit(26) && !paletted && !(bit(30) && bit(31));
    let width = 8usize << (tsp >> 3 & 7);
    let height = 8usize << (tsp & 7);
    let texels = if bit(31) && !planar {
        // The full-size level follows all the smaller ones.
        3 + (width * width - 1) / 3 + width * width
    } else if planar && bit(25) && stride != 0 {
        stride.max(width) * height
    } else {
        width * height
    };
    let len = if bit(30) {
        // A codebook, then one index for at least four texels.
        2048 + 1 + texels.div_ceil(4)
    } else {
        // At most two bytes each. YUV reads one more pair of texels.
        texels * 2 + 4
    };
    ((tcw & 0x1f_ffff) as usize * 8, len)
}

fn drawn(m: &Material, v: &[Vertex; 3], cull: f32) -> bool {
    let [a, b, c] = v;
    let area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    let mode = m.isp >> 27 & 3;
    // The sum is finite only if every depth is.
    (a.z + b.z + c.z).is_finite()
        && area.is_finite()
        && area != 0.
        && !(mode != 0 && area.abs() < cull)
        && !(mode == 2 && area < 0.)
        && !(mode == 3 && area > 0.)
}

fn point(v: &Vertex, shade: &Vertex, material: u32) -> Point {
    let [first, second] = &v.attr;
    let color = |c: Color| u32::from_le_bytes(c.map(|n| (n * 255. + 0.5) as u8));
    [
        v.x.to_bits(),
        v.y.to_bits(),
        v.z.to_bits(),
        first.uv[0].to_bits(),
        first.uv[1].to_bits(),
        second.uv[0].to_bits(),
        second.uv[1].to_bits(),
        color(shade.attr[0].color),
        color(shade.attr[0].offset),
        color(shade.attr[1].color),
        color(shade.attr[1].offset),
        material,
    ]
}

/// Whether any pixel of a tile could be inside a volume triangle. Each edge is
/// tried at the corner most inside it, with room for the shader's rounding.
fn reaches(volume: &[f32; 16], tile: [usize; 2]) -> bool {
    let [x, y] = tile.map(|n| (n * 32) as f32);
    volume[..12]
        .as_chunks::<4>()
        .0
        .iter()
        .all(|&[a, b, c, side]| {
            let (a, b, c) = (a * side, b * side, c * side);
            let nearest = a * (x + 16.) + b * (y + 16.) + c;
            nearest + (a.abs() + b.abs()) * 17. + c.abs() * 1e-5 >= 0.
        })
}

/// Edge and depth planes of a volume triangle. Each edge is evaluated from
/// its lower endpoint, so both triangles that share it agree on every pixel.
fn volume(t: &Triangle) -> Option<[f32; 16]> {
    let p = t.v.map(|v| [v.x, v.y, v.z].map(f64::from));
    let [a, b, c] = p;
    let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
    let mut out = [0.; 16];
    for (i, (from, to)) in [(a, b), (b, c), (c, a)].into_iter().enumerate() {
        let flipped = (from[0], from[1]) > (to[0], to[1]);
        let (low, high) = if flipped { (to, from) } else { (from, to) };
        let (x, y) = (low[1] - high[1], high[0] - low[0]);
        out[i * 4] = x as f32;
        out[i * 4 + 1] = y as f32;
        out[i * 4 + 2] = -(x * low[0] + y * low[1]) as f32;
        out[i * 4 + 3] = if flipped == (area < 0.) { 1. } else { -1. };
    }
    let [u, v] = [b, c].map(|q| q[2] - a[2]);
    let dx = (u * (c[1] - a[1]) - v * (b[1] - a[1])) / area;
    let dy = (v * (b[0] - a[0]) - u * (c[0] - a[0])) / area;
    out[12] = dx as f32;
    out[13] = dy as f32;
    out[14] = (a[2] - dx * a[0] - dy * a[1]) as f32;
    // Open volumes set the inside state rather than toggling it.
    let sets = t.m.pcw & VOLUME_LAST == 0 && t.m.isp >> 29 > 0;
    out[15] = f32::from(u8::from(sets));
    out.iter().all(|n| n.is_finite()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_is_listed_in_every_tile_it_touches() {
        let mut seed = 1u32;
        let mut random = |scale: f32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1 << 24) as f32 - 0.5) * scale
        };
        let (mut listed, mut skipped) = (0, 0);
        for round in 0..3000 {
            // From slivers inside one tile to corners far off the screen.
            let scale = [8., 100., 1000., 1e6][round % 4];
            let mut t = Triangle::default();
            for v in &mut t.v {
                (v.x, v.y, v.z) = (64. + random(scale), 64. + random(scale), 1.);
            }
            let Some(planes) = volume(&t) else { continue };
            for tile in (0..16).map(|n| [n % 4, n / 4]) {
                // The shader's test, in the precision it runs at.
                let touched = (0..1024).any(|n| {
                    let [x, y] = [n % 32, n / 32];
                    let (x, y) = (
                        (tile[0] * 32 + x) as f32 + 0.5,
                        (tile[1] * 32 + y) as f32 + 0.5,
                    );
                    planes[..12]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|[a, b, c, side]| (a * x + b * y + c >= 0.) == (*side > 0.))
                });
                let listing = reaches(&planes, tile);
                assert!(
                    listing || !touched,
                    "{:?} {tile:?}",
                    t.v.map(|v| (v.x, v.y))
                );
                listed += u32::from(listing);
                skipped += u32::from(!listing);
            }
        }
        assert!(listed > 1000 && skipped > 1000, "{listed} {skipped}");
    }
}
