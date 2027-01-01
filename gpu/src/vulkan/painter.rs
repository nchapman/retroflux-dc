//! Draws one scene at a time and reads it back.
use super::{
    memory::{Access, Buffer, Image, kinds},
    shaders,
    textures::{Loader, Read, Stock, Texture as Held, every_level},
};
use crate::{
    Features, Frame, GLOBALS, Result, State, Step, TABLES, Texture, VERTEX,
    rect::Rect,
    shaders::{DRAW, constants},
    textures::{Color, Palette, Store, Textures, Want},
};
use naga::ShaderStage;
use retroflux_graphics::vulkan::{
    VkContext,
    ash::{Device, vk},
};
use std::{
    collections::{HashMap, hash_map::Entry},
    ops::Range,
    time::Duration,
};
use vk::BufferUsageFlags as Usage;

/// Reads back as 0xAARRGGBB words.
const COLOR: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// What Apple's OpenGL driver blends in for a 565 target.
const DEEP: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// The factors that replace what is there, in the top bits of a TSP word.
const REPLACE: u8 = 1 << 5;
/// `BLEND` in the shader, if not a pair of factors.
const BY_DEVICE: u32 = 256;
const ONLY_ROUND: u32 = 257;
/// How many triangles to compare each with, at most.
const MOST_APART: usize = 64;
pub(crate) const DEPTH: vk::Format = vk::Format::D32_SFLOAT;
/// How long to wait for the GPU before calling it stuck.
const PATIENT: Duration = Duration::from_secs(10);

/// What it draws to, all of one size. The first is the picture, and the second
/// a buffer that a scene can blend with.
#[derive(Default)]
struct Target {
    size: [u32; 2],
    /// Its colors are `DEEP`.
    deep: bool,
    colors: [Image; 2],
    /// What a draw reads of a color that may itself be drawn to.
    copy: Image,
    depth: Image,
    framebuffers: [vk::Framebuffer; 2],
}

/// Indices into the layouts of descriptor sets. The first two have one set
/// each.
const INPUTS: usize = 0;
const SECONDARY: usize = 1;
const TEXTURES: usize = 2;

/// Entries of a frame's tables that are for fog. The rest is the palette.
const FOG_BYTES: usize = 128 * 4;
/// Where a frame's globals have these.
const PALETTE_FORMAT: usize = 88;
const STRIDE: usize = 92;

/// The bits of the TSP word that have a texture filtered, and the one of them
/// that takes two passes.
const SMOOTH: u32 = 0x6000;
const TWO_PASSES: u32 = 0x4000;
const TEXTURED: u32 = 1 << 3;

/// The words of a `Material` that matter here.
type Material = [u32; 8];

/// Vertices of a step that need no other textures than the first of them.
struct Piece {
    step: usize,
    range: Range<u32>,
    set: vk::DescriptorSet,
}

/// Draws scenes on the device it was created on, which all of its methods must
/// be given. Dropping it leaks what it holds; `destroy` does not.
pub struct Painter {
    device: vk::Device,
    set_layouts: [vk::DescriptorSetLayout; 3],
    pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
    /// Whether the sets refer to the present buffers and images.
    bound: bool,
    layout: vk::PipelineLayout,
    /// By whether the target is deep, then whether to clear the color, then the
    /// depth.
    passes: [[[vk::RenderPass; 2]; 2]; 2],
    vertex: vk::ShaderModule,
    fragments: HashMap<[u32; 5], vk::ShaderModule>,
    /// By fixed state, and whether the target is deep.
    pipelines: HashMap<(State, bool), vk::Pipeline>,
    commands: vk::CommandPool,
    drawing: Work,
    waking: Work,
    globals: Buffer,
    tables: Buffer,
    vertices: Buffer,
    /// Which of those each corner is, see [`share`].
    indices: Buffer,
    shared: Vec<u32>,
    materials: Buffer,
    volumes: Buffer,
    bins: Buffer,
    /// What textures are copied from.
    staging: Buffer,
    textures: Textures<Held>,
    /// Lives as long as the painter, once made.
    stock: Option<Stock>,
    /// For draws that read no texture, or only one.
    blank: Option<Read>,
    blank_texture: Option<Held>,
    blank_is_new: bool,
    pieces: Vec<Piece>,
    picture: Buffer,
    /// Something to write to when there is nothing to draw.
    idle: Buffer,
    target: Target,
    /// The device can blend in `DEEP`.
    deepens: bool,
    failed: bool,
}

/// Commands that run once at a time.
#[derive(Default)]
struct Work {
    commands: vk::CommandBuffer,
    done: vk::Fence,
    pending: bool,
}

impl Work {
    fn begin(&mut self, device: &Device) -> Result<vk::CommandBuffer> {
        assert!(!self.pending, "the GPU is still busy");
        let info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: neither the commands nor the fence are in use, and the pool
        // allows for its buffers to be reset one by one.
        unsafe {
            device.reset_fences(&[self.done])?;
            device.begin_command_buffer(self.commands, &info)?;
        }
        Ok(self.commands)
    }

    fn submit(&mut self, context: &VkContext) -> Result<()> {
        let commands = [self.commands];
        let submits = [vk::SubmitInfo::default().command_buffers(&commands)];
        // SAFETY: `begin` came before, and whoever recorded the commands ended
        // every render pass and only used what the painter owns. It keeps that
        // until the fence is signaled.
        unsafe {
            context.device().end_command_buffer(self.commands)?;
            context.submit(&submits, self.done)?;
        }
        self.pending = true;
        Ok(())
    }

    /// Returns whether it is done within `patience`.
    fn wait(&mut self, device: &Device, patience: Duration) -> Result<bool> {
        if self.pending {
            // SAFETY: the fence is live and was submitted.
            match unsafe { device.wait_for_fences(&[self.done], true, patience.as_nanos() as u64) }
            {
                Ok(()) => self.pending = false,
                Err(vk::Result::TIMEOUT) => (),
                Err(e) => {
                    // A lost device is done with everything.
                    self.pending = e != vk::Result::ERROR_DEVICE_LOST;
                    return Err(e.into());
                }
            }
        }
        Ok(!self.pending)
    }

    fn finish(&mut self, device: &Device) -> Result<()> {
        if self.wait(device, PATIENT)? {
            Ok(())
        } else {
            Err("the GPU is stuck".into())
        }
    }
}

