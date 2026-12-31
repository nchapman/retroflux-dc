//! Draws one scene at a time and reads it back.
use super::{
    memory::{Access, Buffer, Image, kinds, whole},
    shaders,
};
use crate::{
    Frame, GLOBALS, RAM, Result, State, Step, TABLES, VERTEX,
    shaders::{DECODE, DRAW, constants},
};
use naga::ShaderStage;
use retroflux_graphics::vulkan::{
    VkContext,
    ash::{Device, vk},
};
use std::{
    collections::{HashMap, hash_map::Entry},
    time::Duration,
};
use vk::BufferUsageFlags as Usage;

/// Reads back as 0xAARRGGBB words.
const COLOR: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// Deep enough to dither from. It clamps after every blend, unlike floats.
const DEEP: vk::Format = vk::Format::R16G16B16A16_UNORM;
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
    /// What a draw reads while the secondary buffer may itself be drawn to.
    copy: Image,
    depth: Image,
    framebuffers: [vk::Framebuffer; 2],
}

/// Indices into the descriptor sets. The first three are what a draw binds.
const INPUTS: usize = 0;
const SECONDARY: usize = 1;
const MEMORY: usize = 2;
const DECODER: usize = 3;

/// Draws scenes on the device it was created on, which all of its methods must
/// be given. Dropping it leaks what it holds; `destroy` does not.
pub struct Painter {
    device: vk::Device,
    set_layouts: [vk::DescriptorSetLayout; 4],
    pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
    /// Whether the sets refer to the present buffers and images.
    bound: bool,
    layout: vk::PipelineLayout,
    decoder_layout: vk::PipelineLayout,
    decoder: vk::Pipeline,
    /// By whether the target is deep, then whether to clear the color, then the
    /// depth.
    passes: [[[vk::RenderPass; 2]; 2]; 2],
    vertex: vk::ShaderModule,
    fragments: HashMap<[u32; 5], vk::ShaderModule>,
    /// By fixed state, whether every texture is decoded in advance and whether
    /// the target is deep.
    pipelines: HashMap<(State, bool, bool), vk::Pipeline>,
    commands: vk::CommandPool,
    drawing: Work,
    waking: Work,
    globals: Buffer,
    tables: Buffer,
    vertices: Buffer,
    materials: Buffer,
    volumes: Buffer,
    bins: Buffer,
    items: Buffer,
    /// The guest's video memory.
    ram: Buffer,
    /// Decoded textures.
    texels: Buffer,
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
    /// Leave room for this many decoded texels.
    ///
    /// # Errors
    /// If the device lacks something, such as memory.
    pub fn new(context: &VkContext, texels: u32) -> Result<Self> {
        let storage = |access| Buffer::new(Usage::STORAGE_BUFFER, access);
        let mut painter = Self {
            device: context.device().handle(),
            set_layouts: Default::default(),
            pool: Default::default(),
            sets: Vec::new(),
            bound: false,
            layout: Default::default(),
            decoder_layout: Default::default(),
            decoder: Default::default(),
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
            materials: storage(Access::Write),
            volumes: storage(Access::Write),
            bins: storage(Access::Write),
            items: storage(Access::Write),
            ram: storage(Access::Write),
            texels: storage(Access::None),
            picture: Buffer::new(Usage::TRANSFER_DST, Access::Read),
            idle: Buffer::new(Usage::TRANSFER_DST, Access::None),
            target: Target::default(),
            deepens: deepens(context),
            failed: false,
        };
        if let Err(e) = painter.create(context, texels) {
            // Nothing was submitted, so it cannot be stuck.
            let _ = painter.destroy(context);
            return Err(e);
        }
        Ok(painter)
    }

