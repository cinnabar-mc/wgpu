//! Runs Reflex surfaces on a fake `VK_NV_low_latency2` driver.
//!
//! The fake wraps whichever Vulkan driver is present. It adds the extensions Reflex needs and
//! replaces the swapchain functions, so no window or NVIDIA GPU is needed. It logs the calls whose
//! order matters, and detects calls that use a swapchain without external synchronization.
//!
//! Waits for a sleep that is never signaled return immediately, and only add up their timeouts.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    ffi::{c_char, c_void, CStr},
    mem::transmute,
    sync::atomic::Ordering,
    time::Duration,
};
use std::{
    sync::{mpsc, Condvar, Mutex as StdMutex, MutexGuard, OnceLock},
    thread,
    time::Instant,
};

use ash::{khr, nv, vk, vk::Handle as _};
use wgt::{ReflexCapabilities, ReflexError, ReflexMarker, ReflexMode, ReflexSleepMode};

use super::{SwapchainReflexState, TEARDOWN_TIMEOUT_NS};
use crate::{
    vulkan::pnext_chain::find_in_chain, Adapter as _, Device as _, Instance as _, Queue as _,
    Surface as _,
};

const PRESENT_ID2: &CStr = c"VK_KHR_present_id2";
const PRESENT_ID_FEATURES: vk::StructureType =
    vk::StructureType::PHYSICAL_DEVICE_PRESENT_ID_FEATURES_KHR;
const PRESENT_ID2_FEATURES: vk::StructureType = vk::StructureType::from_raw(1_000_479_002);

const ON: ReflexSleepMode = ReflexSleepMode::new(ReflexMode::On, 0);

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    CreateDevice,
    DestroyDevice,
    DeviceWaitIdle,
    CreateSwapchain,
    DestroySwapchain,
    Acquire,
    Present,
    SetMode,
    SetMarker,
    Sleep,
    Timings,
    WaitForSleep,
    DestroySleepSemaphore,
    QuerySurface,
}

#[derive(Default)]
struct Driver {
    // Behavior chosen by a test.
    /// The features of the present ID extensions, or `None` to leave out the extension.
    present_id: Option<bool>,
    present_id2: Option<bool>,
    /// Never signal sleeps.
    stuck: bool,
    /// See [`block`].
    block: Option<Call>,

    // Observations.
    calls: Vec<Call>,
    /// The total timeout of waits for sleeps that weren't signaled.
    waited_ns: u64,
    sleep_semaphores: Vec<vk::Semaphore>,
    /// Swapchains being used by a call that needs external synchronization.
    in_use: Vec<vk::SwapchainKHR>,
    unsynchronized: bool,
    swapchains: u64,
    /// The extensions and features of the last created device.
    device_extensions: Vec<Vec<u8>>,
    device_features: Vec<vk::StructureType>,
}

static DRIVER: StdMutex<Option<Driver>> = StdMutex::new(None);
static CHANGED: Condvar = Condvar::new();

fn driver<T>(access: impl FnOnce(&mut Driver) -> T) -> T {
    let result = access(DRIVER.lock().unwrap().as_mut().expect("no test is running"));
    CHANGED.notify_all();
    result
}

/// Waits until `condition` holds. Panics after [`TIMEOUT`].
fn wait_until(condition: impl Fn(&Driver) -> bool) {
    let (_driver, timeout) = CHANGED
        .wait_timeout_while(DRIVER.lock().unwrap(), TIMEOUT, |driver| {
            !condition(driver.as_ref().unwrap())
        })
        .unwrap();
    assert!(!timeout.timed_out());
}

/// Like [`wait_until`], for state that changes without a driver call.
fn poll_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

/// Keeps calls of one kind from returning until the result is dropped, even by a failed test.
fn block(call: Call) -> impl Sized {
    driver(|driver| driver.block = Some(call));
    scopeguard::guard((), |()| driver(|driver| driver.block = None))
}

/// Logs a call, and blocks if the test asks for it.
fn enter(call: Call) {
    driver(|driver| driver.calls.push(call));
    wait_until(|driver| driver.block != Some(call));
}

/// Like [`enter`], for calls that need `swapchain` to be externally synchronized.
fn enter_synchronized(call: Call, swapchain: vk::SwapchainKHR) -> impl Sized {
    driver(|driver| {
        driver.unsynchronized |= driver.in_use.contains(&swapchain);
        driver.in_use.push(swapchain);
    });
    enter(call);
    scopeguard::guard(swapchain, |swapchain| {
        driver(|driver| {
            let index = driver.in_use.iter().position(|&s| s == swapchain).unwrap();
            driver.in_use.remove(index);
        })
    })
}

struct RealDriver {
    entry: ash::Entry,
    instance: ash::InstanceFnV1_0,
    get_features2: vk::PFN_vkGetPhysicalDeviceFeatures2,
}

static REAL: OnceLock<RealDriver> = OnceLock::new();