impl Painter {
    /// # Errors
    /// If the device lacks something, such as memory.
    pub fn new(context: &VkContext, features: Features) -> Result<Self> {
        let storage = |access| Buffer::new(Usage::STORAGE_BUFFER, access);
        let mut painter = Self {
            device: context.device().handle(),
            set_layouts: Default::default(),
            pool: Default::default(),
            sets: Vec::new(),
            bound: false,
            layout: Default::default(),
            passes: Default::default(),
            vertex: Default::default(),
            fragments: HashMap::new(),
            pipelines: HashMap::new(),
            commands: Default::default(),
            drawing: Work::default(),
            waking: Work::default(),
            globals: Buffer::new(Usage::UNIFORM_BUFFER, Access::Write),
            tables: storage(Access::Write),
            vertices: Buffer::new(Usage::VERTEX_BUFFER, Access::Write),
            indices: Buffer::new(Usage::INDEX_BUFFER, Access::Write),
            shared: Vec::new(),
            materials: storage(Access::Write),
            volumes: storage(Access::Write),
            bins: storage(Access::Write),
            staging: Buffer::new(Usage::TRANSFER_SRC, Access::Write),
            textures: Textures::default(),
            stock: None,
            blank: None,
            blank_texture: None,
            blank_is_new: true,
            pieces: Vec::new(),
            picture: Buffer::new(Usage::TRANSFER_DST, Access::Read),
            idle: Buffer::new(Usage::TRANSFER_DST, Access::None),
            target: Target::default(),
            deepens: deepens(context),
            failed: false,
        };
        if let Err(e) = painter.create(context, features) {
            // Nothing was submitted, so it cannot be stuck.
            let _ = painter.destroy(context);
            return Err(e);
        }
        Ok(painter)
    }

