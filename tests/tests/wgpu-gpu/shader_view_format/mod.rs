use wgpu::{util::DeviceExt, DownlevelFlags, Limits, TextureFormat};
use wgpu_test::{
    apply, gpu_test, FailureCase, GpuTestConfiguration, TestParameters, TestingContext,
};

pub fn all_tests(vec: &mut Vec<wgpu_test::GpuTestInitializer>) {
    vec.push(REINTERPRET_SRGB);
    vec.push(DEPTH_QUERIES);
    vec.push(DEPTH_FETCH_FILTERS);
    vec.push(DEPTH_STAGE_TYPES);
}

#[apply(gpu_test!)]
static REINTERPRET_SRGB: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .downlevel_flags(DownlevelFlags::VIEW_FORMATS)
            .limits(Limits::downlevel_defaults()),
    )
    .run_async(|ctx| async move {
        let unorm_data: [[u8; 4]; 4] = [
            [180, 0, 0, 255],
            [0, 84, 0, 127],
            [0, 0, 62, 100],
            [62, 180, 84, 90],
        ];
        let srgb_data: [[u8; 4]; 4] = [
            [116, 0, 0, 255],
            [0, 23, 0, 127],
            [0, 0, 12, 100],
            [12, 116, 23, 90],
        ];

        let shader = ctx
            .device
            .create_shader_module(wgpu::include_wgsl!("view_format.wgsl"));

        for sample_count in [1, 4] {
            // Reinterpret Rgba8Unorm as Rgba8UnormSrgb
            reinterpret(
                &ctx,
                &shader,
                sample_count,
                TextureFormat::Rgba8Unorm,
                TextureFormat::Rgba8UnormSrgb,
                &unorm_data,
                &srgb_data,
            )
            .await;

            // Reinterpret Rgba8UnormSrgb back to Rgba8Unorm
            reinterpret(
                &ctx,
                &shader,
                sample_count,
                TextureFormat::Rgba8UnormSrgb,
                TextureFormat::Rgba8Unorm,
                &srgb_data,
                &unorm_data,
            )
            .await;
        }
    });

async fn reinterpret(
    ctx: &TestingContext,
    shader: &wgpu::ShaderModule,
    sample_count: u32,
    src_format: wgpu::TextureFormat,
    reinterpret_to: wgpu::TextureFormat,
    src_data: &[[u8; 4]],
    expect_data: &[[u8; 4]],
) {
    let size = wgpu::Extent3d {
        width: 2,
        height: 2,
        depth_or_array_layers: 1,
    };

    let layers: Vec<[u8; 4]> = core::iter::repeat_n([0; 4], 16 + 4 + 16)
        .chain(src_data.iter().copied())
        .collect();
    let tex = ctx.device.create_texture_with_data(
        &ctx.queue,
        &wgpu::TextureDescriptor {
            label: None,
            dimension: wgpu::TextureDimension::D2,
            size: wgpu::Extent3d {
                width: size.width * 2,
                height: size.height * 2,
                depth_or_array_layers: 2,
            },
            format: src_format,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            mip_level_count: 2,
            sample_count: 1,
            view_formats: &[reinterpret_to],
            texture_binding_view_dimension: None,
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        bytemuck::cast_slice(&layers),
    );
    let tv = tex.create_view(&wgpu::TextureViewDescriptor {
        format: Some(reinterpret_to),
        dimension: Some(wgpu::TextureViewDimension::D2),
        base_mip_level: 1,
        mip_level_count: Some(1),
        base_array_layer: 1,
        array_layer_count: Some(1),
        ..Default::default()
    });
    let pipeline = ctx
        .device
        .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("reinterpret pipeline"),
            layout: None,
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),

                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(src_format.into())],
            }),
            primitive: wgpu::PrimitiveState {
                front_face: wgpu::FrontFace::Cw,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: sample_count,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        });
    let bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&tv),
        }],
        label: None,
    });

    let target_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: src_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let msaa_view = (sample_count > 1).then(|| {
        ctx.device
            .create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: reinterpret_to,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[src_format],
                texture_binding_view_dimension: None,
            })
            .create_view(&wgpu::TextureViewDescriptor {
                format: Some(src_format),
                ..Default::default()
            })
    });
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: None,
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            ops: wgpu::Operations::default(),
            resolve_target: msaa_view.as_ref().map(|_| &target_view),
            view: msaa_view.as_ref().unwrap_or(&target_view),
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    rpass.set_pipeline(&pipeline);
    rpass.set_bind_group(0, &bind_group, &[]);
    rpass.draw(0..3, 0..1);
    drop(rpass);
    ctx.queue.submit(Some(encoder.finish()));

    let read_buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as u64 * 2,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &read_buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                rows_per_image: None,
            },
        },
        size,
    );
    ctx.queue.submit(Some(encoder.finish()));

    let slice = read_buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| ());
    ctx.async_poll(wgpu::PollType::wait_indefinitely())
        .await
        .unwrap();

    let data: Vec<u8> = slice.get_mapped_range().unwrap().to_vec();
    let tolerance_data: [[u8; 4]; 4] = [[1, 0, 0, 0], [0, 1, 0, 0], [0, 0, 1, 0], [1, 1, 1, 0]];

    for h in 0..size.height {
        let offset = h * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        for w in 0..size.width {
            let expect = expect_data[(h * size.width + w) as usize];
            let tolerance = tolerance_data[(h * size.width + w) as usize];
            let index = (w * 4 + offset) as usize;
            if expect[0].abs_diff(data[index]) > tolerance[0]
                || expect[1].abs_diff(data[index + 1]) > tolerance[1]
                || expect[2].abs_diff(data[index + 2]) > tolerance[2]
                || expect[3].abs_diff(data[index + 3]) > tolerance[3]
            {
                panic!(
                    "Reinterpret {:?} as {:?} mismatch! expect {:?} get [{}, {}, {}, {}]",
                    src_format,
                    reinterpret_to,
                    expect,
                    data[index],
                    data[index + 1],
                    data[index + 2],
                    data[index + 3]
                )
            }
        }
    }
}

