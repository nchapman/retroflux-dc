//! The shaders, in the WGSL that every kind of device gets them from.
use crate::{Result, State};
use naga::{
    Module, ShaderStage,
    back::pipeline_constants::process_overrides,
    valid::{Capabilities, ModuleInfo, ValidationFlags, Validator},
};
use std::{borrow::Cow, sync::LazyLock};

/// Values for some of a shader's `override`s.
pub(crate) type Constants<'a> = &'a [(&'a str, u32)];

pub(crate) struct Shader(Module, ModuleInfo);

/// The sources are part of the program, so they compile or its tests fail.
pub(crate) fn shader(source: &str) -> Shader {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
    let info = Validator::new(ValidationFlags::all(), Capabilities::IMMEDIATES)
        .validate(&module)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
    Shader(module, info)
}

pub(crate) static DRAW: LazyLock<Shader> = LazyLock::new(|| {
    shader(concat!(
        include_str!("common.wgsl"),
        include_str!("texture.wgsl"),
        include_str!("pvr.wgsl")
    ))
});
/// Has the device filter textures.
pub(crate) static TEXTURED: LazyLock<Shader> = LazyLock::new(|| {
    shader(concat!(
        include_str!("common.wgsl"),
        include_str!("gles/draw.wgsl")
    ))
});
pub(crate) static ROWS: LazyLock<Shader> = LazyLock::new(|| shader(include_str!("gles/rows.wgsl")));
pub(crate) static DECODE: LazyLock<Shader> = LazyLock::new(|| {
    shader(concat!(
        include_str!("texture.wgsl"),
        include_str!("decode.wgsl")
    ))
});
pub(crate) static PRESENT: LazyLock<Shader> =
    LazyLock::new(|| shader(include_str!("present.wgsl")));

/// What `pvr.wgsl` leaves open.
pub(crate) fn constants(state: State, decoded: bool) -> [(&'static str, u32); 5] {
    [
        ("REJECTS", state.rejects),
        ("SHADOWED", state.shadowed),
        ("TWO_VOLUME", state.two_volume),
        ("SECONDARY", state.reads_secondary()),
        ("DECODED", decoded),
    ]
    .map(|(name, on)| (name, u32::from(on)))
}

impl Shader {
    /// For one entry point, with these constants set.
    pub fn fix(
        &self,
        stage: ShaderStage,
        entry: &str,
        constants: Constants<'_>,
    ) -> Result<(Cow<'_, Module>, Cow<'_, ModuleInfo>)> {
        let constants = constants
            .iter()
            .map(|&(name, on)| (name.to_owned(), f64::from(on)))
            .collect();
        Ok(process_overrides(
            &self.0,
            &self.1,
            Some((stage, entry)),
            &constants,
        )?)
    }
}

/// Every set of constants that a draw can have.
#[cfg(test)]
pub(crate) fn every_state() -> impl Iterator<Item = [(&'static str, u32); 5]> {
    (0..32u8).map(|bits| {
        let bit = |n: u8| bits >> n & 1 != 0;
        let state = State {
            blend: (bits & 1) << 1,
            depth: 7,
            write: true,
            rejects: bit(1),
            shadowed: bit(2),
            two_volume: bit(3),
            mark: None,
        };
        constants(state, bit(4))
    })
}
