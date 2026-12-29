use alloc::{sync::Arc, vec::Vec};
use core::ffi::c_void;

use ash::{nv, vk};
use wgpu_sync::Mutex;
use wgt::{ReflexError, ReflexFrameReport, ReflexMarker, ReflexMode, ReflexSleepMode};

use super::{NativeSwapchain, Swapchain};
use crate::vulkan::{DeviceShared, Surface};

// Revision 1 used a different vkGetLatencyTimingsNV ABI.
pub(in crate::vulkan) const MIN_REVISION: u32 = 2;

pub(in crate::vulkan) fn capabilities(revision: u32) -> wgt::ReflexCapabilities {
    if revision < MIN_REVISION {
        return wgt::ReflexCapabilities::default();
    }
    wgt::ReflexCapabilities {
        supported: true,
        boost: true,
        markers: true,
        timings: true,
        explicit_submission_ids: revision >= 3,
    }
}

/// The chain must be valid for the duration of this call.
pub(super) unsafe fn latency_mode_enable(chain: *const c_void) -> Option<bool> {
    let mut next = chain.cast::<vk::BaseInStructure>();
    while let Some(header) = unsafe { next.as_ref() } {
        if header.s_type == vk::StructureType::SWAPCHAIN_LATENCY_CREATE_INFO_NV {
            let info = unsafe { &*next.cast::<vk::SwapchainLatencyCreateInfoNV>() };
            return Some(info.latency_mode_enable == vk::TRUE);
        }
        next = header.p_next;
    }
    None
}

fn sleep_mode_info(mode: ReflexSleepMode) -> vk::LatencySleepModeInfoNV<'static> {
    vk::LatencySleepModeInfoNV::default()
        .low_latency_mode(mode.mode != ReflexMode::Off)
        .low_latency_boost(mode.mode == ReflexMode::OnBoost)
        .minimum_interval_us(mode.minimum_interval_us)
}

fn latency_marker(marker: ReflexMarker) -> vk::LatencyMarkerNV {
    match marker {
        ReflexMarker::SimulationStart => vk::LatencyMarkerNV::SIMULATION_START,
        ReflexMarker::SimulationEnd => vk::LatencyMarkerNV::SIMULATION_END,
        ReflexMarker::RenderSubmitStart => vk::LatencyMarkerNV::RENDERSUBMIT_START,
        ReflexMarker::RenderSubmitEnd => vk::LatencyMarkerNV::RENDERSUBMIT_END,
        ReflexMarker::PresentStart => vk::LatencyMarkerNV::PRESENT_START,
        ReflexMarker::PresentEnd => vk::LatencyMarkerNV::PRESENT_END,
        ReflexMarker::InputSample => vk::LatencyMarkerNV::INPUT_SAMPLE,
        ReflexMarker::TriggerFlash => vk::LatencyMarkerNV::TRIGGER_FLASH,
    }
}

fn frame_report(report: &vk::LatencyTimingsFrameReportNV<'_>) -> ReflexFrameReport {
    ReflexFrameReport {
        frame_id: report.present_id,
        input_sample_time_us: report.input_sample_time_us,
        sim_start_time_us: report.sim_start_time_us,
        sim_end_time_us: report.sim_end_time_us,
        render_submit_start_time_us: report.render_submit_start_time_us,
        render_submit_end_time_us: report.render_submit_end_time_us,
        present_start_time_us: report.present_start_time_us,
        present_end_time_us: report.present_end_time_us,
        driver_start_time_us: report.driver_start_time_us,
        driver_end_time_us: report.driver_end_time_us,
        os_render_queue_start_time_us: report.os_render_queue_start_time_us,
        os_render_queue_end_time_us: report.os_render_queue_end_time_us,
        gpu_render_start_time_us: report.gpu_render_start_time_us,
        gpu_render_end_time_us: report.gpu_render_end_time_us,
        // Vulkan does not report GPU active or total frame durations.
        ..Default::default()
    }
}

fn driver_error(error: vk::Result) -> ReflexError {
    match error {
        vk::Result::ERROR_DEVICE_LOST => ReflexError::DeviceLost,
        other => ReflexError::DriverError(other.as_raw()),
    }
}