fn real() -> &'static RealDriver {
    REAL.get().unwrap()
}

/// Casts a function returned by the real driver to its type.
macro_rules! real_device_fn {
    ($device:expr, $name:literal, $ty:ty) => {
        transmute::<vk::PFN_vkVoidFunction, Option<$ty>>((real().instance.get_device_proc_addr)(
            $device,
            $name.as_ptr(),
        ))
        .unwrap()
    };
}

unsafe extern "system" fn get_instance_proc_addr(
    instance: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let fake = match unsafe { CStr::from_ptr(name) }.to_bytes() {
        b"vkGetDeviceProcAddr" => get_device_proc_addr as *const c_void,
        b"vkEnumerateDeviceExtensionProperties" => {
            enumerate_device_extension_properties as *const c_void
        }
        b"vkGetPhysicalDeviceFeatures2" | b"vkGetPhysicalDeviceFeatures2KHR" => {
            get_physical_device_features2 as *const c_void
        }
        b"vkCreateDevice" => create_device as *const c_void,
        b"vkDestroySurfaceKHR" => destroy_surface as *const c_void,
        b"vkGetPhysicalDeviceSurfaceSupportKHR" => get_surface_support as *const c_void,
        b"vkGetPhysicalDeviceSurfaceCapabilitiesKHR" => get_surface_capabilities as *const c_void,
        b"vkGetPhysicalDeviceSurfaceFormatsKHR" => get_surface_formats as *const c_void,
        b"vkGetPhysicalDeviceSurfacePresentModesKHR" => get_surface_present_modes as *const c_void,
        _ => return unsafe { (real().entry.static_fn().get_instance_proc_addr)(instance, name) },
    };
    unsafe { transmute::<*const c_void, vk::PFN_vkVoidFunction>(fake) }
}

unsafe extern "system" fn get_device_proc_addr(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let fake = match unsafe { CStr::from_ptr(name) }.to_bytes() {
        b"vkDestroyDevice" => destroy_device as *const c_void,
        b"vkDeviceWaitIdle" => device_wait_idle as *const c_void,
        b"vkDestroySemaphore" => destroy_semaphore as *const c_void,
        b"vkWaitSemaphores" | b"vkWaitSemaphoresKHR" => wait_semaphores as *const c_void,
        b"vkCreateSwapchainKHR" => create_swapchain as *const c_void,
        b"vkDestroySwapchainKHR" => destroy_swapchain as *const c_void,
        b"vkGetSwapchainImagesKHR" => get_swapchain_images as *const c_void,
        b"vkAcquireNextImageKHR" => acquire_next_image as *const c_void,
        b"vkQueuePresentKHR" => queue_present as *const c_void,
        b"vkSetLatencySleepModeNV" => set_latency_sleep_mode as *const c_void,
        b"vkSetLatencyMarkerNV" => set_latency_marker as *const c_void,
        b"vkLatencySleepNV" => latency_sleep as *const c_void,
        b"vkGetLatencyTimingsNV" => get_latency_timings as *const c_void,
        _ => return unsafe { (real().instance.get_device_proc_addr)(device, name) },
    };
    unsafe { transmute::<*const c_void, vk::PFN_vkVoidFunction>(fake) }
}

/// Implements the Vulkan convention for returning arrays.
unsafe fn write_array<T: Copy>(items: &[T], count: *mut u32, output: *mut T) -> vk::Result {
    unsafe {
        if output.is_null() {
            *count = items.len() as u32;
            return vk::Result::SUCCESS;
        }
        let written = items.len().min(*count as usize);
        output.copy_from_nonoverlapping(items.as_ptr(), written);
        *count = written as u32;
        if written < items.len() {
            vk::Result::INCOMPLETE
        } else {
            vk::Result::SUCCESS
        }
    }
}

unsafe extern "system" fn enumerate_device_extension_properties(
    physical_device: vk::PhysicalDevice,
    layer: *const c_char,
    count: *mut u32,
    properties: *mut vk::ExtensionProperties,
) -> vk::Result {
    let real = real().instance.enumerate_device_extension_properties;
    let mut extensions = Vec::new();
    unsafe {
        let mut count = 0;
        let _ = real(physical_device, layer, &mut count, core::ptr::null_mut());
        extensions.resize(count as usize, vk::ExtensionProperties::default());
        let _ = real(physical_device, layer, &mut count, extensions.as_mut_ptr());
    }
    let fakes = driver(|driver| {
        [
            (khr::swapchain::NAME, true, 70),
            (nv::low_latency2::NAME, true, 3),
            (khr::present_id::NAME, driver.present_id.is_some(), 1),
            (PRESENT_ID2, driver.present_id2.is_some(), 1),
        ]
    });
    for (name, supported, version) in fakes {
        extensions.retain(|extension| extension.extension_name_as_c_str() != Ok(name));
        if supported {
            extensions.push(
                vk::ExtensionProperties::default()
                    .extension_name(name)
                    .unwrap()
                    .spec_version(version),
            );
        }
    }
    unsafe { write_array(&extensions, count, properties) }
}