    /// Everything that does not depend on what is drawn.
    fn create(&mut self, context: &VkContext, features: Features) -> Result<()> {
        let device = context.device();
        let kinds = kinds(context);
        for (buffer, size) in [
            (&mut self.globals, GLOBALS),
            (&mut self.tables, TABLES),
            (&mut self.vertices, 1 << 20),
            (&mut self.indices, 1 << 17),
            (&mut self.materials, 1 << 16),
            (&mut self.volumes, 1 << 14),
            (&mut self.bins, 1 << 14),
            (&mut self.staging, 1 << 20),
            (&mut self.idle, 256),
        ] {
            buffer.allocate(device, &kinds, size)?;
        }
        self.create_sets(device)?;
        let layout = self.set_layouts[TEXTURES];
        let stock = self
            .stock
            .insert(Stock::new(context, layout, features.anisotropy));
        let mut loader = Loader(device, stock);
        let blank = loader.create(Color::Number, [1, 1], 1)?;
        self.blank_texture = Some(blank);
        loader.upload((blank, 0, [0, 0, 1, 1]), Color::Number, &[0]);
        self.blank = Some((blank.view(), stock.sampler(device, 0, false, false)?));
        let formats = [COLOR, DEEP]
            .into_iter()
            .take(1 + usize::from(self.deepens));
        for (format, passes) in formats.zip(&mut self.passes) {
            for (color, passes) in passes.iter_mut().enumerate() {
                for (depth, pass) in passes.iter_mut().enumerate() {
                    *pass = create_pass(device, format, color == 1, depth == 1)?;
                }
            }
        }
        let vertex = shaders::compile(&DRAW, ShaderStage::Vertex, "vertex", &[])?;
        self.vertex = shaders::module(device, &vertex)?;
        let pool = vk::CommandPoolCreateInfo::default()
            .queue_family_index(context.family())
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: the family is the one the device was created with, and each
        // handle is recorded for `destroy`.
        unsafe {
            self.commands = device.create_command_pool(&pool, None)?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.commands)
                .command_buffer_count(2);
            let buffers = device.allocate_command_buffers(&info)?;
            for (work, commands) in [&mut self.drawing, &mut self.waking]
                .into_iter()
                .zip(buffers)
            {
                work.commands = commands;
                work.done = device.create_fence(&Default::default(), None)?;
            }
        }
        Ok(())
    }

    fn create_sets(&mut self, device: &Device) -> Result<()> {
        use vk::{DescriptorType as Type, ShaderStageFlags as Stage};
        let entry = |binding, ty, stage| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(stage)
        };
        let storage = |n, stage| entry(n, Type::STORAGE_BUFFER, stage);
        let fragment = Stage::FRAGMENT;
        let bindings: [&[_]; 3] = [
            &[
                entry(0, Type::UNIFORM_BUFFER, Stage::VERTEX | fragment),
                storage(1, fragment),
                storage(2, Stage::VERTEX | fragment),
                storage(3, fragment),
                storage(4, fragment),
            ],
            &[entry(0, Type::SAMPLED_IMAGE, fragment)],
            &[
                entry(0, Type::SAMPLED_IMAGE, fragment),
                entry(1, Type::SAMPLED_IMAGE, fragment),
                entry(2, Type::SAMPLER, fragment),
                entry(3, Type::SAMPLER, fragment),
            ],
        ];
        let sizes = [
            (Type::UNIFORM_BUFFER, 1),
            (Type::SAMPLED_IMAGE, 1),
            (Type::STORAGE_BUFFER, 4),
        ]
        .map(|(ty, count)| {
            vk::DescriptorPoolSize::default()
                .ty(ty)
                .descriptor_count(count)
        });
        let pool = vk::DescriptorPoolCreateInfo::default()
            .max_sets(TEXTURES as u32)
            .pool_sizes(&sizes);
        // SAFETY: the pool has room for exactly these sets, and each handle is
        // recorded for `destroy`.
        unsafe {
            for (layout, bindings) in self.set_layouts.iter_mut().zip(bindings) {
                let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings);
                *layout = device.create_descriptor_set_layout(&info, None)?;
            }
            self.pool = device.create_descriptor_pool(&pool, None)?;
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.pool)
                .set_layouts(&self.set_layouts[..TEXTURES]);
            self.sets = device.allocate_descriptor_sets(&info)?;
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(&self.set_layouts);
            self.layout = device.create_pipeline_layout(&info, None)?;
        }
        Ok(())
    }

    /// Whether it can do what [`Frame::dithers`] asks for.
    #[must_use]
    pub fn dithers(&self) -> bool {
        self.deepens
    }

    /// Replace part of video memory, from byte `at`.
    ///
    /// # Panics
    /// Outside of video memory, or while drawing.
    pub fn write_ram(&mut self, at: usize, bytes: &[u8]) {
        assert!(!self.drawing.pending, "video memory is in use");
        self.textures.write(at, bytes);
    }

    /// Start drawing. Call `finish` next.
    ///
    /// # Errors
    /// If the device is lost or lacks something, such as memory. The painter
    /// is of no use after that.
    ///
    /// # Panics
    /// If the frame does not have the sizes and ranges that it should.
    pub fn draw(&mut self, context: &VkContext, frame: &Frame<'_>) -> Result<()> {
        // Stays set if this fails or unwinds, half way through anything.
        if std::mem::replace(&mut self.failed, true) {
            return Err("an earlier picture failed".into());
        }
        self.start(context, frame)?;
        self.failed = false;
        Ok(())
    }

    fn start(&mut self, context: &VkContext, frame: &Frame<'_>) -> Result<()> {
        frame.check();
        assert!(!frame.dithers || self.deepens, "ask `dithers` first");
        let device = self.device(context);
        let commands = self.drawing.begin(device)?;
        self.plan(device, frame)?;
        let stock = self.stock.as_ref().expect("made with the painter");
        share(bytemuck::cast_slice(frame.vertices), &mut self.shared);
        self.globals.write(0, frame.globals);
        self.tables.write(0, frame.tables);
        for (buffer, bytes) in [
            (&mut self.vertices, frame.vertices),
            (&mut self.indices, bytemuck::cast_slice(&self.shared)),
            (&mut self.materials, frame.materials),
            (&mut self.volumes, frame.volumes),
            (&mut self.bins, frame.bins),
            (&mut self.staging, &stock.staged),
        ] {
            if bytes.len() > buffer.size {
                buffer.allocate(device, &kinds(context), bytes.len().next_power_of_two())?;
                self.bound = false;
            }
            buffer.write(0, bytes);
        }
        if (self.target.size, self.target.deep) != (frame.size, frame.dithers) {
            self.create_target(context, frame.size, frame.dithers)?;
        }
        if !self.bound {
            self.bind(device);
        }
        for step in frame.steps {
            if let Step::Draw(state, _) = step {
                self.prepare(device, *state)?;
            }
        }
        let stock = self.stock.as_ref().expect("made with the painter");
        stock.record(device, commands, self.staging.handle);
        self.record(device, commands, frame);
        self.drawing.submit(context)
    }

    /// Have every texture, and split the steps where those change.
    fn plan(&mut self, device: &Device, frame: &Frame<'_>) -> Result<()> {
        let word = |at: usize| {
            let bytes = frame.globals[at..][..4].try_into().expect("four bytes");
            u32::from_ne_bytes(bytes)
        };
        let palette = Palette {
            format: word(PALETTE_FORMAT),
            colors: bytemuck::pod_collect_to_vec(&frame.tables[FOG_BYTES..]),
        };
        let stock = self.stock.as_mut().expect("made with the painter");
        let blank = self.blank.expect("made with the painter");
        // The first scene has to upload this.
        if self.blank_is_new {
            self.blank_is_new = false;
        } else {
            stock.begin(device)?;
        }
        self.textures.begin(&mut Loader(device, stock), palette);
        self.pieces.clear();
        let vertices: &[Vertex] = bytemuck::cast_slice(frame.vertices);
        let materials: &[Material] = bytemuck::cast_slice(frame.materials);
        for (step, what) in frame.steps.iter().enumerate() {
            let Step::Draw(state, range) = what else {
                continue;
            };
            let mut start = range.start;
            let mut last: Option<[Option<Read>; 2]> = None;
            while start < range.end {
                let which = vertices[start as usize][VERTEX / 4 - 1] as usize;
                let next = frame.runs.get(which + 1);
                let end = next.map_or(range.end, |next| next.start.min(range.end));
                assert!(start < end, "the materials are out of order");
                let &[pcw, tsp0, tcw0, tsp1, tcw1, _, _, flags] = &materials[which];
                let mut reads = [None; 2];
                if pcw & TEXTURED != 0 {
                    for (side, words) in [[tsp0, tcw0], [tsp1, tcw1]].into_iter().enumerate() {
                        if side == 0 || state.two_volume {
                            let [tsp, tcw] = words;
                            let texture = Texture::new(tsp, tcw, 0);
                            let want = Want {
                                // Flycast has the colors of others looked up
                                // in advance.
                                numbers: side == 0
                                    && texture.paletted()
                                    && !texture.mipped()
                                    && !texture.compressed()
                                    && tsp & TWO_PASSES == 0,
                                packed: flags >> (5 + side) & 1 != 0,
                            };
                            let loader = &mut Loader(device, stock);
                            let found = self.textures.find(loader, words, word(STRIDE), want)?;
                            let smooth = tsp & SMOOTH != 0 && !want.numbers;
                            let mipped = texture.mipped() && flags & 7 != 4;
                            let sampler = stock.sampler(device, tsp, smooth, mipped)?;
                            reads[side] = Some((found.view(), sampler));
                        }
                    }
                }
                // Whatever reads none can go with any.
                let fits = last.is_some_and(|last| {
                    let mut both = last.iter().zip(&reads);
                    both.all(|(a, b)| a.is_none() || b.is_none() || a == b)
                });
                if fits {
                    let all = last.as_mut().expect("something fits it");
                    for (all, read) in all.iter_mut().zip(reads) {
                        *all = all.or(read);
                    }
                } else {
                    last = Some(reads);
                    self.pieces.push(Piece {
                        step,
                        range: start..start,
                        set: vk::DescriptorSet::null(),
                    });
                }
                let piece = self.pieces.last_mut().expect("just added");
                piece.range.end = end;
                let reads = last.expect("just set").map(|read| read.unwrap_or(blank));
                piece.set = stock.set(device, reads)?;
                start = end;
            }
        }
        Ok(())
    }

    /// Wait until the picture is drawn.
    ///
    /// # Errors
    /// If the device is lost or stuck.
    pub fn finish(&mut self, context: &VkContext) -> Result<()> {
        self.drawing.finish(self.device(context))
    }

    /// Put the rows of the last picture in `out`, top first, as 0xAARRGGBB
    /// words.
    ///
    /// # Panics
    /// While drawing.
    pub fn read(&self, out: &mut Vec<u32>) {
        assert!(!self.drawing.pending, "the picture is not finished");
        let [width, height] = self.target.size;
        let pixels = width as usize * height as usize;
        out.clear();
        if self.target.deep {
            let deep: &[[u16; 4]] = bytemuck::cast_slice(&self.picture.bytes()[..pixels * 8]);
            for (y, row) in deep.chunks_exact(width as usize).enumerate() {
                out.extend(row.iter().enumerate().map(|(x, &c)| dithered(c, x, y)));
            }
        } else {
            out.extend_from_slice(bytemuck::cast_slice(&self.picture.bytes()[..pixels * 4]));
        }
    }

    /// Give the device a little to do, so that it does not power down.
    ///
    /// # Errors
    /// If the device is lost.
    pub fn nudge(&mut self, context: &VkContext) -> Result<()> {
        let device = self.device(context);
        if !self.waking.wait(device, Duration::ZERO)? {
            return Ok(());
        }
        let commands = self.waking.begin(device)?;
        // SAFETY: nothing ever reads this buffer.
        unsafe { device.cmd_fill_buffer(commands, self.idle.handle, 0, vk::WHOLE_SIZE, 0) };
        self.waking.submit(context)
    }

    /// Wait until the device has nothing left to do.
    ///
    /// # Errors
    /// If the device is lost or stuck.
    pub fn rest(&mut self, context: &VkContext) -> Result<()> {
        let device = self.device(context);
        self.drawing.finish(device)?;
        self.waking.finish(device)
    }

    /// Whether the device is known to have nothing left to do.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        !self.drawing.pending && !self.waking.pending
    }

    /// Have the next picture fail as it does on a lost device, to test what
    /// the caller makes of that.
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// The device that everything here belongs to.
    fn device<'a>(&self, context: &'a VkContext) -> &'a Device {
        let device = context.device();
        assert_eq!(device.handle(), self.device, "another device");
        device
    }

    /// Give everything back to the device. Returns whether that was possible.
    /// If the device is stuck it still uses some of it, so it must not be
    /// destroyed.
    #[must_use]
    pub fn destroy(mut self, context: &VkContext) -> bool {
        let device = self.device(context);
        for work in [&mut self.drawing, &mut self.waking] {
            let _ = work.finish(device);
            if work.pending {
                // Leaking is all that is left to do.
                return false;
            }
        }
        for buffer in [
            &mut self.globals,
            &mut self.tables,
            &mut self.vertices,
            &mut self.indices,
            &mut self.materials,
            &mut self.volumes,
            &mut self.bins,
            &mut self.staging,
            &mut self.picture,
            &mut self.idle,
        ] {
            buffer.release(device);
        }
        self.target.release(device);
        if let Some(mut stock) = self.stock {
            let mut loader = Loader(device, &mut stock);
            self.textures.destroy(&mut loader);
            if let Some(blank) = self.blank_texture {
                loader.delete(blank);
            }
            stock.release(device);
        }
        // SAFETY: nothing is pending, and null handles are ignored.
        unsafe {
            for work in [&self.drawing, &self.waking] {
                device.destroy_fence(work.done, None);
            }
            device.destroy_command_pool(self.commands, None);
            for &pipeline in self.pipelines.values() {
                device.destroy_pipeline(pipeline, None);
            }
            for &module in self.fragments.values().chain([&self.vertex]) {
                device.destroy_shader_module(module, None);
            }
            for pass in self.passes.into_iter().flatten().flatten() {
                device.destroy_render_pass(pass, None);
            }
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_pool(self.pool, None);
            for layout in self.set_layouts {
                device.destroy_descriptor_set_layout(layout, None);
            }
        }
        true
    }

    fn create_target(&mut self, context: &VkContext, size: [u32; 2], deep: bool) -> Result<()> {
        use vk::ImageUsageFlags as Use;
        let device = context.device();
        self.bound = false;
        self.target.release(device);
        let target = &mut self.target;
        let format = if deep { DEEP } else { COLOR };
        let source = Use::COLOR_ATTACHMENT | Use::TRANSFER_SRC;
        for color in &mut target.colors {
            color.allocate(context, size, format, source)?;
        }
        let copied = Use::SAMPLED | Use::TRANSFER_DST;
        target.copy.allocate(context, size, format, copied)?;
        let depth = Use::DEPTH_STENCIL_ATTACHMENT;
        target.depth.allocate(context, size, DEPTH, depth)?;
        for (framebuffer, color) in target.framebuffers.iter_mut().zip(&target.colors) {
            let views = [color.view, target.depth.view];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(self.passes[usize::from(deep)][0][0])
                .attachments(&views)
                .width(size[0])
                .height(size[1])
                .layers(1);
            // SAFETY: the views have the formats of the pass, and this size.
            *framebuffer = unsafe { device.create_framebuffer(&info, None)? };
        }
        let bytes = size[0] as usize * size[1] as usize * if deep { 8 } else { 4 };
        self.picture.allocate(device, &kinds(context), bytes)?;
        // Set last, so that a failure is not taken for a usable target.
        (self.target.size, self.target.deep) = (size, deep);
        Ok(())
    }

    /// Point the descriptor sets at the present buffers and images.
    fn bind(&mut self, device: &Device) {
        use vk::DescriptorType as Type;
        let whole = |buffer: &Buffer| {
            [vk::DescriptorBufferInfo::default()
                .buffer(buffer.handle)
                .range(vk::WHOLE_SIZE)]
        };
        let buffers = [
            (INPUTS, 0, whole(&self.globals)),
            (INPUTS, 1, whole(&self.tables)),
            (INPUTS, 2, whole(&self.materials)),
            (INPUTS, 3, whole(&self.volumes)),
            (INPUTS, 4, whole(&self.bins)),
        ];
        let image = [vk::DescriptorImageInfo::default()
            .image_view(self.target.copy.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let mut writes: Vec<_> = buffers
            .iter()
            .map(|(set, binding, buffer)| {
                let uniform = (*set, *binding) == (INPUTS, 0);
                vk::WriteDescriptorSet::default()
                    .dst_set(self.sets[*set])
                    .dst_binding(*binding)
                    .descriptor_type(if uniform {
                        Type::UNIFORM_BUFFER
                    } else {
                        Type::STORAGE_BUFFER
                    })
                    .buffer_info(buffer)
            })
            .collect();
        writes.push(
            vk::WriteDescriptorSet::default()
                .dst_set(self.sets[SECONDARY])
                .descriptor_type(Type::SAMPLED_IMAGE)
                .image_info(&image),
        );
        // SAFETY: every buffer and image is live and suits its binding, and
        // no pending commands use the sets.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        self.bound = true;
    }

    /// Have a pipeline for this state.
    fn prepare(&mut self, device: &Device, state: State) -> Result<()> {
        let deep = self.target.deep;
        if self.pipelines.contains_key(&(state, deep)) {
            return Ok(());
        }
        let [a, b, c, d] = constants(state);
        let how = match state.blend & !3 {
            _ if !deep || state.uses_secondary() => BY_DEVICE,
            REPLACE => ONLY_ROUND,
            factors => u32::from(factors),
        };
        let fixed = [a, b, c, d, ("BLEND", how)];
        let fragment = match self.fragments.entry(fixed.map(|(_, on)| on)) {
            Entry::Occupied(module) => *module.get(),
            Entry::Vacant(place) => {
                let code = shaders::compile(&DRAW, ShaderStage::Fragment, "fragment", &fixed)?;
                *place.insert(shaders::module(device, &code)?)
            }
        };
        let stages = [
            shaders::stage(self.vertex, vk::ShaderStageFlags::VERTEX),
            shaders::stage(fragment, vk::ShaderStageFlags::FRAGMENT),
        ];
        let bindings = [vk::VertexInputBindingDescription::default().stride(VERTEX as u32)];
        let (float2, bytes) = (vk::Format::R32G32_SFLOAT, vk::Format::R8G8B8A8_UNORM);
        let mut location = 0;
        let attributes = [
            (vk::Format::R32G32B32_SFLOAT, 0),
            (float2, 12),
            (float2, 20),
            (bytes, 28),
            (bytes, 32),
            (bytes, 36),
            (bytes, 40),
            (vk::Format::R32_UINT, 44),
        ]
        .map(|(format, offset)| {
            location += 1;
            vk::VertexInputAttributeDescription::default()
                .location(location - 1)
                .format(format)
                .offset(offset)
        });
        let input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attributes);
        let depth = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(true)
            .depth_write_enable(state.write)
            // Larger reciprocal depths are nearer, and the scale keeps their
            // order. The guest numbers the comparisons as Vulkan does.
            .depth_compare_op(vk::CompareOp::from_raw(i32::from(state.depth & 7)));
        self.pipelines.insert(
            (state, deep),
            create_pipeline(
                device,
                (self.layout, self.passes[usize::from(deep)][0][0]),
                &stages,
                &input,
                &depth,
                blend(if how == BY_DEVICE {
                    state.blend
                } else {
                    REPLACE
                }),
            )?,
        );
        Ok(())
    }

    /// Record every step, then the copy to where the CPU can read it.
    fn record(&self, device: &Device, commands: vk::CommandBuffer, frame: &Frame<'_>) {
        let target = &self.target;
        // Not every pipeline reads this, but it must always be readable.
        let unread = (vk::ImageLayout::UNDEFINED, Moment::START);
        transition(device, commands, target.copy.handle, unread, SAMPLED);
        // Buffers start out black and infinitely far away.
        if frame.uses_secondary() {
            self.begin_pass(device, commands, 1, [true; 2]);
            // SAFETY: that pass is open.
            unsafe { device.cmd_end_render_pass(commands) };
        }
        let mut fresh = true;
        let mut clear_depth = true;
        let mut steps = frame.steps.iter().enumerate().peekable();
        let mut pieces = self.pieces.iter().peekable();
        while let Some((_, step)) = steps.peek() {
            debug_assert!(
                !matches!(step, Step::Cast(..) | Step::Darken(_)),
                "the scene asks `casts` first"
            );
            let Step::Draw(first, _) = step else {
                clear_depth = true;
                steps.next();
                continue;
            };
            let (into, from) = (
                usize::from(first.writes_secondary()),
                first.reads_secondary(),
            );
            if target.deep && blends_itself(*first) {
                let (at, _) = steps.next().expect("just seen");
                let clears = [std::mem::take(&mut fresh), std::mem::take(&mut clear_depth)];
                if clears.contains(&true) {
                    self.begin_pass(device, commands, 0, clears);
                    // SAFETY: that pass is open.
                    unsafe { device.cmd_end_render_pass(commands) };
                }
                while let Some(piece) = pieces.next_if(|p| p.step == at) {
                    self.draw_blended(device, commands, frame, *first, piece);
                }
                continue;
            }
            if from {
                self.copy_color(device, commands, 1, target.whole());
            }
            let clear = into == 0 && std::mem::take(&mut fresh);
            let clears = [clear, std::mem::take(&mut clear_depth)];
            self.begin_pass(device, commands, into, clears);
            while let Some((at, Step::Draw(state, _))) = steps.next_if(|(_, s)| match s {
                Step::Draw(s, _) => {
                    usize::from(s.writes_secondary()) == into
                        && s.reads_secondary() == from
                        && !(target.deep && blends_itself(*s))
                }
                _ => false,
            }) {
                let pipeline = self.pipelines[&(*state, target.deep)];
                // SAFETY: a pass is open that suits the pipeline, whose
                // inputs `begin_pass` bound all of but the textures. Those and
                // the pieces are of this frame, whose ranges `draw` checked.
                unsafe {
                    let graphics = vk::PipelineBindPoint::GRAPHICS;
                    device.cmd_bind_pipeline(commands, graphics, pipeline);
                    while let Some(Piece { range, set, .. }) = pieces.next_if(|p| p.step == at) {
                        let sets = [*set];
                        let layout = self.layout;
                        let first = TEXTURES as u32;
                        device.cmd_bind_descriptor_sets(
                            commands,
                            graphics,
                            layout,
                            first,
                            &sets,
                            &[],
                        );
                        let count = range.end - range.start;
                        device.cmd_draw_indexed(commands, count, 1, range.start, 0, 0);
                    }
                }
                if state.feeds_itself() {
                    break;
                }
            }
            // SAFETY: the pass is still open.
            unsafe { device.cmd_end_render_pass(commands) };
        }
        if fresh {
            self.begin_pass(device, commands, 0, [true; 2]);
            // SAFETY: that pass is open.
            unsafe { device.cmd_end_render_pass(commands) };
        }
        self.copy_out(device, commands);
    }

    /// Draw triangles whose shader reads what is behind them. Those that share
    /// no pixel can go together.
    fn draw_blended(
        &self,
        device: &Device,
        commands: vk::CommandBuffer,
        frame: &Frame<'_>,
        state: State,
        piece: &Piece,
    ) {
        let vertices: &[Vertex] = bytemuck::cast_slice(frame.vertices);
        let corners = |start: u32| {
            [0, 1, 2].map(|i| {
                let [x, y, ..] = vertices[start as usize + i];
                [x, y].map(f32::from_bits)
            })
        };
        let mut start = piece.range.start;
        while start < piece.range.end {
            let mut group = vec![corners(start)];
            let mut end = start + 3;
            while end < piece.range.end && group.len() < MOST_APART {
                let next = corners(end);
                if !group.iter().all(|other| are_apart(other, &next)) {
                    break;
                }
                group.push(next);
                end += 3;
            }
            let mut place = around(&group[0]);
            group.iter().for_each(|t| place.cover(around(t)));
            if let Some(area) = self.target.within(place) {
                self.copy_color(device, commands, 0, area);
                self.begin_pass(device, commands, 0, [false; 2]);
                let graphics = vk::PipelineBindPoint::GRAPHICS;
                // SAFETY: as in `record`, and the pass was just opened.
                unsafe {
                    let pipeline = self.pipelines[&(state, true)];
                    device.cmd_bind_pipeline(commands, graphics, pipeline);
                    let (first, sets) = (TEXTURES as u32, [piece.set]);
                    device.cmd_bind_descriptor_sets(
                        commands,
                        graphics,
                        self.layout,
                        first,
                        &sets,
                        &[],
                    );
                    device.cmd_draw_indexed(commands, end - start, 1, start, 0, 0);
                    device.cmd_end_render_pass(commands);
                }
            }
            start = end;
        }
    }

    /// Open a pass that draws to one of the colors, with all that any draw
    /// needs but its pipeline.
    fn begin_pass(
        &self,
        device: &Device,
        commands: vk::CommandBuffer,
        into: usize,
        clear: [bool; 2],
    ) {
        let [width, height] = self.target.size;
        let area = vk::Rect2D::default().extent(vk::Extent2D { width, height });
        let viewport = vk::Viewport {
            width: width as f32,
            height: height as f32,
            max_depth: 1.,
            ..Default::default()
        };
        // Zero is transparent black, and infinitely far away.
        let zeros = [vk::ClearValue::default(); 2];
        let [color, depth] = clear.map(usize::from);
        let info = vk::RenderPassBeginInfo::default()
            .render_pass(self.passes[usize::from(self.target.deep)][color][depth])
            .framebuffer(self.target.framebuffers[into])
            .render_area(area)
            .clear_values(&zeros);
        // SAFETY: recording has begun and no pass is open. The framebuffer
        // suits every one of these passes, which only differ in what they
        // load. All that is bound is live until the commands are done.
        unsafe {
            device.cmd_begin_render_pass(commands, &info, vk::SubpassContents::INLINE);
            device.cmd_set_viewport(commands, 0, &[viewport]);
            device.cmd_set_scissor(commands, 0, &[area]);
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.layout,
                0,
                &self.sets,
                &[],
            );
            device.cmd_bind_vertex_buffers(commands, 0, &[self.vertices.handle], &[0]);
            device.cmd_bind_index_buffer(commands, self.indices.handle, 0, vk::IndexType::UINT32);
        }
    }

    /// Let the next draws read what is in this part of a color now.
    fn copy_color(
        &self,
        device: &Device,
        commands: vk::CommandBuffer,
        which: usize,
        area: vk::Rect2D,
    ) {
        let (from, to) = (self.target.colors[which].handle, self.target.copy.handle);
        transition(device, commands, from, DRAWN, COPIED_FROM);
        let unread = (vk::ImageLayout::UNDEFINED, SAMPLED.1);
        transition(device, commands, to, unread, COPIED_TO);
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let vk::Offset2D { x, y } = area.offset;
        let offset = vk::Offset3D { x, y, z: 0 };
        let region = vk::ImageCopy::default()
            .src_subresource(layers)
            .src_offset(offset)
            .dst_subresource(layers)
            .dst_offset(offset)
            .extent(area.extent.into());
        // SAFETY: the area is inside of both, which were just put in these
        // layouts, and no pass is open.
        unsafe {
            device.cmd_copy_image(commands, from, COPIED_FROM.0, to, COPIED_TO.0, &[region]);
        }
        transition(device, commands, from, COPIED_FROM, DRAWN);
        transition(device, commands, to, COPIED_TO, SAMPLED);
    }

    /// Copy the picture to where the CPU can read it.
    fn copy_out(&self, device: &Device, commands: vk::CommandBuffer) {
        let from = self.target.colors[0].handle;
        transition(device, commands, from, DRAWN, COPIED_FROM);
        let region = vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(self.target.extent());
        let written = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)];
        // SAFETY: the buffer holds as many pixels as the image, which was just
        // put in this layout, and no pass is open.
        unsafe {
            device.cmd_copy_image_to_buffer(
                commands,
                from,
                COPIED_FROM.0,
                self.picture.handle,
                &[region],
            );
            device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &written,
                &[],
                &[],
            );
        }
    }
}

