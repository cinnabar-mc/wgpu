//! Surface tests that need a real window.
//!
//! These cannot live in the `wgpu-gpu` harness: that harness runs each test on a
//! worker thread, and `winit` requires the main thread. This binary therefore
//! forces `libtest-mimic` to run trials inline on the main thread.
//!
//! For web, this is covered by an ordinary gpu test,
//! `tests/tests/wgpu-gpu/surface_configure_web.rs`.
//!
//! This test only supports environments where creating a window and running
//! integration tests is readily supported, meaning it:
//!  - does not build for wasm,
//!  - does not build for iOS, tvOS, watchOS, or Android,
//!  - marks itself as "ignored" on Linux if none of `WAYLAND_DISPLAY`, `WAYLAND_SOCKET`, or
//!    `DISPLAY` is set.

#[cfg(any(
    target_arch = "wasm32",
    all(target_vendor = "apple", not(target_os = "macos")),
    target_os = "android",
))]
fn main() {}

#[cfg(all(
    not(target_arch = "wasm32"),
    any(not(target_vendor = "apple"), target_os = "macos"),
    not(target_os = "android"),
))]
fn main() {
    native::main();
}

#[cfg(all(
    not(target_arch = "wasm32"),
    any(not(target_vendor = "apple"), target_os = "macos"),
    not(target_os = "android"),
))]
mod native {
    use std::{cell::RefCell, sync::Arc};

    use libtest_mimic::{Completion, Failed, Trial};
    use wgpu::{ReflexError, ReflexMarker, ReflexMode, ReflexSleepMode};
    use winit::{
        application::ApplicationHandler,
        dpi::PhysicalSize,
        event_loop::{ActiveEventLoop, EventLoop},
        platform::run_on_demand::EventLoopExtRunOnDemand,
        window::{Window, WindowAttributes},
    };

    type SurfaceTest = fn(&ActiveEventLoop, &wgpu::Instance) -> Completion;

    struct Harness {
        test: SurfaceTest,
        result: Option<Result<Completion, Failed>>,
    }

