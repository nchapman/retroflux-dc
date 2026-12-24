//! The PowerVR renderer. Everything the guest can see stays in `Pvr` and
//! VRAM; the GPU only holds scratch copies that one render uses and drops.
mod scene;
mod staging;
mod textures;

use super::{
    Pvr, Surface,
    ta::{Pass, unpack},
    vram::{self, Mirror},
};
use crate::timeline::{Span, span};
use scene::{Scene, State, Step, View};
use staging::Staging;
use std::{
    collections::HashMap,
    error::Error,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use textures::Textures;
use wgpu::BufferUsages as Usage;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// Fog table, then palette.
const TABLES: usize = 128 + 1024;
const GLOBALS: usize = 24;
/// How long to wait for the GPU before calling it stuck.
pub(super) const PATIENT: Duration = Duration::from_secs(10);

/// One device serves every machine in the process, and goes with the last one.
#[derive(Clone)]
pub(crate) struct Gpu(Arc<Mutex<Renderer>>);

static SHARED: Mutex<Weak<Mutex<Renderer>>> = Mutex::new(Weak::new());

impl Gpu {
    pub(crate) fn open() -> std::result::Result<Self, String> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(live) = shared.upgrade().map(Self)
            && live.is_usable()
        {
            return Ok(live);
        }
        let renderer = Renderer::new().map_err(|e| format!("Dreamcast needs a GPU: {e}"))?;
        let gpu = Arc::new(Mutex::new(renderer));
        *shared = Arc::downgrade(&gpu);
        Ok(Self(gpu))
    }

    /// Give the device a little to do, so that it does not power down, and
    /// return it to wait for. If it is lost, the next render finds out.
    pub(super) fn nudge(&self) -> Option<wgpu::Device> {
        // Another machine that holds the lock is drawing.
        let renderer = self.0.try_lock().ok()?;
        let mut commands = renderer.device.create_command_encoder(&Default::default());
        // Every render writes these again.
        commands.clear_buffer(&renderer.globals, 0, None);
        renderer.queue.submit([commands.finish()]);
        Some(renderer.device.clone())
    }

    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        let status = self.lock().device.poll(wgpu::PollType::Poll);
        status.unwrap().is_queue_empty()
    }

    /// A panic while drawing may have left the renderer half updated.
    pub(super) fn is_usable(&self) -> bool {
        !self.0.is_poisoned()
    }

    #[cfg(test)]
    pub(super) fn poison(&self) {
        let gpu = self.clone();
        let unwound = std::thread::spawn(move || {
            let _guard = gpu.0.lock();
            panic!("render failed");
        });
        assert!(unwound.join().is_err());
    }

    /// A device that no other machine shares.
    #[cfg(test)]
    pub(super) fn private() -> Self {
        Self(Arc::new(Mutex::new(Renderer::new().unwrap())))
    }

    /// Leave room for this many decoded texels in memory not drawn from yet.
    #[cfg(test)]
    pub(super) fn limit_textures(&self, texels: u32) {
        self.lock().capacity = texels;
    }

    /// Whether the last render decoded a texture in advance.
    #[cfg(test)]
    pub(super) fn decodes(&self) -> bool {
        !self.lock().item_list.is_empty()
    }

    #[cfg(test)]
    pub(super) fn lose(&self) {
        self.lock().device.destroy();
    }

    fn lock(&self) -> MutexGuard<'_, Renderer> {
        self.0.lock().unwrap_or_else(|poisoned| {
            // Another machine panicked while drawing, perhaps half way
            // through an update. Start over.
            let mut renderer = poisoned.into_inner();
            *renderer = Renderer::new().unwrap_or_else(|e| panic!("GPU not recovered: {e}"));
            self.0.clear_poison();
            renderer
        })
    }

    /// Draw every pass into `target`, whose size is already set.
    pub(super) fn render(&self, p: &Pvr, vram: &mut Mirror, passes: &[Pass], target: &mut Surface) {
        let mut renderer = self.lock();
        let size = [target.width, target.height];
        let drawn = renderer.render(p, vram, passes, size, &mut target.pixels);
        if let Err(first) = drawn {
            // A lost device takes nothing of the guest's with it.
            match Renderer::new() {
                Ok(fresh) => *renderer = fresh,
                Err(e) => panic!("GPU lost ({first}) and not recovered: {e}"),
            }
            if let Err(e) = renderer.render(p, vram, passes, size, &mut target.pixels) {
                panic!("GPU render failed: {first}, then {e}");
            }
        }
    }
}