/// Sets the `VkBool32` of a present ID features struct, if it is in the chain.
unsafe fn set_present_id_feature(chain: *const c_void, s_type: vk::StructureType, value: bool) {
    // `VkPhysicalDevicePresentId2FeaturesKHR` has the same layout.
    if let Some(features) = unsafe { find_in_chain(chain, s_type) } {
        let features = features.cast::<vk::PhysicalDevicePresentIdFeaturesKHR>();
        unsafe { (*features.as_ptr()).present_id = value.into() };
    }
}

unsafe extern "system" fn get_physical_device_features2(
    physical_device: vk::PhysicalDevice,
    features: *mut vk::PhysicalDeviceFeatures2<'_>,
) {
    let (present_id, present_id2) = driver(|driver| (driver.present_id, driver.present_id2));
    unsafe {
        (real().get_features2)(physical_device, features);
        let chain = (*features).p_next;
        set_present_id_feature(chain, PRESENT_ID_FEATURES, present_id == Some(true));
        set_present_id_feature(chain, PRESENT_ID2_FEATURES, present_id2 == Some(true));
    }
}

unsafe extern "system" fn create_device(
    physical_device: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    device: *mut vk::Device,
) -> vk::Result {
    unsafe {
        let mut info = *info;
        let names = core::slice::from_raw_parts(
            info.pp_enabled_extension_names,
            info.enabled_extension_count as usize,
        );
        let mut features = Vec::new();
        let mut next = info.p_next.cast::<vk::BaseInStructure<'_>>();
        while let Some(header) = next.as_ref() {
            features.push(header.s_type);
            next = header.p_next;
        }
        driver(|driver| {
            driver.device_extensions = names
                .iter()
                .map(|&name| CStr::from_ptr(name).to_bytes().to_vec())
                .collect();
            driver.device_features = features;
        });
        enter(Call::CreateDevice);

        // The real driver rejects extensions and features it doesn't have.
        let names = names
            .iter()
            .copied()
            .filter(|&name| {
                ![
                    khr::swapchain::NAME,
                    nv::low_latency2::NAME,
                    khr::present_id::NAME,
                    PRESENT_ID2,
                ]
                .contains(&CStr::from_ptr(name))
            })
            .collect::<Vec<_>>();
        info.enabled_extension_count = names.len() as u32;
        info.pp_enabled_extension_names = names.as_ptr();
        for s_type in [PRESENT_ID_FEATURES, PRESENT_ID2_FEATURES] {
            set_present_id_feature(info.p_next, s_type, false);
        }
        (real().instance.create_device)(physical_device, &info, allocator, device)
    }
}

unsafe extern "system" fn destroy_surface(
    _instance: vk::Instance,
    _surface: vk::SurfaceKHR,
    _allocator: *const vk::AllocationCallbacks<'_>,
) {
}

unsafe extern "system" fn get_surface_support(
    _physical_device: vk::PhysicalDevice,
    _family: u32,
    _surface: vk::SurfaceKHR,
    supported: *mut vk::Bool32,
) -> vk::Result {
    enter(Call::QuerySurface);
    unsafe { *supported = vk::TRUE };
    vk::Result::SUCCESS
}

unsafe extern "system" fn get_surface_capabilities(
    _physical_device: vk::PhysicalDevice,
    _surface: vk::SurfaceKHR,
    capabilities: *mut vk::SurfaceCapabilitiesKHR,
) -> vk::Result {
    enter(Call::QuerySurface);
    unsafe {
        *capabilities = vk::SurfaceCapabilitiesKHR {
            min_image_count: 2,
            ..Default::default()
        }
    };
    vk::Result::SUCCESS
}

unsafe extern "system" fn get_surface_formats(
    _physical_device: vk::PhysicalDevice,
    _surface: vk::SurfaceKHR,
    count: *mut u32,
    formats: *mut vk::SurfaceFormatKHR,
) -> vk::Result {
    enter(Call::QuerySurface);
    let format = vk::SurfaceFormatKHR {
        format: vk::Format::B8G8R8A8_UNORM,
        color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
    };
    unsafe { write_array(&[format], count, formats) }
}

unsafe extern "system" fn get_surface_present_modes(
    _physical_device: vk::PhysicalDevice,
    _surface: vk::SurfaceKHR,
    count: *mut u32,
    modes: *mut vk::PresentModeKHR,
) -> vk::Result {
    enter(Call::QuerySurface);
    unsafe { write_array(&[vk::PresentModeKHR::FIFO], count, modes) }
}

unsafe extern "system" fn destroy_device(
    device: vk::Device,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    enter(Call::DestroyDevice);
    unsafe {
        real_device_fn!(device, c"vkDestroyDevice", vk::PFN_vkDestroyDevice)(device, allocator)
    }
}

