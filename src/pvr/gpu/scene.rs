//! Turn the TA's triangle lists into GPU buffers and as few draws as possible.
use super::super::{
    framebuffer::packed_key,
    ta::{Color, Material, Pass, Triangle, Vertex},
    vram::Pages,
};
use retroflux_dc_gpu::{Cast, Run, State, Step, Texture};

/// Far beyond any game, these keep every buffer within the sizes that all GPUs
/// allow and the work per pixel finite, whatever the guest submits.
const MAX_VERTICES: usize = 1 << 22;
const MAX_BINS: usize = 1 << 20;

/// No shadow volumes reach this material.
const NO_BINS: u32 = u32::MAX;
/// No vertex stands for a corner yet.
const NOT_MADE: u32 = u32::MAX;
/// Bin entries that end a group of volume triangles.
const INCLUDE: u32 = u32::MAX - 1;
const EXCLUDE: u32 = u32::MAX;
const TEXTURED: u32 = 1 << 3;
const TWO_VOLUME: u32 = 1 << 6;
const SHADOW: u32 = 1 << 7;
/// Ways to blend, as in the top byte of the TSP word: not at all, and by alpha.
const REPLACE: u8 = 1 << 5;
const MIX: u8 = 4 << 5 | 5 << 2;
/// In a volume's header, the bit that means two volumes in a polygon's.
const VOLUME_LAST: u32 = 1 << 6;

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
    /// Which of those each corner is, if the painter shares them.
    pub indices: Vec<u32>,
    /// Which corner of a strip each corner of the pass's triangles is.
    corners: Vec<[u32; 3]>,
    /// The vertex that was last made for each of those.
    made: Vec<u32>,
    pub materials: Vec<Shading>,
    /// Where the triangles of each are.
    pub runs: Vec<Run>,
    /// The header whose triangles go on in the last step, with the last
    /// material.
    open: Option<Material>,
    /// Set before `build`. See `Surface::packed_texture`.
    pub packed_textures: Vec<u32>,
    pub volumes: Vec<[f32; 16]>,
    pub bins: Vec<u32>,
    pub steps: Vec<Step>,
    /// Every page of VRAM that a texture can touch.
    pub pages: Pages,
    order: Vec<(f32, u32)>,
    /// Triangles belong to the first pass of the render.
    first_pass: bool,
    /// Volumes shadow this pass's opaque triangles after all of those.
    deferred: bool,
    /// A limit was reached.
    full: bool,
}

/// Viewport and thresholds that apply to every pass of a render.
#[derive(Clone, Copy)]
pub(super) struct View {
    pub size: [usize; 2],
    /// Texels per row of a texture that takes its stride from a register.
    pub stride: usize,
    /// The painter can draw volumes, so that not every pixel must look for
    /// those that reach it.
    pub casts: bool,
    /// The painter takes indices and culls.
    pub shares: bool,
    /// Whatever has no clip of its own must be cut to the one for all.
    pub cuts: bool,
}

/// What a pass is made of.
struct Kinds {
    /// Whether volumes can shadow anything opaque, and anything translucent.
    shadowed: [bool; 2],
    /// See `Scene::deferred`.
    deferred: bool,
}

impl Scene {
    pub fn build(&mut self, view: View, background: &[Triangle], passes: &[Pass]) {
        self.vertices.clear();
        self.indices.clear();
        self.materials.clear();
        self.runs.clear();
        self.volumes.clear();
        self.bins.clear();
        self.steps.clear();
        self.pages.clear();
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
        self.open = None;
        let kinds = self.kinds(view, background, pass);
        if view.shares {
            let count = strip_corners(&pass.triangles, &mut self.corners);
            self.made.clear();
            self.made.resize(count as usize, NOT_MADE);
        }
        let lists = [0, 1, 2, 3, 4].map(|list| pass.triangles.list(list));
        self.deferred = kinds.deferred;
        // Who looks for a volume from its own pixels.
        let looks = [
            kinds.shadowed[0] && !kinds.deferred || kinds.shadowed[1] && pass.shared,
            kinds.shadowed[1] && !pass.shared,
        ];
        let bins = [0, 1].map(|n| {
            if looks[n] {
                self.bin_volumes(view, &pass.triangles, lists[[1, 3][n]])
            } else {
                NO_BINS
            }
        });
        for t in background {
            self.triangle(view, pass, bins, t, None);
        }
        for list in [0, 4] {
            for &i in lists[list] {
                self.triangle(view, pass, bins, &pass.triangles[i as usize], Some(i));
            }
        }
        if self.deferred {
            self.cast_volumes(view, &pass.triangles, lists[1]);
        }
        if pass.autosort {
            let mut order = std::mem::take(&mut self.order);
            order.clear();
            order.extend(lists[2].iter().map(|&i| {
                let v = &pass.triangles[i as usize].v;
                (v.iter().map(|v| v.z).fold(f32::INFINITY, f32::min), i)
            }));
            order.sort_by(|a, b| a.0.total_cmp(&b.0));
            for &(_, i) in &order {
                self.triangle(view, pass, bins, &pass.triangles[i as usize], Some(i));
            }
            self.order = order;
        } else {
            for &i in lists[2] {
                self.triangle(view, pass, bins, &pass.triangles[i as usize], Some(i));
            }
        }
    }

