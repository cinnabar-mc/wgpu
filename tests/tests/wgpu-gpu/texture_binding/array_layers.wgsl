@group(0) @binding(0)
var layers: texture_2d_array<SCALAR>;
@group(0) @binding(1)
var<storage, read_write> texels: array<u32>;

@compute @workgroup_size(1) fn csLoad(@builtin(global_invocation_id) id: vec3u) {
    texels[id.x] = u32(textureLoad(layers, vec2u(0), id.x, 0).x);
}
