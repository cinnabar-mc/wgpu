use wgpu::*;
use wgpu_test::{gpu_test, FailureCase, GpuTestConfiguration, GpuTestInitializer, TestParameters};

pub fn all_tests(vec: &mut Vec<GpuTestInitializer>) {
    vec.extend([
        STENCIL_ONLY_VIEW_CREATION,
        DEPTH_ONLY_VIEW_CREATION,
        SHARED_USAGE_VIEW_CREATION,
        ETC2_VIEW_FORMATS,
        ASTC_VIEW_FORMATS,
    ]);
}

#[gpu_test]
static STENCIL_ONLY_VIEW_CREATION: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .skip(FailureCase::webgl2()) // WebGL doesn't have stencil only views
            .limits(wgpu::Limits::downlevel_defaults())
            .enable_noop(),
    )
    .run_async(|ctx| async move {
        for format in [TextureFormat::Stencil8, TextureFormat::Depth24PlusStencil8] {
            let texture = ctx.device.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::COPY_DST
                    | TextureUsages::COPY_SRC
                    | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let _view = texture.create_view(&TextureViewDescriptor {
                aspect: TextureAspect::StencilOnly,
                ..Default::default()
            });
        }
    });

#[gpu_test]
static DEPTH_ONLY_VIEW_CREATION: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().enable_noop())
    .run_async(|ctx| async move {
        for format in [
            TextureFormat::Depth16Unorm,
            TextureFormat::Depth24Plus,
            TextureFormat::Depth24PlusStencil8,
        ] {
            let texture = ctx.device.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::COPY_DST
                    | TextureUsages::COPY_SRC
                    | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let _view = texture.create_view(&TextureViewDescriptor {
                aspect: TextureAspect::DepthOnly,
                ..Default::default()
            });
        }
    });

#[gpu_test]
static SHARED_USAGE_VIEW_CREATION: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .downlevel_flags(DownlevelFlags::VIEW_FORMATS)
            .enable_noop(),
    )
    .run_async(|ctx| async move {
        {
            let (texture_format, view_format) =
                (TextureFormat::Rgba8Unorm, TextureFormat::Rgba8UnormSrgb);
            let texture = ctx.device.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: texture_format,
                usage: TextureUsages::COPY_DST
                    | TextureUsages::STORAGE_BINDING
                    | TextureUsages::TEXTURE_BINDING
                    | TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[TextureFormat::Rgba8UnormSrgb],
            });
            let _view = texture.create_view(&TextureViewDescriptor {
                aspect: TextureAspect::All,
                format: Some(view_format),
                usage: Some(
                    TextureUsages::COPY_DST
                        | TextureUsages::TEXTURE_BINDING
                        | TextureUsages::RENDER_ATTACHMENT,
                ),
                ..Default::default()
            });
        }
    });

#[gpu_test]
static ETC2_VIEW_FORMATS: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .features(Features::TEXTURE_COMPRESSION_ETC2)
            .downlevel_flags(DownlevelFlags::VIEW_FORMATS),
    )
    .run_sync(|ctx| {
        for format in [
            TextureFormat::Etc2Rgb8Unorm,
            TextureFormat::Etc2Rgb8A1Unorm,
            TextureFormat::Etc2Rgba8Unorm,
        ] {
            compressed_view_formats(&ctx, format);
        }
    });

#[gpu_test]
static ASTC_VIEW_FORMATS: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(
        TestParameters::default()
            .features(Features::TEXTURE_COMPRESSION_ASTC)
            .downlevel_flags(DownlevelFlags::VIEW_FORMATS),
    )
    .run_sync(|ctx| {
        compressed_view_formats(
            &ctx,
            TextureFormat::Astc {
                block: AstcBlock::B5x4,
                channel: AstcChannel::Unorm,
            },
        );
    });

fn compressed_view_formats(ctx: &wgpu_test::TestingContext, linear: TextureFormat) {
    let desktop_gl = unsafe { ctx.adapter.as_hal::<wgpu::hal::gles::Api>() }
        .is_some_and(|gl| matches!(gl.get_glsl_version(), naga::back::glsl::Version::Desktop(_)));
    let (width, height) = linear.block_dimensions();
    let srgb = linear.add_srgb_suffix();
    for (format, alternate) in [(linear, srgb), (srgb, linear)] {
        let desc = TextureDescriptor {
            label: None,
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[alternate],
        };
        let check_view = |texture: &Texture| {
            wgpu_test::fail_if(
                &ctx.device,
                desktop_gl,
                || {
                    texture.create_view(&TextureViewDescriptor {
                        format: Some(alternate),
                        ..Default::default()
                    })
                },
                Some("does not support alternate view formats"),
            );
        };
        #[cfg(not(target_arch = "wasm32"))]
        if desktop_gl {
            let source = ctx.device.create_texture(&TextureDescriptor {
                view_formats: &[],
                ..desc
            });
            check_view(&import_gl_texture(ctx, &source, &desc));
        }
        check_view(&ctx.device.create_texture(&desc));
        let same = ctx.device.create_texture(&TextureDescriptor {
            view_formats: &[format],
            ..desc
        });
        same.create_view(&TextureViewDescriptor::default());
    }
}

/// Wraps the GL texture behind `texture` in a second wgpu texture described by `desc`,
/// leaving ownership of the GL name with `texture`.
#[cfg(not(target_arch = "wasm32"))]
fn import_gl_texture(
    ctx: &wgpu_test::TestingContext,
    texture: &Texture,
    desc: &TextureDescriptor,
) -> Texture {
    use wgpu::hal::gles;
    let name = match unsafe { texture.as_hal::<gles::Api>() }.unwrap().inner {
        gles::TextureInner::Texture { raw, .. } => raw.0,
        _ => unreachable!("sampled compressed textures use GL texture storage"),
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: None,
        size: desc.size,
        mip_level_count: desc.mip_level_count,
        sample_count: desc.sample_count,
        dimension: desc.dimension,
        format: desc.format,
        usage: TextureUses::RESOURCE,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: desc.view_formats.to_vec(),
    };
    unsafe {
        let hal_texture = ctx.device.as_hal::<gles::Api>().unwrap().texture_from_raw(
            name,
            &hal_desc,
            Some(Box::new(|| {})),
        );
        ctx.device.create_texture_from_hal::<gles::Api>(
            hal_texture,
            desc,
            TextureUses::UNINITIALIZED,
        )
    }
}
