//! Whole-pass compute replay. The GPU never owns guest state: a successful
//! dispatch fills exactly the ARGB surface consumed by the normal resolver.
use super::{Pass, Primitive, Pvr, Surface, pack, unpack};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use wgpu::BufferUsages as Usage;

const MAX_TRIS: usize = 256;
const MAX_TILES: usize = 64 * 16;
const MAX_LINKS: usize = 32768;
const VRAM: usize = 8 << 20;

#[derive(Default)]
pub(in crate::pvr) struct Hardware {
    pub(in crate::pvr) enabled: bool,
    gpu: Option<Box<Gpu>>,
    draws: u64,
}

impl Clone for Hardware {
    fn clone(&self) -> Self {
        // Preserve the host preference, not the device, counters or staging.
        Self {
            enabled: self.enabled,
            ..Self::default()
        }
    }
}

impl Hardware {
    pub(in crate::pvr) fn invalidate(&mut self) {
        self.gpu = None;
        self.draws = 0;
    }
}

impl Pvr {
    pub(crate) fn enable_hardware(&mut self) -> Result<(), String> {
        let gpu = Gpu::new().map_err(|e| format!("PVR compute: {e}"))?;
        self.hardware = Hardware {
            enabled: true,
            gpu: Some(Box::new(gpu)),
            draws: 0,
        };
        Ok(())
    }

    /// Preserve selection across power cycles, never the device or counters.
    pub(crate) fn inherit_renderer(&mut self, previous: &Self) {
        self.hardware = previous.hardware.clone();
    }

    pub(crate) fn hardware_draws(&self) -> u64 {
        self.hardware.draws
    }

    #[cfg(test)]
    pub(in crate::pvr) fn repeat_readback(&self, target: &mut Surface) {
        let gpu = self.hardware.gpu.as_ref().unwrap();
        let commands = gpu.device.create_command_encoder(&Default::default());
        gpu.readback(commands, target).unwrap();
    }

    pub(super) fn try_hardware(
        &mut self,
        vram: &[u8],
        pass: &Pass,
        prims: &[Primitive],
        target: &mut Surface,
    ) -> bool {
        if !self.hardware.enabled
            || prims.is_empty()
            || prims.len() > MAX_TRIS
            || vram.len() != VRAM
        {
            return false;
        }
        if self.hardware.gpu.is_none() && self.enable_hardware().is_err() {
            self.hardware.enabled = false;
            return false;
        }
        let stride = (self.read(0xe4) & 31) * 32;
        let alpha = self.read(0x11c) & 255;
        let gpu = self.hardware.gpu.as_mut().unwrap();
        let Some(textured) = gpu.scene.build(prims, pass.autosort, stride, alpha, target) else {
            return false;
        };
        if gpu.draw(textured.then_some(vram), target).is_err() {
            // A failed mapping may still be pending. Never reuse that device.
            self.hardware.gpu = None;
            self.hardware.enabled = false;
            return false;
        }
        self.hardware.draws = self.hardware.draws.saturating_add(1);
        true
    }
}

// One triangle record in tile.wgsl: three (xy, uv) vertices, then two
// four-word groups for depth/color/control and planar texture layout.
const TRI_BYTES: usize = 20 * 4;
#[derive(Default)]
struct Scene {
    triangles: Vec<u8>,
    bins: Vec<u8>,
}

impl Scene {
    fn build(
        &mut self,
        prims: &[Primitive],
        autosort: bool,
        stride: u32,
        alpha: u32,
        target: &Surface,
    ) -> Option<bool> {
        self.triangles.clear();
        let mut textured = false;
        for prim in prims {
            textured |= self.encode(prim, autosort, stride, alpha)?;
        }
        // Prefix offsets followed by ordered primitive indices per 32x32 tile.
        let tiles = target.pixels.len() / 1024;
        self.bins.clear();
        self.bins.resize((tiles + 1) * 4, 0);
        let mut offset = tiles + 1;
        for tile in 0..tiles {
            let x = tile * 32 % target.width;
            let y = tile * 32 / target.width * 32;
            self.bins[tile * 4..][..4].copy_from_slice(&(offset as u32).to_le_bytes());
            for (i, prim) in prims.iter().enumerate() {
                if prim.visible(x, y, [target.width, target.height]) {
                    if offset > tiles + MAX_LINKS {
                        return None;
                    }
                    self.bins.extend_from_slice(&(i as u32).to_le_bytes());
                    offset += 1;
                }
            }
        }
        self.bins[tiles * 4..][..4].copy_from_slice(&(offset as u32).to_le_bytes());
        Some(textured)
    }