/// One machine's VRAM on the device that `renderer` identifies.
pub(super) struct Memory {
    renderer: u64,
    buffer: wgpu::Buffer,
    /// Decoded texels, and which textures they are.
    texels: wgpu::Buffer,
    textures: Textures,
    group: wgpu::BindGroup,
}

/// Set to accept a Vulkan driver that draws on the CPU, as in CI.
const SOFTWARE_GPU: &str = "RETROFLUX_DC_SOFTWARE_GPU";

struct Renderer {
    id: u64,
    device: wgpu::Device,
    queue: wgpu::Queue,
    staging: Staging,
    failed: Arc<AtomicBool>,
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    inputs: wgpu::BindGroupLayout,
    accumulation: wgpu::BindGroupLayout,
    memory: wgpu::BindGroupLayout,
    /// By fixed state and whether every texture is decoded in advance.
    pipelines: HashMap<(State, bool), wgpu::RenderPipeline>,
    decoder: wgpu::ComputePipeline,
    decoding: wgpu::BindGroupLayout,
    /// How many decoded texels to keep.
    capacity: u32,
    items: wgpu::Buffer,
    item_list: Vec<textures::Item>,
    globals: wgpu::Buffer,
    tables: wgpu::Buffer,
    vertices: wgpu::Buffer,
    materials: wgpu::Buffer,
    volumes: wgpu::Buffer,
    bins: wgpu::Buffer,
    group: Option<wgpu::BindGroup>,
    target: Option<Target>,
    scene: Scene,
}

struct Target {
    size: [usize; 2],
    color: wgpu::Texture,
    secondary: wgpu::Texture,
    /// What a draw reads while the secondary buffer may itself be bound.
    copy: wgpu::Texture,
    depth: wgpu::TextureView,
    accumulation: wgpu::BindGroup,
    readback: wgpu::Buffer,
    row: usize,
}