unsafe extern "system" fn device_wait_idle(device: vk::Device) -> vk::Result {
    enter(Call::DeviceWaitIdle);
    unsafe { real_device_fn!(device, c"vkDeviceWaitIdle", vk::PFN_vkDeviceWaitIdle)(device) }
}

unsafe extern "system" fn destroy_semaphore(
    device: vk::Device,
    semaphore: vk::Semaphore,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    if driver(|driver| driver.sleep_semaphores.contains(&semaphore)) {
        driver(|driver| driver.sleep_semaphores.retain(|&s| s != semaphore));
        enter(Call::DestroySleepSemaphore);
    }
    unsafe {
        real_device_fn!(device, c"vkDestroySemaphore", vk::PFN_vkDestroySemaphore)(
            device, semaphore, allocator,
        )
    }
}

unsafe extern "system" fn wait_semaphores(
    device: vk::Device,
    info: *const vk::SemaphoreWaitInfo<'_>,
    timeout_ns: u64,
) -> vk::Result {
    let real = unsafe { real_device_fn!(device, c"vkWaitSemaphores", vk::PFN_vkWaitSemaphores) };
    let semaphore = unsafe { *(*info).p_semaphores };
    if !driver(|driver| driver.sleep_semaphores.contains(&semaphore)) {
        return unsafe { real(device, info, timeout_ns) };
    }
    enter(Call::WaitForSleep);
    let result = unsafe { real(device, info, 0) };
    if result == vk::Result::TIMEOUT {
        driver(|driver| driver.waited_ns += timeout_ns);
    }
    result
}

unsafe extern "system" fn create_swapchain(
    _device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    _allocator: *const vk::AllocationCallbacks<'_>,
    swapchain: *mut vk::SwapchainKHR,
) -> vk::Result {
    let _synchronized = enter_synchronized(Call::CreateSwapchain, unsafe { (*info).old_swapchain });
    let handle = driver(|driver| {
        driver.swapchains += 1;
        driver.swapchains
    });
    unsafe { *swapchain = vk::SwapchainKHR::from_raw(handle) };
    vk::Result::SUCCESS
}

unsafe extern "system" fn destroy_swapchain(
    _device: vk::Device,
    swapchain: vk::SwapchainKHR,
    _allocator: *const vk::AllocationCallbacks<'_>,
) {
    let _synchronized = enter_synchronized(Call::DestroySwapchain, swapchain);
}

unsafe extern "system" fn get_swapchain_images(
    _device: vk::Device,
    _swapchain: vk::SwapchainKHR,
    count: *mut u32,
    images: *mut vk::Image,
) -> vk::Result {
    let handles = [1, 2, 3].map(vk::Image::from_raw);
    unsafe { write_array(&handles, count, images) }
}

unsafe extern "system" fn acquire_next_image(
    _device: vk::Device,
    swapchain: vk::SwapchainKHR,
    _timeout: u64,
    _semaphore: vk::Semaphore,
    _fence: vk::Fence,
    index: *mut u32,
) -> vk::Result {
    let _synchronized = enter_synchronized(Call::Acquire, swapchain);
    unsafe { *index = 0 };
    vk::Result::SUCCESS
}

unsafe extern "system" fn queue_present(
    _queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> vk::Result {
    let _synchronized = enter_synchronized(Call::Present, unsafe { *(*info).p_swapchains });
    vk::Result::SUCCESS
}

unsafe extern "system" fn set_latency_sleep_mode(
    _device: vk::Device,
    _swapchain: vk::SwapchainKHR,
    _info: *const vk::LatencySleepModeInfoNV<'_>,
) -> vk::Result {
    enter(Call::SetMode);
    vk::Result::SUCCESS
}

unsafe extern "system" fn set_latency_marker(
    _device: vk::Device,
    _swapchain: vk::SwapchainKHR,
    _info: *const vk::SetLatencyMarkerInfoNV<'_>,
) {
    enter(Call::SetMarker);
}

unsafe extern "system" fn latency_sleep(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *const vk::LatencySleepInfoNV<'_>,
) -> vk::Result {
    let _synchronized = enter_synchronized(Call::Sleep, swapchain);
    let info = unsafe { &*info };
    let stuck = driver(|driver| {
        if !driver.sleep_semaphores.contains(&info.signal_semaphore) {
            driver.sleep_semaphores.push(info.signal_semaphore);
        }
        driver.stuck
    });
    if stuck {
        return vk::Result::SUCCESS;
    }
    unsafe { signal_sleep(device, info.signal_semaphore, info.value) };
    vk::Result::SUCCESS
}

unsafe fn signal_sleep(device: vk::Device, semaphore: vk::Semaphore, value: u64) {
    let info = vk::SemaphoreSignalInfo::default()
        .semaphore(semaphore)
        .value(value);
    let signal =
        unsafe { real_device_fn!(device, c"vkSignalSemaphore", vk::PFN_vkSignalSemaphore) };
    assert_eq!(unsafe { signal(device, &info) }, vk::Result::SUCCESS);
}

unsafe extern "system" fn get_latency_timings(
    _device: vk::Device,
    swapchain: vk::SwapchainKHR,
    info: *mut vk::GetLatencyMarkerInfoNV<'_>,
) {
    let _synchronized = enter_synchronized(Call::Timings, swapchain);
    unsafe { (*info).timing_count = 1 };
}

type Running = MutexGuard<'static, ()>;

/// Installs the fake driver. The tests share it, so they run one at a time.
fn install(present_id: Option<bool>, present_id2: Option<bool>) -> Option<Running> {
    static RUNNING: StdMutex<()> = StdMutex::new(());
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if REAL.get().is_none() {
        let entry = match unsafe { ash::Entry::load() } {
            Ok(entry) => entry,
            Err(error) => {
                std::eprintln!("missing fixture: Vulkan loader for Reflex ({error})");
                return None;
            }
        };
        let info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let info = vk::InstanceCreateInfo::default().application_info(&info);
        let instance = match unsafe { entry.create_instance(&info, None) } {
            Ok(instance) => instance,
            Err(error) => {
                std::eprintln!("missing fixture: Vulkan instance for Reflex ({error})");
                return None;
            }
        };
        // The loader returns the same functions for every instance.
        let _ = REAL.set(RealDriver {
            instance: instance.fp_v1_0().clone(),
            get_features2: instance.fp_v1_1().get_physical_device_features2,
            entry,
        });
    }
    *DRIVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Driver {
        present_id,
        present_id2,
        ..Default::default()
    });
    Some(running)
}

