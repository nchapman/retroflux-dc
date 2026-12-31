//! The PowerVR renderer. Everything the guest can see stays in `Pvr` and
//! VRAM; the GPU only holds scratch copies that one render uses and drops.
mod scene;
mod server;
mod textures;

use super::{
    Pvr, Surface,
    ta::{Pass, unpack},
    vram::Mirror,
};
use crate::timeline::{Span, span};
use retroflux_dc_gpu::{Context, Frame, Painter};
use retroflux_sdk::GraphicsError;
use scene::{Scene, View};
#[cfg(test)]
pub(super) use server::NUDGE;
pub(crate) use server::{Gpu, Loan};
use textures::Textures;

type Result<T> = std::result::Result<T, GraphicsError>;

/// Draws for one machine at a time, on the device that every method is given.
/// Call `release` before dropping it, unless the device is gone.
pub(crate) struct Drawer {
    /// Made when there is something to draw, and again after any failure.
    painter: Option<Painter>,
    /// Matches that of the memory that the painter has a copy of.
    memory: u64,
    /// How many decoded texels to keep.
    capacity: u32,
    textures: Textures,
    items: Vec<textures::Item>,
    scene: Scene,
}

impl Default for Drawer {
    fn default() -> Self {
        Self {
            painter: None,
            memory: 0,
            capacity: textures::CAPACITY,
            textures: Textures::default(),
            items: Vec::new(),
            scene: Scene::default(),
        }
    }
}

impl Drawer {
    /// Find out whether the device will do.
    pub fn prepare(&mut self, context: Context<'_>) -> Result<&mut Painter> {
        if self.painter.is_none() {
            self.memory = 0;
            self.painter = Some(Painter::new(context, self.capacity)?);
        }
        Ok(self.painter.as_mut().expect("just made"))
    }

    /// Returns whether the device is done with everything. If not, it must not
    /// be destroyed.
    pub fn release(&mut self, context: Context<'_>) -> bool {
        self.painter.take().is_none_or(|p| p.destroy(context))
    }

    /// Draw every pass into `target`, whose size is already set.
    fn draw(
        &mut self,
        context: Context<'_>,
        p: &Pvr,
        vram: &mut Mirror,
        passes: &[Pass],
        target: &mut Surface,
    ) -> Result<()> {
        let preparing = span(Span::RenderPrepare);
        self.prepare(context)?;
        let painter = self.painter.as_mut().expect("just prepared");
        let size = [target.width, target.height];
        let scene = &mut self.scene;
        let view = View {
            size,
            cull: f32::from_bits(p.read(0x78)),
            stride: stride(p),
            casts: painter.casts(),
        };
        scene.packed_textures.clear();
        if !p.copies_screens {
            scene.packed_textures.extend(&p.packed_textures);
        }
        scene.build(view, &p.background(vram), passes);
        #[cfg(feature = "profile")]
        scene.count();
        if !vram.claim(&mut self.memory) {
            self.textures = Textures::default();
        }
        let changed = vram.refresh(&scene.pages, |at, bytes| {
            painter.write_ram(context, at, bytes);
        });
        self.textures.changed(&changed);
        let used = &scene.textures;
        let places = self.textures.place(used, self.capacity, &mut self.items);
        let decoded = !places.contains(&textures::ABSENT);
        scene.place(places);
        let mut tables = [0; 128 + 1024];
        let (fog, palette) = tables.split_at_mut(128);
        fog.copy_from_slice(&p.regs[0x200 / 4..][..128]);
        palette.copy_from_slice(&p.regs[0x1000 / 4..][..1024]);
        let globals = globals(p, size);
        let dithers = painter.dithers() && !p.copies_screens && target.is_565_texture();
        let frame = Frame {
            size: size.map(|n| n as u32),
            globals: bytemuck::cast_slice(&globals),
            tables: bytemuck::cast_slice(&tables),
            vertices: bytemuck::cast_slice(&scene.vertices),
            materials: bytemuck::cast_slice(&scene.materials),
            runs: &scene.runs,
            volumes: bytemuck::cast_slice(&scene.volumes),
            bins: bytemuck::cast_slice(&scene.bins),
            items: &self.items,
            decoded,
            steps: &scene.steps,
            dithers,
        };
        painter.draw(context, &frame)?;
        preparing.end();
        let drawing = span(Span::RenderGpu);
        painter.finish(context)?;
        drawing.end();
        let _span = span(Span::RenderCopy);
        target.pixels = painter.read(context)?;
        if dithers {
            target.set_dithered();
        }
        Ok(())
    }
}

/// Texels per row of a texture that takes its stride from a register.
fn stride(p: &Pvr) -> usize {
    (p.read(0xe4) & 31) as usize * 32
}

/// Matches `Globals` in the shader.
fn globals(p: &Pvr, size: [usize; 2]) -> [f32; 24] {
    let mut out = [0.; 24];
    out[0] = size[0] as f32;
    out[1] = size[1] as f32;
    out[2] = f32::from_bits(size[0] as u32 / 32);
    out[3] = f32::from_bits(p.read(0x11c) & 255);
    for (slot, register) in [(4, 0xb0), (8, 0xb4), (12, 0xc0), (16, 0xbc)] {
        out[slot..slot + 4].copy_from_slice(&unpack(p.read(register)));
    }
    let density = p.read(0xb8);
    out[20] = (density >> 8 & 255) as f32 / 128. * 2f32.powi(i32::from(density as i8));
    out[21] = (p.read(0x74) & 255) as f32 / 256.;
    out[22] = f32::from_bits(p.read(0x108) & 3);
    out[23] = f32::from_bits(stride(p) as u32);
    out
}
