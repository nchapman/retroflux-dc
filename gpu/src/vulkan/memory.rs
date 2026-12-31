//! Buffers and images, each with memory of its own. There are few of them.
use crate::Result;
use retroflux_graphics::vulkan::{
    VkContext,
    ash::{Device, vk},
};
use vk::MemoryPropertyFlags as Property;

/// What the CPU does with a buffer.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Access {
    None,
    Write,
    Read,
}

/// Handles are null, and the size zero, until allocated and once released.
pub(crate) struct Buffer {
    pub handle: vk::Buffer,
    memory: vk::DeviceMemory,
    pub size: usize,
    usage: vk::BufferUsageFlags,
    access: Access,
    /// Mapped for as long as the memory lives, unless `access` is `None`.
    data: *mut u8,
}

impl Buffer {
    /// Nothing yet, but knows what it will be for.
    pub fn new(usage: vk::BufferUsageFlags, access: Access) -> Self {
        Self {
            handle: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            size: 0,
            usage,
            access,
            data: std::ptr::null_mut(),
        }
    }

    /// Replace it with one of `size` bytes, which the caller sees to that the
    /// GPU has stopped using. What it held is lost.
    pub fn allocate(&mut self, device: &Device, kinds: &Kinds, size: usize) -> Result<()> {
        self.release(device);
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(self.usage);
        // SAFETY: a plain buffer of a nonzero size on a live device. Each
        // handle is recorded before the next call, for `release`.
        let needs = unsafe {
            self.handle = device.create_buffer(&info, None)?;
            device.get_buffer_memory_requirements(self.handle)
        };
        let shared = Property::HOST_VISIBLE | Property::HOST_COHERENT;
        let choices: &[Property] = match self.access {
            Access::None => &[Property::DEVICE_LOCAL],
            // The GPU reads these more often than the CPU writes them.
            Access::Write => &[shared | Property::DEVICE_LOCAL, shared],
            Access::Read => &[shared | Property::HOST_CACHED, shared],
        };
        self.memory = allocate(device, kinds, needs, choices)?;
        // SAFETY: the memory is new, large enough and of a type that suits the
        // buffer. It is only mapped here, and only if it can be.
        unsafe {
            device.bind_buffer_memory(self.handle, self.memory, 0)?;
            if self.access != Access::None {
                let all = vk::MemoryMapFlags::empty();
                let data = device.map_memory(self.memory, 0, vk::WHOLE_SIZE, all)?;
                self.data = data.cast();
                // The rest of this crate may read all of it.
                self.data.write_bytes(0, size);
            }
        }
        self.size = size;
        Ok(())
    }

    /// Copy `bytes` to `at`, while the GPU does not use that part.
    pub fn write(&mut self, at: usize, bytes: &[u8]) {
        assert!(self.access == Access::Write);
        let end = at.checked_add(bytes.len());
        assert!(end.is_some_and(|end| end <= self.size), "outside a buffer");
        // SAFETY: `data` maps `size` bytes, and nothing borrows them.
        unsafe {
            self.data
                .add(at)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        }
    }

    /// Everything in it, once the GPU is done writing.
    pub fn bytes(&self) -> &[u8] {
        if self.data.is_null() {
            return &[];
        }
        // SAFETY: `data` maps `size` initialized bytes until `release`, which
        // needs `self` to itself, as does `write`.
        unsafe { std::slice::from_raw_parts(self.data, self.size) }
    }

    /// The GPU must be done with it.
    pub fn release(&mut self, device: &Device) {
        // SAFETY: null handles are ignored, and freeing memory unmaps it. The
        // caller sees to it that no command that uses them is pending.
        unsafe {
            device.destroy_buffer(self.handle, None);
            device.free_memory(self.memory, None);
        }
        *self = Self::new(self.usage, self.access);
    }
}

/// One level, one layer, in the fastest layout.
#[derive(Default)]
pub(crate) struct Image {
    pub handle: vk::Image,
    memory: vk::DeviceMemory,
    pub view: vk::ImageView,
}

impl Image {
    /// Fill in an empty one. After an error, `release` what there is.
    pub fn allocate(
        &mut self,
        context: &VkContext,
        size: [u32; 2],
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Result<()> {
        let device = context.device();
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: size[0],
                height: size[1],
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(usage);
        let aspect = if format == super::painter::DEPTH {
            vk::ImageAspectFlags::DEPTH
        } else {
            vk::ImageAspectFlags::COLOR
        };
        // SAFETY: the driver says whether it can make such an image before it
        // is asked to. The memory is new and suits it, and each handle is
        // recorded before the next call, for `release`.
        unsafe {
            let limits = context
                .instance()
                .get_physical_device_image_format_properties(
                    context.physical(),
                    format,
                    info.image_type,
                    info.tiling,
                    info.usage,
                    info.flags,
                )?
                .max_extent;
            if size.contains(&0) || size[0] > limits.width || size[1] > limits.height {
                return Err(format!("the GPU cannot draw {size:?} pixels").into());
            }
            self.handle = device.create_image(&info, None)?;
            let needs = device.get_image_memory_requirements(self.handle);
            self.memory = allocate(device, &kinds(context), needs, &[Property::DEVICE_LOCAL])?;
            device.bind_image_memory(self.handle, self.memory, 0)?;
            let view = vk::ImageViewCreateInfo::default()
                .image(self.handle)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(whole(aspect));
            self.view = device.create_image_view(&view, None)?;
        }
        Ok(())
    }

    /// The GPU must be done with it.
    pub fn release(&mut self, device: &Device) {
        // SAFETY: null handles are ignored. The caller sees to it that no
        // command that uses them is pending.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.handle, None);
            device.free_memory(self.memory, None);
        }
        *self = Self::default();
    }
}

fn whole(aspect: vk::ImageAspectFlags) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(aspect)
        .level_count(1)
        .layer_count(1)
}

/// The memory that a device has.
pub(crate) type Kinds = vk::PhysicalDeviceMemoryProperties;

pub(crate) fn kinds(context: &VkContext) -> Kinds {
    // SAFETY: the physical device belongs to the live instance.
    unsafe {
        context
            .instance()
            .get_physical_device_memory_properties(context.physical())
    }
}

/// Memory with the first of these sets of properties that there is.
fn allocate(
    device: &Device,
    kinds: &Kinds,
    needs: vk::MemoryRequirements,
    choices: &[Property],
) -> Result<vk::DeviceMemory> {
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(needs.size)
        .memory_type_index(kind(kinds, needs, choices)?);
    // SAFETY: the type exists, and the size is what the driver asked for.
    Ok(unsafe { device.allocate_memory(&info, None)? })
}

/// The type of memory that has the first of these sets of properties.
pub(crate) fn kind(
    kinds: &Kinds,
    needs: vk::MemoryRequirements,
    choices: &[Property],
) -> Result<u32> {
    let types = &kinds.memory_types[..kinds.memory_type_count as usize];
    let index = choices
        .iter()
        .find_map(|&wanted| {
            types.iter().enumerate().position(|(i, ty)| {
                needs.memory_type_bits & 1 << i != 0 && ty.property_flags.contains(wanted)
            })
        })
        .ok_or("the GPU has no suitable memory")?;
    Ok(index as u32)
}