type Exposed = crate::ExposedAdapter<crate::api::Vulkan>;
type Open = crate::OpenDevice<crate::api::Vulkan>;

/// Opens an instance on the fake driver, without surface extensions if it is `headless`.
fn instance(headless: bool) -> Option<(crate::vulkan::Instance, Exposed)> {
    let flags = wgt::InstanceFlags::empty();
    let version = vk::API_VERSION_1_2;
    let static_fn = ash::StaticFn {
        get_instance_proc_addr,
    };
    let instance = unsafe {
        let entry = ash::Entry::from_static_fn(static_fn);
        let mut extensions =
            crate::vulkan::Instance::desired_extensions(&entry, version, flags).unwrap();
        extensions.retain(|name| {
            let name = name.to_str().unwrap();
            !(headless && name.contains("surface"))
                && !name.contains("display")
                && !name.contains("direct_mode")
        });
        let names = extensions
            .iter()
            .map(|name| name.as_ptr())
            .collect::<Vec<_>>();
        let application = vk::ApplicationInfo::default().api_version(version);
        let info = vk::InstanceCreateInfo::default()
            .application_info(&application)
            .enabled_extension_names(&names);
        let raw = entry
            .create_instance(&info, None)
            .expect("test instance opens");
        crate::vulkan::Instance::from_raw(
            entry,
            raw,
            version,
            0,
            None,
            extensions,
            flags,
            wgt::MemoryBudgetThresholds::default(),
            false,
            wgt::VulkanSwapchainKind::Native,
            None,
            None,
        )
    }
    .unwrap();
    let exposed = unsafe { instance.enumerate_adapters(None) }
        .into_iter()
        .find(|exposed| exposed.adapter.private_caps.timeline_semaphores);
    let Some(exposed) = exposed else {
        std::eprintln!("missing fixture: Vulkan adapter with timeline semaphores for Reflex");
        return None;
    };
    Some((instance, exposed))
}

fn open(exposed: &Exposed) -> Open {
    unsafe {
        exposed.adapter.open(
            wgt::Features::empty(),
            &exposed.capabilities.limits,
            &wgt::MemoryHints::default(),
        )
    }
    .expect("test device opens")
}

fn surface(instance: &crate::vulkan::Instance) -> crate::vulkan::Surface {
    instance.create_surface_from_vk_surface_khr(vk::SurfaceKHR::from_raw(1), None)
}

fn configure(surface: &crate::vulkan::Surface, open: &Open) {
    let config = crate::SurfaceConfiguration {
        maximum_frame_latency: 2,
        present_mode: wgt::PresentMode::Mailbox,
        composite_alpha_mode: wgt::CompositeAlphaMode::Opaque,
        format: wgt::TextureFormat::Bgra8Unorm,
        color_space: wgt::SurfaceColorSpace::Srgb,
        extent: wgt::Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        usage: wgt::TextureUses::COLOR_TARGET,
        view_formats: Vec::new(),
    };
    unsafe { surface.configure(&open.device, &config) }.unwrap();
}

/// A configured surface. The fields are in drop order.
struct Fixture {
    surface: crate::vulkan::Surface,
    open: Open,
    exposed: Exposed,
    instance: crate::vulkan::Instance,
    _running: Running,
}

