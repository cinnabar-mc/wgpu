//! Tests of the sampler types that the GLSL backend declares for depth textures.

#![cfg(all(feature = "wgsl-in", glsl_out))]

use alloc::collections::BTreeSet;

use naga::{
    back::{glsl, pipeline_constants::process_overrides},
    proc::BoundsCheckPolicies,
    valid::{Capabilities, ModuleInfo, ValidationFlags, Validator},
    Module, ResourceBinding, ShaderStage,
};

const STAGES: [(ShaderStage, &str); 2] =
    [(ShaderStage::Vertex, "vs"), (ShaderStage::Fragment, "fs")];

/// Returns a module whose entry points evaluate `vertex` and `fragment`.
fn parse(vertex: &str, fragment: &str) -> (Module, ModuleInfo) {
    // The writer keeps unreachable functions, so only declare this one for its caller.
    let load = if vertex == LOAD_IN_FUNCTION {
        "fn load() -> f32 { return textureLoad(depth, vec2(0), 0); }"
    } else {
        ""
    };
    let source = format!(
        "@group(0) @binding(0) var depth: texture_depth_2d;
        @group(0) @binding(1) var compare: sampler_comparison;
        fn width(t: texture_depth_2d) -> u32 {{ return textureDimensions(t).x; }}
        {load}
        @vertex fn vs() -> @builtin(position) vec4<f32> {{ return vec4(f32({vertex})); }}
        @fragment fn fs() -> @location(0) f32 {{ return f32({fragment}); }}"
    );
    let module = naga::front::wgsl::parse_str(&source).expect("module should parse");
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .expect("module should validate");
    (module, info)
}

fn write(
    module: &Module,
    info: &ModuleInfo,
    (shader_stage, entry_point): (ShaderStage, &str),
    depth_loads: &BTreeSet<ResourceBinding>,
) -> Result<String, glsl::Error> {
    let options = glsl::Options::default();
    let pipeline_options = glsl::PipelineOptions {
        shader_stage,
        entry_point: entry_point.to_string(),
        multiview: None,
        depth_loads: depth_loads.clone(),
    };
    let mut output = String::new();
    glsl::Writer::new(
        &mut output,
        module,
        info,
        &options,
        &pipeline_options,
        BoundsCheckPolicies::default(),
    )?
    .write()?;
    Ok(output)
}

/// Writes both stages of a pipeline from modules reduced to one entry point, as wgpu-hal does.
fn write_pipeline(vertex: &str, fragment: &str) -> Result<[String; 2], glsl::Error> {
    let (module, info) = parse(vertex, fragment);
    let stages = STAGES.map(|stage| {
        process_overrides(&module, &info, Some(stage), &Default::default())
            .expect("module has no overrides")
    });
    let depth_loads = stages
        .iter()
        .flat_map(|(module, info)| glsl::depth_loads(module, info, 0))
        .collect();
    let [vertex, fragment] = [0, 1].map(|index| {
        let (ref module, ref info) = stages[index];
        write(module, info, STAGES[index], &depth_loads)
    });
    Ok([vertex?, fragment?])
}

const LOAD: &str = "textureLoad(depth, vec2(0), 0)";
const LOAD_IN_FUNCTION: &str = "load()";
const QUERY: &str = "textureDimensions(depth).x";
const QUERY_IN_FUNCTION: &str = "width(depth)";
const COMPARE: &str = "textureSampleCompareLevel(depth, compare, vec2(0.0), 0.5)";

/// GL rejects draws whose stages declare different sampler types for one texture unit.
#[test]
fn stages_declare_the_same_type() {
    for (sampler, uses) in [
        (
            "sampler2D",
            &[
                (LOAD, LOAD),
                (LOAD, QUERY),
                (QUERY, LOAD),
                (LOAD_IN_FUNCTION, QUERY),
            ][..],
        ),
        (
            "sampler2DShadow",
            &[
                (QUERY, COMPARE),
                (COMPARE, QUERY),
                (QUERY_IN_FUNCTION, COMPARE),
                (QUERY, QUERY_IN_FUNCTION),
            ],
        ),
    ] {
        for &(vertex, fragment) in uses {
            let stages = write_pipeline(vertex, fragment).unwrap();
            for (glsl, stage) in stages.iter().zip(["vs", "fs"]) {
                let declaration = format!("uniform highp {sampler} _group_0_binding_0_{stage};");
                assert!(
                    glsl.contains(&declaration),
                    "{vertex} with {fragment} should declare `{declaration}`:\n{glsl}"
                );
            }
        }
    }
}

#[test]
fn pipelines_cannot_mix_loads_with_shadow_uses() {
    for shadow_use in [COMPARE, QUERY_IN_FUNCTION] {
        write_pipeline(LOAD, shadow_use).expect_err(shadow_use);
        write_pipeline(shadow_use, LOAD).expect_err(shadow_use);
    }
}

#[test]
fn unrelated_entry_points_do_not_affect_the_type() {
    for shadow_use in [COMPARE, QUERY_IN_FUNCTION] {
        let (module, info) = parse(LOAD, shadow_use);
        for stage in STAGES {
            write(&module, &info, stage, &BTreeSet::new()).expect(shadow_use);
        }
    }
}