impl Renderer {
    fn new() -> Result<Self> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))?;
        // wgpu offers a CPU rasterizer when there is nothing better. It is far
        // too slow to play on, but tests may ask for it.
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu && std::env::var_os(SOFTWARE_GPU).is_none() {
            return Err(format!("only a software GPU was found: {}", info.name).into());
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
        // wgpu's default handler panics on whichever thread notices. Record the
        // failure instead, so the render that hit it can be repeated.
        let failed = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&failed);
        device.set_device_lost_callback(move |_, _| lost.store(true, Ordering::Release));
        let errors = Arc::clone(&failed);
        device.on_uncaptured_error(Arc::new(move |e| {
            eprintln!("PVR: {e}");
            errors.store(true, Ordering::Release);
        }));
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("PVR"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("gpu/texture.wgsl"),
                    include_str!("gpu/pvr.wgsl")
                )
                .into(),
            ),
        });
        let storage = storage(true);
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let inputs = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("PVR inputs"),
            entries: &[
                entry(
                    0,
                    wgpu::ShaderStages::VERTEX_FRAGMENT,
                    buffer_binding(wgpu::BufferBindingType::Uniform),
                ),
                entry(1, fragment, storage),
                entry(2, fragment, storage),
                entry(3, fragment, storage),
                entry(4, fragment, storage),
            ],
        });
        let accumulation = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("PVR secondary buffer"),
            entries: &[entry(
                0,
                fragment,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            )],
        });
        let memory = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("PVR VRAM"),
            entries: &[entry(0, fragment, storage), entry(1, fragment, storage)],
        });
        let (decoder, decoding) = create_decoder(&device);
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("PVR"),
            bind_group_layouts: &[Some(&inputs), Some(&accumulation), Some(&memory)],
            immediate_size: 0,
        });
        let input = |size, usage| create_buffer(&device, size, usage | Usage::COPY_DST);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Ok(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            globals: input(GLOBALS * 4, Usage::UNIFORM),
            tables: input(TABLES * 4, Usage::STORAGE),
            vertices: input(1 << 20, Usage::VERTEX),
            materials: input(1 << 16, Usage::STORAGE),
            volumes: input(1 << 14, Usage::STORAGE),
            bins: input(1 << 14, Usage::STORAGE),
            group: None,
            target: None,
            scene: Scene::default(),
            pipelines: HashMap::new(),
            decoder,
            decoding,
            capacity: textures::CAPACITY,
            items: input(1 << 14, Usage::STORAGE),
            item_list: Vec::new(),
            staging: Staging::default(),
            device,
            queue,
            failed,
            shader,
            layout,
            inputs,
            accumulation,
            memory,
        })
    }

    fn render(
        &mut self,
        p: &Pvr,
        vram: &mut Mirror,
        passes: &[Pass],
        size: [usize; 2],
        pixels: &mut [u32],
    ) -> Result<()> {
        let preparing = span(Span::RenderPrepare);
        let view = View {
            size,
            cull: f32::from_bits(p.read(0x78)),
            stride: stride(p),
        };
        self.scene.build(view, &p.background(vram), passes);
        #[cfg(feature = "profile")]
        self.scene.count();
        let mut commands = self.device.create_command_encoder(&Default::default());
        self.upload_vram(vram, &mut commands)?;
        let decoded = self.place_textures(vram, &mut commands)?;
        self.upload(p, size, &mut commands)?;
        if self.target.as_ref().is_none_or(|t| t.size != size) {
            self.target = Some(self.create_target(size));
        }
        for step in &self.scene.steps {
            if let Step::Draw(state, _) = step
                && !self.pipelines.contains_key(&(*state, decoded))
            {
                let pipeline = self.pipeline(*state, decoded);
                self.pipelines.insert((*state, decoded), pipeline);
            }
        }
        let memory = vram.gpu.as_ref().expect("VRAM was just uploaded");
        self.encode(memory, decoded, &mut commands);
        self.staging
            .submit(&self.queue, commands.finish(), &self.failed);
        preparing.end();
        self.read(pixels)
    }

    fn upload(
        &mut self,
        p: &Pvr,
        size: [usize; 2],
        commands: &mut wgpu::CommandEncoder,
    ) -> Result<()> {
        let mut tables = [0; TABLES];
        let (fog, palette) = tables.split_at_mut(128);
        fog.copy_from_slice(&p.regs[0x200 / 4..][..128]);
        palette.copy_from_slice(&p.regs[0x1000 / 4..][..1024]);
        let tables = bytemuck::cast_slice(&tables);
        self.staging
            .write(&self.device, commands, (&self.tables, 0), tables)?;
        let globals = globals(p, size);
        let globals = bytemuck::cast_slice(&globals);
        self.staging
            .write(&self.device, commands, (&self.globals, 0), globals)?;

        let scene = &self.scene;
        let mut moved = self.group.is_none();
        for (buffer, bytes) in [
            (&mut self.vertices, bytemuck::cast_slice(&scene.vertices)),
            (&mut self.materials, bytemuck::cast_slice(&scene.materials)),
            (&mut self.volumes, bytemuck::cast_slice(&scene.volumes)),
            (&mut self.bins, bytemuck::cast_slice::<_, u8>(&scene.bins)),
        ] {
            moved |= self.staging.fill(&self.device, commands, buffer, bytes)?;
        }
        if moved {
            let buffers = [
                &self.globals,
                &self.tables,
                &self.materials,
                &self.volumes,
                &self.bins,
            ];
            self.group = Some(bind(&self.device, &self.inputs, &buffers));
        }
        Ok(())
    }

    fn upload_vram(
        &mut self,
        vram: &mut Mirror,
        commands: &mut wgpu::CommandEncoder,
    ) -> Result<()> {
        if vram.gpu.as_ref().is_none_or(|m| m.renderer != self.id) {
            let usage = Usage::STORAGE | Usage::COPY_DST;
            let buffer = create_buffer(&self.device, vram::SIZE, usage);
            let usage = Usage::STORAGE;
            let texels = create_buffer(&self.device, self.capacity as usize * 4, usage);
            let group = bind(&self.device, &self.memory, &[&buffer, &texels]);
            vram.gpu = Some(Memory {
                renderer: self.id,
                buffer,
                texels,
                textures: Textures::default(),
                group,
            });
            vram.forget();
        }
        let buffer = vram.gpu.as_ref().expect("just created").buffer.clone();
        let mut staged = Ok(());
        let changed = vram.refresh(&self.scene.pages, |at, bytes| {
            if staged.is_ok() {
                staged = self
                    .staging
                    .write(&self.device, commands, (&buffer, at), bytes);
            }
        });
        // The mirror counts the rest as uploaded, but the device is lost.
        staged?;
        let memory = vram.gpu.as_mut().expect("just created");
        memory.textures.changed(&changed);
        Ok(())
    }

    /// Decide where each texture of the scene is decoded and which have yet to
    /// be. Returns whether all of them have a place.
    fn place_textures(
        &mut self,
        vram: &mut Mirror,
        commands: &mut wgpu::CommandEncoder,
    ) -> Result<bool> {
        let memory = vram.gpu.as_mut().expect("VRAM was just uploaded");
        let used = &self.scene.textures;
        let capacity = (memory.texels.size() / 4) as u32;
        let places = memory.textures.place(used, capacity, &mut self.item_list);
        let decoded = !places.contains(&textures::ABSENT);
        self.scene.place(places);
        let bytes = bytemuck::cast_slice(&self.item_list);
        self.staging
            .fill(&self.device, commands, &mut self.items, bytes)?;
        Ok(decoded)
    }

    fn decode(&self, memory: &Memory, commands: &mut wgpu::CommandEncoder) {
        let buffers = [&memory.buffer, &self.items, &memory.texels];
        let group = bind(&self.device, &self.decoding, &buffers);
        let mut pass = commands.begin_compute_pass(&Default::default());
        pass.set_pipeline(&self.decoder);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(self.item_list.len() as u32, 1, 1);
    }

    fn create_target(&self, size: [usize; 2]) -> Target {
        let extent = wgpu::Extent3d {
            width: size[0] as u32,
            height: size[1] as u32,
            depth_or_array_layers: 1,
        };
        let texture = |format, usage| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("PVR target"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let source = attachment | wgpu::TextureUsages::COPY_SRC;
        let copy = texture(
            COLOR,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        let row = (size[0] * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        Target {
            size,
            color: texture(COLOR, source),
            secondary: texture(COLOR, source),
            depth: texture(DEPTH, attachment).create_view(&Default::default()),
            accumulation: self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("PVR secondary buffer"),
                layout: &self.accumulation,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &copy.create_view(&Default::default()),
                    ),
                }],
            }),
            copy,
            readback: create_buffer(
                &self.device,
                row * size[1],
                Usage::MAP_READ | Usage::COPY_DST,
            ),
            row,
        }
    }

    fn pipeline(&self, state: State, decoded: bool) -> wgpu::RenderPipeline {
        let flag = |on| f64::from(u8::from(on));
        let options = wgpu::PipelineCompilationOptions {
            constants: &[
                ("REJECTS", flag(state.rejects)),
                ("SHADOWED", flag(state.shadowed)),
                ("TWO_VOLUME", flag(state.two_volume)),
                ("SECONDARY", flag(state.reads_secondary())),
                ("DECODED", flag(decoded)),
            ],
            ..Default::default()
        };
        self.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("PVR"),
                layout: Some(&self.layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: 48,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![
                            0 => Float32x3, 1 => Float32x2, 2 => Float32x2,
                            3 => Unorm8x4, 4 => Unorm8x4, 5 => Unorm8x4, 6 => Unorm8x4,
                            7 => Uint32
                        ],
                    })],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH,
                    depth_write_enabled: Some(state.write),
                    depth_compare: Some(compare(state.depth)),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fragment"),
                    compilation_options: options,
                    targets: &[Some(wgpu::ColorTargetState {
                        format: COLOR,
                        blend: blend(state.blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
    }

    fn encode(&self, memory: &Memory, decoded: bool, commands: &mut wgpu::CommandEncoder) {
        let target = self.target.as_ref().expect("target is sized first");
        if !self.item_list.is_empty() {
            self.decode(memory, commands);
        }
        let views = [&target.color, &target.secondary].map(|t| t.create_view(&Default::default()));
        // Buffers start out black and infinitely far away.
        let mut fresh = [true; 2];
        let mut clear_depth = true;
        let mut steps = self.scene.steps.iter().peekable();
        while let Some(step) = steps.peek() {
            let Step::Draw(first, _) = step else {
                clear_depth = true;
                steps.next();
                continue;
            };
            let (into, from) = (
                usize::from(first.writes_secondary()),
                first.reads_secondary(),
            );
            if from {
                if std::mem::take(&mut fresh[1]) {
                    clear(commands, &views[1]);
                }
                commands.copy_texture_to_texture(
                    target.secondary.as_image_copy(),
                    target.copy.as_image_copy(),
                    target.copy.size(),
                );
            }
            let mut pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("PVR"),
                color_attachments: &[Some(attachment(&views[into], &mut fresh[into]))],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &target.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: if std::mem::take(&mut clear_depth) {
                            wgpu::LoadOp::Clear(0.)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_bind_group(0, &self.group, &[]);
            pass.set_bind_group(1, &target.accumulation, &[]);
            pass.set_bind_group(2, &memory.group, &[]);
            pass.set_vertex_buffer(0, self.vertices.slice(..));
            while let Some(Step::Draw(state, range)) = steps.next_if(|s| match s {
                Step::Draw(s, _) => {
                    usize::from(s.writes_secondary()) == into && s.reads_secondary() == from
                }
                Step::ClearDepth => false,
            }) {
                pass.set_pipeline(&self.pipelines[&(*state, decoded)]);
                pass.draw(range.clone(), 0..1);
                if state.feeds_itself() {
                    break;
                }
            }
        }
        if fresh[0] {
            clear(commands, &views[0]);
        }
        commands.copy_texture_to_buffer(
            target.color.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &target.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.row as u32),
                    rows_per_image: None,
                },
            },
            target.color.size(),
        );
    }

    fn read(&self, pixels: &mut [u32]) -> Result<()> {
        let target = self.target.as_ref().expect("target is sized first");
        let drawing = span(Span::RenderGpu);
        let (tx, rx) = std::sync::mpsc::channel();
        target
            .readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
        self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(PATIENT),
        })?;
        rx.recv_timeout(PATIENT)??;
        drawing.end();
        let _span = span(Span::RenderCopy);
        {
            let bytes = target.readback.get_mapped_range(..)?;
            let rows = pixels.chunks_exact_mut(target.size[0]);
            for (to, from) in rows.zip(bytes.chunks_exact(target.row)) {
                bytemuck::cast_slice_mut(to).copy_from_slice(&from[..target.size[0] * 4]);
            }
        }
        target.readback.unmap();
        if self.failed.load(Ordering::Acquire) {
            return Err("GPU submission failed".into());
        }
        Ok(())
    }
}

