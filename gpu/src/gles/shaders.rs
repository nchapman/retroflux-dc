//! WGSL to the GLSL that a program needs.
use crate::{
    Result,
    shaders::{Constants, Shader},
};
use naga::{
    ResourceBinding, ShaderStage,
    back::glsl,
    proc::{BoundsCheckPolicies, BoundsCheckPolicy},
};
use retroflux_graphics::gles::glow::{self, HasContext};

/// Where each `(group, binding)` goes, in a numbering of its own for uniform
/// blocks, for storage blocks and for textures.
pub(super) type Places = &'static [((u32, u32), u8)];

struct Source {
    text: String,
    /// What stands for each member of the immediate data, in order.
    uniforms: Vec<String>,
}

/// One entry point, with these constants set.
fn translate(
    shader: &Shader,
    stage: ShaderStage,
    entry: &str,
    constants: Constants<'_>,
    places: Places,
) -> Result<Source> {
    let (module, info) = shader.fix(stage, entry, constants)?;
    let options = glsl::Options {
        // `Clip` makes the driver see coordinates as WGSL does.
        writer_flags: glsl::WriterFlags::empty(),
        binding_map: places
            .iter()
            .map(|&((group, binding), place)| (ResourceBinding { group, binding }, place))
            .collect(),
        ..Default::default()
    };
    let pipeline = glsl::PipelineOptions {
        shader_stage: stage,
        entry_point: entry.into(),
        multiview: None,
    };
    // This writer cannot check indices. The shaders mask, or the scene bounds,
    // whatever the guest picks.
    let policies = BoundsCheckPolicies {
        index: BoundsCheckPolicy::Unchecked,
        buffer: BoundsCheckPolicy::Unchecked,
        image_load: BoundsCheckPolicy::Unchecked,
        binding_array: BoundsCheckPolicy::Unchecked,
    };
    let mut text = String::new();
    let written =
        glsl::Writer::new(&mut text, &module, &info, &options, &pipeline, policies)?.write()?;
    let uniforms = written.immediates_items;
    Ok(Source {
        text,
        uniforms: uniforms.into_iter().map(|item| item.access_path).collect(),
    })
}

/// A program of the entry points `vertex` and `fragment`, with these constants
/// set, and what stands for each member of the latter's immediate data.
pub(super) fn program(
    gl: &glow::Context,
    shader: &Shader,
    constants: Constants<'_>,
    places: Places,
) -> Result<(glow::Program, Vec<Option<glow::UniformLocation>>)> {
    let vertex = translate(shader, ShaderStage::Vertex, "vertex", constants, places)?;
    let fragment = translate(shader, ShaderStage::Fragment, "fragment", constants, places)?;
    let program = combine(
        gl,
        &[
            (glow::VERTEX_SHADER, &vertex.text),
            (glow::FRAGMENT_SHADER, &fragment.text),
        ],
    )?;
    // SAFETY: the context is current and the program linked.
    let place = |name| unsafe { gl.get_uniform_location(program, name) };
    let places = fragment.uniforms.iter().map(|name| place(name)).collect();
    Ok((program, places))
}

/// A program of the entry point `main`.
pub(super) fn compute(
    gl: &glow::Context,
    shader: &Shader,
    places: Places,
) -> Result<glow::Program> {
    let source = translate(shader, ShaderStage::Compute, "main", &[], places)?;
    combine(gl, &[(glow::COMPUTE_SHADER, &source.text)])
}

fn combine(gl: &glow::Context, stages: &[(u32, &str)]) -> Result<glow::Program> {
    // SAFETY: the context is current, and whatever fails is deleted again.
    unsafe {
        let program = gl.create_program()?;
        let linked = link(gl, program, stages);
        if linked.is_err() {
            gl.delete_program(program);
        }
        linked.map(|()| program)
    }
}

/// # Safety
/// The context must be current, and the program one of its own.
unsafe fn link(gl: &glow::Context, program: glow::Program, stages: &[(u32, &str)]) -> Result<()> {
    for (stage, source) in stages {
        // SAFETY: as the caller promises. The program keeps an attached shader
        // for as long as it needs it.
        unsafe {
            let shader = gl.create_shader(*stage)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            let compiled = gl.get_shader_compile_status(shader);
            let log = gl.get_shader_info_log(shader);
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
            if !compiled {
                return Err(format!("the driver cannot compile a shader: {log}").into());
            }
        }
    }
    // SAFETY: as above.
    unsafe {
        gl.link_program(program);
        if gl.get_program_link_status(program) {
            Ok(())
        } else {
            let log = gl.get_program_info_log(program);
            Err(format!("the driver cannot link a shader: {log}").into())
        }
    }
}
