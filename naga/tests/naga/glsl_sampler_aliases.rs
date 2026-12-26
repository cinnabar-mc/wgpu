//! Tests of textures that the GLSL backend combines with more than one sampler.

#![cfg(all(feature = "wgsl-in", glsl_out))]

use naga::{
    back::glsl,
    proc::BoundsCheckPolicies,
    valid::{Capabilities, ValidationFlags, Validator},
    ShaderStage,
};

/// Writes a fragment shader that samples `texture` directly with two samplers, then evaluates `color`.
fn write(color: &str) -> Result<(String, glsl::ReflectionInfo), glsl::Error> {
    write_with("", color)
}

/// Like [`write`], with additional `functions` in the module.
fn write_with(functions: &str, color: &str) -> Result<(String, glsl::ReflectionInfo), glsl::Error> {
    let source = format!(
        "@group(0) @binding(0) var texture: texture_2d<f32>;
        @group(0) @binding(1) var other: texture_2d<f32>;
        @group(0) @binding(2) var nearest: sampler;
        @group(0) @binding(3) var linear: sampler;
        fn both(t: texture_2d<f32>, s: sampler) -> vec4f {{ return textureSample(t, s, vec2f()); }}
        fn nested(t: texture_2d<f32>, s: sampler) -> vec4f {{ return both(t, s); }}
        fn only_texture(t: texture_2d<f32>) -> vec4f {{ return textureSample(t, linear, vec2f()); }}
        fn only_sampler(s: sampler) -> vec4f {{ return textureSample(other, s, vec2f()); }}
        fn texture_with(s: sampler) -> vec4f {{ return textureSample(texture, s, vec2f()); }}
        {functions}
        @fragment fn fs() -> @location(0) vec4f {{
            return textureSample(texture, nearest, vec2f())
                + textureSample(texture, linear, vec2f())
                + {color};
        }}"
    );
    let module = naga::front::wgsl::parse_str(&source).expect("module should parse");
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("module should validate");
    let options = glsl::Options {
        writer_flags: glsl::WriterFlags::SAMPLER_ALIASES,
        ..Default::default()
    };
    let pipeline_options = glsl::PipelineOptions {
        shader_stage: ShaderStage::Fragment,
        entry_point: "fs".to_string(),
        multiview: None,
        depth_loads: Default::default(),
    };
    let mut output = String::new();
    let reflection = glsl::Writer::new(
        &mut output,
        &module,
        &info,
        &options,
        &pipeline_options,
        BoundsCheckPolicies::default(),
    )?
    .write()?;
    Ok((output, reflection))
}

#[test]
fn helpers_can_sample_textures_without_aliases() {
    for call in [
        "both(other, linear)",
        "nested(other, linear)",
        "only_texture(other)",
        "only_sampler(linear)",
    ] {
        let (glsl, reflection) = write(call).expect(call);
        assert_eq!(reflection.texture_mapping.len(), 3, "{call}:\n{glsl}");
    }
}

#[test]
fn helpers_cannot_receive_every_sampler_of_an_aliased_texture() {
    for calls in [
        "both(texture, nearest) + both(texture, linear)",
        "nested(texture, nearest) + nested(texture, linear)",
        "texture_with(nearest) + texture_with(linear)",
    ] {
        assert!(
            matches!(write(calls), Err(glsl::Error::ImageMultipleSamplers)),
            "{calls}"
        );
    }
}

#[test]
fn helpers_can_receive_either_sampler_of_an_aliased_texture() {
    for (sampler, index) in [("nearest", 2), ("linear", 3)] {
        let call = format!("both(texture, {sampler})");
        let (glsl, reflection) = write(&call).expect(&call);
        let (name, _) = reflection
            .texture_mapping
            .iter()
            .find(|(_, mapping)| {
                mapping.texture.index() == 0 && mapping.sampler.is_some_and(|s| s.index() == index)
            })
            .expect("the pair should be mapped");
        assert!(glsl.contains(&format!("both({name})")), "{call}:\n{glsl}");
    }
    for call in ["texture_with(nearest)", "texture_with(linear)"] {
        write(call).expect(call);
    }
}

#[test]
fn functions_the_entry_point_never_calls_cannot_fail() {
    let unused = "fn unused() -> vec4f {
        return both(texture, nearest) + both(texture, linear);
    }";
    write_with(unused, "vec4f()").expect("an unused function should not fail");
}