    fn kinds(&self, view: View, background: &[Triangle], pass: &Pass) -> Kinds {
        let mut shadowed = [false; 2];
        let mut simple = view.casts;
        for t in background {
            shadowed[0] |= t.m.pcw & SHADOW != 0;
            simple &= self.can_defer(view, pass, &t.m);
        }
        for m in pass.triangles.headers() {
            if m.list & 1 == 0 {
                shadowed[usize::from(m.list == 2)] |= m.pcw & SHADOW != 0;
            }
            simple = simple && self.can_defer(view, pass, m);
        }
        Kinds {
            shadowed,
            deferred: simple && shadowed[0] && !pass.triangles.list(1).is_empty(),
        }
    }

    /// Draw this, the `n`th of the pass unless it is the background.
    fn triangle(&mut self, view: View, pass: &Pass, bins: [u32; 2], t: &Triangle, n: Option<u32>) {
        let visible = if view.shares {
            t.v.iter().all(|v| (v.x + v.y + v.z).is_finite())
        } else {
            drawn(&t.m, &t.v)
        };
        if !visible {
            return;
        }
        // Most of them continue a strip.
        if self.open.as_ref() == Some(&t.m)
            && self.vertices.len() + 3 <= MAX_VERTICES
            && let Some(Step::Draw(_, range)) = self.steps.last_mut()
        {
            range.end += 3;
            self.add(view, t, n);
            return;
        }
        self.open = None;
        let m = &t.m;
        let bins = if m.pcw & SHADOW == 0 || self.deferred && m.list != 2 {
            NO_BINS
        } else {
            bins[usize::from(m.list == 2 && !pass.shared)]
        };
        let two_volume = m.pcw & TWO_VOLUME != 0 && bins != NO_BINS;
        if two_volume && m.tsp[0] >> 24 != m.tsp[1] >> 24 {
            // Blending is fixed for a draw, so each side needs its own.
            self.draw(view, pass, bins, Side::Lit, t, n);
            self.draw(view, pass, bins, Side::Shadowed, t, n);
        } else {
            self.draw(view, pass, bins, Side::Both, t, n);
        }
    }

    fn draw(
        &mut self,
        view: View,
        pass: &Pass,
        bins: u32,
        side: Side,
        t: &Triangle,
        n: Option<u32>,
    ) {
        let m = &t.m;
        let (depth, write) = depth_state(m, pass.autosort);
        if depth == 0 {
            return;
        }
        if self.vertices.len() + 3 > MAX_VERTICES {
            self.full = true;
            return;
        }
        let blend = self.blend(m, side);
        let state = State {
            blend,
            depth: depth as u8,
            write,
            rejects: m.list == 4 || side != Side::Both || view.cuts || clips(m, view.size),
            shadowed: bins != NO_BINS,
            two_volume: m.pcw & TWO_VOLUME != 0 && bins != NO_BINS,
            mark: (self.deferred && m.list != 2).then_some(m.pcw & SHADOW != 0),
            culls: view.shares && m.isp >> 28 & 1 != 0,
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
            m.list | (side as u32) << 3 | self.packed(m) << 5,
        ];
        if self.materials.last() != Some(&shading) {
            self.materials.push(shading);
            self.runs.push(Run {
                start: self.vertices.len() as u32,
                bounds: [t.v[0].x, t.v[0].y, t.v[0].x, t.v[0].y],
            });
            if m.pcw & TEXTURED != 0 {
                for side in 0..1 + usize::from(state.two_volume) {
                    let texture = Texture::new(m.tsp[side], m.tcw[side], view.stride);
                    let (start, len) = texture.extent();
                    self.pages.cover(start, len);
                }
            }
        }
        let start = self.vertices.len() as u32;
        let end = start + 3;
        self.add(view, t, n);
        if side == Side::Both && !state.feeds_itself() {
            self.open = Some(*m);
        }
        match self.steps.last_mut() {
            Some(Step::Draw(last, range)) if *last == state && !state.feeds_itself() => {
                range.end = end;
            }
            _ => self.steps.push(Step::Draw(state, start..end)),
        }
    }