impl Fixture {
    fn new() -> Option<Self> {
        let running = install(Some(true), None)?;
        let (instance, exposed) = instance(false)?;
        let open = open(&exposed);
        let surface = surface(&instance);
        configure(&surface, &open);
        Some(Self {
            surface,
            open,
            exposed,
            instance,
            _running: running,
        })
    }

    fn set_mode(&self, mode: ReflexSleepMode) {
        self.surface
            .set_reflex_sleep_mode(&self.open.device, mode)
            .unwrap();
    }

    fn sleep(&self) -> Result<(), ReflexError> {
        self.surface.reflex_sleep(&self.open.device)
    }

    fn state(&self) -> Arc<SwapchainReflexState> {
        let active = self.surface.reflex_target.read();
        Arc::clone(&active.target(&self.open.device).unwrap().state)
    }

    fn frame(&self) {
        let device = &self.open.device;
        unsafe {
            let fence = device.create_fence().unwrap();
            let frame = self.surface.acquire_texture(None, &fence).unwrap();
            self.open
                .queue
                .present(&self.surface, frame.texture, &[])
                .unwrap();
            device.destroy_fence(fence);
        }
    }
}

/// Returns the logged calls of the given kinds, and clears the log.
fn take_calls(kinds: &[Call]) -> Vec<Call> {
    driver(|driver| {
        let mut calls = core::mem::take(&mut driver.calls);
        calls.retain(|call| kinds.contains(call));
        calls
    })
}

fn take_waited_ns() -> u64 {
    driver(|driver| core::mem::take(&mut driver.waited_ns))
}

fn assert_synchronized() {
    assert!(
        !driver(|driver| driver.unsynchronized),
        "a swapchain was used without external synchronization"
    );
}

#[test]
fn surface_reaches_the_driver() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (surface, device) = (&fixture.surface, &fixture.open.device);
    fixture.set_mode(ON);
    assert_eq!(surface.reflex_sleep_mode(device), ON);
    fixture.sleep().unwrap();
    surface
        .set_reflex_marker(device, 1, ReflexMarker::SimulationStart)
        .unwrap();
    fixture.frame();
    assert_eq!(surface.reflex_timings(device).unwrap().len(), 1);
    configure(surface, &fixture.open);
    assert_eq!(surface.reflex_sleep_mode(device), ON);
    fixture.sleep().unwrap();
    unsafe { surface.unconfigure(device) };
    assert_eq!(fixture.sleep(), Err(ReflexError::SurfaceUnconfigured));
    assert_synchronized();
}

#[test]
fn acquire_and_present_exclude_sleep_and_timings() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (surface, device) = (&fixture.surface, &fixture.open.device);
    fixture.set_mode(ON);
    let state = fixture.state();
    for blocked in [Call::Acquire, Call::Present] {
        take_calls(&[]);
        let during = thread::scope(|scope| {
            let _blocked = block(blocked);
            scope.spawn(|| fixture.frame());
            wait_until(|driver| driver.calls.contains(&blocked));
            scope.spawn(|| fixture.sleep().unwrap());
            scope.spawn(|| surface.reflex_timings(device).unwrap());
            // Each call holds a reference to the lock it waits for, besides the state's own.
            poll_until(|| Arc::strong_count(&state.swapchain_sync) == 3);
            // Modes and markers may be set at any time.
            scope.spawn(|| {
                fixture.set_mode(ON);
                surface
                    .set_reflex_marker(device, 1, ReflexMarker::PresentStart)
                    .unwrap();
            });
            wait_until(|driver| driver.calls.contains(&Call::SetMarker));
            take_calls(&[Call::Sleep, Call::Timings])
        });
        assert_eq!(during, [], "during {blocked:?}");
        let after = take_calls(&[Call::Sleep, Call::Timings]);
        assert!(after.contains(&Call::Sleep) && after.contains(&Call::Timings));
        assert_synchronized();
    }
}

#[test]
fn sleeping_does_not_block_acquire_or_present() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.set_mode(ON);
    thread::scope(|scope| {
        let _blocked = block(Call::WaitForSleep);
        scope.spawn(|| fixture.sleep().unwrap());
        wait_until(|driver| driver.calls.contains(&Call::WaitForSleep));
        scope.spawn(|| fixture.frame());
        wait_until(|driver| driver.calls.contains(&Call::Present));
    });
    assert_synchronized();
}

/// Neither a call made with Reflex off nor one that was already waiting may be held up.
#[test]
fn turning_reflex_off_ends_the_wait_for_another_sleep() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.set_mode(ON);
    let fixture = &fixture;
    thread::scope(|scope| {
        let _blocked = block(Call::WaitForSleep);
        scope.spawn(|| fixture.sleep().unwrap());
        wait_until(|driver| driver.calls.contains(&Call::WaitForSleep));
        let (sender, results) = mpsc::channel();
        let sleep = |sender: mpsc::Sender<_>| scope.spawn(move || sender.send(fixture.sleep()));
        sleep(sender.clone());
        fixture.set_mode(ReflexSleepMode::OFF);
        sleep(sender);
        for _ in 0..2 {
            // The blocked driver call panics after `TIMEOUT`.
            assert_eq!(results.recv_timeout(TIMEOUT / 2), Ok(Ok(())));
        }
    });
    assert_eq!(take_calls(&[Call::Sleep]), [Call::Sleep]);
}