/// Whether the shader blends, given that the target is deep. It can only read
/// one color, so whatever has to do with the secondary buffer is left to the
/// device.
fn blends_itself(state: State) -> bool {
    !state.uses_secondary() && state.blend & !3 != REPLACE
}

type Vertex = [u32; VERTEX / 4];

/// For each corner of each triangle, the vertex to draw it with: that of the
/// triangle before, if it has the same. Flycast draws strips, which share them,
/// and a GPU may interpolate a little differently between copies.
fn share(vertices: &[Vertex], indices: &mut Vec<u32>) {
    indices.clear();
    indices.reserve(vertices.len());
    for (i, vertex) in vertices.iter().enumerate() {
        let triangle = i / 3 * 3;
        let same = (triangle.saturating_sub(3)..triangle).find(|&j| vertices[j] == *vertex);
        indices.push(same.map_or(i as u32, |j| indices[j]));
    }
}

type Corners = [[f32; 2]; 3];

fn around(t: &Corners) -> Rect {
    let bound = |axis: usize, of: fn(f32, f32) -> f32| of(of(t[0][axis], t[1][axis]), t[2][axis]);
    Rect::around([
        bound(0, f32::min),
        bound(1, f32::min),
        bound(0, f32::max),
        bound(1, f32::max),
    ])
}

