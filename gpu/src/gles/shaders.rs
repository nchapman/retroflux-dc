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

/// What the writer calls the color that a fragment shader returns, and how the
/// shaders read the secondary buffer.
const COLOR: &str = "layout(location = 0) out vec4 _fs2p_location0;";
const READ: &str = "texelFetch(_group_1_binding_0_fs, ivec2(uvec2(in_.pos.xy)), 0)";

/// How a program uses a secondary buffer that is attached as the second color,
/// in one way at most. WGSL has no words for this.
#[derive(Clone, Copy, Default)]
pub(super) struct InPlace {
    pub reads: bool,
    pub writes: bool,
}

impl InPlace {
    fn apply(self, text: &str) -> Result<String> {
        if !self.reads && !self.writes {
            return Ok(text.into());
        }
        if !text.contains(COLOR) || self.reads && !text.contains(READ) {
            return Err("the shader writer has other names than expected".into());
        }
        let color = if self.writes {
            &COLOR.replace("= 0", "= 1")
        } else {
            COLOR
        };
        if !self.reads {
            return Ok(text.replace(COLOR, color));
        }
        let both = format!("{color}\nlayout(location = 1) inout vec4 secondary;");
        let text = text.replace(COLOR, &both).replace(READ, "secondary");
        // Extensions go right after the version.
        let extension = "\n#extension GL_EXT_shader_framebuffer_fetch : require\n";
        Ok(text.replacen('\n', extension, 1))
    }
}

/// A program of `vertex` and the entry point `fragment`, with these constants
/// set, and what stands for each member of the latter's immediate data.
pub(super) fn program(
    gl: &glow::Context,
    vertex: glow::Shader,
    shader: &Shader,
    (constants, in_place): (Constants<'_>, InPlace),
    places: Places,
) -> Result<(glow::Program, Vec<Option<glow::UniformLocation>>)> {
    let source = translate(shader, ShaderStage::Fragment, "fragment", constants, places)?;
    let fragment = compile(gl, glow::FRAGMENT_SHADER, &in_place.apply(&source.text)?)?;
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
