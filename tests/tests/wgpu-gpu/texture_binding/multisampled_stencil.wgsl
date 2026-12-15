@group(0) @binding(0)
var stencil: texture_multisampled_2d<u32>;
@group(0) @binding(1)
var<storage, read_write> samples: array<u32, 4>;

@compute @workgroup_size(1) fn csLoad() {
    for (var i = 0; i < 4; i++) {
        samples[i] = textureLoad(stencil, vec2u(0), i).x;
    }
}