fn create_buffer(device: &wgpu::Device, size: usize, usage: Usage) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("PVR"),
        size: size as u64,
        usage,
        mapped_at_creation: false,
    })
}

fn entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    }
}

fn buffer_binding(ty: wgpu::BufferBindingType) -> wgpu::BindingType {
    wgpu::BindingType::Buffer {
        ty,
        has_dynamic_offset: false,
        min_binding_size: None,
    }
}

fn storage(read_only: bool) -> wgpu::BindingType {
    buffer_binding(wgpu::BufferBindingType::Storage { read_only })
}

/// The compute pipeline that decodes textures, and what it binds.
fn create_decoder(device: &wgpu::Device) -> (wgpu::ComputePipeline, wgpu::BindGroupLayout) {
    let compute = wgpu::ShaderStages::COMPUTE;
    let inputs = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("PVR decoder"),
        entries: &[
            entry(0, compute, storage(true)),
            entry(1, compute, storage(true)),
            entry(2, compute, storage(false)),
        ],
    });
    let source = concat!(
        include_str!("gpu/texture.wgsl"),
        include_str!("gpu/decode.wgsl")
    );
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("PVR decoder"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("PVR decoder"),
        bind_group_layouts: &[Some(&inputs)],
        immediate_size: 0,
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("PVR decoder"),
        layout: Some(&layout),
        module: &shader,
        entry_point: Some("decode"),
        compilation_options: Default::default(),
        cache: None,
    });
    (pipeline, inputs)
}

