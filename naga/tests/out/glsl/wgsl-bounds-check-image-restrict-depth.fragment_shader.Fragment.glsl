#version 430 core
#extension GL_ARB_shader_texture_image_samples : require
uniform sampler2D _group_0_binding_0_fs;

uniform sampler2DArray _group_0_binding_1_fs;

uniform sampler2DMS _group_0_binding_2_fs;

layout(location = 0) out vec4 _fs2p_location0;

float test_textureLoad_depth_2d(ivec2 coords, int level) {
    int _e3_clamped_lod = clamp(level, 0, textureQueryLevels(_group_0_binding_0_fs) - 1);
    float _e3 = texelFetch(_group_0_binding_0_fs, clamp(coords, ivec2(0), textureSize(_group_0_binding_0_fs, _e3_clamped_lod) - ivec2(1)), _e3_clamped_lod).x;
    return _e3;
}

float test_textureLoad_depth_2d_u(ivec2 coords_1, uint level_1) {
    int _e3_clamped_lod = clamp(int(level_1), 0, textureQueryLevels(_group_0_binding_0_fs) - 1);
    float _e3 = texelFetch(_group_0_binding_0_fs, clamp(coords_1, ivec2(0), textureSize(_group_0_binding_0_fs, _e3_clamped_lod) - ivec2(1)), _e3_clamped_lod).x;
    return _e3;
}

float test_textureLoad_depth_2d_array_u(ivec2 coords_2, uint index, int level_2) {
    int _e4_clamped_lod = clamp(level_2, 0, textureQueryLevels(_group_0_binding_1_fs) - 1);
    float _e4 = texelFetch(_group_0_binding_1_fs, clamp(ivec3(coords_2, index), ivec3(0), textureSize(_group_0_binding_1_fs, _e4_clamped_lod) - ivec3(1)), _e4_clamped_lod).x;
    return _e4;
}

float test_textureLoad_depth_2d_array_s(ivec2 coords_3, int index_1, int level_3) {
    int _e4_clamped_lod = clamp(level_3, 0, textureQueryLevels(_group_0_binding_1_fs) - 1);
    float _e4 = texelFetch(_group_0_binding_1_fs, clamp(ivec3(coords_3, index_1), ivec3(0), textureSize(_group_0_binding_1_fs, _e4_clamped_lod) - ivec3(1)), _e4_clamped_lod).x;
    return _e4;
}

float test_textureLoad_depth_multisampled_2d(ivec2 coords_4, int _sample) {
    float _e3 = texelFetch(_group_0_binding_2_fs, clamp(coords_4, ivec2(0), textureSize(_group_0_binding_2_fs) - ivec2(1)), clamp(_sample, 0, textureSamples(_group_0_binding_2_fs) - 1)
).x;
    return _e3;
}

float test_textureLoad_depth_multisampled_2d_u(ivec2 coords_5, uint _sample_1) {
    float _e3 = texelFetch(_group_0_binding_2_fs, clamp(coords_5, ivec2(0), textureSize(_group_0_binding_2_fs) - ivec2(1)), clamp(int(_sample_1), 0, textureSamples(_group_0_binding_2_fs) - 1)
).x;
    return _e3;
}

void main() {
    float _e2 = test_textureLoad_depth_2d(ivec2(0), 0);
    float _e5 = test_textureLoad_depth_2d_u(ivec2(0), 0u);
    float _e9 = test_textureLoad_depth_2d_array_u(ivec2(0), 0u, 0);
    float _e13 = test_textureLoad_depth_2d_array_s(ivec2(0), 0, 0);
    float _e16 = test_textureLoad_depth_multisampled_2d(ivec2(0), 0);
    float _e19 = test_textureLoad_depth_multisampled_2d_u(ivec2(0), 0u);
    _fs2p_location0 = vec4(0.0, 0.0, 0.0, 0.0);
    return;
}