    /// Which of the two textures were rendered and stay packed, as a bit each.
    fn packed(&self, m: &Material) -> u32 {
        if self.packed_textures.is_empty() || m.pcw & TEXTURED == 0 {
            return 0;
        }
        let packed = |side: usize| {
            let (tsp, tcw) = (m.tsp[side], m.tcw[side]);
            // Planar RGB565, neither compressed nor mipmapped.
            tcw >> 26 == 0b11 && self.packed_textures.contains(&packed_key(tsp, tcw))
        };
        u32::from(packed(0)) | u32::from(packed(1)) << 1
    }

    /// Add the vertices of a triangle that has the last material.
    #[inline]
    fn add(&mut self, view: View, t: &Triangle, n: Option<u32>) {
        if let Some(Run { bounds, .. }) = self.runs.last_mut() {
            let [left, top, right, bottom] = bounds;
            for v in &t.v {
                (*left, *top) = (left.min(v.x), top.min(v.y));
                (*right, *bottom) = (right.max(v.x), bottom.max(v.y));
            }
        }
        let material = self.materials.len() as u32 - 1;
        if view.shares {
            self.add_shared(t, n, material);
            return;
        }
        // Flat shading takes the last vertex, whatever the winding.
        let shade = |i| &t.v[if t.m.pcw & 2 == 0 { 2 } else { i }];
        self.vertices
            .extend_from_slice(&[0, 1, 2].map(|i| point(&t.v[i], shade(i), material)));
    }

    /// Flycast draws indexed strips, and a device may filter a texture a little
    /// differently depending on which vertices neighbors have in common. So a
    /// corner of a strip stays one vertex, even if sorting moved its triangles.
    fn add_shared(&mut self, t: &Triangle, n: Option<u32>, material: u32) {
        let start = self.vertices.len() as u32;
        let run = self.runs.last().map_or(0, |run| run.start);
        // Flat shading takes the last vertex, which the device wants first. It
        // drops what goes counterclockwise, so turn what the guest wants so.
        let order = if t.m.isp >> 27 & 3 == 3 {
            [2, 1, 0]
        } else {
            [2, 0, 1]
        };
        for (own, i) in (start..).zip(order) {
            self.vertices.push(point(&t.v[i], &t.v[i], material));
            let made = n.map(|n| &mut self.made[self.corners[n as usize][i] as usize]);
            self.indices.push(match made {
                // One of an earlier run has another material.
                Some(made) if *made != NOT_MADE && *made >= run => *made,
                Some(made) => {
                    *made = own;
                    own
                }
                None => own,
            });
        }
    }

    /// The factors and buffers to blend with, as in the TSP word.
    fn blend(&self, m: &Material, side: Side) -> u8 {
        let blend = (m.tsp[usize::from(side == Side::Shadowed)] >> 24) as u8;
        if self.first_pass && m.list == 0 {
            // Nothing lies behind these, so they replace the picture whatever
            // their factors say. The buffer selection still counts.
            blend & 3 | REPLACE
        } else {
            blend
        }
    }

    /// Whether darkening the finished opaque part of a pass comes to the same
    /// as having each pixel look for its shadow, as far as this goes: the
    /// picture then shows what the depth is of, and nothing that was mixed from
    /// several triangles.
    fn can_defer(&self, view: View, pass: &Pass, m: &Material) -> bool {
        match m.list {
            0 | 4 => {
                let (depth, write) = depth_state(m, pass.autosort);
                let blend = self.blend(m, Side::Both);
                // Alpha is one wherever an alpha test succeeds.
                let replaces = blend == REPLACE || m.list == 4 && blend == MIX;
                let simple = write && m.pcw & TWO_VOLUME == 0;
                depth == 0 || replaces && (simple || m.pcw & SHADOW == 0)
            }
            1 => !clips(m, view.size),
            _ => true,
        }
    }