struct ReflexSleepTracker {
    next_signal_value: u64,
    pending_signal_value: Option<u64>,
    applied_mode: ReflexSleepMode,
}

impl ReflexSleepTracker {
    fn allocate_signal(&mut self) -> Result<u64, ReflexError> {
        let value = self.next_signal_value;
        self.next_signal_value = value
            .checked_add(1)
            .ok_or_else(|| driver_error(vk::Result::ERROR_UNKNOWN))?;
        Ok(value)
    }
}

fn wait_timeout_ns(mode: ReflexSleepMode) -> u64 {
    u64::from(mode.minimum_interval_us)
        .saturating_mul(1_000)
        .saturating_add(1_000_000_000)
        .max(1_000_000_000)
}

fn wait_pending(
    tracker: &Mutex<ReflexSleepTracker>,
    wait: impl FnOnce(u64, u64) -> Result<(), ReflexError>,
) -> Result<(), ReflexError> {
    let (value, timeout) = {
        let tracker = tracker.lock();
        let Some(value) = tracker.pending_signal_value else {
            return Ok(());
        };
        (value, wait_timeout_ns(tracker.applied_mode))
    };
    wait(value, timeout)?;
    tracker.lock().pending_signal_value = None;
    Ok(())
}

pub(super) struct SwapchainReflexState {
    device: Arc<DeviceShared>,
    sleep_semaphore: vk::Semaphore,
    tracker: Mutex<ReflexSleepTracker>,
}

impl SwapchainReflexState {
    fn applied_mode(&self) -> ReflexSleepMode {
        self.tracker.lock().applied_mode
    }

    pub(super) fn new(device: &Arc<DeviceShared>) -> Result<Arc<Self>, crate::DeviceError> {
        debug_assert!(device.low_latency2_revision >= MIN_REVISION);
        Ok(Arc::new(Self {
            device: Arc::clone(device),
            sleep_semaphore: device.new_timeline_semaphore("Reflex sleep")?,
            tracker: Mutex::new(ReflexSleepTracker {
                next_signal_value: 1,
                pending_signal_value: None,
                applied_mode: ReflexSleepMode::OFF,
            }),
        }))
    }

    fn extension(&self) -> &nv::low_latency2::Device {
        self.device.extension_fns.low_latency2.as_ref().unwrap()
    }

    fn apply_mode(&self, raw: vk::SwapchainKHR, mode: ReflexSleepMode) -> Result<(), ReflexError> {
        let mut tracker = self.tracker.lock();
        unsafe {
            self.extension()
                .set_latency_sleep_mode(raw, Some(&sleep_mode_info(mode)))
        }
        .map_err(driver_error)?;
        tracker.applied_mode = mode;
        Ok(())
    }

    fn wait(&self, value: u64, timeout_ns: u64) -> Result<(), ReflexError> {
        if self
            .device
            .wait_for_timeline_semaphore(self.sleep_semaphore, value, timeout_ns)
            .map_err(driver_error)?
        {
            Ok(())
        } else {
            Err(ReflexError::Timeout)
        }
    }
}

impl Drop for SwapchainReflexState {
    fn drop(&mut self) {
        if let Some(value) = self.tracker.get_mut().pending_signal_value {
            let timeout = wait_timeout_ns(self.tracker.get_mut().applied_mode);
            match self.wait(value, timeout) {
                Ok(()) | Err(ReflexError::DeviceLost) => {}
                Err(_) => {
                    // Device idle covers queues, so also confirm the driver's sleep signal.
                    if unsafe { self.device.raw.device_wait_idle() }
                        != Err(vk::Result::ERROR_DEVICE_LOST)
                        && !matches!(
                            self.wait(value, timeout),
                            Ok(()) | Err(ReflexError::DeviceLost)
                        )
                    {
                        log::error!("Failed to retire NVIDIA Reflex sleep semaphore");
                        return;
                    }
                }
            }
        }
        unsafe {
            self.device
                .raw
                .destroy_semaphore(self.sleep_semaphore, None)
        };
    }
}

