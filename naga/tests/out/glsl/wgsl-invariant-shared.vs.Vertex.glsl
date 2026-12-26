#version 320 es

precision highp float;
precision highp int;

struct VertexOutput {
    vec4 position;
};
invariant gl_Position;

void main() {
    VertexOutput _tmp_return = VertexOutput(vec4(0.0, 0.0, 0.0, 1.0));
    gl_Position = _tmp_return.position;
    return;
}

