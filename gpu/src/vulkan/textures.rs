//! Textures of Vulkan, and what a draw needs to read them.
use super::{
    memory::{Kinds, kind, kinds},
    painter::{COPIED_TO, SAMPLED, transition_all},
};
use crate::{
    Result,
    textures::{Area, Color, Store},
};
use retroflux_graphics::vulkan::{
    VkContext,
    ash::{Device, vk},
};
use std::collections::{HashMap, hash_map::Entry};

/// Memory to ask for at once. Drivers allow only so many requests.
const BLOCK: u64 = 2 << 20;
/// Sets to a pool.
const SETS: u32 = 512;

/// Where an image is in memory.
#[derive(Clone, Copy)]
struct Place {
    /// The type of memory, and the size as a power of two.
    class: (u32, u32),
    memory: vk::DeviceMemory,
    offset: u64,
}

/// Memory for images. Each gets the next power of two, so that whatever one
/// leaves fits another.
struct Heap {
    kinds: Kinds,
    blocks: Vec<vk::DeviceMemory>,
    free: HashMap<(u32, u32), Vec<Place>>,
}

impl Heap {
    fn take(&mut self, device: &Device, needs: vk::MemoryRequirements) -> Result<Place> {
        let index = kind(
            &self.kinds,
            needs,
            &[
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::empty(),
            ],
        )?;
        let size = needs.size.max(needs.alignment).max(1024);
        let size = size.next_power_of_two();
        let class = (index, size.ilog2());
        let free = self.free.entry(class).or_default();
        if free.is_empty() {
            let len = size.max(BLOCK);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(len)
                .memory_type_index(index);
            // SAFETY: the type exists. `release` frees it.
            let memory = unsafe { device.allocate_memory(&info, None)? };
            self.blocks.push(memory);
            free.extend((0..len / size).rev().map(|n| Place {
                class,
                memory,
                offset: n * size,
            }));
        }
        Ok(free.pop().expect("just added"))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Texture {
    image: vk::Image,
    view: vk::ImageView,
    place: Place,
}

/// What to copy to an image before drawing.
struct Upload {
    image: vk::Image,
    /// It holds nothing yet.
    new: bool,
    regions: Vec<vk::BufferImageCopy>,
}

/// How to filter a texture and what lies past its edges.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Sampling {
    /// The bits of the TSP word to clamp and to mirror.
    edges: u32,
    smooth: bool,
    mipped: bool,
}

/// A texture as a draw reads it.
pub(super) type Read = (vk::ImageView, vk::Sampler);

/// All that textures take on a device.
pub(super) struct Stock {
    heap: Heap,
    /// The device filters these as they are.
    packs: [bool; 3],
    /// It can sample twice along the longer axis of a footprint.
    anisotropic: bool,
    uploads: Vec<Upload>,
    /// The bytes that those copy from.
    pub staged: Vec<u8>,
    samplers: HashMap<Sampling, vk::Sampler>,
    layout: vk::DescriptorSetLayout,
    pools: Vec<vk::DescriptorPool>,
    /// The sets of this scene.
    sets: HashMap<[Read; 2], vk::DescriptorSet>,
}

const PACKED: [(Color, vk::Format); 3] = [
    (Color::Argb1555, vk::Format::A1R5G5B5_UNORM_PACK16),
    (Color::Rgb565, vk::Format::R5G6B5_UNORM_PACK16),
    (Color::Argb4444, vk::Format::B4G4R4A4_UNORM_PACK16),
];

impl Stock {
    /// `layout` is that of the sets, which has two textures, then a sampler for
    /// each.
    pub fn new(context: &VkContext, layout: vk::DescriptorSetLayout, anisotropic: bool) -> Self {
        use vk::FormatFeatureFlags as Can;
        let needed = Can::SAMPLED_IMAGE | Can::SAMPLED_IMAGE_FILTER_LINEAR | Can::TRANSFER_DST;
        let packs = PACKED.map(|(_, format)| {
            // SAFETY: the physical device belongs to the live instance.
            let can = unsafe {
                context
                    .instance()
                    .get_physical_device_format_properties(context.physical(), format)
                    .optimal_tiling_features
            };
            can.contains(needed)
        });
        Self {
            heap: Heap {
                kinds: kinds(context),
                blocks: Vec::new(),
                free: HashMap::new(),
            },
            packs,
            anisotropic,
            uploads: Vec::new(),
            staged: Vec::new(),
            samplers: HashMap::new(),
            layout,
            pools: Vec::new(),
            sets: HashMap::new(),
        }
    }