/// The driver may be waiting for the thread that makes the Reflex call.
#[test]
fn reflex_calls_give_up_on_a_stuck_acquire() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.set_mode(ON);
    let results = thread::scope(|scope| {
        let _blocked = block(Call::Acquire);
        scope.spawn(|| fixture.frame());
        wait_until(|driver| driver.calls.contains(&Call::Acquire));
        let sleep = scope.spawn(|| fixture.sleep());
        let timings = fixture.surface.reflex_timings(&fixture.open.device);
        (sleep.join().unwrap(), timings.map(|_| ()))
    });
    let timeout = Err(ReflexError::Timeout);
    assert_eq!(results, (timeout, timeout));
    assert_eq!(fixture.sleep(), Ok(()));
    assert_synchronized();
}

#[test]
fn mode_changes_do_not_affect_an_issued_sleep() {
    const SECOND: u64 = 1_000_000_000;
    let Some(fixture) = Fixture::new() else {
        return;
    };
    driver(|driver| driver.stuck = true);
    fixture.set_mode(ReflexSleepMode::new(ReflexMode::On, 5_000_000));
    assert_eq!(fixture.sleep(), Err(ReflexError::Timeout));
    assert_eq!(take_waited_ns(), 6 * SECOND);

    fixture.set_mode(ON);
    assert_eq!(fixture.sleep(), Err(ReflexError::Timeout));
    assert_eq!(take_waited_ns(), 6 * SECOND);

    fixture.set_mode(ReflexSleepMode::OFF);
    assert_eq!(fixture.sleep(), Ok(()));
    assert_eq!(take_waited_ns(), 0);
    assert_eq!(take_calls(&[Call::Sleep]), [Call::Sleep]);

    let semaphore = driver(|driver| {
        driver.stuck = false;
        driver.sleep_semaphores[0]
    });
    unsafe { signal_sleep(fixture.open.device.shared.raw.handle(), semaphore, 1) };
    fixture.set_mode(ON);
    assert_eq!(fixture.sleep(), Ok(()));
    assert_eq!(take_calls(&[Call::Sleep]), [Call::Sleep]);
}

#[test]
fn a_huge_interval_does_not_delay_releasing_the_swapchain() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (surface, device) = (&fixture.surface, &fixture.open.device);
    driver(|driver| driver.stuck = true);
    fixture.set_mode(ReflexSleepMode::new(ReflexMode::On, u32::MAX));
    let state = fixture.state();
    let sleep = thread::scope(|scope| {
        let blocked = block(Call::WaitForSleep);
        let sleep = scope.spawn(|| fixture.sleep());
        wait_until(|driver| driver.calls.contains(&Call::WaitForSleep));
        scope.spawn(|| unsafe { surface.unconfigure(device) });
        poll_until(|| state.released.load(Ordering::Acquire));
        // The sleep must be left with the last reference.
        drop(state);
        drop(blocked);
        sleep.join().unwrap()
    });
    assert_eq!(sleep, Err(ReflexError::SurfaceUnconfigured));
    assert!(take_waited_ns() <= super::WAIT_SLICE_NS + TEARDOWN_TIMEOUT_NS);
    assert_eq!(device.shared.retired_sleep_semaphores.lock().len(), 1);
}

#[test]
fn unsignaled_semaphores_are_destroyed_before_the_device() {
    const KINDS: [Call; 3] = [
        Call::DestroySwapchain,
        Call::DestroySleepSemaphore,
        Call::DestroyDevice,
    ];
    let Some(fixture) = Fixture::new() else {
        return;
    };
    driver(|driver| driver.stuck = true);
    fixture.set_mode(ON);
    let shared = &fixture.open.device.shared;
    let retired = || shared.retired_sleep_semaphores.lock().len();

    // Each swapchain is released with a sleep the driver never finished.
    for count in 1..=2 {
        assert_eq!(fixture.sleep(), Err(ReflexError::Timeout));
        configure(&fixture.surface, &fixture.open);
        assert_eq!(retired(), count);
        assert_eq!(take_calls(&KINDS), [Call::DestroySwapchain]);
    }

    // One that finishes late is destroyed with the next configuration.
    let first = driver(|driver| driver.sleep_semaphores[0]);
    unsafe { signal_sleep(shared.raw.handle(), first, 1) };
    configure(&fixture.surface, &fixture.open);
    assert_eq!(retired(), 1);
    assert_eq!(
        take_calls(&KINDS),
        [Call::DestroySleepSemaphore, Call::DestroySwapchain]
    );

    let Fixture {
        surface,
        open,
        exposed,
        instance,
        _running,
    } = fixture;
    drop(surface);
    assert_eq!(take_calls(&KINDS), [Call::DestroySwapchain]);
    drop(open);
    assert_eq!(
        take_calls(&KINDS),
        [Call::DestroySleepSemaphore, Call::DestroyDevice]
    );
    assert!(driver(|driver| driver.sleep_semaphores.is_empty()));
    drop((exposed, instance));
}

