#version 430 core
uniform sampler2D _group_0_binding_0_vs;

uniform sampler2DShadow _group_0_binding_1_vs;

uniform sampler2DShadow _group_0_binding_2_vs;


uint width(sampler2DShadow texture_) {
    return uvec2(textureSize(texture_, 0).xy).x;
}

void main() {
    uint _e4 = width(_group_0_binding_2_vs);
    uint size = (uvec2(textureSize(_group_0_binding_1_vs, 0).xy).x + _e4);
    float _e9 = texelFetch(_group_0_binding_0_vs, ivec2(0), 0).x;
    gl_Position = vec4(_e9, float(size), 0.0, 1.0);
    gl_Position.yz = vec2(-gl_Position.y, gl_Position.z * 2.0 - gl_Position.w);
    return;
}

