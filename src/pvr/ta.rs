//! TA stream assembly and immutable material/geometry records. List identity
//! belongs to the first global parameter, not to each subsequent packet.
//!
//! What arrives is only kept, and followed far enough to know when a list
//! ends. The geometry is made on other threads: from most of it while the rest
//! arrives, and from what is left by whoever draws it. Flycast
//! 6c97987, core/hw/pvr/ta.cpp and ta_ctx.cpp, divides the work there too.
use super::{Pvr, Words, narrow};
use ahead::{Ahead, Helper, Raw};
use std::collections::BTreeMap;
use triangles::Triangles;

mod ahead;
mod state;
mod triangles;

type Packet = [u32; 16];
/// Red, green, blue, alpha. The guest may give fractions, but only their bytes
/// ever count.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) struct Color(pub [u8; 4]);

impl From<u32> for Color {
    fn from(argb: u32) -> Self {
        let [a, r, g, b] = argb.to_be_bytes();
        Self([r, g, b, a])
    }
}

const U8_TO_F32: [f32; 256] = {
    let mut lut = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = i as f32 / 255.0;
        i += 1;
    }
    lut
};

/// Red, green, blue, alpha.
pub(super) fn unpack(c: u32) -> [f32; 4] {
    let [a, r, g, b] = c.to_be_bytes();
    [
        U8_TO_F32[r as usize],
        U8_TO_F32[g as usize],
        U8_TO_F32[b as usize],
        U8_TO_F32[a as usize],
    ]
}
fn saturate(bits: u32) -> u8 {
    let f = f32::from_bits(bits & 0xffff0000);
    if f.is_nan() {
        255
    } else {
        (f.clamp(0., 1.) * 255.) as u8
    }
}
fn float_color(w: &[u32]) -> Color {
    Color([w[1], w[2], w[3], w[0]].map(saturate))
}
fn intensity(mut c: Color, level: u32) -> Color {
    // The two saturated bytes multiply with an eight-bit shift, not /255.
    let k = u32::from(saturate(level));
    for x in &mut c.0[..3] {
        *x = ((u32::from(*x) * k) >> 8) as u8;
    }
    c
}
fn uv16(value: u32) -> [f32; 2] {
    [
        f32::from_bits(value & 0xffff0000),
        f32::from_bits(value << 16),
    ]
}
#[derive(Clone, Copy, Default)]
pub(super) struct Attr {
    pub uv: [f32; 2],
    pub color: Color,
    pub offset: Color,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Vertex {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub attr: [Attr; 2],
}
impl Vertex {
    fn new(w: &[u32]) -> Self {
        Self {
            x: f32::from_bits(w[0]),
            y: f32::from_bits(w[1]),
            z: f32::from_bits(w[2]),
            ..Self::default()
        }
    }
}
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Material {
    pub pcw: u32,
    pub isp: u32,
    pub tsp: [u32; 2],
    pub tcw: [u32; 2],
    pub list: u32,
    pub clip: [u32; 4],
}
#[derive(Clone, Default)]
pub(super) struct Triangle {
    /// Follows the previous triangle of the same strip or volume header.
    pub continues_strip: bool,
    pub m: Material,
    pub v: [Vertex; 3],
}
#[derive(Clone, Default)]
pub(super) struct Pass {
    pub bytes: usize,
    rewound: bool,
    pub triangles: Triangles,
    pub autosort: bool,
    pub keep_z: bool,
    pub shared: bool,
    /// What has arrived since `triangles` were made. It counts in `bytes`.
    raw: Raw,
    /// How much of that is parsed already.
    ahead: Ahead,
    /// The parser as it was before that, once it has gone on to something else.
    parser: Option<Box<Parser>>,
    /// The stream was still open when the render started, so the TA wants the
    /// parser back.
    lent: bool,
}
#[derive(Clone, Default)]
pub(super) struct Ta {
    contexts: BTreeMap<u32, Pass>,
    current: Option<u32>,
    pass: usize,
    /// As it was before what the current pass has yet to parse.
    parser: Parser,
    /// Where the stream is by now.
    tracker: Tracker,
    /// The parser went along with a render, and nothing has reset it since.
    lending: bool,
    helper: Helper,
}
/// As much of a parser as decides how long packets are and when lists end.
#[derive(Clone, Copy, Default)]
struct Tracker {
    list: Option<u32>,
    /// Vertices take 64 bytes.
    wide: bool,
    /// The next 32 bytes complete a packet.
    half: bool,
}
#[derive(Clone, Default)]
pub(super) struct Parser {
    partial: Vec<u8>,
    list: Option<u32>,
    header: Option<Material>,
    face: [Attr; 2],
    strip: Vec<Vertex>,
    odd: bool,
    continues_strip: bool,
    clip: [u32; 4],
}
/// The interrupt for the end of a list.
fn end_of(list: u32) -> u32 {
    match list {
        n @ 0..=3 => 1 << (7 + n),
        4 => 1 << 21,
        _ => 0,
    }
}
impl Tracker {
    fn of(parser: &Parser) -> Self {
        let mut tracker = Self {
            list: parser.list,
            wide: parser.needs_more(7 << 29),
            half: false,
        };
        if let Some(&pcw) = parser.partial.first_chunk()
            && parser.partial.len() >= 32
        {
            tracker.follow(u32::from_le_bytes(pcw));
        }
        tracker
    }

