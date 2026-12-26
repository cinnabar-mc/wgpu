struct VertexOutput {
    @builtin(position) @invariant position: vec4f,
}

@vertex
fn vs() -> VertexOutput {
    return VertexOutput(vec4f(0.0, 0.0, 0.0, 1.0));
}

@fragment
fn fs(input: VertexOutput) -> @location(0) vec4f {
    return input.position;
}
