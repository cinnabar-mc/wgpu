#version 320 es

precision highp float;
precision highp int;

struct VertexOutput {
    vec4 position;
};
layout(location = 0) out vec4 _fs2p_location0;

void main() {
    VertexOutput input_ = VertexOutput(gl_FragCoord);
    _fs2p_location0 = input_.position;
    return;
}

