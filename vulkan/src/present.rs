//! Shows a finished picture in the frame that a host lends.
use crate::{
    Result,
    memory::{Access, Buffer, Kinds, kinds},
    painter::create_pipeline,
    shaders,
};
use naga::ShaderStage;
use retroflux_graphics::vulkan::{
    FORMAT, VkContext, VkFrame,
    ash::{Device, vk},
};
use retroflux_sdk::Generation;
use std::{collections::HashMap, sync::Arc};
use vk::ShaderStageFlags as Stage;

/// A finished picture, for whoever shows it.
#[derive(Clone, Default)]
pub struct Picture {
    /// In pixels.
    pub width: u32,
    /// In pixels.
    pub height: u32,
    /// Rows of 0xffRRGGBB words, top first, without gaps.
    pub pixels: Arc<Vec<u32>>,
}

/// Stretches pictures over a host's frames. Every method must be given the
/// device it was created on. Dropping it leaks what it holds; `destroy` does
/// not.
#[derive(Default)]
pub struct Screen {
    device: vk::Device,
    kinds: Kinds,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pass: vk::RenderPass,
    pipeline: vk::Pipeline,
    slots: HashMap<u32, Slot>,
}

/// What a frame uses for as long as the host may still show it.
struct Slot {
    /// The image that the framebuffer is for.
    image: Option<Generation>,
    framebuffer: vk::Framebuffer,
    pixels: Buffer,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
}

impl Screen {
    /// # Errors
    /// If the device lacks something, such as memory.
    pub fn new(context: &VkContext) -> Result<Self> {
        let mut screen = Self {
            device: context.device().handle(),
            kinds: kinds(context),
            ..Self::default()
        };
        if let Err(e) = screen.create(context.device()) {
            screen.destroy(context);
            return Err(e);
        }
        Ok(screen)
    }