/// Whether two triangles are known to share no pixel: they are far apart, or on
/// either side of an edge that both have, as in a strip.
fn are_apart(a: &Corners, b: &Corners) -> bool {
    if !around(a).meets(around(b)) {
        return true;
    }
    let lone = |t: &Corners, other: &Corners| {
        let mut own = t.iter().filter(|v| !other.contains(v));
        own.next().filter(|_| own.next().is_none()).copied()
    };
    let (Some(p), Some(q)) = (lone(a, b), lone(b, a)) else {
        return false;
    };
    let mut edge = a.iter().filter(|v| **v != p);
    let (Some(&from), Some(&to)) = (edge.next(), edge.next()) else {
        return false;
    };
    let side = |v: [f32; 2]| {
        let [from, to, v] = [from, to, v].map(|v| v.map(f64::from));
        (to[0] - from[0]) * (v[1] - from[1]) - (to[1] - from[1]) * (v[0] - from[0])
    };
    side(p) * side(q) < 0.
}

impl Target {
    fn whole(&self) -> vk::Rect2D {
        let [width, height] = self.size;
        vk::Rect2D::default().extent(vk::Extent2D { width, height })
    }

    /// The part of a place that is in the picture, if any is.
    fn within(&self, place: Rect) -> Option<vk::Rect2D> {
        let [(x, width), (y, height)] = [0, 1].map(|axis| {
            let low = place.low[axis].max(0);
            let end = place.high[axis]
                .saturating_add(1)
                .min(self.size[axis] as i32);
            (low, end.saturating_sub(low))
        });
        (width > 0 && height > 0).then_some(vk::Rect2D {
            offset: vk::Offset2D { x, y },
            extent: vk::Extent2D {
                width: width as u32,
                height: height as u32,
            },
        })
    }