    /// Go past 32 bytes that start with `pcw`. Returns interrupts.
    #[inline]
    fn follow(&mut self, pcw: u32) -> u32 {
        if std::mem::take(&mut self.half) {
            return 0;
        }
        let id = pcw >> 24 & 7;
        match pcw >> 29 {
            0 => {
                self.wide = false;
                return end_of(self.list.take().unwrap_or(id));
            }
            kind @ (4 | 5) => {
                let list = *self.list.get_or_insert(id);
                self.half = kind == 4 && is_wide_header(list, pcw);
                self.wide = list <= 4 && has_wide_vertices(list, pcw);
            }
            7 => self.half = self.wide,
            _ => (),
        }
        0
    }
}
fn is_wide_header(list: u32, pcw: u32) -> bool {
    list & 1 == 0 && pcw & 0x30 == 0x20 && (pcw & 64 != 0 || pcw & 12 == 12)
}
fn has_wide_vertices(list: u32, pcw: u32) -> bool {
    list & 1 != 0 || pcw >> 29 == 5 || (pcw & 8 != 0 && (pcw & 64 != 0 || pcw & 48 == 16))
}
impl Pass {
    /// Make the triangles of everything that has arrived, if this has the
    /// parser for it. Returns that afterwards.
    pub fn parse(&mut self) -> Returned {
        let mut parser = self.parser.take()?;
        self.parse_with(&mut parser);
        Some(parser)
    }

    fn parse_with(&mut self, parser: &mut Parser) {
        let mut raw = std::mem::take(&mut self.raw);
        // It counts them again.
        self.bytes -= 32 * raw.len();
        let mut done = 0;
        if let Some((chunks, made)) = self.ahead.take() {
            let pass;
            (*parser, pass) = *made;
            (self.bytes, self.triangles) = (pass.bytes, pass.triangles);
            done = chunks;
        }
        for bursts in raw.after(done) {
            parser.feed(bursts.as_flattened(), self);
        }
        raw.clear();
        self.raw = raw;
    }

    /// Start over, with the same memory.
    fn restart(&mut self) {
        let mut old = std::mem::take(self);
        old.triangles.clear();
        old.raw.clear();
        (self.triangles, self.raw) = (old.triangles, old.raw);
    }

    pub fn into_buffers(self) -> Buffers {
        (self.triangles, self.raw.into_buffer())
    }
}
/// The parser as a pass leaves it.
pub(super) type Returned = Option<Box<Parser>>;
/// What a pass is made of, for the next one.
pub(super) type Buffers = (Triangles, Vec<[u8; 32]>);
impl Ta {
    pub fn reset_parser(&mut self) {
        let parser = std::mem::replace(&mut self.parser, Parser::reset());
        self.tracker = Tracker::default();
        self.lending = false;
        if let Some(pass) = self.current.and_then(|k| self.contexts.get_mut(&k))
            && !pass.raw.is_empty()
            && pass.parser.is_none()
        {
            pass.parser = Some(Box::new(parser));
        }
    }

    /// Whether a 32-byte burst could end a list and so raise an interrupt.
    /// May claim so for the second half of a vertex, never the reverse.
    pub fn may_end_list(&self, burst: &[u8]) -> bool {
        !self.parser.partial.len().is_multiple_of(32) || burst[3] >> 5 == 0
    }

    /// Like `feed`, for bursts of which none may end a list. If they need
    /// anything but to be kept, this does nothing and returns `false`.
    #[inline]
    pub fn keep(&mut self, bursts: &[[u8; 32]]) -> bool {
        if !self.parser.partial.len().is_multiple_of(32) {
            return false;
        }
        let bytes = bursts.as_flattened().len();
        let Some(ctx) = self.current.and_then(|k| self.contexts.get_mut(&k)) else {
            return false;
        };
        if ctx.rewound || ctx.parser.is_some() || ctx.bytes + bytes > MOST_BYTES {
            return false;
        }
        for burst in bursts {
            let irq = self.tracker.follow(burst.word(0));
            debug_assert_eq!(irq, 0, "it ends a list");
        }
        ctx.raw.extend(bursts);
        ctx.bytes += bytes;
        if ctx.raw.is_plenty() {
            ctx.hand_over(&self.parser, &mut self.helper);
        }
        true
    }

    #[cfg(test)]
    pub fn kept(&self) -> Vec<[u8; 32]> {
        let current = self.current.and_then(|k| self.contexts.get(&k));
        current.map_or_else(Vec::new, |pass| {
            pass.raw.after(0).flatten().copied().collect()
        })
    }