/// Bind whole buffers in order.
fn bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffers: &[&wgpu::Buffer],
) -> wgpu::BindGroup {
    let entries: Vec<_> = (0..)
        .zip(buffers)
        .map(|(binding, buffer)| wgpu::BindGroupEntry {
            binding,
            resource: buffer.as_entire_binding(),
        })
        .collect();
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("PVR"),
        layout,
        entries: &entries,
    })
}

fn attachment<'a>(
    view: &'a wgpu::TextureView,
    fresh: &mut bool,
) -> wgpu::RenderPassColorAttachment<'a> {
    wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: if std::mem::take(fresh) {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            } else {
                wgpu::LoadOp::Load
            },
            store: wgpu::StoreOp::Store,
        },
    }
}

fn clear(commands: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
    commands.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("PVR clear"),
        color_attachments: &[Some(attachment(view, &mut true))],
        ..Default::default()
    });
}

/// Larger reciprocal depths are nearer, and the scale keeps their order.
fn compare(mode: u8) -> wgpu::CompareFunction {
    use wgpu::CompareFunction as C;
    [
        C::Never,
        C::Less,
        C::Equal,
        C::LessEqual,
        C::Greater,
        C::NotEqual,
        C::GreaterEqual,
        C::Always,
    ][usize::from(mode & 7)]
}