    fn extent(&self) -> vk::Extent3D {
        let [width, height] = self.size;
        vk::Extent3D {
            width,
            height,
            depth: 1,
        }
    }

    fn release(&mut self, device: &Device) {
        for framebuffer in self.framebuffers {
            // SAFETY: nothing that uses it is pending. Null is ignored.
            unsafe { device.destroy_framebuffer(framebuffer, None) };
        }
        for image in self
            .colors
            .iter_mut()
            .chain([&mut self.copy, &mut self.depth])
        {
            image.release(device);
        }
        *self = Self::default();
    }
}

/// What Apple's OpenGL driver stores in a 565 target, widened to an 0xAARRGGBB
/// word. Measured with GL 4.1 on an M4 Max, for every half float up to one: it
/// adds these sixteenths of a step to what a pass ends with, and rounds down.
/// Every other threshold is a little less, so that an exact step is not reached.
fn dithered(color: [u16; 4], x: usize, y: usize) -> u32 {
    const RED: [[u8; 4]; 4] = [[15, 7, 13, 5], [3, 11, 1, 9], [13, 5, 15, 7], [1, 9, 3, 11]];
    const GREEN: [[u8; 2]; 2] = [[6, 14], [10, 2]];
    let [r, g, b, a] = color.map(widened);
    let step = |value: f32, most: f32, sixteenths: u8| {
        // Less than any two sums differ by.
        let less = if sixteenths & 3 == 3 || sixteenths & 7 == 6 {
            1. / 65536.
        } else {
            0.
        };
        (value * most + f32::from(sixteenths) / 16. - less).min(most) as u32
    };
    let r = step(r, 31., RED[y % 4][x % 4]);
    let g = step(g, 63., GREEN[y % 2][x % 2]);
    let b = step(b, 31., RED[(y % 4) ^ 1][x % 4]);
    let a = step(a, 255., 8);
    a << 24 | (r << 3 | r >> 2) << 16 | (g << 2 | g >> 4) << 8 | (b << 3 | b >> 2)
}

