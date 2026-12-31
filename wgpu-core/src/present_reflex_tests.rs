//! Checks Reflex calls against concurrent configurations and device-lost callbacks.
//!
//! The noop backend runs with a surface, adapter, device and queue that wrap its own. The surface
//! follows the contract of [`hal::Surface::set_reflex_sleep_mode`]. A [`Script`] lets a test act at
//! chosen points.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::{
    sync::{mpsc, Barrier, Mutex as StdMutex},
    thread,
};

use hal::Instance as _;
use wgt::{ReflexError, ReflexMarker, ReflexSleepMode};

use crate::{
    device::{queue::Queue, Device, DeviceError},
    instance::{Adapter, Instance, Surface},
    lock::{rank, Mutex},
    present::{ConfigureSurfaceError, ReflexHandle, ReflexOwner},
};

const TIMEOUT: Duration = Duration::from_secs(10);

type Hook = Box<dyn FnOnce() + Send>;
type SleepHook = Box<dyn FnOnce(&AtomicBool) + Send>;

/// Identifies a device by the address of its hal device.
fn address(device: &dyn hal::DynDevice) -> usize {
    core::ptr::from_ref(device).cast::<()>() as usize
}

/// A device call that can be made to fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceCall {
    Wait,
    GetFenceValue,
    MapBuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Marker(u64, ReflexMarker),
    Present,
}

#[derive(Default)]
struct Script {
    configured_for: Option<usize>,
    /// Devices on which every Reflex call and `configure` fail.
    lost: Vec<usize>,
    /// The call that reports the loss of a device.
    lost_in: Option<(usize, DeviceCall)>,
    /// The markers and presentations so far.
    events: Vec<Event>,
    /// Runs in the next `configure`, once the surface is unconfigured.
    on_configure: Option<Hook>,
    on_present: Option<Hook>,
    /// Runs in the next Reflex call, before it uses the configuration.
    before_reflex: Option<Hook>,
    on_sleep: Option<SleepHook>,
    /// Runs in the next Reflex call, before it returns.
    after_reflex: Option<Hook>,
}

struct TestSurface {
    inner: hal::noop::Context,
    script: Arc<StdMutex<Script>>,
}

impl TestSurface {
    fn run(&self, hook: impl FnOnce(&mut Script) -> Option<Hook>) {
        let hook = hook(&mut self.script.lock().unwrap());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn reflex<T>(&self, device: &dyn hal::DynDevice, value: T) -> Result<T, ReflexError> {
        self.run(|script| script.before_reflex.take());
        let result = {
            let script = self.script.lock().unwrap();
            if script.configured_for != Some(address(device)) {
                Err(ReflexError::SurfaceUnconfigured)
            } else if script.lost.contains(&address(device)) {
                Err(ReflexError::DeviceLost)
            } else {
                Ok(value)
            }
        };
        self.run(|script| script.after_reflex.take());
        result
    }
}

/// The noop backend downcasts its arguments, so it is given the inner object.
impl hal::DynResource for TestSurface {
    fn as_any(&self) -> &dyn Any {
        &self.inner
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        &mut self.inner
    }
}

impl hal::DynSurface for TestSurface {
    unsafe fn configure(
        &self,
        device: &dyn hal::DynDevice,
        _config: &hal::SurfaceConfiguration,
    ) -> Result<(), hal::SurfaceError> {
        self.run(|script| script.on_configure.take());
        let mut script = self.script.lock().unwrap();
        if script.lost.contains(&address(device)) {
            return Err(hal::SurfaceError::Device(hal::DeviceError::Lost));
        }
        script.configured_for = Some(address(device));
        Ok(())
    }
    unsafe fn unconfigure(&self, _device: &dyn hal::DynDevice) {
        self.script.lock().unwrap().configured_for = None;
    }
    unsafe fn acquire_texture(
        &self,
        _timeout: Option<Duration>,
        _fence: &dyn hal::DynFence,
    ) -> Result<hal::DynAcquiredSurfaceTexture, hal::SurfaceError> {
        Ok(hal::DynAcquiredSurfaceTexture {
            texture: Box::new(hal::noop::Resource),
            suboptimal: false,
        })
    }
    unsafe fn discard_texture(&self, _texture: Box<dyn hal::DynSurfaceTexture>) {}
    fn set_reflex_sleep_mode(
        &self,
        device: &dyn hal::DynDevice,
        _mode: ReflexSleepMode,
    ) -> Result<(), ReflexError> {
        self.reflex(device, ())
    }
    fn reflex_sleep_mode(&self, device: &dyn hal::DynDevice) -> ReflexSleepMode {
        self.reflex(device, ReflexSleepMode::new(wgt::ReflexMode::On, 0))
            .unwrap_or(ReflexSleepMode::OFF)
    }
    fn reflex_sleep(&self, device: &dyn hal::DynDevice) -> Result<(), ReflexError> {
        self.reflex(device, ())
    }
    fn reflex_sleep_cancellable(
        &self,
        device: &dyn hal::DynDevice,
        closing: &AtomicBool,
    ) -> Result<(), ReflexError> {
        let hook = self.script.lock().unwrap().on_sleep.take();
        if let Some(hook) = hook {
            hook(closing);
        }
        if closing.load(Ordering::Acquire) {
            return Err(ReflexError::SurfaceUnconfigured);
        }
        self.reflex_sleep(device)
    }
    fn set_reflex_marker(
        &self,
        device: &dyn hal::DynDevice,
        frame_id: u64,
        marker: ReflexMarker,
    ) -> Result<(), ReflexError> {
        let event = Event::Marker(frame_id, marker);
        self.script.lock().unwrap().events.push(event);
        self.reflex(device, ())
    }
    fn reflex_timings(
        &self,
        device: &dyn hal::DynDevice,
    ) -> Result<Vec<wgt::ReflexFrameReport>, ReflexError> {
        self.reflex(device, Vec::new())
    }
}

/// The noop device, but with calls that can fail.
struct TestDevice {
    inner: Box<dyn hal::DynDevice>,
    script: Arc<StdMutex<Script>>,
}

impl TestDevice {
    fn check(&self, call: DeviceCall) -> Result<(), hal::DeviceError> {
        if self.script.lock().unwrap().lost_in == Some((address(self), call)) {
            return Err(hal::DeviceError::Lost);
        }
        Ok(())
    }
}

/// The noop queue, but it records presentations.
struct TestQueue {
    inner: Box<dyn hal::DynQueue>,
    script: Arc<StdMutex<Script>>,
}

/// The noop adapter, but with support for surfaces.
struct TestAdapter {
    inner: Box<dyn hal::DynAdapter>,
    script: Arc<StdMutex<Script>>,
}

macro_rules! impl_wrapped_resource {
    ($($ty:ty),*) => {$(
        impl hal::DynResource for $ty {
            fn as_any(&self) -> &dyn Any {
                self.inner.as_any()
            }
            fn as_any_mut(&mut self) -> &mut dyn Any {
                self.inner.as_any_mut()
            }
        }
    )*};
}
impl_wrapped_resource!(TestDevice, TestQueue, TestAdapter);

/// Implements methods by calling them on `self.inner`.
macro_rules! forward {
    ($(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?;)*) => {$(
        unsafe fn $name(&self, $($arg: $ty),*) $(-> $ret)? {
            unsafe { self.inner.$name($($arg),*) }
        }
    )*};
}

type Hal<T> = Result<Box<T>, hal::DeviceError>;
type Pipeline<T> = Result<Box<T>, hal::PipelineError>;

impl hal::DynDevice for TestDevice {
    unsafe fn map_buffer(
        &self,
        buffer: &dyn hal::DynBuffer,
        range: hal::MemoryRange,
    ) -> Result<hal::BufferMapping, hal::DeviceError> {
        self.check(DeviceCall::MapBuffer)?;
        unsafe { self.inner.map_buffer(buffer, range) }
    }
    unsafe fn get_fence_value(
        &self,
        fence: &dyn hal::DynFence,
    ) -> Result<hal::FenceValue, hal::DeviceError> {
        self.check(DeviceCall::GetFenceValue)?;
        unsafe { self.inner.get_fence_value(fence) }
    }
    unsafe fn wait(
        &self,
        fence: &dyn hal::DynFence,
        value: hal::FenceValue,
        timeout: Option<Duration>,
    ) -> Result<bool, hal::DeviceError> {
        self.check(DeviceCall::Wait)?;
        unsafe { self.inner.wait(fence, value, timeout) }
    }