    pub fn feed(&mut self, bytes: &[u8]) -> u32 {
        let Some(ctx) = self.current.and_then(|k| self.contexts.get_mut(&k)) else {
            return 0;
        };
        if ctx.rewound && !bytes.is_empty() {
            ctx.restart();
        }
        // The parser has been reset since.
        ctx.parse();
        let mut irq = 0;
        let mut rest = bytes;
        if self.parser.partial.len().is_multiple_of(32) {
            while let Some((burst, after)) = rest.split_first_chunk::<32>()
                && ctx.bytes + 32 <= MOST_BYTES
            {
                irq |= self.tracker.follow(burst.word(0));
                ctx.raw.push(*burst);
                ctx.bytes += 32;
                rest = after;
            }
            if ctx.raw.is_plenty() {
                ctx.hand_over(&self.parser, &mut self.helper);
            }
        }
        if !rest.is_empty() {
            ctx.parse_with(&mut self.parser);
            irq |= self.parser.feed(rest, ctx);
            self.tracker = Tracker::of(&self.parser);
        }
        irq
    }

    /// Leave nothing running. What is made already stays.
    pub fn rest(&mut self) {
        self.helper.rest();
    }

    /// Take the parser back from a pass that was drawn.
    pub fn return_parser(&mut self, pass: &Pass, parser: Returned) {
        if let Some(parser) = parser
            && pass.lent
            && std::mem::take(&mut self.lending)
        {
            self.parser = *parser;
        }
    }

    /// Whether every triangle has been made.
    fn is_parsed(&self) -> bool {
        self.contexts.values().all(|pass| pass.raw.is_empty())
    }

    fn parse(&mut self) {
        for (key, pass) in &mut self.contexts {
            if pass.parse().is_none() && Some(*key) == self.current {
                pass.parse_with(&mut self.parser);
            }
        }
    }
}
const MOST_BYTES: usize = 8 << 20;
impl Parser {
    fn reset() -> Self {
        Self {
            clip: [0, 0, 39, 14],
            ..Self::default()
        }
    }

    fn feed(&mut self, bytes: &[u8], ctx: &mut Pass) -> u32 {
        let mut irq = 0;
        let mut rest = bytes;
        // Fast path for 32-byte-aligned SQ bursts and CH2 DMA transfers.
        while rest.len() >= 32 && ctx.bytes + 32 <= MOST_BYTES {
            if self.partial.is_empty() {
                let mut w = [0u32; 16];
                let chunks = rest[..32].as_chunks::<4>().0;
                for i in 0..8 {
                    w[i] = u32::from_le_bytes(chunks[i]);
                }
                ctx.bytes += 32;
                if self.needs_more(w[0]) {
                    if rest.len() >= 64 && ctx.bytes + 32 <= MOST_BYTES {
                        let chunks2 = rest[32..64].as_chunks::<4>().0;
                        for i in 0..8 {
                            w[8 + i] = u32::from_le_bytes(chunks2[i]);
                        }
                        ctx.bytes += 32;
                        rest = &rest[64..];
                        irq |= self.packet(&w, ctx);
                    } else {
                        self.partial.extend_from_slice(&rest[..32]);
                        rest = &rest[32..];
                    }
                } else {
                    rest = &rest[32..];
                    irq |= self.packet(&w, ctx);
                }
            } else if self.partial.len() == 32 {
                let mut w = [0u32; 16];
                let c1 = self.partial.as_chunks::<4>().0;
                let c2 = rest[..32].as_chunks::<4>().0;
                for i in 0..8 {
                    w[i] = u32::from_le_bytes(c1[i]);
                    w[8 + i] = u32::from_le_bytes(c2[i]);
                }
                ctx.bytes += 32;
                rest = &rest[32..];
                self.partial.clear();
                irq |= self.packet(&w, ctx);
            } else {
                break;
            }
        }
        for &b in rest {
            if ctx.bytes >= MOST_BYTES {
                break;
            }
            self.partial.push(b);
            ctx.bytes += 1;
            if !matches!(self.partial.len(), 32 | 64) {
                continue;
            }
            let mut w = [0; 16];
            for (i, b) in self.partial.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_le_bytes(*b);
            }
            if self.partial.len() == 32 && self.needs_more(w[0]) {
                continue;
            }
            self.partial.clear();
            irq |= self.packet(&w, ctx);
        }
        irq
    }

