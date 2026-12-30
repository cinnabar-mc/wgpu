use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{ffi::c_void, mem::offset_of, sync::atomic::Ordering, time::Duration};
use std::sync::{LazyLock, OnceLock};

use bytemuck::Zeroable;
use hashbrown::HashMap;
use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
use wgpu_sync::{
    atomic::{AtomicBool, AtomicU64},
    Mutex,
};
use windows::{core::Interface as _, Win32::Graphics::Direct3D12};

const fn nvapi_version<T>(version: u32) -> u32 {
    (size_of::<T>() as u32) | (version << 16)
}

#[repr(C)]
#[derive(Zeroable)]
struct SetSleepModeParamsV1 {
    version: u32,
    low_latency_mode: u8,
    low_latency_boost: u8,
    padding: [u8; 2],
    minimum_interval_us: u32,
    use_markers_to_optimize: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

impl From<wgt::ReflexSleepMode> for SetSleepModeParamsV1 {
    fn from(mode: wgt::ReflexSleepMode) -> Self {
        Self {
            version: nvapi_version::<Self>(1),
            low_latency_mode: u8::from(mode.mode != wgt::ReflexMode::Off),
            low_latency_boost: u8::from(mode.mode == wgt::ReflexMode::OnBoost),
            minimum_interval_us: mode.minimum_interval_us,
            ..Self::zeroed()
        }
    }
}

#[repr(C)]
#[derive(Zeroable)]
struct GetSleepStatusParamsV1 {
    version: u32,
    _reserved: [u8; 132],
}

#[repr(C)]
#[derive(Zeroable)]
struct LatencyMarkerParamsV1 {
    version: u32,
    padding: u32,
    frame_id: u64,
    marker_type: i32,
    padding2: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

impl LatencyMarkerParamsV1 {
    fn new(frame_id: u64, marker: wgt::ReflexMarker) -> Result<Self, wgt::ReflexError> {
        if frame_id == 0 {
            return Err(wgt::ReflexError::InvalidFrameId);
        }
        Ok(Self {
            version: nvapi_version::<Self>(1),
            frame_id,
            marker_type: match marker {
                wgt::ReflexMarker::SimulationStart => 0,
                wgt::ReflexMarker::SimulationEnd => 1,
                wgt::ReflexMarker::RenderSubmitStart => 2,
                wgt::ReflexMarker::RenderSubmitEnd => 3,
                wgt::ReflexMarker::PresentStart => 4,
                wgt::ReflexMarker::PresentEnd => 5,
                wgt::ReflexMarker::InputSample => 6,
                wgt::ReflexMarker::TriggerFlash => 7,
            },
            ..Self::zeroed()
        })
    }
}

#[repr(C)]
#[derive(Zeroable)]
struct LatencyFrameReport {
    frame_id: u64,
    input_sample_time: u64,
    sim_start_time: u64,
    sim_end_time: u64,
    render_submit_start_time: u64,
    render_submit_end_time: u64,
    present_start_time: u64,
    present_end_time: u64,
    driver_start_time: u64,
    driver_end_time: u64,
    os_render_queue_start_time: u64,
    os_render_queue_end_time: u64,
    gpu_render_start_time: u64,
    gpu_render_end_time: u64,
    gpu_active_render_time_us: u32,
    gpu_frame_time_us: u32,
    camera_constructed_time: u64,
    cross_adapter_copy_time_us: u32,
    ai_frame_time_us: u32,
    reserved: [u8; 104],
}

#[repr(C)]
#[derive(Zeroable)]
struct LatencyResultParamsV1 {
    version: u32,
    padding: u32,
    frame_reports: [LatencyFrameReport; 64],
    reserved: [u8; 32],
}

impl LatencyResultParamsV1 {
    /// Boxed because it takes 15 KiB.
    fn new() -> Box<Self> {
        let mut params = bytemuck::zeroed_box::<Self>();
        params.version = nvapi_version::<Self>(1);
        params
    }