#[test]
fn sleep_semaphores_are_destroyed_before_their_swapchain() {
    const KINDS: [Call; 4] = [
        Call::DeviceWaitIdle,
        Call::DestroySleepSemaphore,
        Call::CreateSwapchain,
        Call::DestroySwapchain,
    ];
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.set_mode(ON);
    fixture.sleep().unwrap();
    take_calls(&[]);
    configure(&fixture.surface, &fixture.open);
    assert_eq!(take_calls(&KINDS), KINDS);

    // A surface can be dropped without being unconfigured.
    fixture.sleep().unwrap();
    take_calls(&[]);
    let Fixture {
        surface,
        open,
        exposed,
        instance,
        _running,
    } = fixture;
    drop(surface);
    assert_eq!(
        take_calls(&KINDS),
        [Call::DestroySleepSemaphore, Call::DestroySwapchain]
    );
    drop((open, exposed, instance));
}

#[test]
fn calls_for_another_device_do_not_reach_the_driver() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.set_mode(ON);
    let other = open(&fixture.exposed);
    let surface = &fixture.surface;
    take_calls(&[]);
    let unconfigured = ReflexError::SurfaceUnconfigured;
    let device = &other.device;
    assert_eq!(surface.reflex_sleep(device), Err(unconfigured));
    assert_eq!(surface.reflex_timings(device), Err(unconfigured));
    assert_eq!(surface.set_reflex_sleep_mode(device, ON), Err(unconfigured));
    assert_eq!(
        surface.set_reflex_marker(device, 1, ReflexMarker::InputSample),
        Err(unconfigured)
    );
    assert_eq!(surface.reflex_sleep_mode(device), ReflexSleepMode::OFF);
    assert_eq!(
        take_calls(&[Call::Sleep, Call::Timings, Call::SetMode, Call::SetMarker]),
        []
    );
}

#[test]
fn surfaces_of_another_instance_are_not_queried() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let supported = ReflexCapabilities {
        supported: true,
        boost: true,
        markers: true,
        timings: true,
        explicit_submission_ids: false,
    };
    let capabilities = |exposed: &Exposed| unsafe {
        exposed
            .adapter
            .surface_reflex_capabilities(&fixture.surface)
    };
    assert_eq!(capabilities(&fixture.exposed), supported);
    let (_instance, other) = instance(false).unwrap();
    take_calls(&[]);
    assert_eq!(capabilities(&other), ReflexCapabilities::default());
    assert!(unsafe { other.adapter.surface_capabilities(&fixture.surface) }.is_none());
    assert_eq!(take_calls(&[Call::QuerySurface]), []);
}

#[test]
fn devices_are_created_with_one_present_id_extension() {
    let present_ids = || {
        driver(|driver| {
            let extension = |name: &CStr| {
                driver
                    .device_extensions
                    .iter()
                    .filter(|enabled| **enabled == name.to_bytes())
                    .count()
            };
            let features = |s_type| {
                driver
                    .device_features
                    .iter()
                    .filter(|&&enabled| enabled == s_type)
                    .count()
            };
            [
                extension(nv::low_latency2::NAME),
                extension(khr::present_id::NAME),
                features(PRESENT_ID_FEATURES),
                extension(PRESENT_ID2),
                features(PRESENT_ID2_FEATURES),
            ]
        })
    };
    for (present_id, present_id2, headless, expected) in [
        (Some(true), Some(true), false, [1, 1, 1, 0, 0]),
        (Some(false), Some(true), false, [1, 0, 0, 1, 1]),
        (Some(false), Some(false), false, [0; 5]),
        (Some(true), Some(true), true, [0; 5]),
    ] {
        let Some(_running) = install(present_id, present_id2) else {
            return;
        };
        let Some((_instance, exposed)) = instance(headless) else {
            return;
        };
        let opened = open(&exposed);
        assert_eq!(present_ids(), expected);
        let reflex = opened.device.shared.extension_fns.low_latency2.is_some();
        assert_eq!(reflex, expected[0] == 1);
        drop(opened);

        // Callers may already enable the features themselves.
        let mut features = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let opened = unsafe {
            exposed.adapter.open_with_callback(
                wgt::Features::empty(),
                &exposed.capabilities.limits,
                &wgt::MemoryHints::default(),
                Some(Box::new(|args| {
                    *args.create_info = args.create_info.push_next(&mut features);
                })),
            )
        }
        .expect("test device opens");
        assert_eq!(present_ids()[2], 1);
        drop(opened);
    }
}
