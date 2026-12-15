#version 430 core
uniform sampler2D _group_0_binding_0_fs;

uniform sampler2DShadow _group_0_binding_1_fs;

layout(location = 0) out vec4 _fs2p_location0;

uint width(sampler2DShadow texture_) {
    return uvec2(textureSize(texture_, 0).xy).x;
}

void main() {
    float depth = texture(_group_0_binding_1_fs, vec3(vec2(0.0), 0.5));
    _fs2p_location0 = vec4(depth, float(uvec2(textureSize(_group_0_binding_0_fs, 0).xy).x), 0.0, 1.0);
    return;
}