    fn create(&mut self, device: &Device) -> Result<()> {
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(Stage::FRAGMENT)];
        let set = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        let sizes = [vk::PushConstantRange::default()
            .stage_flags(Stage::FRAGMENT)
            .size(16)];
        // The host lends an image in this layout, and wants it back in it.
        let layout = vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL;
        let attachments = [vk::AttachmentDescription::default()
            .format(FORMAT)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(layout)
            .final_layout(layout)];
        let colors = [vk::AttachmentReference::default().layout(layout)];
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colors)];
        let pass = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses);
        // SAFETY: each handle is recorded for `destroy` before the next call,
        // and the later ones refer to the earlier ones.
        unsafe {
            self.set_layout = device.create_descriptor_set_layout(&set, None)?;
            let sets = [self.set_layout];
            let info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&sets)
                .push_constant_ranges(&sizes);
            self.layout = device.create_pipeline_layout(&info, None)?;
            self.pass = device.create_render_pass(&pass, None)?;
        }
        let mut modules = [vk::ShaderModule::null(); 2];
        let made = self.create_pipeline(device, &mut modules);
        for module in modules {
            // SAFETY: a pipeline does not need its modules once it is made.
            unsafe { device.destroy_shader_module(module, None) };
        }
        made
    }

    fn create_pipeline(
        &mut self,
        device: &Device,
        modules: &mut [vk::ShaderModule; 2],
    ) -> Result<()> {
        for (module, (stage, entry)) in modules.iter_mut().zip([
            (ShaderStage::Vertex, "vertex"),
            (ShaderStage::Fragment, "fragment"),
        ]) {
            *module = shaders::module(device, &shaders::PRESENT.compile(stage, entry, &[])?)?;
        }
        self.pipeline = create_pipeline(
            device,
            (self.layout, self.pass),
            &[
                shaders::stage(modules[0], Stage::VERTEX),
                shaders::stage(modules[1], Stage::FRAGMENT),
            ],
            &Default::default(),
            &Default::default(),
            vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::RGBA),
        )?;
        Ok(())
    }

    /// Fill the frame, whatever its size, with a picture.
    ///
    /// # Errors
    /// If the device is lost or lacks something, such as memory.
    ///
    /// # Panics
    /// If the picture is empty, or does not have as many pixels as it says.
    pub fn draw(&mut self, frame: &VkFrame<'_>, picture: &Picture) -> Result<()> {
        let bytes: &[u8] = bytemuck::cast_slice(&picture.pixels);
        let count = picture.width as usize * picture.height as usize;
        assert!(count > 0 && picture.pixels.len() == count, "not a picture");
        let device = frame.device();
        assert_eq!(device.handle(), self.device, "another device");
        let (width, height) = frame.extent();
        let slot = self.slots.entry(frame.slot()).or_insert_with(Slot::new);
        // The host is done with whatever it last showed from this slot.
        slot.prepare(device, &self.kinds, self.set_layout, bytes.len())?;
        slot.pixels.write(0, bytes);
        if slot.image != Some(frame.target_id()) {
            slot.image = None;
            let views = [frame.view()];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(self.pass)
                .attachments(&views)
                .width(width)
                .height(height)
                .layers(1);
            // SAFETY: as above for the old one. The view is of this size, and
            // is what the pass expects.
            unsafe {
                device.destroy_framebuffer(slot.framebuffer, None);
                slot.framebuffer = vk::Framebuffer::null();
                slot.framebuffer = device.create_framebuffer(&info, None)?;
            }
            slot.image = Some(frame.target_id());
        }
        let commands = frame.command();
        let area = vk::Rect2D::default().extent(vk::Extent2D { width, height });
        let viewport = vk::Viewport {
            width: width as f32,
            height: height as f32,
            max_depth: 1.,
            ..Default::default()
        };
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.pass)
            .framebuffer(slot.framebuffer)
            .render_area(area);
        let graphics = vk::PipelineBindPoint::GRAPHICS;
        let sizes = [picture.width, picture.height, width, height];
        // SAFETY: the host has begun these commands outside of any pass, and
        // keeps the slot to itself until they are done. All of it was made to
        // go together, and the shader checks what it indexes.
        unsafe {
            device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
            device.cmd_set_viewport(commands, 0, &[viewport]);
            device.cmd_set_scissor(commands, 0, &[area]);
            device.cmd_bind_pipeline(commands, graphics, self.pipeline);
            device.cmd_bind_descriptor_sets(commands, graphics, self.layout, 0, &[slot.set], &[]);
            let sizes = bytemuck::bytes_of(&sizes);
            device.cmd_push_constants(commands, self.layout, Stage::FRAGMENT, 0, sizes);
            device.cmd_draw(commands, 3, 1, 0, 0);
            device.cmd_end_render_pass(commands);
        }
        Ok(())
    }

    /// Give everything back to the device, which must be done with every frame.
    pub fn destroy(self, context: &VkContext) {
        let device = context.device();
        assert_eq!(device.handle(), self.device, "another device");
        for mut slot in self.slots.into_values() {
            slot.pixels.release(device);
            // SAFETY: no frame is pending, and null handles are ignored.
            unsafe {
                device.destroy_framebuffer(slot.framebuffer, None);
                device.destroy_descriptor_pool(slot.pool, None);
            }
        }
        // SAFETY: as above.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_render_pass(self.pass, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

impl Slot {
    fn new() -> Self {
        Self {
            image: None,
            framebuffer: Default::default(),
            pixels: Buffer::new(vk::BufferUsageFlags::STORAGE_BUFFER, Access::Write),
            pool: Default::default(),
            set: Default::default(),
        }
    }

    /// Make room for this many bytes. The shader sees all of the buffer.
    fn prepare(
        &mut self,
        device: &Device,
        kinds: &Kinds,
        layout: vk::DescriptorSetLayout,
        bytes: usize,
    ) -> Result<()> {
        if bytes <= self.pixels.size {
            return Ok(());
        }
        self.pixels
            .allocate(device, kinds, bytes.next_power_of_two())?;
        let bound = self.bind(device, layout);
        if bound.is_err() {
            // So that the next frame does not take it for usable.
            self.pixels.release(device);
        }
        bound
    }

    /// Point the set at the present buffer.
    fn bind(&mut self, device: &Device, layout: vk::DescriptorSetLayout) -> Result<()> {
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        // SAFETY: the host is done with the slot, so its set can change. The
        // pool has room for one set with one buffer, which is live.
        unsafe {
            if self.pool == vk::DescriptorPool::null() {
                let sizes = [vk::DescriptorPoolSize::default()
                    .ty(storage)
                    .descriptor_count(1)];
                let info = vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes);
                self.pool = device.create_descriptor_pool(&info, None)?;
            }
            device.reset_descriptor_pool(self.pool, Default::default())?;
            let layouts = [layout];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.pool)
                .set_layouts(&layouts);
            self.set = device.allocate_descriptor_sets(&info)?[0];
            let buffer = [vk::DescriptorBufferInfo::default()
                .buffer(self.pixels.handle)
                .range(vk::WHOLE_SIZE)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .descriptor_type(storage)
                .buffer_info(&buffer);
            device.update_descriptor_sets(&[write], &[]);
        }
        Ok(())
    }
}