    fn needs_more(&self, pcw: u32) -> bool {
        match pcw >> 29 {
            4 => is_wide_header(self.list.unwrap_or((pcw >> 24) & 7), pcw),
            7 => self
                .header
                .is_some_and(|m| has_wide_vertices(m.list, m.pcw)),
            _ => false,
        }
    }
    fn packet(&mut self, w: &Packet, pass: &mut Pass) -> u32 {
        let pcw = w[0];
        let id = pcw >> 24 & 7;
        match pcw >> 29 {
            0 => {
                self.header = None;
                self.strip.clear();
                self.continues_strip = false;
                return end_of(self.list.take().unwrap_or(id));
            }
            1 => self.clip = [w[4] & 63, w[5] & 31, w[6] & 63, w[7] & 31],
            4 | 5 => {
                self.strip.clear();
                self.continues_strip = false;
                self.odd = false;
                let list = *self.list.get_or_insert(id);
                if list > 4 {
                    self.header = None;
                    return 0;
                }
                let mut m = Material {
                    pcw,
                    isp: w[1],
                    tsp: [w[2], w[4]],
                    tcw: [w[3], w[5]],
                    list,
                    clip: self.clip,
                };
                if pcw >> 29 == 5 {
                    m.isp ^= 1 << 27;
                    self.face[0] = Attr {
                        color: Color::from(w[4]),
                        offset: Color::from(w[5]),
                        ..Attr::default()
                    };
                } else if list & 1 == 0 && pcw & 48 == 32 {
                    let i = if self.needs_more(pcw) { 8 } else { 4 };
                    self.face[0].color = float_color(&w[i..]);
                    if pcw & 64 != 0 {
                        self.face[1].color = float_color(&w[12..]);
                    } else if i == 8 {
                        self.face[0].offset = float_color(&w[12..]);
                    }
                }
                self.header = Some(m);
            }
            7 => {
                if let Some(m) = self.header {
                    if m.list & 1 != 0 || m.pcw >> 29 == 5 {
                        self.quad(w, m, pass);
                    } else {
                        let v = self.vertex(w, m);
                        if self.strip.len() == 2 {
                            let a = self.strip[0];
                            let b = self.strip[1];
                            if pass.triangles.capacity() == 0 {
                                pass.triangles.reserve(512);
                            }
                            pass.triangles.push(Triangle {
                                m,
                                continues_strip: self.continues_strip,
                                v: if self.odd { [b, a, v] } else { [a, b, v] },
                            });
                            if pcw & (1 << 28) != 0 {
                                self.strip.clear();
                                self.continues_strip = false;
                                self.odd = false;
                            } else {
                                self.continues_strip = true;
                                self.odd = !self.odd;
                                self.strip[0] = b;
                                self.strip[1] = v;
                            }
                        } else if pcw & (1 << 28) != 0 {
                            self.strip.clear();
                            self.continues_strip = false;
                            self.odd = false;
                        } else {
                            self.strip.push(v);
                        }
                    }
                }
            }
            _ => {}
        }
        0
    }
    fn vertex(&self, w: &Packet, m: Material) -> Vertex {
        let mut v = Vertex::new(&w[1..]);
        let tex = m.pcw & 8 != 0;
        let dual = m.pcw & 64 != 0;
        if !dual {
            let attr = &mut v.attr[0];
            if tex {
                attr.uv = if m.pcw & 1 != 0 {
                    uv16(w[4])
                } else {
                    [f32::from_bits(w[4]), f32::from_bits(w[5])]
                };
            }
            match (m.pcw >> 4) & 3 {
                0 => {
                    attr.color = Color::from(w[6]);
                    attr.offset = Color::from(w[7]);
                }
                1 => {
                    attr.color = float_color(&w[if tex { 8 } else { 4 }..]);
                    if tex {
                        attr.offset = float_color(&w[12..]);
                    }
                }
                _ => {
                    attr.color = intensity(self.face[0].color, w[6]);
                    attr.offset = intensity(self.face[0].offset, w[7]);
                }
            }
            return v;
        }
        for i in 0..=1 {
            let attr = &mut v.attr[i];
            let start = 4 + i * 4;
            if tex {
                attr.uv = if m.pcw & 1 != 0 {
                    uv16(w[start])
                } else {
                    [f32::from_bits(w[start]), f32::from_bits(w[start + 1])]
                };
            }
            let index = if !tex { 4 + i } else { start + 2 };
            match (m.pcw >> 4) & 3 {
                0 => {
                    attr.color = Color::from(w[index]);
                    attr.offset = Color::from(w[index + 1]);
                }
                1 => {
                    attr.color = float_color(&w[if tex { 8 } else { 4 }..]);
                    if tex {
                        attr.offset = float_color(&w[12..]);
                    }
                }
                _ => {
                    attr.color = intensity(self.face[i].color, w[index]);
                    attr.offset = intensity(self.face[i].offset, w[index + 1]);
                }
            }
        }
        v
    }
    fn quad(&mut self, w: &Packet, m: Material, pass: &mut Pass) {
        let mut v = [1, 4, 7, 10].map(|i| Vertex::new(&w[i..]));
        if m.list & 1 != 0 {
            pass.triangles.push(Triangle {
                m,
                continues_strip: std::mem::replace(&mut self.continues_strip, true),
                v: [v[0], v[1], v[2]],
            });
            return;
        }
        for (i, p) in v.iter_mut().take(3).enumerate() {
            p.attr[0] = self.face[0];
            p.attr[0].uv = uv16(w[13 + i]);
        }
        let [a, b, c, mut d] = v;
        // Flycast's order of operations, fused where its compiler fuses them.
        let [ab, ac, ad] = [b, c, d].map(|to| [to.x - a.x, to.y - a.y]);
        let cross = |u: [f32; 2]| u[0].mul_add(ab[1], -(u[1] * ab[0]));
        let t = cross(ad) / cross(ac);
        let axis = usize::from(ab[0] == 0.);
        let s = (-t).mul_add(ac[axis], ad[axis]) / ab[axis];
        let plane = |x: f32, y: f32, z: f32| t.mul_add(z - x, s.mul_add(y - x, x));
        d.z = plane(a.z, b.z, c.z);
        d.attr[0] = self.face[0];
        d.attr[0].uv =
            std::array::from_fn(|i| plane(a.attr[0].uv[i], b.attr[0].uv[i], c.attr[0].uv[i]));
        for (continues_strip, v) in [(false, [d, c, a]), (true, [a, c, b])] {
            pass.triangles.push(Triangle {
                m,
                v,
                continues_strip,
            });
        }
    }
}