/// Source and destination factors share a numbering, except that "other
/// color" means the opposite operand.
fn blend(tsp: u8) -> Option<wgpu::BlendState> {
    use wgpu::BlendFactor as F;
    let factor = |n: u8, other: [F; 2]| match n & 7 {
        0 => F::Zero,
        1 => F::One,
        2 => other[0],
        3 => other[1],
        4 => F::SrcAlpha,
        5 => F::OneMinusSrcAlpha,
        6 => F::DstAlpha,
        _ => F::OneMinusDstAlpha,
    };
    let component = wgpu::BlendComponent {
        src_factor: factor(tsp >> 5, [F::Dst, F::OneMinusDst]),
        dst_factor: factor(tsp >> 2, [F::Src, F::OneMinusSrc]),
        operation: wgpu::BlendOperation::Add,
    };
    (component != wgpu::BlendComponent::REPLACE).then_some(wgpu::BlendState {
        color: component,
        alpha: component,
    })
}

/// Texels per row of a texture that takes its stride from a register.
fn stride(p: &Pvr) -> usize {
    (p.read(0xe4) & 31) as usize * 32
}

/// Matches `Globals` in the shader.
fn globals(p: &Pvr, size: [usize; 2]) -> [f32; GLOBALS] {
    let mut out = [0.; GLOBALS];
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
