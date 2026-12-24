//! TA stream assembly and immutable material/geometry records. List identity
//! belongs to the first global parameter, not to each subsequent packet.
use super::{Pvr, narrow, word};
use std::collections::BTreeMap;

mod state;

type Packet = [u32; 16];
pub(super) type Color = [f32; 4]; // red, green, blue, alpha
const U8_TO_F32: [f32; 256] = {
    let mut lut = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = i as f32 / 255.0;
        i += 1;
    }
    lut
};

pub(super) fn unpack(c: u32) -> Color {
    let [a, r, g, b] = c.to_be_bytes();
    [
        U8_TO_F32[r as usize],
        U8_TO_F32[g as usize],
        U8_TO_F32[b as usize],
        U8_TO_F32[a as usize],
    ]
}
#[cfg(any(test, feature = "hardware"))]
pub(super) fn pack(c: Color) -> u32 {
    // Preserve which side of a half-byte the shader float landed on.
    // A second f32 rounding here would turn e.g. 0.9f32 into exactly 229.5.
    let [r, g, b, a] = c.map(|v| (f64::from(v.clamp(0., 1.)) * 255.).round() as u8);
    u32::from_be_bytes([a, r, g, b])
}
fn saturate(bits: u32) -> u32 {
    let f = f32::from_bits(bits & 0xffff0000);
    if f.is_nan() {
        255
    } else {
        (f.clamp(0., 1.) * 255.) as u32
    }
}
fn float_color(w: &[u32]) -> Color {
    [w[1], w[2], w[3], w[0]].map(|f| U8_TO_F32[saturate(f) as usize])
}
fn intensity(mut c: Color, level: u32) -> Color {
    // The two saturated bytes multiply with an eight-bit shift, not /255.
    let k = saturate(level);
    for x in &mut c[..3] {
        let byte = (*x * 255.).round() as u32;
        *x = U8_TO_F32[((byte * k) >> 8).min(255) as usize];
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
#[derive(Clone, Copy, Default)]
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
    pub continues_strip: bool,
    pub m: Material,
    pub v: [Vertex; 3],
}
#[derive(Clone, Default)]
pub(super) struct Pass {
    pub bytes: usize,
    rewound: bool,
    pub triangles: Vec<Triangle>,
    pub autosort: bool,
    pub keep_z: bool,
    pub shared: bool,
}
#[derive(Clone, Default)]
pub(super) struct Ta {
    contexts: BTreeMap<u32, Pass>,
    current: Option<u32>,
    pass: usize,
    parser: Parser,
}
#[derive(Clone, Default)]
struct Parser {
    partial: Vec<u8>,
    list: Option<u32>,
    header: Option<Material>,
    face: [Attr; 2],
    strip: Vec<Vertex>,
    odd: bool,
    continues_strip: bool,
    clip: [u32; 4],
}
impl Ta {
    pub fn reset_parser(&mut self) {
        self.parser.partial.clear();
        self.parser.list = None;
        self.parser.header = None;
        self.parser.face = [Attr::default(); 2];
        self.parser.strip.clear();
        self.parser.odd = false;
        self.parser.continues_strip = false;
        self.parser.clip = [0, 0, 39, 14];
    }
    /// Whether a 32-byte burst could end a list and so raise an interrupt.
    /// May claim so for the second half of a vertex, never the reverse.
    pub fn may_end_list(&self, burst: &[u8]) -> bool {
        !self.parser.partial.len().is_multiple_of(32) || burst[3] >> 5 == 0
    }

    pub fn feed(&mut self, bytes: &[u8]) -> u32 {
        let Some(ctx) = self.current.and_then(|k| self.contexts.get_mut(&k)) else {
            return 0;
        };
        if ctx.rewound && !bytes.is_empty() {
            let mut triangles = std::mem::take(&mut ctx.triangles);
            triangles.clear();
            *ctx = Pass {
                triangles,
                ..Pass::default()
            };
        }
        let mut irq = 0;
        let parser = &mut self.parser;
        let mut rest = bytes;
        // Fast path for 32-byte-aligned SQ bursts and CH2 DMA transfers.
        while rest.len() >= 32 && ctx.bytes + 32 <= (8 << 20) {
            if parser.partial.is_empty() {
                let mut w = [0u32; 16];
                let chunks = rest[..32].as_chunks::<4>().0;
                for i in 0..8 {
                    w[i] = u32::from_le_bytes(chunks[i]);
                }
                ctx.bytes += 32;
                if parser.needs_more(w[0]) {
                    if rest.len() >= 64 && ctx.bytes + 32 <= (8 << 20) {
                        let chunks2 = rest[32..64].as_chunks::<4>().0;
                        for i in 0..8 {
                            w[8 + i] = u32::from_le_bytes(chunks2[i]);
                        }
                        ctx.bytes += 32;
                        rest = &rest[64..];
                        irq |= parser.packet(&w, ctx);
                    } else {
                        parser.partial.extend_from_slice(&rest[..32]);
                        rest = &rest[32..];
                    }
                } else {
                    rest = &rest[32..];
                    irq |= parser.packet(&w, ctx);
                }
            } else if parser.partial.len() == 32 {
                let mut w = [0u32; 16];
                let c1 = parser.partial.as_chunks::<4>().0;
                let c2 = rest[..32].as_chunks::<4>().0;
                for i in 0..8 {
                    w[i] = u32::from_le_bytes(c1[i]);
                    w[8 + i] = u32::from_le_bytes(c2[i]);
                }
                ctx.bytes += 32;
                rest = &rest[32..];
                parser.partial.clear();
                irq |= parser.packet(&w, ctx);
            } else {
                break;
            }
        }
        for &b in rest {
            if ctx.bytes >= 8 << 20 {
                break;
            }
            parser.partial.push(b);
            ctx.bytes += 1;
            if !matches!(parser.partial.len(), 32 | 64) {
                continue;
            }
            let mut w = [0; 16];
            for (i, b) in parser.partial.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_le_bytes(*b);
            }
            if parser.partial.len() == 32 && parser.needs_more(w[0]) {
                continue;
            }
            parser.partial.clear();
            irq |= parser.packet(&w, ctx);
        }
        irq
    }
}
impl Parser {
    fn needs_more(&self, pcw: u32) -> bool {
        match pcw >> 29 {
            4 => {
                self.list.unwrap_or((pcw >> 24) & 7) & 1 == 0
                    && pcw & 0x30 == 0x20
                    && (pcw & 64 != 0 || pcw & 12 == 12)
            }
            7 => self.header.is_some_and(|m| {
                m.list & 1 != 0
                    || m.pcw >> 29 == 5
                    || (m.pcw & 8 != 0 && (m.pcw & 64 != 0 || m.pcw & 48 == 16))
            }),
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
                return match self.list.take().unwrap_or(id) {
                    n @ 0..=3 => 1 << (7 + n),
                    4 => 1 << 21,
                    _ => 0,
                };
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
                        color: unpack(w[4]),
                        offset: unpack(w[5]),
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
                    attr.color = unpack(w[6]);
                    attr.offset = unpack(w[7]);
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
                    attr.color = unpack(w[index]);
                    attr.offset = unpack(w[index + 1]);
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
    fn quad(&self, w: &Packet, m: Material, pass: &mut Pass) {
        let mut v = [1, 4, 7, 10].map(|i| Vertex::new(&w[i..]));
        if m.list & 1 != 0 {
            pass.triangles.push(Triangle {
                m,
                continues_strip: false,
                v: [v[0], v[1], v[2]],
            });
            return;
        }
        for (i, p) in v.iter_mut().take(3).enumerate() {
            p.attr[0] = self.face[0];
            p.attr[0].uv = uv16(w[13 + i]);
        }
        let [a, b, c, mut d] = v;
        let det = |u: Vertex, t: Vertex| (u.x - a.x) * (t.y - a.y) - (u.y - a.y) * (t.x - a.x);
        let s = det(d, c) / det(b, c);
        let t = det(b, d) / det(b, c);
        let plane = |x: f32, y: f32, z: f32| x + s * (y - x) + t * (z - x);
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
    fn regions(&self, vram: &[u8]) -> (usize, usize) {
        let mut addr = self.read(0x2c) as usize;
        let mut size = if self.read(0x7c) & (1 << 21) == 0 {
            20
        } else {
            24
        };
        if (4..size)
            .step_by(4)
            .all(|i| word(vram, addr + i) >> 31 != 0)
        {
            addr += size;
        }
        if word(vram, addr) & (1 << 29) != 0 {
            size = 24;
        }
        (addr, size)
    }
    pub(super) fn region_clip(&self, vram: &[u8]) -> Option<[usize; 4]> {
        let (mut address, step) = self.regions(vram);
        let mut bounds = [usize::MAX, usize::MAX, 0, 0];
        // Bound the walk even if the CPU has not terminated the region array.
        for _ in 0..=3000 {
            let flags = word(vram, address);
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
    pub(super) fn start_list(&mut self, cont: bool, vram: &mut [u8]) {
        self.ta.pass = if cont { self.ta.pass + 1 } else { 0 };
        self.ta.reset_parser();
        let base = self.read(0x124);
        self.ta.current = Some(base);
        // TAData::ClearPartial rewinds the cursor but End() still reports
        // the previous stream until data arrives at the new cursor.
        let pass = self.ta.contexts.entry(base).or_default();
        if pass.rewound {
            let mut triangles = std::mem::take(&mut pass.triangles);
            triangles.clear();
            *pass = Pass {
                triangles,
                ..Pass::default()
            };
        }
        if pass.triangles.capacity() == 0
            && let Some(buf) = self.queue.take_triangle_buf()
        {
            pass.triangles = buf;
        }
        pass.rewound = pass.bytes != 0;
        let (region, size) = self.regions(vram);
        let empty = word(vram, region + size * self.ta.pass + 4) >> 31 != 0;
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
                        vram[narrow(addr + i * block + j)] = *b;
                    }
                }
                break;
            }
            addr += count * block;
        }
    }
    pub(super) fn take_passes(&mut self, vram: &[u8]) -> Vec<Pass> {
        let (mut addr, size) = self.regions(vram);
        let tile = word(vram, addr) & 0x3ffc;
        let mut passes = Vec::new();
        for _ in 0..10 {
            let flags = word(vram, addr);
            if flags & 0x3ffc != tile {
                break;
            }
            let Some(opb) = (4..size)
                .step_by(8)
                .map(|i| word(vram, addr + i))
                .find(|a| a >> 31 == 0)
            else {
                break;
            };
            let key = word(vram, opb as usize);
            if let Some(mut p) = self.ta.contexts.remove(&key) {
                p.autosort = if self.read(0x7c) & (1 << 21) != 0 {
                    flags & (1 << 29) == 0
                } else {
                    self.read(0x98) & 1 == 0
                };
                p.keep_z = flags & (1 << 30) != 0;
                p.shared = word(vram, addr + 8) == word(vram, addr + 16);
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
    pub(super) fn background(&self, vram: &[u8]) -> [Triangle; 2] {
        let tag = self.read(0x8c) as usize;
        let base = (self.read(0x20) as usize & 0xf00000) + ((tag >> 3) & 0x1fffff) * 4;
        let read = |i| word(vram, base + i * 4);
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
            v.attr[0].color = unpack(read(k));
            v.attr[0].offset = unpack(read(k + 1));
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
