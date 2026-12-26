#version 430 core
#extension GL_ARB_shader_texture_image_samples : require
uniform sampler2D _group_0_binding_0_fs;

uniform sampler2DArray _group_0_binding_1_fs;

uniform sampler2DMS _group_0_binding_2_fs;

layout(location = 0) out vec4 _fs2p_location0;

float test_textureLoad_depth_2d(ivec2 coords, int level) {
    float _e3 = (uint(level) < uint(textureQueryLevels(_group_0_binding_0_fs)) && all(lessThan(uvec2(coords), uvec2(textureSize(_group_0_binding_0_fs, level)))) ? texelFetch(_group_0_binding_0_fs, coords, level) : vec4(0.0)).x;
    return _e3;
}

float test_textureLoad_depth_2d_u(ivec2 coords_1, uint level_1) {
    float _e3 = (uint(level_1) < uint(textureQueryLevels(_group_0_binding_0_fs)) && all(lessThan(uvec2(coords_1), uvec2(textureSize(_group_0_binding_0_fs, int(level_1))))) ? texelFetch(_group_0_binding_0_fs, coords_1, int(level_1)) : vec4(0.0)).x;
    return _e3;
}

float test_textureLoad_depth_2d_array_u(ivec2 coords_2, uint index, int level_2) {
    float _e4 = (uint(level_2) < uint(textureQueryLevels(_group_0_binding_1_fs)) && all(lessThan(uvec3(ivec3(coords_2, index)), uvec3(textureSize(_group_0_binding_1_fs, level_2)))) ? texelFetch(_group_0_binding_1_fs, ivec3(coords_2, index), level_2) : vec4(0.0)).x;
    return _e4;
}

float test_textureLoad_depth_2d_array_s(ivec2 coords_3, int index_1, int level_3) {
    float _e4 = (uint(level_3) < uint(textureQueryLevels(_group_0_binding_1_fs)) && all(lessThan(uvec3(ivec3(coords_3, index_1)), uvec3(textureSize(_group_0_binding_1_fs, level_3)))) ? texelFetch(_group_0_binding_1_fs, ivec3(coords_3, index_1), level_3) : vec4(0.0)).x;
    return _e4;
}

float test_textureLoad_depth_multisampled_2d(ivec2 coords_4, int _sample) {
    float _e3 = (uint(_sample) < uint(textureSamples(_group_0_binding_2_fs)) && all(lessThan(uvec2(coords_4), uvec2(textureSize(_group_0_binding_2_fs)))) ? texelFetch(_group_0_binding_2_fs, coords_4, _sample) : vec4(0.0)).x;
    return _e3;
}

float test_textureLoad_depth_multisampled_2d_u(ivec2 coords_5, uint _sample_1) {
    float _e3 = (uint(_sample_1) < uint(textureSamples(_group_0_binding_2_fs)) && all(lessThan(uvec2(coords_5), uvec2(textureSize(_group_0_binding_2_fs)))) ? texelFetch(_group_0_binding_2_fs, coords_5, int(_sample_1)) : vec4(0.0)).x;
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