    fn encode(
        &mut self,
        prim: &Primitive,
        autosort: bool,
        stride: u32,
        alpha: u32,
    ) -> Option<bool> {
        let m = prim.t.m;
        let tsp = m.tsp[0];
        let tcw = m.tcw[0];
        let z = prim.t.v[0].z;
        let textured = m.pcw & 8 != 0;
        let blend = tsp >> 26;
        // TSP top bits encode (src << 3) | dst. Accept zero/zero (empty
        // background, shade ignored), replace and source-over. Color-producing
        // fragments require fog off, no clamp, no offset and flat shading.
        if !matches!(m.list, 0 | 2 | 4)
            || !z.is_normal()
            || z <= 0.
            || tsp & (3 << 24) != 0
            || !matches!(blend, 0 | 8 | 37)
            || (blend == 0 && m.list == 4)
            || (blend != 0 && (tsp >> 21 & 7 != 4 || m.pcw & 6 != 0))
        {
            return None;
        }
        let width = 8 << (tsp >> 3 & 7);
        let height = 8 << (tsp & 7);
        let area = prim.area.abs() as u32;
        // Exact dyadic barycentrics: power-of-two area and constant power-of-two
        // Z. Bound twice-area * texel coordinate to the f32 integer mantissa.
        // TCW high bits: planar RGB565 without VQ or mips. Only nearest
        // sampling, repeat addressing and decal combine are implemented.
        let sampler = (0x3f << 13) | (3 << 6);
        if textured
            && (tcw >> 26 != 3
                || tsp & sampler != 0
                || !area.is_power_of_two()
                || z.to_bits() & 0x7fffff != 0
                || !(1e-20..=1e20).contains(&z))
        {
            return None;
        }
        let attr = prim.t.v[2].attr[0];
        let mut color = pack(attr.color);
        if unpack(color) != attr.color {
            return None;
        }
        if tsp & (1 << 20) == 0 {
            color |= 0xff000000;
        }
        let mut push = |word: u32| self.triangles.extend_from_slice(&word.to_le_bytes());
        for v in prim.t.v {
            if v.z != z {
                return None;
            }
            // Integral screen points keep both half-pixel edge products exact.
            for n in [v.x, v.y] {
                if !(-512.0..=2048.0).contains(&n) || n.fract() != 0. {
                    return None;
                }
                push(n as i32 as u32);
            }
            for (uv, size) in v.attr[0].uv.into_iter().zip([width, height]) {
                let n = if textured { uv * size as f32 } else { 0. };
                if !(0.0..=size as f32).contains(&n)
                    || n.fract() != 0.
                    || (textured && 2 * area as u64 * n as u64 > 1 << 24)
                {
                    return None;
                }
                push(n as u32);
            }
        }
        let (mode, write) = super::depth_state(m, autosort);
        let punch = m.list == 4;
        let control =
            mode | (write as u32) << 3 | (textured as u32) << 4 | (punch as u32) << 5 | alpha << 8;
        let pitch = if tcw & (1 << 25) != 0 && stride != 0 {
            stride
        } else {
            width
        };
        for word in [
            z.to_bits(),
            color,
            control,
            blend,
            (tcw & 0xfffff) * 4,
            width,
            height,
            pitch,
        ] {
            push(word);
        }
        Some(textured)
    }
}