    /// Have the volumes of the opaque list shadow what has been drawn.
    fn cast_volumes(&mut self, view: View, triangles: &[Triangle], list: &[u32]) {
        self.open = None;
        // Where the open volume starts, and its steps.
        let mut start = self.vertices.len() as u32;
        let mut open = self.steps.len();
        let mut faces = list.iter().map(|&i| &triangles[i as usize]).peekable();
        while let Some(t) = faces.next() {
            if drawn(&t.m, &t.v) {
                if self.vertices.len() + 6 > MAX_VERTICES {
                    self.full = true;
                    break;
                }
                let at = self.vertices.len() as u32;
                self.vertices
                    .extend(t.v.iter().map(|v| corner(v.x, v.y, v.z)));
                let cast = if sets(t) { Cast::Set } else { Cast::Toggle };
                match &mut self.steps[open..] {
                    [.., Step::Cast(last, range)] if *last == cast => range.end = at + 3,
                    _ => self.steps.push(Step::Cast(cast, at..at + 3)),
                }
            }
            let mode = t.m.isp >> 29;
            let continues = faces.peek().is_some_and(|next| next.continues_strip);
            if (mode == 1 || mode == 2) && !continues {
                let end = self.vertices.len() as u32;
                if start != end {
                    let cast = if mode == 1 {
                        Cast::Include
                    } else {
                        Cast::Exclude
                    };
                    self.steps.push(Step::Cast(cast, start..end));
                }
                start = end;
                open = self.steps.len();
            }
        }
        // One that never ended counts for nothing.
        self.steps.truncate(open);
        self.vertices.truncate(start as usize);
        let [width, height] = view.size.map(|n| n as f32);
        self.vertices.extend([
            corner(0., 0., 1.),
            corner(width * 2., 0., 1.),
            corner(0., height * 2., 1.),
        ]);
        self.steps.push(Step::Darken(start..start + 3));
    }