    impl ApplicationHandler for Harness {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.test)(event_loop, &create_instance(event_loop))
            }));
            self.result = Some(result.map_err(|e| {
                let message = if let Some(s) = e.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = e.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "panic with non-string payload".to_owned()
                };
                Failed::from(message)
            }));
            event_loop.exit();
        }

        fn window_event(
            &mut self,
            _: &ActiveEventLoop,
            _: winit::window::WindowId,
            _: winit::event::WindowEvent,
        ) {
        }
    }

    fn create_instance(event_loop: &ActiveEventLoop) -> wgpu::Instance {
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
            Box::new(event_loop.owned_display_handle()),
        ))
    }

    fn create_window(event_loop: &ActiveEventLoop) -> Window {
        event_loop
            .create_window(
                WindowAttributes::default()
                    .with_visible(false)
                    .with_inner_size(PhysicalSize::new(256, 256)),
            )
            .expect("failed to create window")
    }

    fn resize(
        window: &Window,
        surface: &wgpu::Surface<'_>,
        device: &wgpu::Device,
        mut config: wgpu::SurfaceConfiguration,
    ) {
        config.width = 512;
        config.height = 512;
        let _ = window.request_inner_size(PhysicalSize::new(config.width, config.height));
        surface.configure(device, &config);
    }

    fn request_device(adapter: &wgpu::Adapter) -> (wgpu::Device, wgpu::Queue) {
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: None,
            required_features: wgpu::Features::empty(),
            required_limits:
                wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
            default_queue: wgpu::QueueDescriptor { label: None },
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .unwrap()
    }

    fn surface_configure(event_loop: &ActiveEventLoop, instance: &wgpu::Instance) -> Completion {
        let window = create_window(event_loop);
        let surface = instance.create_surface(&window).unwrap();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("no adapter supports the window surface");
        let (device, queue) = request_device(&adapter);

        let config = surface.get_default_config(&adapter, 256, 256).unwrap();
        surface.configure(&device, &config);

        // Reconfigure the surface (regression test for https://github.com/gfx-rs/wgpu/issues/10410).
        resize(&window, &surface, &device, config);

        // An invalid configuration is rejected, and leaves the current one in use.
        let current = surface.get_configuration().unwrap();
        assert_eq!((current.width, current.height), (512, 512));
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let invalid = wgpu::SurfaceConfiguration {
            width: 0,
            ..current.clone()
        };
        surface.configure(&device, &invalid);
        assert!(pollster::block_on(scope.pop()).is_some());
        assert_eq!(surface.get_configuration(), Some(current));

        let frame = acquire(&surface);
        render(&device, &queue, &frame);
        queue.present(frame);
        Completion::Completed
    }

    fn acquire(surface: &wgpu::Surface<'_>) -> wgpu::SurfaceTexture {
        let current = surface.get_current_texture();
        let wgpu::CurrentSurfaceTexture::Success(frame) = current else {
            panic!("Unexpected get_current_texture result: {:?}", current);
        };
        frame
    }

    fn render(device: &wgpu::Device, queue: &wgpu::Queue, frame: &wgpu::SurfaceTexture) {
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        queue.submit(Some(enc.finish()));
    }

    const ON: ReflexSleepMode = ReflexSleepMode::new(ReflexMode::On, 0);

    fn assert_reflex_unavailable(surface: &wgpu::Surface<'_>, error: ReflexError) {
        assert_eq!(surface.set_reflex_sleep_mode(ON), Err(error));
        assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
        assert_eq!(surface.reflex_sleep(), Err(error));
        assert_eq!(
            surface.set_reflex_marker(1, ReflexMarker::SimulationStart),
            Err(error)
        );
        assert_eq!(surface.reflex_timings(), Err(error));
    }

    fn reflex_unconfigured(event_loop: &ActiveEventLoop, instance: &wgpu::Instance) -> Completion {
        let surface = instance.create_surface(create_window(event_loop)).unwrap();
        assert_reflex_unavailable(&surface, ReflexError::SurfaceUnconfigured);
        let handle = surface.reflex_handle();
        assert!(handle.is_same_surface(&surface.reflex_handle()));
        assert_eq!(
            handle.set_reflex_marker(0, ReflexMarker::InputSample),
            Err(ReflexError::InvalidFrameId)
        );
        drop(surface);
        let replacement = instance.create_surface(create_window(event_loop)).unwrap();
        assert!(!handle.is_same_surface(&replacement.reflex_handle()));
        assert!(handle.is_same_surface(&handle.clone()));
        assert_eq!(handle.reflex_sleep_mode(), ReflexSleepMode::OFF);
        assert_eq!(handle.reflex_sleep(), Err(ReflexError::SurfaceUnconfigured));
        assert_eq!(
            handle.set_reflex_marker(0, ReflexMarker::InputSample),
            Err(ReflexError::SurfaceUnconfigured)
        );
        Completion::Completed
    }

    fn reflex_noop(event_loop: &ActiveEventLoop, _: &wgpu::Instance) -> Completion {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::NOOP,
            backend_options: wgpu::BackendOptions {
                noop: wgpu::NoopBackendOptions::enabled(),
                ..Default::default()
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance.create_surface(create_window(event_loop)).unwrap();
        let handle = surface.reflex_handle();
        assert!(!handle.is_same_surface(&surface.reflex_handle()));
        assert_eq!(handle.reflex_sleep(), Err(ReflexError::Unsupported));
        drop(surface);
        assert_eq!(handle.reflex_sleep(), Err(ReflexError::Unsupported));
        assert_eq!(handle.reflex_sleep_mode(), ReflexSleepMode::OFF);
        Completion::Completed
    }

    /// Vulkan forbids querying a surface with a physical device of another instance.
    fn reflex_other_instance(event_loop: &ActiveEventLoop, _: &wgpu::Instance) -> Completion {
        let create_instance = || {
            let mut desc = wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(
                event_loop.owned_display_handle(),
            ));
            // DXGI swapchains work with the adapters of any instance.
            desc.backend_options.vulkan.swapchain_kind = wgpu::VulkanSwapchainKind::Native;
            wgpu::Instance::new(desc)
        };
        let (instance, other) = (create_instance(), create_instance());
        let surface = instance.create_surface(create_window(event_loop)).unwrap();
        let mut result = Completion::ignored_with("no Vulkan adapter");
        for adapter in pollster::block_on(other.enumerate_adapters(wgpu::Backends::VULKAN)) {
            assert_eq!(
                surface.reflex_capabilities(&adapter),
                wgpu::ReflexCapabilities::default()
            );
            assert!(!adapter.is_surface_supported(&surface));
            result = Completion::Completed;
        }
        result
    }

    fn reflex_configured(
        event_loop: &ActiveEventLoop,
        instance: &wgpu::Instance,
        supported: bool,
    ) -> Completion {
        let mut result = Completion::ignored_with("no matching surface adapter");
        for adapter in pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all())) {
            let window = Arc::new(create_window(event_loop));
            let surface = instance.create_surface(Arc::clone(&window)).unwrap();
            if !adapter.is_surface_supported(&surface) {
                continue;
            }
            let caps = surface.reflex_capabilities(&adapter);
            if caps.supported != supported {
                continue;
            }
            let info = adapter.get_info();
            eprintln!("{:?} / {}: {caps:?}", info.backend, info.name);
            let (device, queue) = request_device(&adapter);
            let config = surface.get_default_config(&adapter, 256, 256).unwrap();
            surface.configure(&device, &config);
            assert_eq!(surface.reflex_capabilities(&adapter), caps);
            if supported {
                assert!(caps.boost && caps.markers && caps.timings);
                if info.backend == wgpu::Backend::Dx12 {
                    let other_surface = || {
                        let other = instance.create_surface(create_window(event_loop)).unwrap();
                        other.configure(&device, &config);
                        other
                    };
                    surface.set_reflex_sleep_mode(ON).unwrap();
                    let other = other_surface();
                    assert_eq!(other.reflex_sleep_mode(), ON);
                    drop(other);
                    assert_eq!(surface.reflex_sleep_mode(), ON);

                    let other = other_surface();
                    let boost = ReflexSleepMode::new(ReflexMode::OnBoost, 0);
                    other.set_reflex_sleep_mode(boost).unwrap();
                    assert_eq!(surface.reflex_sleep_mode(), boost);
                    resize(&window, &surface, &device, config.clone());
                    assert_eq!(surface.reflex_sleep_mode(), boost);
                    drop(other);
                    assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
                    resize(&window, &surface, &device, config.clone());
                    assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
                }
                reflex_lifecycle(&window, &surface, &device, &queue, config);
            } else {
                assert_eq!(caps, wgpu::ReflexCapabilities::default());
                assert_reflex_unavailable(&surface, ReflexError::Unsupported);
                let frame = acquire(&surface);
                render(&device, &queue, &frame);
                queue.present(frame);
            }
            result = Completion::Completed;
        }
        result
    }

    fn reflex_lifecycle(
        window: &Window,
        surface: &wgpu::Surface<'static>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        config: wgpu::SurfaceConfiguration,
    ) {
        assert_eq!(
            surface.set_reflex_marker(0, ReflexMarker::SimulationStart),
            Err(ReflexError::InvalidFrameId)
        );
        assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
        for mode in [
            ON,
            ReflexSleepMode::new(ReflexMode::OnBoost, 0),
            ReflexSleepMode::new(ReflexMode::On, 10_000),
            ReflexSleepMode::OFF,
        ] {
            surface.set_reflex_sleep_mode(mode).unwrap();
            assert_eq!(surface.reflex_sleep_mode(), mode);
        }

        let handle = surface.reflex_handle();
        handle.set_reflex_sleep_mode(ON).unwrap();
        assert_eq!(surface.reflex_sleep_mode(), ON);
        reflex_frame(surface, device, queue, 1);
        resize(window, surface, device, config);
        assert_eq!(surface.reflex_sleep_mode(), ON);
        assert_eq!(handle.reflex_sleep_mode(), ON);
        assert!(handle.is_same_surface(&surface.reflex_handle()));
        for frame_id in 2..=4 {
            reflex_frame(surface, device, queue, frame_id);
        }
        surface.reflex_timings().unwrap();
        handle.reflex_timings().unwrap();
        surface.set_reflex_sleep_mode(ReflexSleepMode::OFF).unwrap();
    }

    fn reflex_frame(
        surface: &wgpu::Surface<'static>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame_id: u64,
    ) {
        let mark = |marker| surface.set_reflex_marker(frame_id, marker).unwrap();
        let simulation = [
            ReflexMarker::SimulationStart,
            ReflexMarker::InputSample,
            ReflexMarker::SimulationEnd,
        ];
        if frame_id == 1 {
            surface.reflex_sleep().unwrap();
            for marker in simulation {
                mark(marker);
            }
        } else {
            // After resizing, let a simulation worker pace the frame without borrowing the window.
            let handle = surface.reflex_handle();
            std::thread::spawn(move || {
                handle.reflex_sleep().unwrap();
                for marker in simulation {
                    handle.set_reflex_marker(frame_id, marker).unwrap();
                }
            })
            .join()
            .unwrap();
        }

        let frame = acquire(surface);
        assert_eq!(frame.reflex_frame_id(), None);
        frame.set_reflex_frame_id(frame_id);
        assert_eq!(frame.reflex_frame_id(), Some(frame_id));
        frame.set_reflex_frame_id(0);
        assert_eq!(frame.reflex_frame_id(), None);
        frame.set_reflex_frame_id(frame_id);
        mark(ReflexMarker::RenderSubmitStart);
        render(device, queue, &frame);
        mark(ReflexMarker::RenderSubmitEnd);
        queue.present(frame);
    }

    thread_local! {
        // winit allows only one event loop per process.
        static EVENT_LOOP: RefCell<EventLoop<()>> = {
            let mut builder = EventLoop::builder();
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                // Keep the test process out of the Dock and stop it stealing focus.
                builder.with_activation_policy(ActivationPolicy::Prohibited);
            }

            RefCell::new(builder.build().expect("could not create event loop (no display?)"))
        };
    }

    fn trial(name: &str, test: SurfaceTest) -> Trial {
        let trial = Trial::ignorable_test(name, move || {
            let mut harness = Harness { test, result: None };
            EVENT_LOOP
                .with_borrow_mut(|event_loop| event_loop.run_app_on_demand(&mut harness).unwrap());
            harness.result.expect("event loop did not resume")
        });
        // Similar to logic in [`winit::event_loop::EventLoop::new`][winit], but we do it
        // up front so we can mark the test as ignored if there is no display.
        //
        // [winit]: <https://github.com/rust-windowing/winit/blob/2fd05d48b521846c5ae22c6f0a66e10bc0c91ca6/winit/src/platform_impl/linux/mod.rs#L89>.
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        let trial = {
            let have_display = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
                .iter()
                .any(|var| std::env::var(var).is_ok_and(|s| !s.is_empty()));
            trial.with_ignored_flag(!have_display)
        };

        trial
    }

    pub fn main() {
        let mut args = libtest_mimic::Arguments::from_args();
        // `winit` requires the main thread; this makes libtest-mimic run inline.
        args.test_threads = Some(1);
        let trials = vec![
            trial("surface_configure", surface_configure),
            trial("reflex_unconfigured", reflex_unconfigured),
            trial("reflex_noop", reflex_noop),
            trial("reflex_other_instance", reflex_other_instance),
            trial("reflex_unsupported", |event_loop, instance| {
                reflex_configured(event_loop, instance, false)
            }),
            trial("reflex_lifecycle", |event_loop, instance| {
                reflex_configured(event_loop, instance, true)
            }),
        ];
        libtest_mimic::run(&args, trials).exit_if_failed();
    }
}