/// A half float that is finite and not negative.
fn widened(half: u16) -> f32 {
    let (exponent, fraction) = (i32::from(half >> 10), f32::from(half & 1023));
    if exponent == 0 {
        fraction * 2f32.powi(-24)
    } else {
        (1024. + fraction) * 2f32.powi(exponent - 25)
    }
}

/// When, and how, something is used.
#[derive(Clone, Copy)]
pub(super) struct Moment(vk::PipelineStageFlags, vk::AccessFlags);

impl Moment {
    const START: Self = Self(
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::AccessFlags::empty(),
    );
}

/// How an image is used, and the layout that this takes.
pub(super) type Use = (vk::ImageLayout, Moment);
const DRAWN: Use = (
    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    Moment(
        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        vk::AccessFlags::from_raw(
            vk::AccessFlags::COLOR_ATTACHMENT_READ.as_raw()
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE.as_raw(),
        ),
    ),
);
pub(super) const SAMPLED: Use = (
    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    Moment(
        vk::PipelineStageFlags::FRAGMENT_SHADER,
        vk::AccessFlags::SHADER_READ,
    ),
);
const COPIED_FROM: Use = (
    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
    Moment(
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::TRANSFER_READ,
    ),
);
pub(super) const COPIED_TO: Use = (
    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
    Moment(
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::TRANSFER_WRITE,
    ),
);

fn transition(device: &Device, commands: vk::CommandBuffer, image: vk::Image, from: Use, to: Use) {
    transition_all(device, commands, &[image], from, to);
}

pub(super) fn transition_all(
    device: &Device,
    commands: vk::CommandBuffer,
    images: &[vk::Image],
    (old, from): Use,
    (new, to): Use,
) {
    if images.is_empty() {
        return;
    }
    let barriers: Vec<_> = images
        .iter()
        .map(|&image| {
            vk::ImageMemoryBarrier::default()
                .image(image)
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(from.1)
                .dst_access_mask(to.1)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(every_level())
        })
        .collect();
    // SAFETY: recording has begun, no pass is open, and the painter follows
    // each of its images from one use to the next.
    unsafe {
        device.cmd_pipeline_barrier(
            commands,
            from.0,
            to.0,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barriers,
        );
    }
}

/// Vulkan does not guarantee this of `DEEP`.
fn deepens(context: &VkContext) -> bool {
    use vk::FormatFeatureFlags as Can;
    // SAFETY: the physical device belongs to the live instance.
    let can = unsafe {
        context
            .instance()
            .get_physical_device_format_properties(context.physical(), DEEP)
            .optimal_tiling_features
    };
    can.contains(Can::COLOR_ATTACHMENT_BLEND | Can::SAMPLED_IMAGE)
}

/// Color, then depth. All with one format go with the same framebuffers and
/// pipelines.
fn create_pass(
    device: &Device,
    format: vk::Format,
    clear_color: bool,
    clear_depth: bool,
) -> Result<vk::RenderPass> {
    use vk::{AccessFlags as Flags, ImageLayout as Layout, PipelineStageFlags as Stage};
    let color = Layout::COLOR_ATTACHMENT_OPTIMAL;
    let depth = Layout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL;
    let attachments = [(format, color, clear_color), (DEPTH, depth, clear_depth)].map(
        |(format, layout, clear)| {
            let (load, before) = if clear {
                (vk::AttachmentLoadOp::CLEAR, Layout::UNDEFINED)
            } else {
                (vk::AttachmentLoadOp::LOAD, layout)
            };
            vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(load)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(before)
                .final_layout(layout)
        },
    );
    let colors = [vk::AttachmentReference::default().layout(color)];
    let depth = vk::AttachmentReference::default()
        .attachment(1)
        .layout(depth);
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&colors)
        .depth_stencil_attachment(&depth)];
    // Each pass draws over what the one before it drew.
    let stages =
        Stage::COLOR_ATTACHMENT_OUTPUT | Stage::EARLY_FRAGMENT_TESTS | Stage::LATE_FRAGMENT_TESTS;
    let writes = Flags::COLOR_ATTACHMENT_WRITE | Flags::DEPTH_STENCIL_ATTACHMENT_WRITE;
    let reads = Flags::COLOR_ATTACHMENT_READ | Flags::DEPTH_STENCIL_ATTACHMENT_READ;
    let dependencies = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(stages)
        .dst_stage_mask(stages)
        .src_access_mask(writes)
        .dst_access_mask(writes | reads)];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    // SAFETY: the subpass refers to the two attachments that there are.
    Ok(unsafe { device.create_render_pass(&info, None)? })
}