    /// List the volume triangles over each tile, in submission order with the
    /// end of each group marked. Returns where the per-tile offsets start.
    fn bin_volumes(&mut self, view: View, triangles: &[Triangle], list: &[u32]) -> u32 {
        if list.is_empty() {
            return NO_BINS;
        }
        let [across, down] = view.size.map(|n| n / 32);
        let mut tiles = vec![Vec::new(); across * down];
        // Tiles the open group reaches. Others would only combine nothing.
        let mut open = vec![false; tiles.len()];
        let mut listed = self.bins.len() + tiles.len();
        let mut faces = list.iter().map(|&i| &triangles[i as usize]).peekable();
        while let Some(t) = faces.next() {
            // Small faces still count: without one, its volume is open.
            if drawn(&t.m, &t.v)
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

/// Number the corners of strips, so that each triangle has two in common with the
/// one that it continues. Returns how many there are.
fn strip_corners(triangles: &[Triangle], corners: &mut Vec<[u32; 3]>) -> u32 {
    corners.clear();
    let (mut count, mut odd, mut last) = (0, false, [0; 3]);
    corners.extend(triangles.iter().map(|t| {
        if t.continues_strip {
            // Every other one is turned to face the same way, see the parser.
            let [a, b, c] = last;
            last = if odd { [a, c, count] } else { [c, b, count] };
            odd = !odd;
            count += 1;
        } else {
            last = [count, count + 1, count + 2];
            odd = false;
            count += 3;
        }
        last
    }));
    count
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
pub(in super::super) fn clips(m: &Material, [width, height]: [usize; 2]) -> bool {
    let [a, b, c, d] = m.clip.map(|n| n as usize);
    m.pcw >> 16 & 3 >= 2 && (a, b) != (0, 0)
        || m.pcw >> 16 & 3 >= 2 && ((c + 1) * 32 < width || (d + 1) * 32 < height)
}

/// Whether a face can be seen. Like Flycast, this keeps those that the PVR
/// would cull for being smaller than FPU_CULL_VAL. A sliver may turn over when
/// the device snaps its corners to 1/256 of a pixel, which it does before it
/// culls for Flycast.
fn drawn(m: &Material, v: &[Vertex; 3]) -> bool {
    let [a, b, c] = v;
    let area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    let mode = m.isp >> 27 & 3;
    // The sum is finite only if every depth is.
    (a.z + b.z + c.z).is_finite()
        && area.is_finite()
        && area != 0.
        && (mode < 2 || {
            let snap = |v: f32| f64::from((v * 256.).round_ties_even());
            let [a, b, c] = [a, b, c].map(|v| [snap(v.x), snap(v.y)]);
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if mode == 2 { area >= 0. } else { area <= 0. }
        })
}

fn point(v: &Vertex, shade: &Vertex, material: u32) -> Point {
    let [first, second] = &v.attr;
    let color = |c: Color| u32::from_le_bytes(c.0);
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

/// Open volumes set the inside state rather than toggling it.
fn sets(t: &Triangle) -> bool {
    t.m.pcw & VOLUME_LAST == 0 && t.m.isp >> 29 > 0
}

/// A vertex that has nothing but a position.
fn corner(x: f32, y: f32, z: f32) -> Point {
    let mut point = [0; 12];
    point[..3].copy_from_slice(&[x, y, z].map(f32::to_bits));
    point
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
    out[15] = f32::from(u8::from(sets(t)));
    out.iter().all(|n| n.is_finite()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Slivers from Virtua Tennis that turn over, one each way.
    #[test]
    fn a_sliver_faces_the_way_it_does_once_its_corners_are_snapped() {
        let face = |mode: u32, corners: [[u32; 2]; 3]| {
            let m = Material {
                isp: mode << 27,
                ..Material::default()
            };
            let v = corners.map(|[x, y]| Vertex {
                x: f32::from_bits(x),
                y: f32::from_bits(y),
                z: 1.,
                ..Vertex::default()
            });
            [mode, u32::from(drawn(&m, &v))]
        };
        let turns_negative = [
            [0x42f0_04e4, 0x43b3_e09d],
            [0x42ec_291f, 0x43b6_61aa],
            [0x4302_7517, 0x43a6_50ec],
        ];
        let turns_positive = [
            [0x4377_a27b, 0x421e_52f9],
            [0x4377_0715, 0x420e_720e],
            [0x4378_e1d8, 0x423f_1129],
        ];
        let all = |corners| [0, 1, 2, 3].map(|mode| face(mode, corners));
        assert_eq!(all(turns_negative), [[0, 1], [1, 1], [2, 0], [3, 1]]);
        assert_eq!(all(turns_positive), [[0, 1], [1, 1], [2, 1], [3, 0]]);
    }

    const SHARES: View = View {
        size: [64, 64],
        stride: 0,
        casts: false,
        shares: true,
        cuts: false,
    };

    /// A strip as the parser leaves it, whose corners are as deep as given.
    fn strip(m: Material, depths: &[f32]) -> Vec<Triangle> {
        let corner = |i: usize| Vertex {
            x: (i / 2 * 8) as f32,
            y: (i % 2 * 8) as f32,
            z: depths[i],
            ..Vertex::default()
        };
        (0..depths.len() - 2)
            .map(|i| Triangle {
                m,
                continues_strip: i > 0,
                v: if i % 2 == 1 {
                    [i + 1, i, i + 2].map(corner)
                } else {
                    [i, i + 1, i + 2].map(corner)
                },
            })
            .collect()
    }

    /// Where the corners of each triangle are, and how many vertices they use.
    fn built(triangles: Vec<Triangle>, autosort: bool) -> (Vec<[u32; 3]>, usize) {
        let mut pass = Pass::default();
        pass.triangles = triangles.into();
        pass.autosort = autosort;
        let mut scene = Scene::default();
        scene.build(SHARES, &[], &[pass]);
        let mut used = scene.indices.clone();
        used.sort_unstable();
        used.dedup();
        (scene.indices.as_chunks().0.to_vec(), used.len())
    }

    #[test]
    fn a_strip_has_one_vertex_for_each_corner() {
        let m = Material {
            isp: 7 << 29,
            ..Material::default()
        };
        let (indices, used) = built(strip(m, &[1.; 6]), false);
        assert_eq!(indices, [[0, 1, 2], [3, 0, 2], [6, 0, 3], [9, 6, 3]]);
        assert_eq!(used, 6);
        // Neither another strip nor another material shares them.
        let mut both = strip(m, &[1.; 4]);
        both.extend(strip(m, &[1.; 4]));
        both[1].m.tsp = [1; 2];
        assert_eq!(built(both, false).1, 6 + 4);
    }

    #[test]
    fn sorting_does_not_part_the_triangles_of_a_strip() {
        let m = Material {
            list: 2,
            ..Material::default()
        };
        // The last of them is the farthest.
        assert_eq!(built(strip(m, &[5., 4., 3., 2., 1.]), true).1, 5);
    }

    #[test]
    fn what_the_guest_culls_goes_counterclockwise() {
        for mode in 0..4 {
            let m = Material {
                isp: 7 << 29 | mode << 27,
                ..Material::default()
            };
            let mut pass = Pass::default();
            pass.triangles = strip(m, &[1.; 4]).into();
            let mut scene = Scene::default();
            scene.build(SHARES, &[], &[pass]);
            let Step::Draw(state, _) = &scene.steps[0] else {
                panic!("{:?}", scene.steps)
            };
            assert_eq!(state.culls, mode >= 2);
            for (t, of) in strip(m, &[1.; 4])
                .iter()
                .zip(scene.indices.as_chunks::<3>().0)
            {
                let [a, b, c] = of.map(|i| {
                    let [x, y, ..] = scene.vertices[i as usize];
                    [x, y].map(f32::from_bits)
                });
                let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                if mode >= 2 {
                    assert_eq!(area > 0., drawn(&t.m, &t.v), "{mode}");
                }
            }
        }
    }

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