    forward! {
        fn create_buffer(
            desc: &hal::BufferDescriptor,
        ) -> Result<(Box<dyn hal::DynBuffer>, wgt::BufferAddress), hal::DeviceError>;
        fn destroy_buffer(buffer: Box<dyn hal::DynBuffer>);
        fn add_raw_buffer(buffer: &dyn hal::DynBuffer);
        fn unmap_buffer(buffer: &dyn hal::DynBuffer);
        fn flush_mapped_ranges(buffer: &dyn hal::DynBuffer, ranges: &[hal::MemoryRange]);
        fn invalidate_mapped_ranges(buffer: &dyn hal::DynBuffer, ranges: &[hal::MemoryRange]);
        fn create_texture(desc: &hal::TextureDescriptor) -> Hal<dyn hal::DynTexture>;
        fn destroy_texture(texture: Box<dyn hal::DynTexture>);
        fn add_raw_texture(texture: &dyn hal::DynTexture);
        fn create_texture_view(
            texture: &dyn hal::DynTexture,
            desc: &hal::TextureViewDescriptor,
        ) -> Hal<dyn hal::DynTextureView>;
        fn destroy_texture_view(view: Box<dyn hal::DynTextureView>);
        fn create_sampler(desc: &hal::SamplerDescriptor) -> Hal<dyn hal::DynSampler>;
        fn destroy_sampler(sampler: Box<dyn hal::DynSampler>);
        fn create_command_encoder(
            desc: &hal::CommandEncoderDescriptor<dyn hal::DynQueue>,
        ) -> Hal<dyn hal::DynCommandEncoder>;
        fn create_bind_group_layout(
            desc: &hal::BindGroupLayoutDescriptor,
        ) -> Hal<dyn hal::DynBindGroupLayout>;
        fn destroy_bind_group_layout(layout: Box<dyn hal::DynBindGroupLayout>);
        fn create_pipeline_layout(
            desc: &hal::PipelineLayoutDescriptor<dyn hal::DynBindGroupLayout>,
        ) -> Hal<dyn hal::DynPipelineLayout>;
        fn destroy_pipeline_layout(layout: Box<dyn hal::DynPipelineLayout>);
        fn create_bind_group(
            desc: &hal::BindGroupDescriptor<
                dyn hal::DynBindGroupLayout,
                dyn hal::DynBuffer,
                dyn hal::DynSampler,
                dyn hal::DynTextureView,
                dyn hal::DynAccelerationStructure,
            >,
        ) -> Hal<dyn hal::DynBindGroup>;
        fn destroy_bind_group(group: Box<dyn hal::DynBindGroup>);
        fn create_shader_module(
            desc: &hal::ShaderModuleDescriptor,
            shader: hal::ShaderInput,
        ) -> Result<Box<dyn hal::DynShaderModule>, hal::ShaderError>;
        fn destroy_shader_module(module: Box<dyn hal::DynShaderModule>);
        fn create_render_pipeline(
            desc: &hal::RenderPipelineDescriptor<
                dyn hal::DynPipelineLayout,
                dyn hal::DynShaderModule,
                dyn hal::DynPipelineCache,
            >,
        ) -> Pipeline<dyn hal::DynRenderPipeline>;
        fn destroy_render_pipeline(pipeline: Box<dyn hal::DynRenderPipeline>);
        fn create_compute_pipeline(
            desc: &hal::ComputePipelineDescriptor<
                dyn hal::DynPipelineLayout,
                dyn hal::DynShaderModule,
                dyn hal::DynPipelineCache,
            >,
        ) -> Pipeline<dyn hal::DynComputePipeline>;
        fn destroy_compute_pipeline(pipeline: Box<dyn hal::DynComputePipeline>);
        fn create_ray_tracing_pipeline(
            desc: &hal::RayTracingPipelineDescriptor<
                dyn hal::DynPipelineLayout,
                dyn hal::DynShaderModule,
                dyn hal::DynPipelineCache,
            >,
        ) -> Pipeline<dyn hal::DynRayTracingPipeline>;
        fn destroy_ray_tracing_pipeline(pipeline: Box<dyn hal::DynRayTracingPipeline>);
        fn get_raytracing_pipeline_group_data(
            pipeline: &dyn hal::DynRayTracingPipeline,
            groups: core::ops::Range<u32>,
        ) -> Result<Vec<u8>, hal::DeviceError>;
        fn create_pipeline_cache(
            desc: &hal::PipelineCacheDescriptor<'_>,
        ) -> Result<Box<dyn hal::DynPipelineCache>, hal::PipelineCacheError>;
        fn destroy_pipeline_cache(cache: Box<dyn hal::DynPipelineCache>);
        fn create_query_set(
            desc: &wgt::QuerySetDescriptor<hal::Label>,
        ) -> Hal<dyn hal::DynQuerySet>;
        fn destroy_query_set(set: Box<dyn hal::DynQuerySet>);
        fn create_fence() -> Hal<dyn hal::DynFence>;
        fn destroy_fence(fence: Box<dyn hal::DynFence>);
        fn start_graphics_debugger_capture() -> bool;
        fn stop_graphics_debugger_capture();
        fn pipeline_cache_get_data(cache: &dyn hal::DynPipelineCache) -> Option<Vec<u8>>;
        fn create_acceleration_structure(
            desc: &hal::AccelerationStructureDescriptor,
        ) -> Hal<dyn hal::DynAccelerationStructure>;
        fn get_acceleration_structure_build_sizes(
            desc: &hal::GetAccelerationStructureBuildSizesDescriptor<dyn hal::DynBuffer>,
        ) -> hal::AccelerationStructureBuildSizes;
        fn get_acceleration_structure_device_address(
            structure: &dyn hal::DynAccelerationStructure,
        ) -> wgt::BufferAddress;
        fn destroy_acceleration_structure(structure: Box<dyn hal::DynAccelerationStructure>);
    }

