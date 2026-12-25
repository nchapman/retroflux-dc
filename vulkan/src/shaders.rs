//! WGSL to the SPIR-V that a pipeline needs.
use crate::{Result, State};
use naga::{
    Module, ShaderStage,
    back::{pipeline_constants::process_overrides, spv},
    proc::{BoundsCheckPolicies, BoundsCheckPolicy},
    valid::{Capabilities, ModuleInfo, ValidationFlags, Validator},
};
use retroflux_graphics::vulkan::ash::{Device, vk};
use std::sync::LazyLock;

pub(crate) struct Shader(Module, ModuleInfo);

/// The sources are part of the program, so they compile or its tests fail.
fn shader(source: &str) -> Shader {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
    let info = Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
        .validate(&module)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
    Shader(module, info)
}

pub(crate) static DRAW: LazyLock<Shader> = LazyLock::new(|| {
    shader(concat!(
        include_str!("texture.wgsl"),
        include_str!("pvr.wgsl")
    ))
});
pub(crate) static DECODE: LazyLock<Shader> = LazyLock::new(|| {
    shader(concat!(
        include_str!("texture.wgsl"),
        include_str!("decode.wgsl")
    ))
});
pub(crate) static PRESENT: LazyLock<Shader> =
    LazyLock::new(|| shader(include_str!("present.wgsl")));

/// What `pvr.wgsl` leaves open.
pub(crate) fn constants(state: State, decoded: bool) -> [(&'static str, bool); 5] {
    [
        ("REJECTS", state.rejects),
        ("SHADOWED", state.shadowed),
        ("TWO_VOLUME", state.two_volume),
        ("SECONDARY", state.reads_secondary()),
        ("DECODED", decoded),
    ]
}

impl Shader {
    /// One entry point, with these constants set.
    pub fn compile(
        &self,
        stage: ShaderStage,
        entry: &str,
        constants: &[(&str, bool)],
    ) -> Result<Vec<u32>> {
        let constants = constants
            .iter()
            .map(|&(name, on)| (name.to_owned(), f64::from(u8::from(on))))
            .collect();
        let (module, info) = process_overrides(&self.0, &self.1, Some((stage, entry)), &constants)?;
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
}

pub(crate) fn module(device: &Device, code: &[u32]) -> Result<vk::ShaderModule> {
    let info = vk::ShaderModuleCreateInfo::default().code(code);
    // SAFETY: `Shader::compile` made this from a module that was validated.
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

    #[test]
    fn every_shader_compiles_for_every_state() {
        for bits in 0..64u8 {
            let bit = |n: u8| bits >> n & 1 != 0;
            let state = State {
                blend: (bits & 1) << 1,
                depth: 7,
                write: true,
                rejects: bit(1),
                shadowed: bit(2),
                two_volume: bit(3),
            };
            let constants = constants(state, bit(4));
            for (stage, entry) in [
                (ShaderStage::Vertex, "vertex"),
                (ShaderStage::Fragment, "fragment"),
            ] {
                assert!(!DRAW.compile(stage, entry, &constants).unwrap().is_empty());
            }
        }
        DECODE.compile(ShaderStage::Compute, "decode", &[]).unwrap();
        PRESENT.compile(ShaderStage::Vertex, "vertex", &[]).unwrap();
        PRESENT
            .compile(ShaderStage::Fragment, "fragment", &[])
            .unwrap();
    }
}