    fn reports(&self) -> Vec<wgt::ReflexFrameReport> {
        // NVAPI places the newest completed frame in slot 63.
        self.frame_reports
            .iter()
            .filter(|r| {
                r.frame_id != 0
                    || r.input_sample_time != 0
                    || r.sim_start_time != 0
                    || r.present_start_time != 0
            })
            .map(|r| wgt::ReflexFrameReport {
                frame_id: r.frame_id,
                input_sample_time_us: r.input_sample_time,
                sim_start_time_us: r.sim_start_time,
                sim_end_time_us: r.sim_end_time,
                render_submit_start_time_us: r.render_submit_start_time,
                render_submit_end_time_us: r.render_submit_end_time,
                present_start_time_us: r.present_start_time,
                present_end_time_us: r.present_end_time,
                driver_start_time_us: r.driver_start_time,
                driver_end_time_us: r.driver_end_time,
                os_render_queue_start_time_us: r.os_render_queue_start_time,
                os_render_queue_end_time_us: r.os_render_queue_end_time,
                gpu_render_start_time_us: r.gpu_render_start_time,
                gpu_render_end_time_us: r.gpu_render_end_time,
                gpu_active_render_time_us: r.gpu_active_render_time_us,
                gpu_frame_time_us: r.gpu_frame_time_us,
            })
            .collect()
    }
}

const _: () = {
    assert!(size_of::<SetSleepModeParamsV1>() == 44);
    assert!(nvapi_version::<SetSleepModeParamsV1>(1) == 0x0001_002C);
    assert!(offset_of!(SetSleepModeParamsV1, version) == 0);
    assert!(offset_of!(SetSleepModeParamsV1, low_latency_mode) == 4);
    assert!(offset_of!(SetSleepModeParamsV1, low_latency_boost) == 5);
    assert!(offset_of!(SetSleepModeParamsV1, padding) == 6);
    assert!(offset_of!(SetSleepModeParamsV1, minimum_interval_us) == 8);
    assert!(offset_of!(SetSleepModeParamsV1, use_markers_to_optimize) == 12);
    assert!(offset_of!(SetSleepModeParamsV1, use_min_queue_time) == 13);
    assert!(offset_of!(SetSleepModeParamsV1, reserved) == 14);

    assert!(size_of::<GetSleepStatusParamsV1>() == 136);
    assert!(nvapi_version::<GetSleepStatusParamsV1>(1) == 0x0001_0088);
    assert!(offset_of!(GetSleepStatusParamsV1, version) == 0);

    assert!(size_of::<LatencyMarkerParamsV1>() == 88);
    assert!(nvapi_version::<LatencyMarkerParamsV1>(1) == 0x0001_0058);
    assert!(offset_of!(LatencyMarkerParamsV1, version) == 0);
    assert!(offset_of!(LatencyMarkerParamsV1, padding) == 4);
    assert!(offset_of!(LatencyMarkerParamsV1, frame_id) == 8);
    assert!(offset_of!(LatencyMarkerParamsV1, marker_type) == 16);
    assert!(offset_of!(LatencyMarkerParamsV1, padding2) == 20);
    assert!(offset_of!(LatencyMarkerParamsV1, reserved0) == 24);
    assert!(offset_of!(LatencyMarkerParamsV1, reserved) == 32);

    assert!(size_of::<LatencyFrameReport>() == 240);
    assert!(offset_of!(LatencyFrameReport, frame_id) == 0);
    assert!(offset_of!(LatencyFrameReport, input_sample_time) == 8);
    assert!(offset_of!(LatencyFrameReport, sim_start_time) == 16);
    assert!(offset_of!(LatencyFrameReport, sim_end_time) == 24);
    assert!(offset_of!(LatencyFrameReport, render_submit_start_time) == 32);
    assert!(offset_of!(LatencyFrameReport, render_submit_end_time) == 40);
    assert!(offset_of!(LatencyFrameReport, present_start_time) == 48);
    assert!(offset_of!(LatencyFrameReport, present_end_time) == 56);
    assert!(offset_of!(LatencyFrameReport, driver_start_time) == 64);
    assert!(offset_of!(LatencyFrameReport, driver_end_time) == 72);
    assert!(offset_of!(LatencyFrameReport, os_render_queue_start_time) == 80);
    assert!(offset_of!(LatencyFrameReport, os_render_queue_end_time) == 88);
    assert!(offset_of!(LatencyFrameReport, gpu_render_start_time) == 96);
    assert!(offset_of!(LatencyFrameReport, gpu_render_end_time) == 104);
    assert!(offset_of!(LatencyFrameReport, gpu_active_render_time_us) == 112);
    assert!(offset_of!(LatencyFrameReport, gpu_frame_time_us) == 116);
    assert!(offset_of!(LatencyFrameReport, camera_constructed_time) == 120);
    assert!(offset_of!(LatencyFrameReport, cross_adapter_copy_time_us) == 128);
    assert!(offset_of!(LatencyFrameReport, ai_frame_time_us) == 132);
    assert!(offset_of!(LatencyFrameReport, reserved) == 136);

    assert!(size_of::<LatencyResultParamsV1>() == 15400);
    assert!(nvapi_version::<LatencyResultParamsV1>(1) == 0x0001_3C28);
    assert!(offset_of!(LatencyResultParamsV1, version) == 0);
    assert!(offset_of!(LatencyResultParamsV1, padding) == 4);
    assert!(offset_of!(LatencyResultParamsV1, frame_reports) == 8);
    assert!(offset_of!(LatencyResultParamsV1, reserved) == 15368);
};

type QueryInterface = unsafe extern "C" fn(u32) -> *mut c_void;
type Initialize = unsafe extern "C" fn() -> i32;
type Sleep = unsafe extern "C" fn(*mut c_void) -> i32;
type DeviceCall<T> = unsafe extern "C" fn(*mut c_void, *mut T) -> i32;

struct NvApiLib {
    _library: Library,
    set_sleep_mode: DeviceCall<SetSleepModeParamsV1>,
    get_sleep_status: DeviceCall<GetSleepStatusParamsV1>,
    sleep: Sleep,
    set_latency_marker: DeviceCall<LatencyMarkerParamsV1>,
    get_latency: DeviceCall<LatencyResultParamsV1>,
}

impl NvApiLib {
    fn get() -> Option<&'static Self> {
        static NVAPI: OnceLock<Option<NvApiLib>> = OnceLock::new();
        NVAPI.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        let library =
            unsafe { Library::load_with_flags("nvapi64.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()? };
        let query = unsafe {
            *library
                .get::<QueryInterface>(b"nvapi_QueryInterface\0")
                .ok()?
        };

        // Each NVAPI interface ID fixes the C signature. A null address means unsupported.
        macro_rules! resolve {
            ($id:expr, $ty:ty) => {
                unsafe { core::mem::transmute::<*mut c_void, Option<$ty>>(query($id)) }?
            };
        }

        let initialize = resolve!(0x0150_E828, Initialize);
        let api = Self {
            set_sleep_mode: resolve!(0xAC1C_A9E0, DeviceCall<SetSleepModeParamsV1>),
            get_sleep_status: resolve!(0xAEF9_6CA1, DeviceCall<GetSleepStatusParamsV1>),
            sleep: resolve!(0x852C_D1D2, Sleep),
            set_latency_marker: resolve!(0xD998_4C05, DeviceCall<LatencyMarkerParamsV1>),
            get_latency: resolve!(0x1A58_7F9C, DeviceCall<LatencyResultParamsV1>),
            _library: library,
        };
        (unsafe { initialize() } == 0).then_some(api)
    }
}

pub(super) fn device_supports_sleep(raw_device: &Direct3D12::ID3D12Device) -> bool {
    let Some(api) = NvApiLib::get() else {
        return false;
    };
    let mut params = GetSleepStatusParamsV1::zeroed();
    params.version = nvapi_version::<GetSleepStatusParamsV1>(1);
    unsafe { (api.get_sleep_status)(raw_device.as_raw(), &mut params) == 0 }
}

fn check_status(status: i32) -> Result<(), wgt::ReflexError> {
    match status {
        0 => Ok(()),
        -104 => Err(wgt::ReflexError::Unsupported),
        -179 => Err(wgt::ReflexError::DeviceLost),
        -191 => Err(wgt::ReflexError::Timeout),
        _ => Err(wgt::ReflexError::DriverError(status)),
    }
}

/// A mode that was set on a surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModeRequest {
    mode: wgt::ReflexSleepMode,
    /// The position among all requests, starting at 1. Surfaces on one native device share its
    /// mode, so a surface may only restore a request if none has been made since.
    order: u64,
}

impl ModeRequest {
    fn new(mode: wgt::ReflexSleepMode) -> Self {
        static NEXT_ORDER: AtomicU64 = AtomicU64::new(1);
        Self {
            mode,
            order: NEXT_ORDER.fetch_add(1, Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct ReflexState {
    applied_mode: wgt::ReflexSleepMode,
    /// The surface that disables the mode when it is detached.
    owner_surface_id: Option<u64>,
    /// The [`ModeRequest::order`] of the newest request for this device.
    newest_request: u64,
}

impl ReflexState {
    fn set_mode(&mut self, surface_id: u64, request: ModeRequest) {
        self.applied_mode = request.mode;
        self.owner_surface_id = request.mode.is_enabled().then_some(surface_id);
        self.newest_request = request.order;
    }

    fn detach_surface(
        &mut self,
        surface_id: u64,
        disable: impl FnOnce() -> Result<(), wgt::ReflexError>,
    ) -> Result<(), wgt::ReflexError> {
        if self.owner_surface_id == Some(surface_id) {
            self.owner_surface_id = None;
            disable()?;
            self.applied_mode = wgt::ReflexSleepMode::OFF;
        }
        Ok(())
    }
}

static DEVICES: LazyLock<Mutex<HashMap<usize, Weak<Dx12ReflexDevice>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct Dx12ReflexDevice {
    api: &'static NvApiLib,
    raw_device: Direct3D12::ID3D12Device,
    sleep_gate: Mutex<()>,
    state: Mutex<ReflexState>,
}

impl Drop for Dx12ReflexDevice {
    fn drop(&mut self) {
        let key = self.raw_device.as_raw() as usize;
        let mut devices = DEVICES.lock();
        if devices
            .get(&key)
            .is_some_and(|weak| core::ptr::eq(weak.as_ptr(), self))
        {
            devices.remove(&key);
        }
    }
}

impl Dx12ReflexDevice {
    pub(super) fn new_for_nvidia(raw_device: Direct3D12::ID3D12Device) -> Option<Arc<Self>> {
        if !device_supports_sleep(&raw_device) {
            return None;
        }
        let key = raw_device.as_raw() as usize;
        let mut devices = DEVICES.lock();
        if let Some(device) = devices.get(&key).and_then(Weak::upgrade) {
            return Some(device);
        }
        let device = Arc::new(Self {
            api: NvApiLib::get()?,
            raw_device,
            sleep_gate: Mutex::new(()),
            state: Mutex::default(),
        });
        devices.insert(key, Arc::downgrade(&device));
        Some(device)
    }

    fn apply_mode(&self, mode: wgt::ReflexSleepMode) -> Result<(), wgt::ReflexError> {
        let mut params = SetSleepModeParamsV1::from(mode);
        check_status(unsafe { (self.api.set_sleep_mode)(self.raw_device.as_raw(), &mut params) })
    }

    fn set_sleep_mode(
        &self,
        surface_id: u64,
        mode: wgt::ReflexSleepMode,
    ) -> Result<ModeRequest, wgt::ReflexError> {
        let mut state = self.state.lock();
        self.apply_mode(mode)?;
        let request = ModeRequest::new(mode);
        state.set_mode(surface_id, request);
        Ok(request)
    }

    /// Applies an earlier request again, unless it has been superseded. Returns whether it was
    /// applied.
    fn restore_sleep_mode(
        &self,
        surface_id: u64,
        request: ModeRequest,
    ) -> Result<bool, wgt::ReflexError> {
        let mut state = self.state.lock();
        if state.newest_request > request.order {
            return Ok(false);
        }
        self.apply_mode(request.mode)?;
        state.set_mode(surface_id, request);
        Ok(true)
    }

    pub(super) fn applied_mode(&self) -> wgt::ReflexSleepMode {
        self.state.lock().applied_mode
    }

    fn detach_surface(&self, surface_id: u64) {
        if let Err(err) = self
            .state
            .lock()
            .detach_surface(surface_id, || self.apply_mode(wgt::ReflexSleepMode::OFF))
        {
            log::warn!("Failed to disable NVIDIA Reflex on surface detach: {err}");
        }
    }

    pub(super) fn set_marker(
        &self,
        frame_id: u64,
        marker: wgt::ReflexMarker,
    ) -> Result<(), wgt::ReflexError> {
        let mut params = LatencyMarkerParamsV1::new(frame_id, marker)?;
        check_status(unsafe {
            (self.api.set_latency_marker)(self.raw_device.as_raw(), &mut params)
        })
    }

    pub(super) fn timings(&self) -> Result<Vec<wgt::ReflexFrameReport>, wgt::ReflexError> {
        let mut params = LatencyResultParamsV1::new();
        check_status(unsafe { (self.api.get_latency)(self.raw_device.as_raw(), &mut *params) })?;
        Ok(params.reports())
    }
}

/// The device a surface is configured for, with its [`super::Device::device_id`].
enum ActiveDevice {
    Unconfigured,
    Unsupported(u64),
    Supported(u64, Arc<Dx12ReflexDevice>),
}

/// The Reflex state of a surface.
///
/// `requested` is locked before `active`, and both before [`Dx12ReflexDevice::state`].
pub(super) struct SurfaceReflex {
    surface_id: u64,
    active: Mutex<ActiveDevice>,
    /// The last mode set on this surface, to restore it when the surface is configured again.
    requested: Mutex<ModeRequest>,
}

impl SurfaceReflex {
    pub(super) fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            surface_id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            active: Mutex::new(ActiveDevice::Unconfigured),
            requested: Mutex::default(),
        }
    }

    /// Returns the Reflex device if the surface is configured for `device`.
    pub(super) fn device(
        &self,
        device: &super::Device,
    ) -> Result<Arc<Dx12ReflexDevice>, wgt::ReflexError> {
        match &*self.active.lock() {
            ActiveDevice::Supported(id, reflex) if *id == device.device_id => {
                Ok(Arc::clone(reflex))
            }
            ActiveDevice::Unsupported(id) if *id == device.device_id => {
                Err(wgt::ReflexError::Unsupported)
            }
            _ => Err(wgt::ReflexError::SurfaceUnconfigured),
        }
    }

    pub(super) fn set_sleep_mode(
        &self,
        device: &super::Device,
        mode: wgt::ReflexSleepMode,
    ) -> Result<(), wgt::ReflexError> {
        let mut requested = self.requested.lock();
        *requested = self.device(device)?.set_sleep_mode(self.surface_id, mode)?;
        Ok(())
    }

    pub(super) fn sleep(&self, device: &super::Device) -> Result<(), wgt::ReflexError> {
        self.sleep_cancellable(device, &AtomicBool::new(false))
    }

    pub(super) fn sleep_cancellable(
        &self,
        device: &super::Device,
        closing: &AtomicBool,
    ) -> Result<(), wgt::ReflexError> {
        // A gate is shared by all surfaces of the device. Only cancel this caller.
        let is_enabled = || {
            if closing.load(Ordering::Acquire) {
                return Err(wgt::ReflexError::SurfaceUnconfigured);
            }
            Ok(self.device(device)?.applied_mode().is_enabled())
        };
        let reflex = self.device(device)?;
        let _gate = loop {
            if !is_enabled()? {
                return Ok(());
            }
            if let Some(gate) = reflex.sleep_gate.try_lock_for(Duration::from_millis(100)) {
                break gate;
            }
        };
        if !is_enabled()? {
            return Ok(());
        }
        check_status(unsafe { (reflex.api.sleep)(reflex.raw_device.as_raw()) })
    }

    /// Activates the device the surface has been configured for, and restores the surface's mode
    /// unless the mode of the device has been set through another surface since.
    pub(super) fn attach(&self, device: &super::Device) -> Result<(), crate::DeviceError> {
        let mut requested = self.requested.lock();
        let active = match &device.reflex {
            Some(reflex) => {
                // A surface without a mode must not disable another's.
                if requested.mode.is_enabled() {
                    match reflex.restore_sleep_mode(self.surface_id, *requested) {
                        Ok(true) => {}
                        Ok(false) => *requested = ModeRequest::default(),
                        Err(wgt::ReflexError::DeviceLost) => return Err(crate::DeviceError::Lost),
                        Err(err) => {
                            log::warn!("Failed to restore NVIDIA Reflex mode: {err}");
                            *requested = ModeRequest::default();
                        }
                    }
                }
                ActiveDevice::Supported(device.device_id, Arc::clone(reflex))
            }
            None => ActiveDevice::Unsupported(device.device_id),
        };
        *self.active.lock() = active;
        Ok(())
    }

    /// Deactivates the device, and disables its mode if this surface was the last to enable it.
    pub(super) fn detach(&self) {
        // Serialize with setters that have already cloned the active device.
        let _requested = self.requested.lock();
        let old = core::mem::replace(&mut *self.active.lock(), ActiveDevice::Unconfigured);
        if let ActiveDevice::Supported(_, reflex) = old {
            reflex.detach_surface(self.surface_id);
        }
    }
}

impl Drop for SurfaceReflex {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Adapter as _, Instance as _};

    const ON: wgt::ReflexSleepMode = wgt::ReflexSleepMode::new(wgt::ReflexMode::On, 0);

    #[test]
    fn marker_parameters() {
        use wgt::ReflexMarker::*;

        assert!(matches!(
            LatencyMarkerParamsV1::new(0, SimulationStart),
            Err(wgt::ReflexError::InvalidFrameId)
        ));
        for (marker, expected) in [
            (SimulationStart, 0),
            (SimulationEnd, 1),
            (RenderSubmitStart, 2),
            (RenderSubmitEnd, 3),
            (PresentStart, 4),
            (PresentEnd, 5),
            (InputSample, 6),
            (TriggerFlash, 7),
        ] {
            let params = LatencyMarkerParamsV1::new(u64::MAX, marker).unwrap();
            assert_eq!(params.version, 0x0001_0058);
            assert_eq!(params.frame_id, u64::MAX);
            assert_eq!(params.marker_type, expected);
            assert_eq!(params.reserved0, 0);
            assert_eq!(params.reserved, [0; 56]);
        }
    }

    #[test]
    fn sleep_parameters() {
        use wgt::ReflexMode::*;

        for (mode, enabled, boost) in [(Off, 0, 0), (On, 1, 0), (OnBoost, 1, 1)] {
            for interval in [0, 16_667, u32::MAX] {
                let params = SetSleepModeParamsV1::from(wgt::ReflexSleepMode::new(mode, interval));
                assert_eq!(params.version, 0x0001_002C);
                assert_eq!(params.low_latency_mode, enabled);
                assert_eq!(params.low_latency_boost, boost);
                assert_eq!(params.minimum_interval_us, interval);
                assert_eq!(params.use_markers_to_optimize, 0);
                assert_eq!(params.use_min_queue_time, 0);
                assert_eq!(params.reserved, [0; 30]);
            }
        }
    }

    #[test]
    fn filters_empty_reports_and_keeps_partial_frames() {
        let mut params = LatencyResultParamsV1::new();
        assert_eq!(params.version, 0x0001_3C28);
        assert_eq!(params.reserved, [0; 32]);
        assert!(params.reports().is_empty());

        params.frame_reports[0].frame_id = 42;
        params.frame_reports[1].gpu_frame_time_us = 123;
        params.frame_reports[2].input_sample_time = 100;
        params.frame_reports[3].sim_start_time = 200;
        params.frame_reports[63].present_start_time = 300;
        let reports = params.reports();
        assert_eq!(reports.len(), 4);
        assert_eq!(reports[0].frame_id, 42);
        assert_eq!(reports[1].input_sample_time_us, 100);
        assert_eq!(reports[2].sim_start_time_us, 200);
        assert_eq!(reports[3].present_start_time_us, 300);
    }

    #[test]
    fn converts_all_timestamps_and_durations_oldest_first() {
        let mut params = LatencyResultParamsV1::new();
        params.frame_reports[0].frame_id = 1;
        params.frame_reports[63] = LatencyFrameReport {
            frame_id: 64,
            input_sample_time: 101,
            sim_start_time: 102,
            sim_end_time: 103,
            render_submit_start_time: 104,
            render_submit_end_time: 105,
            present_start_time: 106,
            present_end_time: 107,
            driver_start_time: 108,
            driver_end_time: 109,
            os_render_queue_start_time: 110,
            os_render_queue_end_time: 111,
            gpu_render_start_time: 112,
            gpu_render_end_time: 113,
            gpu_active_render_time_us: 114,
            gpu_frame_time_us: 115,
            ..LatencyFrameReport::zeroed()
        };
        assert_eq!(
            params.reports(),
            [
                wgt::ReflexFrameReport {
                    frame_id: 1,
                    ..Default::default()
                },
                wgt::ReflexFrameReport {
                    frame_id: 64,
                    input_sample_time_us: 101,
                    sim_start_time_us: 102,
                    sim_end_time_us: 103,
                    render_submit_start_time_us: 104,
                    render_submit_end_time_us: 105,
                    present_start_time_us: 106,
                    present_end_time_us: 107,
                    driver_start_time_us: 108,
                    driver_end_time_us: 109,
                    os_render_queue_start_time_us: 110,
                    os_render_queue_end_time_us: 111,
                    gpu_render_start_time_us: 112,
                    gpu_render_end_time_us: 113,
                    gpu_active_render_time_us: 114,
                    gpu_frame_time_us: 115,
                }
            ]
        );
    }

    #[test]
    fn only_the_last_enabled_surface_disables_sleep_on_detach() {
        let mut state = ReflexState::default();
        let pacing = wgt::ReflexSleepMode::new(wgt::ReflexMode::Off, 16_667);
        state.set_mode(1, ModeRequest::new(ON));
        state.set_mode(2, ModeRequest::new(pacing));
        state
            .detach_surface(1, || panic!("non-owner disabled sleep"))
            .unwrap();
        assert_eq!(state.applied_mode, pacing);
        assert_eq!(state.owner_surface_id, Some(2));
        let mut disabled = false;
        state
            .detach_surface(2, || {
                disabled = true;
                Ok(())
            })
            .unwrap();
        assert!(disabled);
        assert_eq!(state.applied_mode, wgt::ReflexSleepMode::OFF);
        assert_eq!(state.owner_surface_id, None);
        state
            .detach_surface(2, || panic!("disabled twice"))
            .unwrap();
    }

    #[test]
    fn disabling_clears_ownership_and_failed_detach_keeps_applied_mode() {
        let mut state = ReflexState::default();
        state.set_mode(1, ModeRequest::new(ON));
        state.set_mode(2, ModeRequest::new(wgt::ReflexSleepMode::OFF));
        assert_eq!(state.owner_surface_id, None);
        state.set_mode(1, ModeRequest::new(ON));
        let failure = Err(wgt::ReflexError::DriverError(-1));
        assert_eq!(state.detach_surface(1, || failure), failure);
        assert_eq!(state.owner_surface_id, None);
        assert_eq!(state.applied_mode, ON);
    }

    #[test]
    fn propagates_driver_status() {
        assert_eq!(check_status(0), Ok(()));
        assert_eq!(check_status(-104), Err(wgt::ReflexError::Unsupported));
        assert_eq!(check_status(-179), Err(wgt::ReflexError::DeviceLost));
        assert_eq!(check_status(-191), Err(wgt::ReflexError::Timeout));
        for code in [-1, 1] {
            assert_eq!(check_status(code), Err(wgt::ReflexError::DriverError(code)));
        }
    }

    /// The mode last sent to [`fake_set_sleep_mode`]. The driver's mode is device-wide.
    static DRIVER_MODE: Mutex<wgt::ReflexSleepMode> = Mutex::new(wgt::ReflexSleepMode::OFF);

    unsafe extern "C" fn fake_set_sleep_mode(
        _device: *mut c_void,
        params: *mut SetSleepModeParamsV1,
    ) -> i32 {
        let params = unsafe { &*params };
        let mode = match (params.low_latency_mode, params.low_latency_boost) {
            (0, 0) => wgt::ReflexMode::Off,
            (1, 0) => wgt::ReflexMode::On,
            (1, 1) => wgt::ReflexMode::OnBoost,
            _ => return -5,
        };
        *DRIVER_MODE.lock() = wgt::ReflexSleepMode::new(mode, params.minimum_interval_us);
        0
    }
    unsafe extern "C" fn fake_sleep(_device: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn fake_call<T>(_device: *mut c_void, _params: *mut T) -> i32 {
        0
    }

    /// Opens two devices, which share the native device of their adapter. The instance has to
    /// outlive them.
    fn devices() -> Option<(super::super::Instance, [super::super::Device; 2])> {
        let instance = unsafe {
            super::super::Instance::init(&crate::InstanceDescriptor {
                name: "Reflex test",
                flags: wgt::InstanceFlags::empty(),
                memory_budget_thresholds: wgt::MemoryBudgetThresholds::default(),
                backend_options: wgt::BackendOptions::default(),
                telemetry: None,
                display: None,
            })
        }
        .ok();
        let exposed = instance
            .as_ref()
            .and_then(|instance| unsafe { instance.enumerate_adapters(None) }.pop());
        let (Some(instance), Some(exposed)) = (instance, exposed) else {
            std::eprintln!("missing fixture: DX12 adapter for Reflex");
            return None;
        };
        let open = || {
            let (features, limits) = (wgt::Features::empty(), &exposed.capabilities.limits);
            unsafe { exposed.adapter.open(features, limits, &Default::default()) }
                .expect("test device opens")
                .device
        };
        let devices = [open(), open()];
        Some((instance, devices))
    }

    /// Gives `devices`, which must share a native device, the Reflex state of a fake driver.
    fn use_fake_driver(
        devices: &mut [super::super::Device],
        set_sleep_mode: DeviceCall<SetSleepModeParamsV1>,
    ) -> Arc<Dx12ReflexDevice> {
        let library = unsafe {
            Library::load_with_flags("kernel32.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap()
        };
        let reflex = Arc::new(Dx12ReflexDevice {
            api: Box::leak(Box::new(NvApiLib {
                _library: library,
                set_sleep_mode,
                get_sleep_status: fake_call,
                sleep: fake_sleep,
                set_latency_marker: fake_call,
                get_latency: fake_call,
            })),
            raw_device: devices[0].raw.clone(),
            sleep_gate: Mutex::new(()),
            state: Mutex::default(),
        });
        for device in devices {
            device.reflex = Some(Arc::clone(&reflex));
        }
        reflex
    }

    /// Reconfigures a surface like `wgpu-core`, which unconfigures it first.
    fn resize(surface: &SurfaceReflex, device: &super::super::Device) {
        surface.detach();
        surface.detach();
        surface.attach(device).unwrap();
    }

    #[test]
    fn resizing_restores_a_mode_only_if_no_other_surface_changed_it() {
        const OFF: wgt::ReflexSleepMode = wgt::ReflexSleepMode::OFF;
        const BOOST: wgt::ReflexSleepMode = wgt::ReflexSleepMode::new(wgt::ReflexMode::OnBoost, 0);
        let driver_mode = || *DRIVER_MODE.lock();
        let Some((_instance, mut devices)) = devices() else {
            return;
        };
        let reflex = use_fake_driver(&mut devices, fake_set_sleep_mode);
        let target = &devices[0];
        let surface = || {
            let surface = SurfaceReflex::new();
            surface.attach(target).unwrap();
            surface
        };

        // A surface that keeps its mode restores it, even next to other surfaces.
        let a = surface();
        a.set_sleep_mode(target, ON).unwrap();
        a.detach();
        assert_eq!(driver_mode(), OFF);
        a.attach(target).unwrap();
        assert_eq!(driver_mode(), ON);
        let b = surface();
        resize(&b, target);
        assert_eq!(driver_mode(), ON);
        resize(&a, target);
        assert_eq!(driver_mode(), ON);

        // Another surface's newer mode survives, including when it is `OFF`.
        for newer in [OFF, BOOST] {
            a.set_sleep_mode(target, ON).unwrap();
            b.set_sleep_mode(target, newer).unwrap();
            for _ in 0..2 {
                resize(&a, target);
                assert_eq!(driver_mode(), newer);
                assert_eq!(reflex.applied_mode(), newer);
            }
            resize(&b, target);
            assert_eq!(driver_mode(), newer);
        }

        // So does the reset when the surface that made the newer request is dropped.
        a.set_sleep_mode(target, ON).unwrap();
        b.set_sleep_mode(target, BOOST).unwrap();
        drop(b);
        assert_eq!(driver_mode(), OFF);
        resize(&a, target);
        assert_eq!(driver_mode(), OFF);

        // A request made while the other surface is unconfigured is newer, too.
        let b = surface();
        a.set_sleep_mode(target, ON).unwrap();
        a.detach();
        b.set_sleep_mode(target, BOOST).unwrap();
        a.attach(target).unwrap();
        assert_eq!(driver_mode(), BOOST);

        // The surface can take over again.
        a.set_sleep_mode(target, ON).unwrap();
        resize(&a, target);
        assert_eq!(driver_mode(), ON);
        drop(b);
        assert_eq!(driver_mode(), ON);
        drop(a);
        assert_eq!(driver_mode(), OFF);
    }

    /// Devices of one adapter share its native device, but a surface belongs to only one of them.
    #[test]
    fn calls_for_another_device_are_rejected() {
        const ERROR: wgt::ReflexError = wgt::ReflexError::SurfaceUnconfigured;
        let Some((_instance, mut devices)) = devices() else {
            return;
        };
        let surface = SurfaceReflex::new();
        let assert_rejected = |device: &super::super::Device| {
            assert_eq!(surface.device(device).err(), Some(ERROR));
            assert_eq!(surface.set_sleep_mode(device, ON), Err(ERROR));
            assert_eq!(surface.sleep(device), Err(ERROR));
        };
        // The adapter may support Reflex.
        for device in &mut devices {
            device.reflex = None;
        }
        assert_rejected(&devices[0]);
        surface.attach(&devices[0]).unwrap();
        assert_rejected(&devices[1]);
        assert_eq!(
            surface.sleep(&devices[0]),
            Err(wgt::ReflexError::Unsupported)
        );

        use_fake_driver(&mut devices, fake_call);
        surface.attach(&devices[0]).unwrap();
        assert_rejected(&devices[1]);
        assert_eq!(surface.sleep(&devices[0]), Ok(()));
    }

    #[test]
    fn waiting_for_another_sleep_ends_on_cancellation_or_detach() {
        let Some((_instance, mut devices)) = devices() else {
            return;
        };
        let reflex = use_fake_driver(&mut devices, fake_call);
        let (surface, other) = (SurfaceReflex::new(), SurfaceReflex::new());
        surface.attach(&devices[0]).unwrap();
        other.attach(&devices[0]).unwrap();
        // The other surface keeps Reflex on.
        other.set_sleep_mode(&devices[0], ON).unwrap();
        for cancel in [true, false] {
            let closing = AtomicBool::new(false);
            let (sender, results) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                // Dropped before the waiter is joined, so that a failure doesn't hang.
                let _other_sleep = reflex.sleep_gate.lock();
                scope.spawn(|| {
                    sender.send(None).unwrap();
                    sender
                        .send(Some(surface.sleep_cancellable(&devices[0], &closing)))
                        .unwrap();
                });
                assert_eq!(results.recv(), Ok(None));
                // The call waits for longer than a slice.
                assert!(results.recv_timeout(Duration::from_millis(150)).is_err());
                if cancel {
                    closing.store(true, Ordering::Release);
                } else {
                    surface.detach();
                }
                let result = results.recv_timeout(Duration::from_secs(10));
                let expected = Err(wgt::ReflexError::SurfaceUnconfigured);
                assert_eq!(result, Ok(Some(expected)));
            });
            assert_eq!(other.sleep(&devices[0]), Ok(()));
        }
    }
}
