//! A device of the core's own, for hosts that only take pixels.
use crate::Result;
use retroflux_graphics::vulkan::{
    VkContext,
    ash::{Device, Entry, Instance, vk},
};
use retroflux_sdk::VkRequirements;
use std::{ffi::CStr, sync::LazyLock};

/// Set to accept a driver that draws on the CPU, as in CI. It is far too slow
/// to play on.
const SOFTWARE_GPU: &str = "RETROFLUX_DC_SOFTWARE_GPU";

/// Stays loaded, because some drivers do not survive being unloaded.
static ENTRY: LazyLock<std::result::Result<Entry, String>> = LazyLock::new(|| {
    // SAFETY: this is the platform's Vulkan library, and is never unloaded.
    let mut entry = unsafe { Entry::load() };
    // On macOS that is optional, and Homebrew keeps it out of the usual paths.
    // MoltenVK alone will do: it has the same entry points.
    #[cfg(target_os = "macos")]
    for name in [
        "libMoltenVK.dylib",
        "/opt/homebrew/lib/libvulkan.dylib",
        "/opt/homebrew/lib/libMoltenVK.dylib",
        "/usr/local/lib/libvulkan.dylib",
        "/usr/local/lib/libMoltenVK.dylib",
    ] {
        if entry.is_err() {
            // SAFETY: as above.
            entry = unsafe { Entry::load_from(name) };
        }
    }
    entry.map_err(|e| format!("Vulkan is not installed: {e}"))
});

/// Destroys what it holds, and nothing else may be using that by then.
struct Handles {
    instance: Instance,
    device: Option<Device>,
}

impl Drop for Handles {
    fn drop(&mut self) {
        // SAFETY: the owner has finished all work and destroyed every child.
        unsafe {
            if let Some(device) = &self.device {
                device.destroy_device(None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

/// The best GPU of this computer, for one thread. Whoever draws with it must
/// destroy their objects before dropping this.
pub struct Own {
    context: VkContext,
    _handles: Handles,
}

impl Own {
    /// # Errors
    /// Without a usable GPU.
    pub fn open() -> Result<Self> {
        let entry = ENTRY.as_ref().map_err(|e| e.as_str())?;
        let mut handles = Handles {
            instance: create_instance(entry)?,
            device: None,
        };
        let instance = handles.instance.clone();
        let (gpu, family) = choose(&instance)?;
        let device = create_device(&instance, gpu, family)?;
        handles.device = Some(device.clone());
        // SAFETY: the family has the one queue that was asked for.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: these all belong together and outlive the context, which
        // stays on this thread as the only user of the queue.
        let context = unsafe {
            VkContext::new(
                instance,
                gpu,
                device,
                family,
                VkRequirements::GRAPHICS_COMPUTE,
                move |device, submits, fence| device.queue_submit(queue, submits, fence),
            )?
        };
        Ok(Self {
            context,
            _handles: handles,
        })
    }

    /// What to draw with.
    #[must_use]
    pub fn context(&self) -> &VkContext {
        &self.context
    }
}

fn has(extensions: &[vk::ExtensionProperties], name: &CStr) -> bool {
    extensions
        .iter()
        .any(|e| e.extension_name_as_c_str() == Ok(name))
}

fn create_instance(entry: &Entry) -> Result<Instance> {
    let app = vk::ApplicationInfo::default()
        .application_name(c"Retroflux DC")
        .api_version(vk::API_VERSION_1_1);
    let mut info = vk::InstanceCreateInfo::default().application_info(&app);
    // SAFETY: the library is loaded, and everything that `info` refers to
    // lives until the call returns.
    unsafe {
        let extensions = entry.enumerate_instance_extension_properties(None)?;
        // The loader hides drivers that translate to another API, such as
        // MoltenVK, from those who do not say that they can cope.
        let names = [vk::KHR_PORTABILITY_ENUMERATION_NAME.as_ptr()];
        if has(&extensions, vk::KHR_PORTABILITY_ENUMERATION_NAME) {
            info = info
                .flags(vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR)
                .enabled_extension_names(&names);
        }
        Ok(entry.create_instance(&info, None)?)
    }
}

/// The fastest kind of GPU that there is, and its queue family.
fn choose(instance: &Instance) -> Result<(vk::PhysicalDevice, u32)> {
    let software = std::env::var_os(SOFTWARE_GPU).is_some();
    let wanted = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
    // SAFETY: the instance is live, and so are the devices that it lists.
    unsafe {
        instance
            .enumerate_physical_devices()?
            .into_iter()
            .filter_map(|gpu| {
                let rank = match instance.get_physical_device_properties(gpu).device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                    vk::PhysicalDeviceType::CPU if software => 3,
                    vk::PhysicalDeviceType::CPU => return None,
                    _ => 2,
                };
                let family = instance
                    .get_physical_device_queue_family_properties(gpu)
                    .iter()
                    .position(|f| f.queue_count > 0 && f.queue_flags.contains(wanted))?;
                Some((rank, gpu, family as u32))
            })
            .min_by_key(|&(rank, ..)| rank)
            .map(|(_, gpu, family)| (gpu, family))
            .ok_or_else(|| "no Vulkan driver has a GPU to draw with".into())
    }
}

fn create_device(instance: &Instance, gpu: vk::PhysicalDevice, family: u32) -> Result<Device> {
    let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&[1.])];
    let mut info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
    // SAFETY: the device belongs to the live instance, and everything that
    // `info` refers to lives until the call returns.
    unsafe {
        let extensions = instance.enumerate_device_extension_properties(gpu)?;
        // Whoever has it insists that it is enabled.
        let names = [vk::KHR_PORTABILITY_SUBSET_NAME.as_ptr()];
        if has(&extensions, vk::KHR_PORTABILITY_SUBSET_NAME) {
            info = info.enabled_extension_names(&names);
        }
        Ok(instance.create_device(gpu, &info, None)?)
    }
}
