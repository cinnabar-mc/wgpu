//! Tests of modules that the GLSL backend cannot express.

use naga::{
    back::glsl,
    proc::BoundsCheckPolicies,
    valid::{Capabilities, ValidationFlags, Validator},
    ShaderStage,
};

fn write_vertex(source: &str) -> Result<String, glsl::Error> {
    let module = naga::front::wgsl::parse_str(source).expect("module should parse");
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("module should validate");
    let options = glsl::Options::default();
    let pipeline_options = glsl::PipelineOptions {
        shader_stage: ShaderStage::Vertex,
        entry_point: "vs".to_string(),
        multiview: None,
    };
    let mut output = String::new();
    glsl::Writer::new(
        &mut output,
        &module,
        &info,
        &options,
        &pipeline_options,
        BoundsCheckPolicies::default(),
    )?
    .write()?;
    Ok(output)
}

/// A loaded depth texture needs a non-shadow type, which would not match the shadow type that
/// comparison sampling in another stage or a function parameter declares for it.
#[test]
fn depth_loads_cannot_share_a_texture_with_shadow_uses() {
    let vertex = "
        @vertex fn vs() -> @builtin(position) vec4<f32> {
            return vec4(textureLoad(depth, vec2(0), 0));
        }";
    write_vertex(&format!(
        "@group(0) @binding(0) var depth: texture_depth_2d; {vertex}"
    ))
    .expect("a depth texture that is only loaded should be supported");
    for shadow_use in [
        "@group(0) @binding(1) var compare: sampler_comparison;
        @fragment fn fs() -> @location(0) f32 {
            return textureSampleCompare(depth, compare, vec2(0.0), 0.5);
        }",
        "fn width(t: texture_depth_2d) -> u32 { return textureDimensions(t).x; }
        @fragment fn fs() -> @location(0) f32 {
            return f32(width(depth));
        }",
    ] {
        let source =
            format!("@group(0) @binding(0) var depth: texture_depth_2d; {shadow_use} {vertex}");
        write_vertex(&source).expect_err(shadow_use);
    }
}