/// One for triangles that fill any size of target.
pub(crate) fn create_pipeline(
    device: &Device,
    (layout, pass): (vk::PipelineLayout, vk::RenderPass),
    stages: &[vk::PipelineShaderStageCreateInfo<'_>],
    input: &vk::PipelineVertexInputStateCreateInfo<'_>,
    depth: &vk::PipelineDepthStencilStateCreateInfo<'_>,
    blend: vk::PipelineColorBlendAttachmentState,
) -> Result<vk::Pipeline> {
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.);
    let samples = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blends = [blend];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blends);
    let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(stages)
        .vertex_input_state(input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&samples)
        .depth_stencil_state(depth)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(pass);
    // SAFETY: the callers pass shaders, a layout and a pass that go together.
    let made = unsafe { device.create_graphics_pipelines(Default::default(), &[info], None) };
    Ok(made.map_err(|(_, e)| e)?[0])
}

/// Source and destination factors share a numbering, except that "other
/// color" means the opposite operand.
fn blend(tsp: u8) -> vk::PipelineColorBlendAttachmentState {
    use vk::BlendFactor as F;
    let factor = |n: u8, other: [F; 2]| match n & 7 {
        0 => F::ZERO,
        1 => F::ONE,
        2 => other[0],
        3 => other[1],
        4 => F::SRC_ALPHA,
        5 => F::ONE_MINUS_SRC_ALPHA,
        6 => F::DST_ALPHA,
        _ => F::ONE_MINUS_DST_ALPHA,
    };
    let from = factor(tsp >> 5, [F::DST_COLOR, F::ONE_MINUS_DST_COLOR]);
    let to = factor(tsp >> 2, [F::SRC_COLOR, F::ONE_MINUS_SRC_COLOR]);
    vk::PipelineColorBlendAttachmentState::default()
        .blend_enable((from, to) != (F::ONE, F::ZERO))
        .src_color_blend_factor(from)
        .dst_color_blend_factor(to)
        .src_alpha_blend_factor(from)
        .dst_alpha_blend_factor(to)
        .color_write_mask(vk::ColorComponentFlags::RGBA)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: [[f32; 2]; 4] = [[0., 0.], [0., 9.], [9., 0.], [9., 9.]];

    fn corners(of: [usize; 3]) -> Corners {
        of.map(|i| SQUARE[i])
    }

    #[test]
    fn a_strip_shares_the_vertices_that_its_triangles_have_in_common() {
        let [a, b, c, d, e] = [1, 2, 3, 4, 5].map(|n| [n; VERTEX / 4]);
        let mut other = b;
        other[VERTEX / 4 - 1] = 9;
        let mut indices = vec![7];
        share(&[a, b, c, c, b, d, c, d, e], &mut indices);
        assert_eq!(indices, [0, 1, 2, 2, 1, 5, 2, 5, 8]);
        // One differs in its material, and the last comes too late.
        share(&[a, b, c, a, other, d, b, d, e], &mut indices);
        assert_eq!(indices, [0, 1, 2, 0, 4, 5, 6, 5, 8]);
        share(&[], &mut indices);
        assert!(indices.is_empty());
    }

    #[test]
    fn the_halves_of_a_square_are_apart() {
        assert!(are_apart(&corners([0, 1, 2]), &corners([2, 1, 3])));
        assert!(are_apart(&corners([3, 2, 1]), &corners([0, 1, 2])));
    }

    #[test]
    fn triangles_on_the_same_side_of_an_edge_are_not_apart() {
        assert!(!are_apart(&corners([0, 1, 2]), &corners([0, 1, 3])));
        assert!(!are_apart(&corners([0, 1, 2]), &corners([0, 1, 2])));
    }

    #[test]
    fn triangles_without_a_common_edge_are_apart_if_their_bounds_are() {
        let moved = |by: f32| corners([0, 1, 2]).map(|[x, y]| [x + by, y]);
        assert!(are_apart(&corners([0, 1, 2]), &moved(20.)));
        assert!(!are_apart(&corners([0, 1, 2]), &moved(5.)));
    }

    /// The colors that dithering takes exactly to a whole step, as GL stored
    /// them: every sixteenth, at a pixel that adds as much to red.
    #[test]
    fn exact_steps_are_kept_by_every_other_threshold_only() {
        let red = |half: u16, x, y| dithered([half, 0, 0, 0], x, y) >> 19 & 31;
        let sixteenths = [
            (0x2c00, (2, 1), 2),  // 1
            (0x3200, (0, 1), 5),  // 3
            (0x3500, (3, 0), 10), // 5
            (0x3700, (1, 0), 13), // 7
            (0x3880, (3, 1), 18), // 9
            (0x3980, (1, 1), 21), // 11
            (0x3a80, (2, 0), 26), // 13
            (0x3b80, (0, 0), 29), // 15
        ];
        for (half, (x, y), stored) in sixteenths {
            assert_eq!(red(half, x, y), stored, "{half:#x}");
        }
        let green = |half: u16, x, y| dithered([0, half, 0, 0], x, y) >> 10 & 63;
        for (half, (x, y), stored) in [
            (0x3000, (1, 1), 8),  // 2
            (0x3600, (0, 0), 23), // 6
            (0x3900, (0, 1), 40), // 10
            (0x3b00, (1, 0), 55), // 14
        ] {
            assert_eq!(green(half, x, y), stored, "{half:#x}");
        }
        // These are just past a step.
        assert_eq!(red(0x1822, 0, 0), 1);
        assert_eq!(green(0x1811, 1, 0), 1);
    }

    #[test]
    fn half_floats_widen_exactly() {
        for (half, value) in [(0, 0.), (1, 2f32.powi(-24)), (0x3800, 0.5), (0x3c00, 1.)] {
            assert_eq!(widened(half).to_bits(), value.to_bits());
        }
    }
}