#[apply(gpu_test!)]
static DEPTH_QUERIES: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .test_features_limits()
            .downlevel_flags(DownlevelFlags::VIEW_FORMATS),
    )
    .run_async(|ctx| async move {
        let module = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(
                    r#"
                @group(0) @binding(0) var single: texture_depth_2d;
                @group(0) @binding(1) var multi: texture_depth_multisampled_2d;
                @group(0) @binding(2) var<storage, read_write> result: vec4<u32>;
                @compute @workgroup_size(1)
                fn main() {
                    result = vec4(textureNumLevels(single), textureNumSamples(multi),
                        bitcast<u32>(textureLoad(single, vec2i(0), 0)),
                        bitcast<u32>(textureLoad(multi, vec2i(0), 0)));
                }
            "#
                    .into(),
                ),
            });
        let pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: None,
                layout: None,
                module: &module,
                entry_point: None,
                compilation_options: Default::default(),
                cache: None,
            });
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        let mut view = |sample_count, mip_level_count| {
            let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                mip_level_count,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let attachment = texture.create_view(&wgpu::TextureViewDescriptor {
                mip_level_count: Some(1),
                ..Default::default()
            });
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &attachment,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.5),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            texture.create_view(&Default::default())
        };
        let multi = view(4, 1);
        let output = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let read = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 32,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let views = [view(1, 3), view(1, 1)];
        for (offset, single) in [(0, &views[0]), (16, &views[1])] {
            let group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(single),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&multi),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: output.as_entire_binding(),
                    },
                ],
            });
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
            drop(pass);
            encoder.copy_buffer_to_buffer(&output, 0, &read, offset, 16);
        }
        ctx.queue.submit([encoder.finish()]);
        let slice = read.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| ());
        ctx.async_poll(wgpu::PollType::wait_indefinitely())
            .await
            .unwrap();
        let half = 0.5f32.to_bits();
        assert_eq!(
            bytemuck::cast_slice::<u8, u32>(&slice.get_mapped_range().unwrap()),
            &[3, 4, half, half, 1, 4, half, half]
        );
    });

/// GLES treats a depth texture fetched without a sampler as incomplete unless the
/// texture's own filters are nearest, so fetches would read zero. Fetches above the base level
/// are undefined unless the minification filter also selects mip levels.
#[apply(gpu_test!)]
static DEPTH_FETCH_FILTERS: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().skip(FailureCase::backend(!wgpu::Backends::GL)))
    .run_sync(|ctx| {
        use glow::HasContext as _;
        use wgpu::hal::gles;

        let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let gles::TextureInner::Texture { raw, target } =
            unsafe { texture.as_hal::<gles::Api>() }.unwrap().inner
        else {
            unreachable!("sampled depth textures use GL texture storage");
        };
        let device = unsafe { ctx.device.as_hal::<gles::Api>() }.unwrap();
        let gl = device.context().lock();
        let filters = unsafe {
            gl.bind_texture(target, Some(raw));
            let filters = [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER]
                .map(|parameter| gl.get_tex_parameter_i32(target, parameter) as u32);
            gl.bind_texture(target, None);
            filters
        };
        assert_eq!(filters, [glow::NEAREST_MIPMAP_NEAREST, glow::NEAREST]);
    });

/// GL cannot bind one depth texture to a fetching and a comparing stage, so creating such a
/// pipeline has to fail instead of every draw with it.
#[apply(gpu_test!)]
static DEPTH_STAGE_TYPES: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .downlevel_flags(DownlevelFlags::COMPARISON_SAMPLERS)
            .skip(FailureCase::backend(!wgpu::Backends::GL)),
    )
    .run_async(|ctx| async move {
        let module = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(
                    "
                @group(0) @binding(0) var depth: texture_depth_2d;
                @group(0) @binding(1) var compare: sampler_comparison;
                @vertex fn vs_load() -> @builtin(position) vec4f {
                    return vec4(textureLoad(depth, vec2(0), 0));
                }
                @vertex fn vs_query() -> @builtin(position) vec4f {
                    return vec4(f32(textureDimensions(depth).x));
                }
                @fragment fn fs_query() -> @location(0) vec4f {
                    return vec4(f32(textureDimensions(depth).x));
                }
                @fragment fn fs_compare() -> @location(0) vec4f {
                    return vec4(textureSampleCompare(depth, compare, vec2(0.0), 0.5));
                }
            "
                    .into(),
                ),
            });
        for (vertex, fragment, supported) in [
            ("vs_load", "fs_query", true),
            ("vs_query", "fs_compare", true),
            ("vs_load", "fs_compare", false),
        ] {
            let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Internal);
            let _pipeline = ctx
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some(vertex),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some(fragment),
                        compilation_options: Default::default(),
                        targets: &[Some(TextureFormat::Rgba8Unorm.into())],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
            let error = scope.pop().await;
            assert_eq!(error.is_none(), supported, "{vertex} {fragment}: {error:?}");
        }
    });
