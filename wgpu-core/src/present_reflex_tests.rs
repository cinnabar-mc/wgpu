//! Checks Reflex calls against concurrent configurations and device-lost callbacks.
//!
//! The noop backend runs with a surface and adapter that wrap its own. The surface follows the
//! contract of [`hal::Surface::set_reflex_sleep_mode`], and lets a test act at chosen points.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{any::Any, time::Duration};
use std::{
    sync::{mpsc, Mutex as StdMutex},
    thread,
};

use hal::{noop::DeviceCall, Instance as _};
use wgt::{ReflexError, ReflexMarker, ReflexSleepMode};

use crate::{
    device::{queue::Queue, Device, DeviceError},
    instance::{Adapter, Instance, Surface},
    lock::{rank, Mutex},
    present::ConfigureSurfaceError,
};

const TIMEOUT: Duration = Duration::from_secs(10);

type Hook = Box<dyn FnOnce() + Send>;

/// Identifies a device by the address of its hal device.
fn address(device: &dyn hal::DynDevice) -> usize {
    core::ptr::from_ref(device).cast::<()>() as usize
}

#[derive(Default)]
struct Script {
    configured_for: Option<usize>,
    /// Devices on which every call fails.
    lost: Vec<usize>,
    /// Runs in the next `configure`, once the surface is unconfigured.
    on_configure: Option<Hook>,
    /// Runs in the next Reflex call, before it uses the configuration.
    before_reflex: Option<Hook>,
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
        Err(hal::SurfaceError::Timeout)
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
    fn set_reflex_marker(
        &self,
        device: &dyn hal::DynDevice,
        _frame_id: u64,
        _marker: ReflexMarker,
    ) -> Result<(), ReflexError> {
        self.reflex(device, ())
    }
    fn reflex_timings(
        &self,
        device: &dyn hal::DynDevice,
    ) -> Result<Vec<wgt::ReflexFrameReport>, ReflexError> {
        self.reflex(device, Vec::new())
    }
}

/// The noop adapter, but with support for surfaces.
struct TestAdapter(Box<dyn hal::DynAdapter>);

impl hal::DynResource for TestAdapter {
    fn as_any(&self) -> &dyn Any {
        self.0.as_any()
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self.0.as_any_mut()
    }
}

impl hal::DynAdapter for TestAdapter {
    unsafe fn open(
        &self,
        features: wgt::Features,
        limits: &wgt::Limits,
        memory_hints: &wgt::MemoryHints,
    ) -> Result<hal::DynOpenDevice, hal::DeviceError> {
        unsafe { self.0.open(features, limits, memory_hints) }
    }
    unsafe fn texture_format_capabilities(
        &self,
        format: wgt::TextureFormat,
    ) -> hal::TextureFormatCapabilities {
        unsafe { self.0.texture_format_capabilities(format) }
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
        unsafe { self.0.get_presentation_timestamp() }
    }
    fn get_ordered_buffer_usages(&self) -> wgt::BufferUses {
        self.0.get_ordered_buffer_usages()
    }
    fn get_ordered_texture_usages(&self) -> wgt::TextureUses {
        self.0.get_ordered_texture_usages()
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

struct TestDevice {
    device: Arc<Device>,
    queue: Arc<Queue>,
}

impl TestDevice {
    /// Makes the device report its loss in `call`.
    fn lose_in(&self, call: DeviceCall) {
        let device = self.device.raw().as_any();
        let device = device.downcast_ref::<hal::noop::Context>().unwrap();
        device.lose_in(call);
    }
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
        exposed.adapter = Box::new(TestAdapter(exposed.adapter));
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

    fn device(&self) -> TestDevice {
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
        TestDevice { device, queue }
    }

    fn configure(&self, device: &TestDevice) {
        self.surface.configure(&device.device, &config()).unwrap();
    }

    fn lose(&self, device: &TestDevice) {
        let address = address(device.device.raw());
        self.script.lock().unwrap().lost.push(address);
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
    device: &TestDevice,
    replacement: &TestDevice,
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
            device.lose_in(call);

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
    device.lose_in(DeviceCall::GetFenceValue);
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
    let reconfigure = |fixture: &Fixture, device: &TestDevice| -> Hook {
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
