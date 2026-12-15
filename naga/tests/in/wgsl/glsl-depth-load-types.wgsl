// Every stage declares a depth texture with the same GLSL type.

@group(0) @binding(0)
var loaded: texture_depth_2d;

@group(0) @binding(1)
var compared: texture_depth_2d;

@group(0) @binding(2)
var queried: texture_depth_2d;

@group(0) @binding(3)
var comparison: sampler_comparison;

fn width(texture: texture_depth_2d) -> u32 {
   return textureDimensions(texture).x;
}

@vertex
fn vertex_shader() -> @builtin(position) vec4<f32> {
    let size = textureDimensions(compared).x + width(queried);
    return vec4<f32>(textureLoad(loaded, vec2<i32>(), 0), f32(size), 0.0, 1.0);
}

@fragment
fn fragment_shader() -> @location(0) vec4<f32> {
    let depth = textureSampleCompare(compared, comparison, vec2<f32>(), 0.5);
    return vec4<f32>(depth, f32(textureDimensions(loaded).x), 0.0, 1.0);
}
