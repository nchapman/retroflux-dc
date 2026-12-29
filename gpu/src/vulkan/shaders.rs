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
        vk::ShaderStageFlags::FRAGMENT => c"fragment",
        _ => c"decode",
    };
    vk::PipelineShaderStageCreateInfo::default()
        .stage(stage)
        .module(module)
        .name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaders::{DECODE, DRAW, PRESENT, every_state};

    #[test]
    fn every_shader_compiles_for_every_state() {
        for constants in every_state() {
            for (stage, entry) in [
                (ShaderStage::Vertex, "vertex"),
                (ShaderStage::Fragment, "fragment"),
            ] {
                let code = compile(&DRAW, stage, entry, &constants).unwrap();
                assert!(!code.is_empty());
            }
        }
        compile(&DECODE, ShaderStage::Compute, "decode", &[]).unwrap();
        compile(&PRESENT, ShaderStage::Vertex, "vertex", &[]).unwrap();
        compile(&PRESENT, ShaderStage::Fragment, "fragment", &[]).unwrap();
    }
}