type ResultGpu<T> = Result<T, Box<dyn std::error::Error>>;
struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    group: wgpu::BindGroup,
    buffers: [wgpu::Buffer; 4],
    staging: wgpu::Buffer,
    scene: Scene,
    failed: Arc<AtomicBool>,
}
impl Gpu {
    fn new() -> ResultGpu<Self> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
        let info = adapter.get_info();
        if !matches!(
            info.device_type,
            wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
        ) {
            return Err("physical GPU required".into());
        }
        #[cfg(test)]
        eprintln!(
            "PVR: {} {:?} {:?}",
            info.name, info.backend, info.device_type
        );
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
        // wgpu's default uncaptured-error handler panics. Quarantine this
        // context instead; failed work cannot supply the guest image.
        let failed = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&failed);
        device.set_device_lost_callback(move |_, _| lost.store(true, Ordering::Release));
        let errors = Arc::clone(&failed);
        device.on_uncaptured_error(Arc::new(move |_| errors.store(true, Ordering::Release)));
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::include_wgsl!("tile.wgsl"));
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("PVR tiles"),
            layout: None,
            module: &module,
            entry_point: None,
            compilation_options: Default::default(),
            cache: None,
        });
        if let Some(err) = pollster::block_on(scope.pop()) {
            return Err(err.into());
        }
        let buffer = |size: usize, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: size as u64,
                usage,
                mapped_at_creation: false,
            })
        };
        let input = Usage::STORAGE | Usage::COPY_DST;
        let size = MAX_TILES * 1024 * 4;
        let buffers = [
            buffer(MAX_TRIS * TRI_BYTES, input),
            buffer((MAX_TILES + 1 + MAX_LINKS) * 4, input),
            buffer(VRAM, input),
            buffer(size, Usage::STORAGE | Usage::COPY_SRC),
        ];
        let staging = buffer(size, Usage::MAP_READ | Usage::COPY_DST);
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[0, 1, 2, 3].map(|binding| wgpu::BindGroupEntry {
                binding,
                resource: buffers[binding as usize].as_entire_binding(),
            }),
        });
        if failed.load(Ordering::Acquire) {
            return Err("GPU resource creation failed".into());
        }
        Ok(Self {
            failed,
            device,
            queue,
            pipeline,
            group,
            buffers,
            staging,
            scene: Scene::default(),
        })
    }

    fn draw(&self, vram: Option<&[u8]>, target: &mut Surface) -> ResultGpu<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err("GPU unavailable".into());
        }
        let [tris, bins, ram, _] = &self.buffers;
        self.queue.write_buffer(tris, 0, &self.scene.triangles);
        self.queue.write_buffer(bins, 0, &self.scene.bins);
        if let Some(bytes) = vram {
            self.queue.write_buffer(ram, 0, bytes);
        }
        let mut commands = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = commands.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.dispatch_workgroups(target.width as u32 / 8, target.height as u32 / 8, 1);
        }
        self.readback(commands, target)
    }

    fn readback(&self, mut commands: wgpu::CommandEncoder, target: &mut Surface) -> ResultGpu<()> {
        let out = &self.buffers[3];
        let size = (target.pixels.len() * 4) as u64;
        commands.copy_buffer_to_buffer(out, 0, &self.staging, 0, size);
        self.queue.submit([commands.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        self.staging
            .map_async(wgpu::MapMode::Read, ..size, move |result| {
                let _ = tx.send(result);
            });
        let timeout = Duration::from_secs(10);
        let start = std::time::Instant::now();
        self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(timeout),
        })?;
        // Another thread may still be delivering the callback. Share the poll
        // deadline, and never keep a completed mapping on a rejected submission.
        rx.recv_timeout(timeout.saturating_sub(start.elapsed()))??;
        let result = self.copy_pixels(target, size);
        self.staging.unmap();
        result
    }

    fn copy_pixels(&self, target: &mut Surface, size: u64) -> ResultGpu<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err("GPU submission failed".into());
        }
        let bytes = self.staging.get_mapped_range(..size)?;
        for (dst, src) in target.pixels.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *dst = u32::from_le_bytes(*src);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pvr::ta::Triangle;

    #[test]
    #[ignore = "requires a physical GPU"]
    fn submission_error_releases_completed_mapping() {
        let gpu = Gpu::new().unwrap();
        let mut target = Surface::new(&Pvr::default());
        let read = |target: &mut Surface| {
            gpu.readback(
                gpu.device.create_command_encoder(&Default::default()),
                target,
            )
        };
        gpu.failed.store(true, Ordering::Release);
        assert_eq!(
            read(&mut target).unwrap_err().to_string(),
            "GPU submission failed"
        );
        gpu.failed.store(false, Ordering::Release);
        read(&mut target).unwrap();
    }

    #[test]
    fn preflight_bounds_and_precision_do_not_require_an_adapter() {
        let mut t = Triangle::default();
        t.m.pcw = 8;
        t.m.tsp[0] = 1 << 29 | 2 << 22 | 26;
        t.m.tcw[0] = 3 << 26;
        for v in &mut t.v {
            v.z = 1.;
        }
        t.v[1].x = 256.;
        t.v[1].attr[0].uv[0] = 1.;
        t.v[2].y = 256.;
        t.v[2].attr[0].uv[1] = 1.;
        let mut target = Surface::new(&Pvr::default());
        let build = |t: &Triangle| {
            let prim = Primitive::new(t, 0.).unwrap();
            let mut scene = Scene::default();
            scene.build(&[prim], true, 0, 255, &target)
        };
        assert_eq!(build(&t), Some(true));
        for invalid in [0.25, 257., 4096.] {
            let mut q = t.clone();
            q.v[1].x = invalid;
            assert_eq!(build(&q), None);
        }
        for invalid in [f32::NAN, -1., 0.1, 2.] {
            let mut q = t.clone();
            q.v[1].attr[0].uv[0] = invalid;
            assert_eq!(build(&q), None);
        }
        let mut q = t.clone();
        q.v[1].z = 2.;
        assert_eq!(build(&q), None);
        q = t.clone();
        q.v[1].x = 1024.; // 2 * area * 64 exceeds the exact numerator budget.
        assert_eq!(build(&q), None);
        t.m.list = 1;
        assert_eq!(build(&t), None);
        // The maximum tile grid cannot overrun the compact index buffer.
        target.width = 2048;
        target.height = 512;
        target.pixels.resize(target.width * target.height, 0);
        t.m.list = 0;
        t.m.pcw = 0;
        t.v[1].x = 2048.;
        t.v[2].y = 512.;
        let mut scene = Scene::default();
        let mut prims: Vec<_> = (0..MAX_LINKS / MAX_TILES)
            .map(|_| Primitive::new(&t, 0.).unwrap())
            .collect();
        assert_eq!(scene.build(&prims, false, 0, 0, &target), Some(false));
        prims.push(Primitive::new(&t, 0.).unwrap());
        assert_eq!(scene.build(&prims, false, 0, 0, &target), None);
    }
}