impl Pvr {
    fn regions(&self, vram: &impl Words) -> (usize, usize) {
        let mut addr = self.read(0x2c) as usize;
        let mut size = if self.read(0x7c) & (1 << 21) == 0 {
            20
        } else {
            24
        };
        if (4..size).step_by(4).all(|i| vram.word(addr + i) >> 31 != 0) {
            addr += size;
        }
        if vram.word(addr) & (1 << 29) != 0 {
            size = 24;
        }
        (addr, size)
    }
    pub(super) fn region_clip(&self, vram: &impl Words) -> Option<[usize; 4]> {
        let (mut address, step) = self.regions(vram);
        let mut bounds = [usize::MAX, usize::MAX, 0, 0];
        // Bound the walk even if the CPU has not terminated the region array.
        for _ in 0..=3000 {
            let flags = vram.word(address);
            let x = (flags as usize >> 2 & 63) * 32;
            let y = (flags as usize >> 8 & 63) * 32;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x + 32);
            bounds[3] = bounds[3].max(y + 32);
            if flags >> 31 != 0 {
                return Some(bounds);
            }
            address += step;
        }
        None
    }
    pub(super) fn start_list(&mut self, cont: bool, vram: &mut super::Vram) {
        self.ta.pass = if cont { self.ta.pass + 1 } else { 0 };
        self.ta.reset_parser();
        let base = self.read(0x124);
        self.ta.current = Some(base);
        // TAData::ClearPartial rewinds the cursor but End() still reports
        // the previous stream until data arrives at the new cursor.
        let pass = self.ta.contexts.entry(base).or_default();
        if pass.rewound {
            pass.restart();
        }
        if pass.triangles.capacity() == 0
            && pass.raw.is_empty()
            && let Some(buffers) = self.queue.take_buffers()
        {
            (pass.triangles, pass.raw) = (buffers.0, Raw::with_buffer(buffers.1));
        }
        pass.rewound = pass.bytes != 0;
        let (region, size) = self.regions(vram);
        let empty = vram.word(region + size * self.ta.pass + 4) >> 31 != 0;
        let tiles = self.read(0x13c) as usize;
        let count = ((tiles & 63) + 1) * (((tiles >> 16) & 15) + 1);
        let mut addr = base as usize;
        // The first enabled non-modifier OPB in each tile links a render pass
        // to its TA context. Firmware can submit another list before rendering it.
        for list in 0..5 {
            let n = (self.read(0x140) >> (4 * list)) & 3;
            if n == 0 {
                continue;
            }
            let block = 16 << n;
            if list % 2 == 0 && !(list == 0 && empty) {
                for i in 0..count {
                    for (j, b) in base.to_le_bytes().iter().enumerate() {
                        let index = narrow(addr + i * block + j);
                        vram.written(index, 1)[index] = *b;
                    }
                }
                break;
            }
            addr += count * block;
        }
    }
    pub(super) fn take_passes(&mut self, vram: &impl Words) -> Vec<Pass> {
        let (mut addr, size) = self.regions(vram);
        let tile = vram.word(addr) & 0x3ffc;
        let mut passes = Vec::new();
        for _ in 0..10 {
            let flags = vram.word(addr);
            if flags & 0x3ffc != tile {
                break;
            }
            let Some(opb) = (4..size)
                .step_by(8)
                .map(|i| vram.word(addr + i))
                .find(|a| a >> 31 == 0)
            else {
                break;
            };
            let key = vram.word(opb as usize);
            if let Some(mut p) = self.ta.contexts.remove(&key) {
                if self.ta.current == Some(key) && p.parser.is_none() && !p.raw.is_empty() {
                    let parser = std::mem::replace(&mut self.ta.parser, Parser::reset());
                    p.parser = Some(Box::new(parser));
                    (p.lent, self.ta.lending) = (true, true);
                }
                p.autosort = if self.read(0x7c) & (1 << 21) != 0 {
                    flags & (1 << 29) == 0
                } else {
                    self.read(0x98) & 1 == 0
                };
                p.keep_z = flags & (1 << 30) != 0;
                p.shared = vram.word(addr + 8) == vram.word(addr + 16);
                passes.push(p);
            } else if passes.is_empty() {
                break;
            }
            if flags >> 31 != 0 {
                break;
            }
            addr += size;
        }
        passes
    }
    pub(super) fn background(&self, vram: &impl Words) -> [Triangle; 2] {
        let tag = self.read(0x8c) as usize;
        let base = (self.read(0x20) as usize & 0xf00000) + ((tag >> 3) & 0x1fffff) * 4;
        let read = |i| vram.word(base + i * 4);
        let isp = read(0);
        let pcw = (isp >> 22) & 15 | ((tag >> 20) as u32 & 128);
        let m = Material {
            pcw,
            isp: 7 << 29,
            tsp: [read(1), 0],
            tcw: [read(2), 0],
            ..Material::default()
        };
        let skip = (tag >> 24) & 7;
        let stride = 3 + skip
            * if pcw & 128 != 0 && self.read(0x74) & 256 != 0 {
                2
            } else {
                1
            };
        let z = (f32::from_bits(self.read(0x88)) - 1e-6).max(1e-11);
        let [mut a, mut b, mut c] = [0, 1, 2].map(|i| {
            let mut k = 3 + ((tag & 7) + i) * stride;
            let mut v = Vertex::new(&[read(k), read(k + 1), read(k + 2)]);
            k += 3;
            v.z = z;
            if pcw & 8 != 0 {
                v.attr[0].uv = if pcw & 1 != 0 {
                    k += 1;
                    uv16(read(k - 1).rotate_left(16))
                } else {
                    k += 2;
                    [f32::from_bits(read(k - 2)), f32::from_bits(read(k - 1))]
                };
            }
            v.attr[0].color = Color::from(read(k));
            v.attr[0].offset = Color::from(read(k + 1));
            v
        });
        if pcw & 8 == 0 {
            a.x = -256.;
            b.x = 896.;
            c.x = a.x;
            a.y = 0.;
            b.y = 0.;
            c.y = 480.;
        } else {
            if c.x == b.x {
                c.x = a.x;
                c.attr[0].uv[0] = a.attr[0].uv[0];
            }
            let du = (b.attr[0].uv[0] - a.attr[0].uv[0]) * 0.4;
            a.x -= 256.;
            b.x += 256.;
            c.x -= 256.;
            a.attr[0].uv[0] -= du;
            b.attr[0].uv[0] += du;
            c.attr[0].uv[0] -= du;
        }
        if self.read(0xf4) & 65536 != 0 {
            a.x *= 2.;
            b.x *= 2.;
            c.x *= 2.;
        }
        let mut d = c;
        d.x = b.x;
        d.attr[0].uv[0] = b.attr[0].uv[0];
        [
            Triangle {
                m,
                continues_strip: false,
                v: [a, b, c],
            },
            Triangle {
                m,
                continues_strip: true,
                v: [c, b, d],
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Field;

    fn saved(ta: &Ta) -> Vec<u8> {
        let mut bytes = vec![0; ta.size()];
        let mut writer = retroflux_state::Writer::new(&mut bytes[..]);
        ta.save(&mut writer).unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn open() -> Ta {
        let mut ta = Ta::default();
        ta.reset_parser();
        ta.current = Some(0);
        ta.contexts.insert(0, Pass::default());
        ta
    }

    /// Packets of every kind, in no sensible order.
    fn stream(seed: u32) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9e37_79b9) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut bytes = Vec::new();
        for _ in 0..200 {
            let kind = [0, 1, 4, 4, 5, 7, 7, 7, 7, 7, 7, 7][next() as usize % 12];
            let pcw = kind << 29 | (next() >> 8 & 0x17ff_ffff);
            bytes.extend(pcw.to_le_bytes());
            for _ in 0..7 {
                bytes.extend(((next() % 64) as f32).to_le_bytes());
            }
        }
        bytes
    }

    /// A turned sprite from 18 Wheeler. Rounding each product by itself puts the
    /// corner a little off the texture coordinates that Flycast draws with.
    #[test]
    fn the_last_corner_of_a_sprite_is_as_precise_as_flycasts() {
        let z = 0x5bb1_a2bc;
        let mut ta = open();
        for packet in [
            [0xa000_0009, 0, 0, 0, u32::MAX, 0, 0, 0],
            [
                0xf000_0000,
                0xc195_fa40,
                0x42cb_6b08,
                z,
                0x43b1_0820,
                0xc329_1ef8,
                z,
                0x4424_afd2,
            ],
            [
                0x437a_4a7c,
                z,
                0x438e_f7e1,
                0x4402_47be,
                0,
                0x3f80,
                0x3f80_3f80,
                0x3f80_3ee0,
            ],
        ] {
            ta.feed(&packet.map(u32::to_le_bytes).concat());
        }
        ta.parse();
        let corner = ta.contexts[&0].triangles[0].v[0];
        assert_eq!(corner.z.to_bits(), z);
        assert_eq!(corner.attr[0].uv, [f32::EPSILON / 2., 0.4375]);
    }

    #[test]
    fn it_makes_no_difference_when_a_stream_is_parsed() {
        for seed in 1..200 {
            let bytes = stream(seed);
            let (mut early, mut late) = (open(), open());
            for (i, burst) in bytes.chunks(32).enumerate() {
                let expected = early.feed(burst);
                early.parse();
                assert_eq!(late.feed(burst), expected, "{seed} {i}");
            }
            assert!(early.contexts[&0].triangles.len() > 5);
            assert_eq!(late.contexts[&0].triangles.len(), 0);
            assert!(saved(&early) == saved(&late), "{seed}");
        }
    }

    #[test]
    fn a_head_start_changes_nothing() {
        for seed in 1..60 {
            let bytes = stream(seed);
            let (first, rest) = bytes.split_at(bytes.len() / 64 * 32);
            let mut plain = open();
            plain.feed(&bytes);
            // Copies have none, whenever they are made.
            let mut ahead = open();
            ahead.feed(first);
            let mut copy = ahead.clone();
            for ta in [&mut ahead, &mut copy] {
                for bursts in rest.chunks(32 * 9) {
                    ta.feed(bursts);
                }
            }
            for ta in [&plain, &ahead, &copy] {
                assert!(ta.contexts[&0].triangles.is_empty());
            }
            assert!(ahead.contexts[&0].ahead.is_begun());
            for ta in [&mut plain, &mut ahead, &mut copy] {
                ta.parse();
            }
            assert!(plain.contexts[&0].triangles.len() > 5);
            assert!(saved(&plain) == saved(&ahead), "{seed}");
            assert!(saved(&plain) == saved(&copy), "{seed}");
        }
    }

    /// The guest may go back and forth between lists before it draws any.
    #[test]
    fn head_starts_of_several_passes_do_not_mix() {
        let (first, second) = (stream(1), stream(2));
        let alone = |bytes: &[u8]| {
            let mut ta = open();
            ta.feed(bytes);
            ta.parse();
            saved(&ta)
        };
        let expected = [alone(&first), alone(&second)];
        let (mut a, mut b) = (open(), open());
        for (one, other) in first.chunks(32 * 10).zip(second.chunks(32 * 10)) {
            a.feed(one);
            b.feed(other);
        }
        // The later one first, while the other is still under way.
        b.parse();
        let dropped = a.clone();
        drop(b.clone());
        a.parse();
        drop(dropped);
        assert!([saved(&a), saved(&b)] == expected);
    }

    #[test]
    fn keeping_a_burst_is_feeding_it() {
        for seed in 1..60 {
            let (mut fed, mut kept) = (open(), open());
            let mut count = 0;
            for bursts in stream(seed).as_chunks::<32>().0.chunks(3) {
                let irq = fed.feed(bursts.as_flattened());
                let quiet = bursts.iter().all(|burst| !kept.may_end_list(burst));
                if quiet && kept.keep(bursts) {
                    assert_eq!(irq, 0);
                    count += bursts.len();
                } else {
                    assert_eq!(kept.feed(bursts.as_flattened()), irq);
                }
            }
            assert!(count > 100, "{count}");
            assert!(saved(&fed) == saved(&kept), "{seed}");
        }
    }

    #[test]
    fn a_stream_can_be_cut_anywhere() {
        for seed in 1..60 {
            let bytes = stream(seed);
            let (mut whole, mut parts) = (open(), open());
            let expected = whole.feed(&bytes);
            let mut irq = 0;
            let mut rest = &bytes[..];
            let mut size = seed as usize;
            while !rest.is_empty() {
                size = size * 5 % 97 + 1;
                let (part, after) = rest.split_at((size * 4).min(rest.len()));
                irq |= parts.feed(part);
                rest = after;
            }
            assert_eq!(irq, expected);
            assert!(saved(&whole) == saved(&parts), "{seed}");
        }
    }

    #[test]
    fn a_drawn_pass_gives_its_parser_back() {
        for seed in 1..60 {
            let mut early = Pvr::default();
            let mut vram = super::super::Vram::default();
            early.write(0x144, 1 << 31, &mut vram);
            let mut late = early.clone();
            for p in [&mut early, &mut late] {
                p.ta.feed(&stream(seed));
            }
            early.ta.parse();
            assert!(!late.ta.is_parsed());
            for p in [&mut early, &mut late] {
                p.write(0x14, 1, &mut vram);
                assert!(p.ta.contexts.is_empty());
                p.finish_render();
            }
            assert!(saved(&early.ta) == saved(&late.ta), "{seed}");
        }
    }

    #[test]
    fn a_reset_does_not_reach_what_came_before() {
        for seed in 1..60 {
            let (first, second) = (stream(seed), stream(seed + 1000));
            let (mut early, mut late) = (open(), open());
            for ta in [&mut early, &mut late] {
                ta.feed(&first);
            }
            early.parse();
            for ta in [&mut early, &mut late] {
                ta.reset_parser();
                ta.feed(&second);
            }
            assert!(saved(&early) == saved(&late), "{seed}");
        }
    }

    #[test]
    fn lists_can_finish_before_or_after_the_guest_sees_the_interrupts() {
        use retroflux_worker::Mode;
        use std::sync::mpsc::channel;

        let bytes = stream(12);
        let mut plain = open();
        let expected: Vec<_> = bytes
            .chunks(32 * 9)
            .map(|chunk| {
                chunk.chunks(32).fold(0, |irq, burst| {
                    let irq = irq | plain.feed(burst);
                    plain.parse();
                    irq
                })
            })
            .collect();
        assert!(expected.iter().any(|irq| *irq != 0));
        for mode in [Mode::Inline, Mode::Thread] {
            let mut ta = open();
            let (resume, wait) = channel();
            let mut gate = (mode == Mode::Thread).then_some(wait);
            ta.helper = Helper::with_worker(mode, move || {
                if let Some(wait) = gate.take() {
                    wait.recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
            });
            let got: Vec<_> = bytes.chunks(32 * 9).map(|chunk| ta.feed(chunk)).collect();
            if mode == Mode::Thread {
                resume.send(()).unwrap();
            }
            assert_eq!(got, expected);
            ta.rest();
            assert!(ta.contexts[&0].ahead.is_begun());
            ta.parse();
            assert!(saved(&ta) == saved(&plain));
        }
    }

    #[test]
    fn restoring_while_another_owner_keeps_the_old_queue_alive() {
        use retroflux_worker::Mode;
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let mut expected = open();
        let bytes = stream(12);
        let (before, after) = bytes.split_at(32 * 101);
        expected.feed(before);
        expected.parse();
        let checkpoint = saved(&expected);

        let (entered, waiting) = channel();
        let (resume, gate) = channel();
        let mut gate = Some(gate);
        let mut ta = open();
        ta.helper = Helper::with_worker(Mode::Thread, move || {
            if let Some(gate) = gate.take() {
                let _ = entered.send(());
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
        });
        let mut other = ta.clone();
        // Disconnect the gate before either machine drops on a test failure.
        let release = resume;
        ta.feed(&stream(7));
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        // A second machine has its own claim behind the abandoned one.
        other.feed(&stream(19));
        let surviving = saved(&other);
        assert!(other.contexts[&0].ahead.is_begun());
        let mut reader = retroflux_state::Reader::new(&checkpoint);
        ta.load(&mut reader).unwrap();
        reader.finish().unwrap();
        assert!(saved(&ta) == checkpoint);
        assert_eq!(ta.feed(after), expected.feed(after));

        release.send(()).unwrap();
        other.parse();
        assert!(saved(&other) == surviving);
        ta.parse();
        expected.parse();
        assert!(saved(&ta) == saved(&expected));
    }

    #[test]
    fn a_stopped_list_worker_never_supplies_partial_geometry() {
        use retroflux_worker::Mode;
        for mode in [Mode::Inline, Mode::Thread] {
            let mut ta = open();
            let mut first = true;
            ta.helper = Helper::with_worker(mode, move || {
                assert!(std::mem::take(&mut first), "stopped between chunks");
            });
            for chunk in stream(7).chunks(32 * 10) {
                ta.feed(chunk);
            }
            ta.rest();
            let expected = saved(&ta.clone());
            ta.parse();
            assert!(saved(&ta) == expected);
        }
    }

    #[test]
    fn resting_keeps_the_prefix_but_not_an_abandoned_pass() {
        use retroflux_worker::Mode;
        let mut ta = open();
        ta.helper = Helper::with_worker(Mode::Thread, || {});
        let abandoned = stream(19);
        // More batches than the queue retains, without drawing a picture.
        for _ in 0..4 {
            for chunk in abandoned.chunks(32 * 10) {
                ta.feed(chunk);
            }
        }
        ta.contexts.get_mut(&0).unwrap().restart();
        ta.reset_parser();
        let bytes = stream(20);
        let (first, last) = bytes.split_at(32 * 101);
        ta.feed(first);
        ta.rest();
        ta.feed(last);
        let expected = saved(&ta.clone());
        ta.parse();
        assert!(saved(&ta) == expected);
    }
}