    fn tlas_instance_to_bytes(&self, instance: hal::TlasInstance, to_extend: &mut Vec<u8>) {
        self.inner.tlas_instance_to_bytes(instance, to_extend);
    }
    fn get_internal_counters(&self) -> wgt::HalCounters {
        self.inner.get_internal_counters()
    }
    fn generate_allocator_report(&self) -> Option<wgt::AllocatorReport> {
        self.inner.generate_allocator_report()
    }
    fn check_if_oom(&self) -> Result<(), hal::DeviceError> {
        self.inner.check_if_oom()
    }
}

impl hal::DynQueue for TestQueue {
    unsafe fn present(
        &self,
        _surface: &dyn hal::DynSurface,
        _texture: Box<dyn hal::DynSurfaceTexture>,
        _damage_rects: &[wgt::Rect<u32>],
    ) -> Result<(), hal::SurfaceError> {
        let hook = self.script.lock().unwrap().on_present.take();
        if let Some(hook) = hook {
            hook();
        }
        self.script.lock().unwrap().events.push(Event::Present);
        Ok(())
    }

    forward! {
        fn submit(
            command_buffers: &[&dyn hal::DynCommandBuffer],
            surface_textures: &[&dyn hal::DynSurfaceTexture],
            signal_fence: (&dyn hal::DynFence, hal::FenceValue),
        ) -> Result<(), hal::DeviceError>;
        fn get_timestamp_period() -> f32;
        fn wait_for_idle() -> Result<(), hal::DeviceError>;
    }
}

impl hal::DynAdapter for TestAdapter {
    unsafe fn open(
        &self,
        features: wgt::Features,
        limits: &wgt::Limits,
        memory_hints: &wgt::MemoryHints,
    ) -> Result<hal::DynOpenDevice, hal::DeviceError> {
        let open = unsafe { self.inner.open(features, limits, memory_hints) }?;
        Ok(hal::DynOpenDevice {
            device: Box::new(TestDevice {
                inner: open.device,
                script: Arc::clone(&self.script),
            }),
            queue: Box::new(TestQueue {
                inner: open.queue,
                script: Arc::clone(&self.script),
            }),
        })
    }
    unsafe fn texture_format_capabilities(
        &self,
        format: wgt::TextureFormat,
    ) -> hal::TextureFormatCapabilities {
        unsafe { self.inner.texture_format_capabilities(format) }
    }
    unsafe fn surface_capabilities(
        &self,
        _surface: &dyn hal::DynSurface,
    ) -> Option<hal::SurfaceCapabilities> {
        Some(hal::SurfaceCapabilities {
            formats: vec![wgt::SurfaceFormatCapabilities {
                format: config().format,
                color_spaces: wgt::SurfaceColorSpaces::SRGB,
            }],
            maximum_frame_latency: 1..=3,
            current_extent: None,
            usage: wgt::TextureUses::COLOR_TARGET,
            present_modes: vec![config().present_mode],
            composite_alpha_modes: vec![config().alpha_mode],
        })
    }
    unsafe fn surface_display_hdr_info(
        &self,
        _surface: &dyn hal::DynSurface,
    ) -> Option<wgt::DisplayHdrInfo> {
        None
    }
    unsafe fn surface_reflex_capabilities(
        &self,
        _surface: &dyn hal::DynSurface,
    ) -> wgt::ReflexCapabilities {
        wgt::ReflexCapabilities::default()
    }
    unsafe fn get_presentation_timestamp(&self) -> wgt::PresentationTimestamp {
        unsafe { self.inner.get_presentation_timestamp() }
    }
    fn get_ordered_buffer_usages(&self) -> wgt::BufferUses {
        self.inner.get_ordered_buffer_usages()
    }
    fn get_ordered_texture_usages(&self) -> wgt::TextureUses {
        self.inner.get_ordered_texture_usages()
    }
}

fn config() -> wgt::SurfaceConfiguration<Vec<wgt::TextureFormat>> {
    wgt::SurfaceConfiguration {
        usage: wgt::TextureUsages::RENDER_ATTACHMENT,
        format: wgt::TextureFormat::Bgra8Unorm,
        color_space: wgt::SurfaceColorSpace::Srgb,
        width: 4,
        height: 4,
        present_mode: wgt::PresentMode::Fifo,
        desired_maximum_frame_latency: 2,
        alpha_mode: wgt::CompositeAlphaMode::Opaque,
        view_formats: Vec::new(),
    }
}

struct OpenDevice {
    device: Arc<Device>,
    queue: Arc<Queue>,
}

struct Fixture {
    surface: Arc<Surface>,
    script: Arc<StdMutex<Script>>,
    adapter: Arc<Adapter>,
}

impl Fixture {
    fn new() -> Self {
        let context = unsafe {
            hal::noop::Context::init(&hal::InstanceDescriptor {
                name: "Reflex test",
                flags: wgt::InstanceFlags::empty(),
                memory_budget_thresholds: wgt::MemoryBudgetThresholds::default(),
                backend_options: wgt::BackendOptions {
                    noop: wgt::NoopBackendOptions {
                        enable: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                telemetry: None,
                display: None,
            })
        }
        .unwrap();
        let adapter =
            |context: &hal::noop::Context| unsafe { context.enumerate_adapters(None) }.remove(0);
        let script = Arc::<StdMutex<Script>>::default();
        let surface: Box<dyn hal::DynSurface> = Box::new(TestSurface {
            // The adapter, instance and surface of the noop backend have the same type.
            inner: adapter(&context).adapter,
            script: Arc::clone(&script),
        });
        let mut exposed = hal::DynExposedAdapter::from(adapter(&context));
        exposed.adapter = Box::new(TestAdapter {
            inner: exposed.adapter,
            script: Arc::clone(&script),
        });
        let instance = Instance::from_hal_instance::<hal::api::Noop>("Reflex test".into(), context);
        Self {
            surface: Arc::new(Surface {
                presentation: Mutex::new(rank::SURFACE_PRESENTATION, None),
                configuration: Mutex::new(rank::SURFACE_CONFIGURATION, None),
                reflex_device: Mutex::new(rank::SURFACE_REFLEX_DEVICE, None),
                surface_per_backend: [(wgt::Backend::Noop, surface)].into_iter().collect(),
            }),
            script,
            adapter: unsafe { instance.create_adapter_from_hal(exposed) },
        }
    }

    fn device(&self) -> OpenDevice {
        let desc = crate::device::DeviceDescriptor {
            required_limits: wgt::Limits::downlevel_defaults(),
            ..Default::default()
        };
        let (device, queue) = unsafe {
            let open = self.adapter.raw.adapter.open(
                desc.required_features,
                &desc.required_limits,
                &desc.memory_hints,
            );
            self.adapter
                .create_device_and_queue_from_hal(open.unwrap(), &desc)
        }
        .unwrap();
        OpenDevice { device, queue }
    }

    fn configure(&self, device: &OpenDevice) {
        self.surface.configure(&device.device, &config()).unwrap();
    }

    fn lose(&self, device: &OpenDevice) {
        let address = address(device.device.raw());
        self.script.lock().unwrap().lost.push(address);
    }

    /// Makes `device` report its loss in `call`.
    fn lose_in(&self, device: &OpenDevice, call: DeviceCall) {
        let address = address(device.device.raw());
        self.script.lock().unwrap().lost_in = Some((address, call));
    }
}

/// Runs `operation` on another thread, so that a deadlock fails the test.
fn finishes<T: Send + 'static>(operation: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _ = sender.send(operation());
    });
    match receiver.recv_timeout(TIMEOUT) {
        Ok(result) => {
            thread.join().unwrap();
            result
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("deadlock"),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
    }
}

/// Makes the device-lost callback use the surface in every way, and report that it is done.
fn use_surface_when_lost(
    fixture: &Fixture,
    device: &OpenDevice,
    replacement: &OpenDevice,
) -> mpsc::Receiver<()> {
    let (sender, receiver) = mpsc::channel();
    let surface = Arc::clone(&fixture.surface);
    let replacement = Arc::clone(&replacement.device);
    device.device.set_device_lost_closure(Box::new(move |_, _| {
        assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
        assert!(surface.set_reflex_sleep_mode(ReflexSleepMode::OFF).is_err());
        surface.unconfigure();
        surface.configure(&replacement, &config()).unwrap();
        assert_ne!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
        sender.send(()).unwrap();
    }));
    receiver
}

#[test]
fn device_lost_callback_can_use_the_surface() {
    type Call = fn(&Surface) -> Result<(), ReflexError>;
    let calls: [Call; 4] = [
        |surface| surface.reflex_sleep(),
        |surface| surface.set_reflex_sleep_mode(ReflexSleepMode::OFF),
        |surface| surface.set_reflex_marker(1, ReflexMarker::SimulationStart),
        |surface| surface.reflex_timings().map(|_| ()),
    ];
    for call in calls {
        let fixture = Fixture::new();
        let (device, replacement) = (fixture.device(), fixture.device());
        fixture.configure(&device);
        fixture.lose(&device);
        let called = use_surface_when_lost(&fixture, &device, &replacement);
        let surface = Arc::clone(&fixture.surface);
        assert_eq!(
            finishes(move || call(&surface)),
            Err(ReflexError::DeviceLost)
        );
        called.try_recv().unwrap();
        assert!(!device.device.is_valid());
        assert!(replacement.device.is_valid());
        assert_eq!(fixture.surface.reflex_sleep(), Ok(()));
    }
}

/// Restoring the Reflex mode can lose the device in `configure`.
#[test]
fn device_lost_callback_can_use_the_surface_being_configured() {
    let fixture = Fixture::new();
    let (device, replacement) = (fixture.device(), fixture.device());
    fixture.lose(&device);
    let called = use_surface_when_lost(&fixture, &device, &replacement);
    let (surface, lost) = (Arc::clone(&fixture.surface), Arc::clone(&device.device));
    assert!(matches!(
        finishes(move || surface.configure(&lost, &config())),
        Err(ConfigureSurfaceError::Device(DeviceError::Lost))
    ));
    called.try_recv().unwrap();
    assert_eq!(fixture.surface.reflex_sleep(), Ok(()));
}

/// Releasing the surface from a device waits for the device and maps its buffers, which can lose it.
#[test]
fn device_lost_callback_can_use_the_surface_being_released() {
    let newest = wgt::SurfaceConfiguration {
        width: 8,
        ..config()
    };
    for call in [
        DeviceCall::Wait,
        DeviceCall::GetFenceValue,
        DeviceCall::MapBuffer,
    ] {
        for reconfigure in [true, false] {
            let fixture = Fixture::new();
            let device = fixture.device();
            let (next, replacement) = (fixture.device(), fixture.device());
            fixture.configure(&device);
            let buffer = device
                .device
                .create_buffer(&crate::resource::BufferDescriptor {
                    label: None,
                    size: 4,
                    usage: wgt::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
            buffer.map_async(wgt::MapMode::Read, 0, None, None);
            fixture.lose_in(&device, call);

            let (sender, called) = mpsc::channel();
            let surface = Arc::clone(&fixture.surface);
            let (target, configuration) = (Arc::clone(&replacement.device), newest.clone());
            device.device.set_device_lost_closure(Box::new(move |_, _| {
                surface.reflex_sleep_mode();
                surface.unconfigure();
                assert_eq!(surface.configuration(), None);
                surface.configure(&target, &configuration).unwrap();
                sender.send(()).unwrap();
            }));
            let (surface, next) = (Arc::clone(&fixture.surface), Arc::clone(&next.device));
            finishes(move || {
                if reconfigure {
                    surface.configure(&next, &config()).unwrap();
                } else {
                    surface.unconfigure();
                }
            });

            called.try_recv().unwrap();
            assert!(!device.device.is_valid());
            // The callback configured the surface last.
            let configured = fixture.surface.configured_device().unwrap();
            assert!(Arc::ptr_eq(&configured, &replacement.device));
            assert_eq!(fixture.surface.configuration(), Some(newest.clone()));
        }
    }
}

#[test]
fn submitting_calls_the_device_lost_callback() {
    let fixture = Fixture::new();
    let device = fixture.device();
    fixture.lose_in(&device, DeviceCall::GetFenceValue);
    let (sender, called) = mpsc::channel();
    let lost = Arc::clone(&device.device);
    device.device.set_device_lost_closure(Box::new(move |_, _| {
        lost.poll(wgt::PollType::Poll).unwrap_err();
        sender.send(()).unwrap();
    }));
    let queue = Arc::clone(&device.queue);
    finishes(move || queue.submit(&[]));
    called.try_recv().unwrap();
}

#[test]
fn failed_configurations_are_not_reported() {
    let fixture = Fixture::new();
    let (device, lost) = (fixture.device(), fixture.device());
    fixture.lose(&lost);
    assert_eq!(fixture.surface.configuration(), None);
    fixture.configure(&device);

    // An invalid configuration leaves the surface alone.
    let invalid = wgt::SurfaceConfiguration {
        width: 0,
        ..config()
    };
    let result = fixture.surface.configure(&device.device, &invalid);
    assert!(matches!(result, Err(ConfigureSurfaceError::ZeroArea)));
    assert_eq!(fixture.surface.configuration(), Some(config()));

    // This one fails once the surface has been released from its device.
    let result = fixture.surface.configure(&lost.device, &config());
    assert!(matches!(result, Err(ConfigureSurfaceError::Device(_))));
    assert_eq!(fixture.surface.configuration(), None);
}

#[test]
fn reflex_calls_do_not_wait_for_a_configuration() {
    let fixture = Fixture::new();
    let (first, second) = (fixture.device(), fixture.device());
    fixture.configure(&first);
    // Reconfiguring for the same device and for another one take different paths.
    for device in [&first, &second] {
        assert_eq!(fixture.surface.reflex_sleep(), Ok(()));
        let (entered, configuring) = mpsc::channel();
        let (finish, finished) = mpsc::channel();
        fixture.script.lock().unwrap().on_configure = Some(Box::new(move || {
            entered.send(()).unwrap();
            // An error means that the test failed.
            let _ = finished.recv();
        }));
        let (surface, target) = (Arc::clone(&fixture.surface), Arc::clone(&device.device));
        let configure = thread::spawn(move || surface.configure(&target, &config()).unwrap());
        configuring.recv_timeout(TIMEOUT).unwrap();

        let surface = Arc::clone(&fixture.surface);
        let results = finishes(move || {
            assert_eq!(surface.reflex_sleep_mode(), ReflexSleepMode::OFF);
            [
                surface.set_reflex_sleep_mode(ReflexSleepMode::OFF),
                surface.reflex_sleep(),
                surface.set_reflex_marker(1, ReflexMarker::SimulationStart),
                surface.reflex_timings().map(|_| ()),
            ]
        });
        assert_eq!(results, [Err(ReflexError::SurfaceUnconfigured); 4]);

        finish.send(()).unwrap();
        configure.join().unwrap();
        assert_eq!(fixture.surface.reflex_sleep(), Ok(()));
    }
    fixture.surface.unconfigure();
    assert_eq!(
        fixture.surface.reflex_sleep(),
        Err(ReflexError::SurfaceUnconfigured)
    );
}

#[test]
fn device_loss_is_attributed_across_a_reconfiguration() {
    let reconfigure = |fixture: &Fixture, device: &OpenDevice| -> Hook {
        let (surface, device) = (Arc::clone(&fixture.surface), Arc::clone(&device.device));
        Box::new(move || surface.configure(&device, &config()).unwrap())
    };

    // The surface moves to another device before the call gets to the backend. The call must not
    // use that device, whose loss it couldn't report.
    let fixture = Fixture::new();
    let (first, second) = (fixture.device(), fixture.device());
    fixture.configure(&first);
    let move_surface = reconfigure(&fixture, &second);
    let (script, lost) = (Arc::clone(&fixture.script), address(second.device.raw()));
    fixture.script.lock().unwrap().before_reflex = Some(Box::new(move || {
        move_surface();
        script.lock().unwrap().lost.push(lost);
    }));
    let surface = Arc::clone(&fixture.surface);
    let result = finishes(move || surface.reflex_sleep());
    assert_eq!(result, Err(ReflexError::SurfaceUnconfigured));
    assert!(first.device.is_valid() && second.device.is_valid());
    assert_eq!(fixture.surface.reflex_sleep(), Err(ReflexError::DeviceLost));
    assert!(first.device.is_valid() && !second.device.is_valid());

    // The surface moves to another device after the backend has reported the loss of the first.
    let fixture = Fixture::new();
    let (first, second) = (fixture.device(), fixture.device());
    fixture.configure(&first);
    fixture.lose(&first);
    fixture.script.lock().unwrap().after_reflex = Some(reconfigure(&fixture, &second));
    let surface = Arc::clone(&fixture.surface);
    assert_eq!(
        finishes(move || surface.reflex_sleep()),
        Err(ReflexError::DeviceLost)
    );
    assert!(!first.device.is_valid() && second.device.is_valid());
    assert_eq!(fixture.surface.reflex_sleep(), Ok(()));
}

#[test]
fn shared_drawable_is_ready_to_present_after_the_last_command_buffer() {
    let fixture = Fixture::new();
    let device = fixture.device();
    fixture.configure(&device);
    let texture = fixture
        .surface
        .get_current_texture()
        .unwrap()
        .texture
        .unwrap();
    let draw = || {
        let encoder = device
            .device
            .create_command_encoder(&wgt::CommandEncoderDescriptor { label: None });
        encoder.transition_resources(
            core::iter::empty(),
            core::iter::once(wgt::TextureTransition {
                texture: Arc::clone(&texture),
                selector: None,
                state: wgt::TextureUses::COLOR_TARGET,
            }),
        );
        encoder.finish(&wgt::CommandBufferDescriptor { label: None })
    };
    assert!(device.queue.submit(&[draw(), draw()]).is_some());
    // Inspect the source state of the next transition before present's fallback clear.
    let mut trackers = device.device.trackers.lock();
    let transition = trackers
        .textures
        .set_single(
            &texture,
            texture.full_range.clone(),
            wgt::TextureUses::COLOR_TARGET,
        )
        .next()
        .unwrap();
    assert_eq!(transition.usage.from, wgt::TextureUses::PRESENT);
    drop(trackers);
    fixture.surface.discard().unwrap();
}

#[test]
fn poll_completes_while_the_driver_is_presenting() {
    let fixture = Fixture::new();
    let device = fixture.device();
    fixture.configure(&device);
    fixture.surface.get_current_texture().unwrap();
    let (started, entering) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    fixture.script.lock().unwrap().on_present = Some(Box::new(move || {
        started.send(()).unwrap();
        resume.recv().unwrap();
    }));
    let surface = Arc::clone(&fixture.surface);
    let queue = Arc::clone(&device.queue);
    let presenter = thread::spawn(move || queue.present(&surface).unwrap());
    entering.recv_timeout(TIMEOUT).unwrap();
    finishes(move || device.device.poll(wgt::PollType::Poll).unwrap());
    release.send(()).unwrap();
    presenter.join().unwrap();
}

#[test]
fn presenting_marks_frames_with_an_id() {
    let fixture = Fixture::new();
    let device = fixture.device();
    fixture.configure(&device);
    let marked = [
        Event::Marker(7, ReflexMarker::PresentStart),
        Event::Present,
        Event::Marker(7, ReflexMarker::PresentEnd),
    ];
    for (frame_id, expected) in [
        (Some(7), &marked[..]),
        (Some(0), &[Event::Present]),
        (None, &[Event::Present]),
    ] {
        fixture.surface.get_current_texture().unwrap();
        fixture
            .surface
            .present_with_damage_and_reflex_frame_id(&[], frame_id)
            .unwrap();
        let events = core::mem::take(&mut fixture.script.lock().unwrap().events);
        assert_eq!(events, expected);
    }
}

#[test]
fn present_reflex_handle_tracks_its_owner_across_configuration() {
    let fixture = Fixture::new();
    let owner = ReflexOwner::new(&fixture.surface);
    let handle = owner.handle();
    assert!(handle.is_same_surface(&handle.clone()));
    assert!(handle.is_same_surface(&owner.handle()));
    assert_eq!(Arc::strong_count(&fixture.surface), 1);
    assert_eq!(
        handle.set_reflex_marker(0, ReflexMarker::SimulationStart),
        Err(ReflexError::InvalidFrameId)
    );
    assert_eq!(handle.reflex_sleep(), Err(ReflexError::SurfaceUnconfigured));
    let device = fixture.device();
    fixture.configure(&device);
    assert_eq!(handle.reflex_sleep(), Ok(()));
    assert_eq!(
        handle.reflex_sleep_mode(),
        fixture.surface.reflex_sleep_mode()
    );
    assert_eq!(handle.reflex_timings(), Ok(Vec::new()));
    handle.set_reflex_sleep_mode(ReflexSleepMode::OFF).unwrap();
    handle
        .set_reflex_marker(1, ReflexMarker::SimulationStart)
        .unwrap();
    assert_eq!(
        fixture.script.lock().unwrap().events,
        [Event::Marker(1, ReflexMarker::SimulationStart)]
    );

    // A frame can keep the core surface alive after its public owner goes away.
    drop(owner);
    let replacement = ReflexOwner::new(&fixture.surface);
    assert!(!handle.is_same_surface(&replacement.handle()));
    assert_eq!(replacement.handle().reflex_sleep(), Ok(()));
    assert_eq!(handle.reflex_sleep_mode(), ReflexSleepMode::OFF);
    let stale = Err(ReflexError::SurfaceUnconfigured);
    assert_eq!(handle.reflex_sleep(), stale);
    assert_eq!(handle.set_reflex_sleep_mode(ReflexSleepMode::OFF), stale);
    assert_eq!(
        handle.set_reflex_marker(1, ReflexMarker::InputSample),
        stale
    );
    assert_eq!(handle.reflex_timings().map(drop), stale);
}

#[test]
fn present_reflex_drop_cancels_and_drains_sleep_before_releasing_surface() {
    finishes(|| {
        let fixture = Fixture::new();
        let device = fixture.device();
        fixture.configure(&device);
        let owner = ReflexOwner::new(&fixture.surface);
        let handle = owner.handle();
        let weak = Arc::downgrade(&fixture.surface);
        let entered = Arc::new(Barrier::new(2));
        let sleeping = Arc::clone(&entered);
        let (cancel, cancelled) = mpsc::channel();
        let (release, released) = mpsc::channel();
        fixture.script.lock().unwrap().on_sleep = Some(Box::new(move |closing| {
            sleeping.wait();
            while !closing.load(Ordering::Acquire) {
                thread::yield_now();
            }
            cancel.send(()).unwrap();
            released.recv_timeout(TIMEOUT).unwrap();
        }));

        let worker = handle.clone();
        let sleep = thread::spawn(move || worker.reflex_sleep());
        entered.wait();
        let surface = fixture.surface;
        let (done, drained) = mpsc::channel();
        let teardown = thread::spawn(move || {
            drop(owner);
            assert_eq!(Arc::strong_count(&surface), 1);
            drop(surface);
            done.send(()).unwrap();
        });
        cancelled.recv_timeout(TIMEOUT).unwrap();
        // Cancellation is visible, but the call still holds its lease.
        assert_eq!(handle.reflex_sleep(), Err(ReflexError::SurfaceUnconfigured));
        assert_eq!(handle.reflex_sleep_mode(), ReflexSleepMode::OFF);
        assert_eq!(drained.try_recv(), Err(mpsc::TryRecvError::Empty));
        release.send(()).unwrap();
        drained.recv_timeout(TIMEOUT).unwrap();
        assert!(weak.upgrade().is_none());
        assert_eq!(sleep.join().unwrap(), Err(ReflexError::SurfaceUnconfigured));
        teardown.join().unwrap();
    });
}

#[test]
fn present_reflex_loss_callback_can_reenter_and_drop_the_owner() {
    type Call = fn(&ReflexHandle) -> Result<(), ReflexError>;
    let calls: [Call; 4] = [
        ReflexHandle::reflex_sleep,
        |handle| handle.set_reflex_sleep_mode(ReflexSleepMode::OFF),
        |handle| handle.set_reflex_marker(1, ReflexMarker::InputSample),
        |handle| handle.reflex_timings().map(drop),
    ];
    for call in calls {
        let fixture = Fixture::new();
        let device = fixture.device();
        fixture.configure(&device);
        fixture.lose(&device);
        let owner = ReflexOwner::new(&fixture.surface);
        let handle = owner.handle();
        let callback = handle.clone();
        let surface = fixture.surface;
        let weak = Arc::downgrade(&surface);
        let (sender, called) = mpsc::channel();
        device.device.set_device_lost_closure(Box::new(move |_, _| {
            assert_eq!(callback.reflex_sleep(), Err(ReflexError::DeviceLost));
            drop(owner);
            drop(surface);
            assert!(weak.upgrade().is_none());
            assert_eq!(
                callback.reflex_sleep(),
                Err(ReflexError::SurfaceUnconfigured)
            );
            sender.send(()).unwrap();
        }));
        assert_eq!(
            finishes(move || call(&handle)),
            Err(ReflexError::DeviceLost)
        );
        called.try_recv().unwrap();
    }
}

#[test]
fn present_reflex_panic_releases_the_lease() {
    let fixture = Fixture::new();
    let device = fixture.device();
    fixture.configure(&device);
    let owner = ReflexOwner::new(&fixture.surface);
    let handle = owner.handle();
    fixture.script.lock().unwrap().before_reflex = Some(Box::new(|| panic!("driver panic")));
    assert!(thread::spawn(move || handle.reflex_sleep()).join().is_err());
    finishes(move || drop(owner));
    assert_eq!(Arc::strong_count(&fixture.surface), 1);
}

#[test]
fn present_reflex_last_device_can_drop_the_surface_owner() {
    #[derive(Clone, Copy)]
    enum Call {
        Sleep,
        Mode,
        Reconfigured,
        Panic,
    }

    for call in [Call::Sleep, Call::Mode, Call::Reconfigured, Call::Panic] {
        finishes(move || {
            let fixture = Fixture::new();
            let (first, next) = (fixture.device(), fixture.device());
            fixture.configure(&first);
            let owner = ReflexOwner::new(&fixture.surface);
            let handle = owner.handle();
            let surface = Arc::clone(&fixture.surface);
            let weak_surface = Arc::downgrade(&surface);
            let weak_device = Arc::downgrade(&first.device);
            // Destruction of this uncalled closure drops the public surface.
            first.device.set_device_lost_closure(Box::new(move |_, _| {
                drop((owner, surface));
                panic!("the device was never lost");
            }));

            let (entered, paused) = mpsc::channel();
            let (resume, released) = mpsc::channel();
            let pause: Hook = Box::new(move || {
                entered.send(()).unwrap();
                released.recv_timeout(TIMEOUT).unwrap();
                assert!(!matches!(call, Call::Panic), "driver panic");
            });
            if matches!(call, Call::Reconfigured) {
                fixture.script.lock().unwrap().before_reflex = Some(pause);
            } else {
                fixture.script.lock().unwrap().after_reflex = Some(pause);
            }
            let worker = thread::spawn(move || match call {
                Call::Mode => assert_ne!(handle.reflex_sleep_mode(), ReflexSleepMode::OFF),
                Call::Reconfigured => {
                    assert_eq!(handle.reflex_sleep(), Err(ReflexError::SurfaceUnconfigured))
                }
                Call::Sleep | Call::Panic => handle.reflex_sleep().unwrap(),
            });
            paused.recv_timeout(TIMEOUT).unwrap();
            fixture.configure(&next);
            drop(first);
            drop(fixture);
            assert_eq!(weak_device.strong_count(), 1);
            resume.send(()).unwrap();
            assert_eq!(worker.join().is_err(), matches!(call, Call::Panic));
            assert!(weak_device.upgrade().is_none());
            assert!(weak_surface.upgrade().is_none());
        });
    }
}