    /// Begin a scene. The device must be done with the last one.
    pub fn begin(&mut self, device: &Device) -> Result<()> {
        self.uploads.clear();
        self.staged.clear();
        self.sets.clear();
        for &pool in &self.pools {
            // SAFETY: nothing pending uses its sets.
            unsafe { device.reset_descriptor_pool(pool, Default::default())? };
        }
        Ok(())
    }

    /// How the TSP word has a texture read.
    pub fn sampler(
        &mut self,
        device: &Device,
        tsp: u32,
        smooth: bool,
        mipped: bool,
    ) -> Result<vk::Sampler> {
        use vk::{Filter, SamplerAddressMode as Edge, SamplerMipmapMode as Between};
        let sampling = Sampling {
            edges: tsp & 0x7_8000,
            smooth,
            mipped: smooth && mipped,
        };
        let vacant = match self.samplers.entry(sampling) {
            Entry::Occupied(sampler) => return Ok(*sampler.get()),
            Entry::Vacant(vacant) => vacant,
        };
        let edge = |clamp: u32, mirror: u32| {
            if tsp >> clamp & 1 != 0 {
                Edge::CLAMP_TO_EDGE
            } else if tsp >> mirror & 1 != 0 {
                Edge::MIRRORED_REPEAT
            } else {
                Edge::REPEAT
            }
        };
        let filter = if smooth {
            Filter::LINEAR
        } else {
            Filter::NEAREST
        };
        let (between, most) = if sampling.mipped {
            (Between::LINEAR, vk::LOD_CLAMP_NONE)
        } else {
            // What the specification says to do for a filter without levels.
            (Between::NEAREST, 0.25)
        };
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(filter)
            .min_filter(filter)
            .mipmap_mode(between)
            .address_mode_u(edge(16, 18))
            .address_mode_v(edge(15, 17))
            .max_lod(most)
            .anisotropy_enable(smooth && self.anisotropic)
            .max_anisotropy(2.);
        // SAFETY: whoever made the device says whether it is anisotropic.
        Ok(*vacant.insert(unsafe { device.create_sampler(&info, None)? }))
    }

    /// A set of these two, for this scene.
    pub fn set(&mut self, device: &Device, reads: [Read; 2]) -> Result<vk::DescriptorSet> {
        if let Some(&set) = self.sets.get(&reads) {
            return Ok(set);
        }
        let used = self.sets.len();
        let pool = used / SETS as usize;
        if pool == self.pools.len() {
            let sizes = [
                vk::DescriptorType::SAMPLED_IMAGE,
                vk::DescriptorType::SAMPLER,
            ]
            .map(|ty| {
                vk::DescriptorPoolSize::default()
                    .ty(ty)
                    .descriptor_count(2 * SETS)
            });
            let info = vk::DescriptorPoolCreateInfo::default()
                .max_sets(SETS)
                .pool_sizes(&sizes);
            // SAFETY: `release` destroys it.
            self.pools
                .push(unsafe { device.create_descriptor_pool(&info, None)? });
        }
        let layouts = [self.layout];
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.pools[pool])
            .set_layouts(&layouts);
        // SAFETY: the pool has room for `SETS` of them.
        let set = unsafe { device.allocate_descriptor_sets(&info)?[0] };
        let images = reads.map(|(view, _)| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(SAMPLED.0)]
        });
        let samplers =
            reads.map(|(_, sampler)| [vk::DescriptorImageInfo::default().sampler(sampler)]);
        let write = |binding, ty| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(ty)
        };
        let (image, sampler) = (
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::SAMPLER,
        );
        let writes = [
            write(0, image).image_info(&images[0]),
            write(1, image).image_info(&images[1]),
            write(2, sampler).image_info(&samplers[0]),
            write(3, sampler).image_info(&samplers[1]),
        ];
        // SAFETY: the set is new, and what it refers to outlives the scene.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        self.sets.insert(reads, set);
        Ok(set)
    }

    /// Record the uploads, once `from` holds what was staged.
    pub fn record(&self, device: &Device, commands: vk::CommandBuffer, from: vk::Buffer) {
        if self.uploads.is_empty() {
            return;
        }
        let images = |new: bool| {
            let uploads = self.uploads.iter().filter(move |upload| upload.new == new);
            uploads.map(|upload| upload.image).collect::<Vec<_>>()
        };
        let empty = (vk::ImageLayout::UNDEFINED, SAMPLED.1);
        transition_all(device, commands, &images(true), empty, COPIED_TO);
        transition_all(device, commands, &images(false), SAMPLED, COPIED_TO);
        for Upload { image, regions, .. } in &self.uploads {
            // SAFETY: the images are in this layout now, and `Store::upload`
            // made regions within them and the staged bytes.
            unsafe {
                device.cmd_copy_buffer_to_image(commands, from, *image, COPIED_TO.0, regions);
            }
        }
        let all: Vec<_> = self.uploads.iter().map(|upload| upload.image).collect();
        transition_all(device, commands, &all, COPIED_TO, SAMPLED);
    }

    /// The device must be done with everything, and every texture deleted.
    pub fn release(self, device: &Device) {
        // SAFETY: as the caller promises.
        unsafe {
            for sampler in self.samplers.into_values() {
                device.destroy_sampler(sampler, None);
            }
            for pool in self.pools {
                device.destroy_descriptor_pool(pool, None);
            }
            for memory in self.heap.blocks {
                device.free_memory(memory, None);
            }
        }
    }
}

