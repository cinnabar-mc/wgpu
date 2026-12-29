use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{ffi::c_void, mem::offset_of};
use std::sync::{LazyLock, OnceLock};

use bytemuck::Zeroable;
use hashbrown::HashMap;
use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
use wgpu_sync::Mutex;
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
    low_latency_mode: u8,
    fullscreen_vrr: u8,
    control_panel_vsync: u8,
    sleep_interval_us: u32,
    use_game_sleep: u8,
    fullscreen_iflip: u8,
    fg_multiplier: u8,
    dfg_control: u8,
    dfg_frame_time_target_us: u32,
    reserved: [u8; 114],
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
    fn new() -> Self {
        Self {
            version: nvapi_version::<Self>(1),
            ..Self::zeroed()
        }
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

const fn check_abi() {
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
    assert!(offset_of!(GetSleepStatusParamsV1, low_latency_mode) == 4);
    assert!(offset_of!(GetSleepStatusParamsV1, fullscreen_vrr) == 5);
    assert!(offset_of!(GetSleepStatusParamsV1, control_panel_vsync) == 6);
    assert!(offset_of!(GetSleepStatusParamsV1, sleep_interval_us) == 8);
    assert!(offset_of!(GetSleepStatusParamsV1, use_game_sleep) == 12);
    assert!(offset_of!(GetSleepStatusParamsV1, fullscreen_iflip) == 13);
    assert!(offset_of!(GetSleepStatusParamsV1, fg_multiplier) == 14);
    assert!(offset_of!(GetSleepStatusParamsV1, dfg_control) == 15);
    assert!(offset_of!(GetSleepStatusParamsV1, dfg_frame_time_target_us) == 16);
    assert!(offset_of!(GetSleepStatusParamsV1, reserved) == 20);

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
}

const _: () = check_abi();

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
    let mut params = GetSleepStatusParamsV1 {
        version: nvapi_version::<GetSleepStatusParamsV1>(1),
        ..GetSleepStatusParamsV1::zeroed()
    };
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

#[derive(Default)]
struct ReflexState {
    applied_mode: wgt::ReflexSleepMode,
    owner_surface_id: Option<u64>,
}

impl ReflexState {
    fn set_mode(&mut self, surface_id: u64, mode: wgt::ReflexSleepMode) {
        self.applied_mode = mode;
        self.owner_surface_id = mode.is_enabled().then_some(surface_id);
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

    pub(super) fn set_sleep_mode(
        &self,
        surface_id: u64,
        mode: wgt::ReflexSleepMode,
    ) -> Result<(), wgt::ReflexError> {
        let mut state = self.state.lock();
        self.apply_mode(mode)?;
        state.set_mode(surface_id, mode);
        Ok(())
    }

    pub(super) fn applied_mode(&self) -> wgt::ReflexSleepMode {
        self.state.lock().applied_mode
    }

    pub(super) fn detach_surface(&self, surface_id: u64) {
        if let Err(err) = self
            .state
            .lock()
            .detach_surface(surface_id, || self.apply_mode(wgt::ReflexSleepMode::OFF))
        {
            log::warn!("Failed to disable NVIDIA Reflex on surface detach: {err}");
        }
    }

    pub(super) fn sleep(&self) -> Result<(), wgt::ReflexError> {
        let _gate = self.sleep_gate.lock();
        if !self.applied_mode().is_enabled() {
            return Ok(());
        }
        check_status(unsafe { (self.api.sleep)(self.raw_device.as_raw()) })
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
        check_status(unsafe { (self.api.get_latency)(self.raw_device.as_raw(), &mut params) })?;
        Ok(params.reports())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_layouts_and_versions() {
        check_abi();
    }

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
        state.set_mode(1, wgt::ReflexSleepMode::new(wgt::ReflexMode::On, 0));
        state.set_mode(2, pacing);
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
        let on = wgt::ReflexSleepMode::new(wgt::ReflexMode::On, 0);
        state.set_mode(1, on);
        state.set_mode(2, wgt::ReflexSleepMode::OFF);
        assert_eq!(state.owner_surface_id, None);
        state.set_mode(1, on);
        let failure = Err(wgt::ReflexError::DriverError(-1));
        assert_eq!(state.detach_surface(1, || failure), failure);
        assert_eq!(state.owner_surface_id, None);
        assert_eq!(state.applied_mode, on);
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
}