pub(in crate::vulkan) struct VulkanReflexTarget {
    raw_swapchain: vk::SwapchainKHR,
    state: Arc<SwapchainReflexState>,
}

pub(in crate::vulkan) enum VulkanReflexSurfaceState {
    Unconfigured,
    Unsupported,
    Supported(VulkanReflexTarget),
}

impl VulkanReflexSurfaceState {
    pub(in crate::vulkan) fn configured(swapchain: &dyn Swapchain) -> Self {
        let Some(native) = swapchain.as_any().downcast_ref::<NativeSwapchain>() else {
            return Self::Unsupported;
        };
        let Some(state) = &native.reflex else {
            return Self::Unsupported;
        };
        Self::Supported(VulkanReflexTarget {
            raw_swapchain: native.as_raw(),
            state: Arc::clone(state),
        })
    }

    fn target(&self) -> Result<&VulkanReflexTarget, ReflexError> {
        match self {
            Self::Unconfigured => Err(ReflexError::SurfaceUnconfigured),
            Self::Unsupported => Err(ReflexError::Unsupported),
            Self::Supported(target) => Ok(target),
        }
    }

    pub(in crate::vulkan) fn applied_mode(&self) -> ReflexSleepMode {
        self.target()
            .map_or(ReflexSleepMode::OFF, |target| target.state.applied_mode())
    }
}

pub(in crate::vulkan) fn clear_target(surface: &Surface) {
    // Drain sleepers so the last state reference drops while the queue is synchronized.
    let _gate = surface.reflex_sleep_gate.lock();
    *surface.reflex_target.write() = VulkanReflexSurfaceState::Unconfigured;
}

pub(in crate::vulkan) fn restore_mode(
    target: &VulkanReflexSurfaceState,
    mode: ReflexSleepMode,
) -> Result<(), ReflexError> {
    if mode.is_enabled() {
        if let VulkanReflexSurfaceState::Supported(target) = target {
            target.state.apply_mode(target.raw_swapchain, mode)?;
        }
    }
    Ok(())
}

pub(in crate::vulkan) fn set_mode(
    surface: &Surface,
    mode: ReflexSleepMode,
) -> Result<(), ReflexError> {
    let active = surface.reflex_target.read();
    let target = active.target()?;
    let mut requested = surface.requested_reflex_mode.lock();
    target.state.apply_mode(target.raw_swapchain, mode)?;
    *requested = mode;
    Ok(())
}

pub(in crate::vulkan) fn sleep(surface: &Surface) -> Result<(), ReflexError> {
    let _gate = surface.reflex_sleep_gate.lock();
    let reflex = Arc::clone(&surface.reflex_target.read().target()?.state);
    let wait = |value, timeout| reflex.wait(value, timeout);
    wait_pending(&reflex.tracker, wait)?;

    {
        let active = surface.reflex_target.read();
        let target = active.target()?;
        let mut tracker = reflex.tracker.lock();
        if !tracker.applied_mode.is_enabled() {
            return Ok(());
        }
        let value = tracker.allocate_signal()?;
        let info = vk::LatencySleepInfoNV::default()
            .signal_semaphore(reflex.sleep_semaphore)
            .value(value);
        unsafe {
            reflex
                .extension()
                .latency_sleep(target.raw_swapchain, &info)
        }
        .map_err(driver_error)?;
        tracker.pending_signal_value = Some(value);
    }

    wait_pending(&reflex.tracker, wait)
}

pub(in crate::vulkan) fn set_marker(
    surface: &Surface,
    frame_id: u64,
    marker: ReflexMarker,
) -> Result<(), ReflexError> {
    if frame_id == 0 {
        return Err(ReflexError::InvalidFrameId);
    }
    let active = surface.reflex_target.read();
    let target = active.target()?;
    let info = vk::SetLatencyMarkerInfoNV::default()
        .present_id(frame_id)
        .marker(latency_marker(marker));
    unsafe {
        target
            .state
            .extension()
            .set_latency_marker(target.raw_swapchain, &info)
    };
    Ok(())
}