impl Texture {
    pub fn view(self) -> vk::ImageView {
        self.view
    }
}

/// A stock with its device, which must be done with the last scene.
pub(super) struct Loader<'a>(pub &'a Device, pub &'a mut Stock);

impl Loader<'_> {
    fn format(&self, color: Color) -> vk::Format {
        let mut packed = PACKED.iter().zip(self.1.packs);
        if color == Color::Number {
            vk::Format::R8_UNORM
        } else if let Some((&(_, format), true)) = packed.find(|((kind, _), _)| *kind == color) {
            format
        } else {
            vk::Format::R8G8B8A8_UNORM
        }
    }
}

impl Store for Loader<'_> {
    type Texture = Texture;

    fn packs(&self, color: Color) -> bool {
        !matches!(
            self.format(color),
            vk::Format::R8_UNORM | vk::Format::R8G8B8A8_UNORM
        )
    }

    fn create(&mut self, color: Color, [width, height]: [u32; 2], levels: u32) -> Result<Texture> {
        let format = self.format(color);
        let Self(device, stock) = self;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(levels)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
        // SAFETY: every device has room for 1024 by 1024 texels of these
        // formats, and the guest has nothing larger. The memory suits the
        // image, which goes again if anything else fails.
        unsafe {
            let image = device.create_image(&info, None)?;
            let made = (|| {
                let needs = device.get_image_memory_requirements(image);
                let place = stock.heap.take(device, needs)?;
                device.bind_image_memory(image, place.memory, place.offset)?;
                let view = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(every_level());
                let view = device.create_image_view(&view, None)?;
                Ok(Texture { image, view, place })
            })();
            if made.is_err() {
                device.destroy_image(image, None);
            } else {
                stock.uploads.push(Upload {
                    image,
                    new: true,
                    regions: Vec::new(),
                });
            }
            made
        }
    }

    fn upload(&mut self, (to, level, area): (Texture, u32, Area), _: Color, bytes: &[u8]) {
        let stock = &mut *self.1;
        // Copies must start at a multiple of four bytes.
        stock
            .staged
            .resize(stock.staged.len().next_multiple_of(4), 0);
        let [x, y, width, height] = area;
        let region = vk::BufferImageCopy::default()
            .buffer_offset(stock.staged.len() as u64)
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(level)
                    .layer_count(1),
            )
            .image_offset(vk::Offset3D {
                x: x as i32,
                y: y as i32,
                z: 0,
            })
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            });
        stock.staged.extend_from_slice(bytes);
        match stock.uploads.last_mut() {
            Some(last) if last.image == to.image => last.regions.push(region),
            _ => stock.uploads.push(Upload {
                image: to.image,
                new: false,
                regions: vec![region],
            }),
        }
    }

    fn delete(&mut self, texture: Texture) {
        // SAFETY: the device is done with every earlier scene, and this one
        // does not use it.
        unsafe {
            self.0.destroy_image_view(texture.view, None);
            self.0.destroy_image(texture.image, None);
        }
        let free = self.1.heap.free.entry(texture.place.class);
        free.or_default().push(texture.place);
    }
}

pub(super) fn every_level() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(vk::REMAINING_MIP_LEVELS)
        .layer_count(1)
}