    /// Everything that does not depend on what is drawn.
    fn create(&mut self, context: &VkContext, texels: u32) -> Result<()> {
        check_limits(context, texels)?;
        let device = context.device();
        let kinds = kinds(context);
        for (buffer, size) in [
            (&mut self.globals, GLOBALS),
            (&mut self.tables, TABLES),
            (&mut self.vertices, 1 << 20),
            (&mut self.materials, 1 << 16),
            (&mut self.volumes, 1 << 14),
            (&mut self.bins, 1 << 14),
            (&mut self.items, 1 << 14),
            (&mut self.ram, RAM),
            (&mut self.texels, texels.max(1) as usize * 4),
            (&mut self.idle, 256),
        ] {
            buffer.allocate(device, &kinds, size)?;
        }
        self.create_sets(device)?;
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
        self.create_decoder(device)?;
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
        let (fragment, compute) = (Stage::FRAGMENT, Stage::COMPUTE);
        let bindings: [&[_]; 4] = [
            &[
                entry(0, Type::UNIFORM_BUFFER, Stage::VERTEX | fragment),
                storage(1, fragment),
                storage(2, fragment),
                storage(3, fragment),
                storage(4, fragment),
            ],
            &[entry(0, Type::SAMPLED_IMAGE, fragment)],
            &[storage(0, fragment), storage(1, fragment)],
            &[
                storage(0, compute),
                storage(1, compute),
                storage(2, compute),
            ],
        ];
        let sizes = [
            (Type::UNIFORM_BUFFER, 1),
            (Type::SAMPLED_IMAGE, 1),
            (Type::STORAGE_BUFFER, 9),
        ]
        .map(|(ty, count)| {
            vk::DescriptorPoolSize::default()
                .ty(ty)
                .descriptor_count(count)
        });
        let pool = vk::DescriptorPoolCreateInfo::default()
            .max_sets(4)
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
                .set_layouts(&self.set_layouts);
            self.sets = device.allocate_descriptor_sets(&info)?;
            let (draw, decode) = self.set_layouts.split_at(DECODER);
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(draw);
            self.layout = device.create_pipeline_layout(&info, None)?;
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(decode);
            self.decoder_layout = device.create_pipeline_layout(&info, None)?;
        }
        Ok(())
    }

    fn create_decoder(&mut self, device: &Device) -> Result<()> {
        let code = shaders::compile(&DECODE, ShaderStage::Compute, "decode", &[])?;
        let module = shaders::module(device, &code)?;
        let info = vk::ComputePipelineCreateInfo::default()
            .stage(shaders::stage(module, vk::ShaderStageFlags::COMPUTE))
            .layout(self.decoder_layout);
        // SAFETY: the layout has every binding of the shader, whose module is
        // no longer needed afterwards.
        self.decoder = unsafe {
            let made = device.create_compute_pipelines(Default::default(), &[info], None);
            device.destroy_shader_module(module, None);
            made.map_err(|(_, e)| e)?[0]
        };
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
        self.ram.write(at, bytes);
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
        self.globals.write(0, frame.globals);
        self.tables.write(0, frame.tables);
        for (buffer, bytes) in [
            (&mut self.vertices, frame.vertices),
            (&mut self.materials, frame.materials),
            (&mut self.volumes, frame.volumes),
            (&mut self.bins, frame.bins),
            (&mut self.items, bytemuck::cast_slice(frame.items)),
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
                self.prepare(device, *state, frame.decoded)?;
            }
        }
        if !frame.items.is_empty() {
            self.decode(device, commands, frame.items.len() as u32);
        }
        self.record(device, commands, frame);
        self.drawing.submit(context)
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
            &mut self.materials,
            &mut self.volumes,
            &mut self.bins,
            &mut self.items,
            &mut self.ram,
            &mut self.texels,
            &mut self.picture,
            &mut self.idle,
        ] {
            buffer.release(device);
        }
        self.target.release(device);
        // SAFETY: nothing is pending, and null handles are ignored.
        unsafe {
            for work in [&self.drawing, &self.waking] {
                device.destroy_fence(work.done, None);
            }
            device.destroy_command_pool(self.commands, None);
            for &pipeline in self.pipelines.values().chain([&self.decoder]) {
                device.destroy_pipeline(pipeline, None);
            }
            for &module in self.fragments.values().chain([&self.vertex]) {
                device.destroy_shader_module(module, None);
            }
            for pass in self.passes.into_iter().flatten().flatten() {
                device.destroy_render_pass(pass, None);
            }
            for layout in [self.layout, self.decoder_layout] {
                device.destroy_pipeline_layout(layout, None);
            }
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
            (MEMORY, 0, whole(&self.ram)),
            (MEMORY, 1, whole(&self.texels)),
            (DECODER, 0, whole(&self.ram)),
            (DECODER, 1, whole(&self.items)),
            (DECODER, 2, whole(&self.texels)),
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
    fn prepare(&mut self, device: &Device, state: State, decoded: bool) -> Result<()> {
        let deep = self.target.deep;
        if self.pipelines.contains_key(&(state, decoded, deep)) {
            return Ok(());
        }
        let fixed = constants(state, decoded);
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
            (state, decoded, deep),
            create_pipeline(
                device,
                (self.layout, self.passes[usize::from(deep)][0][0]),
                &stages,
                &input,
                &depth,
                blend(state.blend),
            )?,
        );
        Ok(())
    }

    /// Record the decoding of the first `items`.
    fn decode(&self, device: &Device, commands: vk::CommandBuffer, items: u32) {
        let compute = vk::PipelineBindPoint::COMPUTE;
        let written = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)];
        // SAFETY: recording has begun, everything bound is live until the
        // commands are done, and the shader checks what it indexes.
        unsafe {
            device.cmd_bind_pipeline(commands, compute, self.decoder);
            device.cmd_bind_descriptor_sets(
                commands,
                compute,
                self.decoder_layout,
                0,
                &[self.sets[DECODER]],
                &[],
            );
            device.cmd_dispatch(commands, items, 1, 1);
            device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &written,
                &[],
                &[],
            );
        }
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
        let mut steps = frame.steps.iter().peekable();
        while let Some(step) = steps.peek() {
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
            if from {
                self.copy_secondary(device, commands);
            }
            let clear = into == 0 && std::mem::take(&mut fresh);
            let clears = [clear, std::mem::take(&mut clear_depth)];
            self.begin_pass(device, commands, into, clears);
            while let Some(Step::Draw(state, range)) = steps.next_if(|s| match s {
                Step::Draw(s, _) => {
                    usize::from(s.writes_secondary()) == into && s.reads_secondary() == from
                }
                _ => false,
            }) {
                let pipeline = self.pipelines[&(*state, frame.decoded, target.deep)];
                let count = range.end - range.start;
                // SAFETY: a pass is open that suits the pipeline, whose
                // inputs `begin_pass` bound. `draw` checked the range.
                unsafe {
                    let graphics = vk::PipelineBindPoint::GRAPHICS;
                    device.cmd_bind_pipeline(commands, graphics, pipeline);
                    device.cmd_draw(commands, count, 1, range.start, 0);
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
                &self.sets[..DECODER],
                &[],
            );
            device.cmd_bind_vertex_buffers(commands, 0, &[self.vertices.handle], &[0]);
        }
    }

    /// Let the next draws read what is in the secondary buffer now.
    fn copy_secondary(&self, device: &Device, commands: vk::CommandBuffer) {
        let (from, to) = (self.target.colors[1].handle, self.target.copy.handle);
        transition(device, commands, from, DRAWN, COPIED_FROM);
        let unread = (vk::ImageLayout::UNDEFINED, SAMPLED.1);
        transition(device, commands, to, unread, COPIED_TO);
        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let region = vk::ImageCopy::default()
            .src_subresource(layers)
            .dst_subresource(layers)
            .extent(self.target.extent());
        // SAFETY: both have this size and were just put in these layouts, and
        // no pass is open.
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

impl Target {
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
/// word. Measured with GL 4.1 on an M4 Max: it adds these sixteenths of a step
/// to what a pass ends with, and rounds down.
fn dithered(color: [u16; 4], x: usize, y: usize) -> u32 {
    const RED: [[u8; 4]; 4] = [[15, 7, 13, 5], [3, 11, 1, 9], [13, 5, 15, 7], [1, 9, 3, 11]];
    const GREEN: [[u8; 2]; 2] = [[6, 14], [10, 2]];
    let [r, g, b, a] = color.map(|n| f32::from(n) / 65535.);
    let step = |value: f32, most: f32, sixteenths: u8| {
        (value * most + f32::from(sixteenths) / 16.).min(most) as u32
    };
    let r = step(r, 31., RED[y % 4][x % 4]);
    let g = step(g, 63., GREEN[y % 2][x % 2]);
    let b = step(b, 31., RED[(y % 4) ^ 1][x % 4]);
    let a = step(a, 255., 8);
    a << 24 | (r << 3 | r >> 2) << 16 | (g << 2 | g >> 4) << 8 | (b << 3 | b >> 2)
}

/// When, and how, something is used.
#[derive(Clone, Copy)]
struct Moment(vk::PipelineStageFlags, vk::AccessFlags);

impl Moment {
    const START: Self = Self(
        vk::PipelineStageFlags::TOP_OF_PIPE,
        vk::AccessFlags::empty(),
    );
}

/// How an image is used, and the layout that this takes.
type Use = (vk::ImageLayout, Moment);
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
const SAMPLED: Use = (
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
const COPIED_TO: Use = (
    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
    Moment(
        vk::PipelineStageFlags::TRANSFER,
        vk::AccessFlags::TRANSFER_WRITE,
    ),
);

fn transition(
    device: &Device,
    commands: vk::CommandBuffer,
    image: vk::Image,
    (old, from): Use,
    (new, to): Use,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .image(image)
        .old_layout(old)
        .new_layout(new)
        .src_access_mask(from.1)
        .dst_access_mask(to.1)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(whole(vk::ImageAspectFlags::COLOR));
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
            &[barrier],
        );
    }
}

/// What Vulkan guarantees is less than any GPU made this decade has.
fn check_limits(context: &VkContext, texels: u32) -> Result<()> {
    // SAFETY: the physical device belongs to the live instance.
    let limits = unsafe {
        context
            .instance()
            .get_physical_device_properties(context.physical())
            .limits
    };
    if limits.max_per_stage_descriptor_storage_buffers < 6
        || u64::from(limits.max_storage_buffer_range) < u64::from(texels) * 4
    {
        return Err("the GPU cannot reach enough memory at once".into());
    }
    Ok(())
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