pub(in crate::vulkan) fn timings(surface: &Surface) -> Result<Vec<ReflexFrameReport>, ReflexError> {
    let active = surface.reflex_target.read();
    let target = active.target()?;
    Ok(query_timings(|info| unsafe {
        target
            .state
            .extension()
            .get_latency_timings(target.raw_swapchain, info)
    }))
}

fn query_timings(
    mut query: impl FnMut(&mut vk::GetLatencyMarkerInfoNV<'_>),
) -> Vec<ReflexFrameReport> {
    let mut info = vk::GetLatencyMarkerInfoNV::default();
    query(&mut info);
    let count = info.timing_count.min(256) as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut reports = vec![vk::LatencyTimingsFrameReportNV::default(); count];
    let mut info = vk::GetLatencyMarkerInfoNV::default().timings(&mut reports);
    query(&mut info);
    let written = info.timing_count as usize;
    reports.iter().take(written).map(frame_report).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_revisions() {
        for revision in [0, 1] {
            assert_eq!(capabilities(revision), wgt::ReflexCapabilities::default());
        }
        let revision_two = wgt::ReflexCapabilities {
            supported: true,
            boost: true,
            markers: true,
            timings: true,
            explicit_submission_ids: false,
        };
        assert_eq!(capabilities(2), revision_two);
        for revision in [3, 4] {
            assert_eq!(
                capabilities(revision),
                wgt::ReflexCapabilities {
                    explicit_submission_ids: true,
                    ..revision_two
                }
            );
        }
    }

    #[test]
    fn caller_latency_create_info() {
        let mut formats = vk::ImageFormatListCreateInfo::default();
        let info = vk::SwapchainCreateInfoKHR::default();
        assert_eq!(unsafe { latency_mode_enable(info.p_next) }, None);
        let info = info.push_next(&mut formats);
        assert_eq!(unsafe { latency_mode_enable(info.p_next) }, None);

        for enabled in [true, false] {
            let mut latency =
                vk::SwapchainLatencyCreateInfoNV::default().latency_mode_enable(enabled);
            let mut formats = vk::ImageFormatListCreateInfo::default();
            let info = vk::SwapchainCreateInfoKHR::default().push_next(&mut latency);
            assert_eq!(unsafe { latency_mode_enable(info.p_next) }, Some(enabled));
            let info = info.push_next(&mut formats);
            assert_eq!(unsafe { latency_mode_enable(info.p_next) }, Some(enabled));
        }
    }

    #[test]
    fn sleep_modes() {
        for (mode, interval, enabled, boost) in [
            (ReflexMode::Off, 0, vk::FALSE, vk::FALSE),
            (ReflexMode::Off, 123, vk::FALSE, vk::FALSE),
            (ReflexMode::On, 456, vk::TRUE, vk::FALSE),
            (ReflexMode::OnBoost, 789, vk::TRUE, vk::TRUE),
        ] {
            let info = sleep_mode_info(ReflexSleepMode::new(mode, interval));
            assert_eq!(info.low_latency_mode, enabled);
            assert_eq!(info.low_latency_boost, boost);
            assert_eq!(info.minimum_interval_us, interval);
        }
    }

    #[test]
    fn markers() {
        use vk::LatencyMarkerNV as V;
        use ReflexMarker as M;
        for (marker, expected) in [
            (M::SimulationStart, V::SIMULATION_START),
            (M::SimulationEnd, V::SIMULATION_END),
            (M::RenderSubmitStart, V::RENDERSUBMIT_START),
            (M::RenderSubmitEnd, V::RENDERSUBMIT_END),
            (M::PresentStart, V::PRESENT_START),
            (M::PresentEnd, V::PRESENT_END),
            (M::InputSample, V::INPUT_SAMPLE),
            (M::TriggerFlash, V::TRIGGER_FLASH),
        ] {
            assert_eq!(latency_marker(marker), expected);
        }
    }

    #[test]
    fn timing_query_limits_and_initializes_reports() {
        assert!(query_timings(|info| assert!(info.p_timings.is_null())).is_empty());
        let reports = query_timings(|info| {
            if info.p_timings.is_null() {
                info.timing_count = u32::MAX;
                return;
            }
            assert_eq!(info.timing_count, 256);
            let reports = unsafe {
                core::slice::from_raw_parts_mut(info.p_timings, info.timing_count as usize)
            };
            assert!(reports
                .iter()
                .all(|report| report.s_type == vk::StructureType::LATENCY_TIMINGS_FRAME_REPORT_NV));
            reports[0].present_id = 123;
            info.timing_count = 1;
        });
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].frame_id, 123);
    }

    #[test]
    fn timing_fields() {
        let report = vk::LatencyTimingsFrameReportNV {
            present_id: u64::MAX,
            input_sample_time_us: 1,
            sim_start_time_us: 2,
            sim_end_time_us: 3,
            render_submit_start_time_us: 4,
            render_submit_end_time_us: 5,
            present_start_time_us: 6,
            present_end_time_us: 7,
            driver_start_time_us: 8,
            driver_end_time_us: 9,
            os_render_queue_start_time_us: 10,
            os_render_queue_end_time_us: 11,
            gpu_render_start_time_us: 12,
            gpu_render_end_time_us: 13,
            ..Default::default()
        };
        assert_eq!(
            frame_report(&report),
            ReflexFrameReport {
                frame_id: u64::MAX,
                input_sample_time_us: 1,
                sim_start_time_us: 2,
                sim_end_time_us: 3,
                render_submit_start_time_us: 4,
                render_submit_end_time_us: 5,
                present_start_time_us: 6,
                present_end_time_us: 7,
                driver_start_time_us: 8,
                driver_end_time_us: 9,
                os_render_queue_start_time_us: 10,
                os_render_queue_end_time_us: 11,
                gpu_render_start_time_us: 12,
                gpu_render_end_time_us: 13,
                gpu_active_render_time_us: 0,
                gpu_frame_time_us: 0,
            }
        );
    }

    #[test]
    fn sleep_timeouts_include_the_frame_interval() {
        for (interval, timeout) in [
            (0, 1_000_000_000),
            (5_000_000, 6_000_000_000),
            (u32::MAX, 4_295_967_295_000),
        ] {
            assert_eq!(
                wait_timeout_ns(ReflexSleepMode::new(ReflexMode::On, interval)),
                timeout
            );
        }
    }

    #[test]
    fn failed_wait_keeps_the_pending_signal() {
        let tracker = Mutex::new(ReflexSleepTracker {
            next_signal_value: 8,
            pending_signal_value: Some(7),
            applied_mode: ReflexSleepMode::new(ReflexMode::On, 5_000_000),
        });
        for result in [
            Err(ReflexError::Timeout),
            Err(ReflexError::DriverError(-1)),
            Ok(()),
        ] {
            assert_eq!(
                wait_pending(&tracker, |value, timeout| {
                    assert_eq!((value, timeout), (7, 6_000_000_000));
                    assert!(tracker.try_lock().is_some());
                    result
                }),
                result
            );
            assert_eq!(
                tracker.lock().pending_signal_value,
                result.is_err().then_some(7)
            );
        }
        wait_pending(&tracker, |_, _| panic!("signal was already drained")).unwrap();
        assert_eq!(tracker.lock().allocate_signal(), Ok(8));
    }

    #[test]
    fn signal_values_do_not_wrap() {
        let mut tracker = ReflexSleepTracker {
            next_signal_value: u64::MAX - 1,
            pending_signal_value: Some(9),
            applied_mode: ReflexSleepMode::OFF,
        };
        assert_eq!(tracker.allocate_signal(), Ok(u64::MAX - 1));
        assert!(tracker.allocate_signal().is_err());
        assert_eq!(tracker.next_signal_value, u64::MAX);
        assert_eq!(tracker.pending_signal_value, Some(9));
    }

    #[test]
    fn driver_errors() {
        assert_eq!(
            driver_error(vk::Result::ERROR_DEVICE_LOST),
            ReflexError::DeviceLost
        );
        let error = vk::Result::ERROR_INITIALIZATION_FAILED;
        assert_eq!(
            driver_error(error),
            ReflexError::DriverError(error.as_raw())
        );
    }
}
