//! WGSL to the SPIR-V that a pipeline needs.
use crate::{
    Result,
    shaders::{Constants, Shader},
};
use naga::{
    ShaderStage,
    back::spv,
    proc::{BoundsCheckPolicies, BoundsCheckPolicy},
};
use retroflux_graphics::vulkan::ash::{Device, vk};

/// What a shader may declare: every Vulkan device has these, enabled or not.
const CAPABILITIES: [spv::Capability; 2] = [spv::Capability::Shader, spv::Capability::ImageQuery];

/// One entry point, with these constants set.
pub(crate) fn compile(
    shader: &Shader,
    stage: ShaderStage,
    entry: &str,
    constants: Constants<'_>,
) -> Result<Vec<u32>> {
    let (module, info) = shader.fix(stage, entry, constants)?;
    // The host's device need not check indices, and the guest picks some
    // of them. Loops all end, and the only image is read where it is drawn.
    let mut options = spv::Options {
        bounds_check_policies: BoundsCheckPolicies {
            index: BoundsCheckPolicy::Restrict,
            buffer: BoundsCheckPolicy::Restrict,
            image_load: BoundsCheckPolicy::Unchecked,
            binding_array: BoundsCheckPolicy::Unchecked,
        },
        force_loop_bounding: false,
        // Keep the numbers that the source gives them.
        fake_missing_bindings: true,
        // No device is asked for more. Without this, `pack4xU8` uses bytes.
        capabilities: Some(CAPABILITIES.into_iter().collect()),
        ..Default::default()
    };
    // MoltenVK does not notice when a name means something in Metal.
    options.flags.remove(spv::WriterFlags::DEBUG);
    let pipeline = spv::PipelineOptions {
        shader_stage: stage,
        entry_point: entry.into(),
    };
    Ok(spv::write_vec(&module, &info, &options, Some(&pipeline))?)
}

pub(crate) fn module(device: &Device, code: &[u32]) -> Result<vk::ShaderModule> {
    let info = vk::ShaderModuleCreateInfo::default().code(code);
    // SAFETY: `compile` made this from a module that was validated.
    Ok(unsafe { device.create_shader_module(&info, None)? })
}

/// Each source has one entry point for a stage, always under the same name.
pub(crate) fn stage(
    module: vk::ShaderModule,
    stage: vk::ShaderStageFlags,
) -> vk::PipelineShaderStageCreateInfo<'static> {
    let name = match stage {
        vk::ShaderStageFlags::VERTEX => c"vertex",
        _ => c"fragment",
    };
    vk::PipelineShaderStageCreateInfo::default()
        .stage(stage)
        .module(module)
        .name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaders::{DRAW, PRESENT, every_state};

    /// Fails if this declares what no device was asked for.
    fn check(code: &[u32]) {
        const OP_CAPABILITY: u32 = 17 | 2 << 16;
        // They come first, after a header of five words.
        let (pairs, _) = code[5..].as_chunks::<2>();
        let declared: Vec<_> = pairs
            .iter()
            .take_while(|op| op[0] == OP_CAPABILITY)
            .map(|op| op[1])
            .collect();
        let known = CAPABILITIES.map(|capability| capability as u32);
        assert!(declared.iter().all(|n| known.contains(n)), "{declared:?}");
    }

    #[test]
    fn every_shader_compiles_for_every_state_without_optional_features() {
        for constants in every_state() {
            for (stage, entry) in [
                (ShaderStage::Vertex, "vertex"),
                (ShaderStage::Fragment, "fragment"),
            ] {
                check(&compile(&DRAW, stage, entry, &constants).unwrap());
            }
        }
        for how in (0..256).step_by(4).chain([256, 257]) {
            let constants = [("BLEND", how)];
            check(&compile(&DRAW, ShaderStage::Fragment, "fragment", &constants).unwrap());
        }
        check(&compile(&PRESENT, ShaderStage::Vertex, "vertex", &[]).unwrap());
        check(&compile(&PRESENT, ShaderStage::Fragment, "fragment", &[]).unwrap());
    }
}
