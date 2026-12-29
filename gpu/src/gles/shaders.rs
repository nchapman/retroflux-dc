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

/// The entry point `vertex`, which does not depend on any constant, so that
/// all programs of a shader can share it.
pub(super) fn vertex(gl: &glow::Context, shader: &Shader, places: Places) -> Result<glow::Shader> {
    let source = translate(shader, ShaderStage::Vertex, "vertex", &[], places)?;
    compile(gl, glow::VERTEX_SHADER, &source.text)
}

/// A program of `vertex` and the entry point `fragment`, with these constants
/// set, and what stands for each member of the latter's immediate data.
pub(super) fn program(
    gl: &glow::Context,
    vertex: glow::Shader,
    shader: &Shader,
    constants: Constants<'_>,
    places: Places,
) -> Result<(glow::Program, Vec<Option<glow::UniformLocation>>)> {
    let source = translate(shader, ShaderStage::Fragment, "fragment", constants, places)?;
    let fragment = compile(gl, glow::FRAGMENT_SHADER, &source.text)?;
    let program = link(gl, &[vertex, fragment]);
    // SAFETY: the context is current. A program keeps what it needs of it.
    unsafe { gl.delete_shader(fragment) };
    let program = program?;
    // SAFETY: the context is current and the program linked.
    let place = |name| unsafe { gl.get_uniform_location(program, name) };
    let places = source.uniforms.iter().map(|name| place(name)).collect();
    Ok((program, places))
}

/// A program of the entry point `main`.
pub(super) fn compute(
    gl: &glow::Context,
    shader: &Shader,
    places: Places,
) -> Result<glow::Program> {
    let source = translate(shader, ShaderStage::Compute, "main", &[], places)?;
    let shader = compile(gl, glow::COMPUTE_SHADER, &source.text)?;
    let program = link(gl, &[shader]);
    // SAFETY: as in `program`.
    unsafe { gl.delete_shader(shader) };
    program
}

fn compile(gl: &glow::Context, stage: u32, source: &str) -> Result<glow::Shader> {
    // SAFETY: the context is current, and what fails is deleted again.
    unsafe {
        let shader = gl.create_shader(stage)?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if gl.get_shader_compile_status(shader) {
            return Ok(shader);
        }
        let log = gl.get_shader_info_log(shader);
        gl.delete_shader(shader);
        Err(format!("the driver cannot compile a shader: {log}").into())
    }
}

fn link(gl: &glow::Context, shaders: &[glow::Shader]) -> Result<glow::Program> {
    // SAFETY: as above, and the shaders are of this context.
    unsafe {
        let program = gl.create_program()?;
        for &shader in shaders {
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        let linked = gl.get_program_link_status(program);
        for &shader in shaders {
            gl.detach_shader(program, shader);
        }
        if linked {
            return Ok(program);
        }
        let log = gl.get_program_info_log(program);
        gl.delete_program(program);
        Err(format!("the driver cannot link a shader: {log}").into())
    }
}
