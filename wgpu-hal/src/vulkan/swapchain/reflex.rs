//! NVIDIA Reflex for native Vulkan swapchains, through `VK_NV_low_latency2`.
//!
//! # Locking
//!
//! `vkSetLatencySleepModeNV` and `vkSetLatencyMarkerNV` may use a swapchain at the same time as
//! any other call except its destruction. `vkLatencySleepNV` and `vkGetLatencyTimingsNV` may not:
//! `vkAcquireNextImageKHR` and `vkQueuePresentKHR` need the swapchain to be externally
//! synchronized.
//!
//! A thread takes these locks in this order, and may skip any of them:
//!
//! 1. `Surface::swapchain` is held by `configure`, `unconfigure`, acquire and present. Reflex calls
//!    never take it, because `configure` can hold it for a long time.
//! 2. `Surface::reflex_sleep_gate` is held by one sleep call at a time, including while it waits
//!    for its semaphore. `clear_target` takes it to let that sleep finish. Other sleep calls wait
//!    for it in slices, so that they return once Reflex is off or the swapchain is released.
//! 3. [`SwapchainReflexState::swapchain_sync`] externally synchronizes the `VkSwapchainKHR`. It is
//!    held only around the acquire, present, `vkLatencySleepNV` and `vkGetLatencyTimingsNV` driver
//!    calls, and never during a semaphore wait.
//! 4. `Surface::reflex_target` is read during every Reflex driver call. Writing it therefore waits
//!    until no Reflex call uses the swapchain. After `clear_target`, the swapchain can be passed to
//!    `vkCreateSwapchainKHR` or destroyed without taking `swapchain_sync`.
//! 5. `Surface::requested_reflex_mode`
//! 6. [`SwapchainReflexState::tracker`]
//!
//! On Windows, an acquire or present can wait for the window's thread to process a message. That
//! thread may be the one making a Reflex call, so Reflex calls only wait for `swapchain_sync` for
//! [`SWAPCHAIN_SYNC_TIMEOUT`]. Setting a mode or marker doesn't take that lock at all.

use alloc::{sync::Arc, vec::Vec};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::time::Instant;

use ash::{nv, vk};
use wgpu_sync::{CondvarMutex, Mutex};
use wgt::{ReflexError, ReflexFrameReport, ReflexMarker, ReflexMode, ReflexSleepMode};

use super::{NativeSwapchain, Swapchain};
use crate::vulkan::{pnext_chain::find_in_chain, Device, DeviceShared, Surface};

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
        // Revision 3 allows this, but submissions aren't tagged with
        // `VkLatencySubmissionPresentIdNV` yet.
        explicit_submission_ids: false,
    }
}

/// Returns `latencyModeEnable` from a caller's `VkSwapchainLatencyCreateInfoNV`, if the chain has
/// one.
///
/// # Safety
///
/// `chain` must be null or point to a valid `pNext` chain.
pub(super) unsafe fn latency_mode_enable(chain: *const c_void) -> Option<bool> {
    let info =
        unsafe { find_in_chain(chain, vk::StructureType::SWAPCHAIN_LATENCY_CREATE_INFO_NV) }?;
    let info = unsafe { info.cast::<vk::SwapchainLatencyCreateInfoNV>().as_ref() };
    Some(info.latency_mode_enable == vk::TRUE)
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

/// The driver signal that ends an issued sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingSignal {
    value: u64,
    /// How long to wait for the signal, from the mode that was applied when the sleep was issued.
    /// A later mode change doesn't affect when the driver signals.
    timeout_ns: u64,
}

struct ReflexSleepTracker {
    next_signal_value: u64,
    pending: Option<PendingSignal>,
    applied_mode: ReflexSleepMode,
}

impl ReflexSleepTracker {
    /// Runs `issue` with the value the next sleep must signal, and records the signal as pending
    /// if the driver accepts the sleep.
    fn issue(
        &mut self,
        issue: impl FnOnce(u64) -> Result<(), ReflexError>,
    ) -> Result<PendingSignal, ReflexError> {
        let value = self.next_signal_value;
        self.next_signal_value = value
            .checked_add(1)
            .ok_or_else(|| driver_error(vk::Result::ERROR_UNKNOWN))?;
        issue(value)?;
        let signal = PendingSignal {
            value,
            timeout_ns: wait_timeout_ns(self.applied_mode),
        };
        self.pending = Some(signal);
        Ok(signal)
    }
}

const NS_PER_SECOND: u64 = 1_000_000_000;

fn wait_timeout_ns(mode: ReflexSleepMode) -> u64 {
    u64::from(mode.minimum_interval_us) * 1_000 + NS_PER_SECOND
}

/// Waits for `signal` without holding the tracker, and clears it once it has arrived.
fn wait_pending(
    tracker: &Mutex<ReflexSleepTracker>,
    signal: PendingSignal,
    wait: impl FnOnce(PendingSignal) -> Result<(), ReflexError>,
) -> Result<(), ReflexError> {
    wait(signal)?;
    tracker.lock().pending = None;
    Ok(())
}

/// Waits for the signal of an earlier sleep that timed out. Returns whether to issue a new sleep.
///
/// With Reflex off there is nothing to pace, so this only checks whether the signal has arrived.
fn drain_pending(
    tracker: &Mutex<ReflexSleepTracker>,
    wait: impl FnOnce(PendingSignal) -> Result<(), ReflexError>,
) -> Result<bool, ReflexError> {
    let (pending, enabled) = {
        let tracker = tracker.lock();
        (tracker.pending, tracker.applied_mode.is_enabled())
    };
    if let Some(mut signal) = pending {
        if !enabled {
            signal.timeout_ns = 0;
        }
        match wait_pending(tracker, signal, wait) {
            Err(ReflexError::Timeout) if !enabled => {}
            result => result?,
        }
    }
    Ok(enabled)
}

/// How long a sleep call can take to notice that its swapchain is being released, or while it
/// waits for another one, that Reflex is off.
const WAIT_SLICE_NS: u64 = NS_PER_SECOND / 10;

/// Polls until the signal arrives, `timeout_ns` elapses or the swapchain is released.
///
/// `poll` waits for up to the given number of nanoseconds and returns whether the signal arrived.
fn wait_in_slices(
    timeout_ns: u64,
    released: &AtomicBool,
    mut poll: impl FnMut(u64) -> Result<bool, vk::Result>,
) -> Result<(), ReflexError> {
    let mut remaining = timeout_ns;
    loop {
        let slice = remaining.min(WAIT_SLICE_NS);
        if poll(slice).map_err(driver_error)? {
            return Ok(());
        }
        remaining -= slice;
        if remaining == 0 {
            return Err(ReflexError::Timeout);
        }
        if released.load(Ordering::Acquire) {
            return Err(ReflexError::SurfaceUnconfigured);
        }
    }
}

/// How long to wait for the last sleep's signal when destroying a sleep semaphore.
///
/// The frame interval is up to the application and can exceed an hour, so it doesn't extend this.
const TEARDOWN_TIMEOUT_NS: u64 = NS_PER_SECOND;

/// How long a Reflex call waits for an acquire or present to finish with the swapchain.
const SWAPCHAIN_SYNC_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct SwapchainReflexState {
    device: Arc<DeviceShared>,
    sleep_semaphore: vk::Semaphore,
    tracker: Mutex<ReflexSleepTracker>,
    /// Externally synchronizes the `VkSwapchainKHR`. See the [module docs](self).
    ///
    /// A [`CondvarMutex`] because it can be locked with a timeout.
    swapchain_sync: Arc<CondvarMutex<()>>,
    /// Set when the surface lets go of the swapchain, to end a long sleep early.
    released: AtomicBool,
}

impl SwapchainReflexState {
    pub(super) fn new(device: &Arc<DeviceShared>) -> Result<Arc<Self>, crate::DeviceError> {
        debug_assert!(device.low_latency2_revision >= MIN_REVISION);
        device
            .retired_sleep_semaphores
            .lock()
            .retain(|&retired| !device.destroy_settled_sleep_semaphore(retired, 0));
        Ok(Arc::new(Self {
            device: Arc::clone(device),
            sleep_semaphore: device.new_timeline_semaphore("Reflex sleep")?,
            tracker: Mutex::new(ReflexSleepTracker {
                next_signal_value: 1,
                pending: None,
                applied_mode: ReflexSleepMode::OFF,
            }),
            swapchain_sync: Arc::default(),
            released: AtomicBool::new(false),
        }))
    }

    /// Externally synchronizes the swapchain for an acquire or present call.
    ///
    /// Reflex calls hold this lock only for driver calls that return immediately.
    pub(super) fn synchronize_swapchain(&self) -> impl Sized + '_ {
        self.swapchain_sync.lock()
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

    fn wait(&self, signal: PendingSignal) -> Result<(), ReflexError> {
        wait_in_slices(signal.timeout_ns, &self.released, |timeout_ns| {
            self.device
                .wait_for_timeline_semaphore(self.sleep_semaphore, signal.value, timeout_ns)
        })
    }
}

impl Drop for SwapchainReflexState {
    fn drop(&mut self) {
        let semaphore = RetiredSleepSemaphore {
            raw: self.sleep_semaphore,
            pending_value: self.tracker.get_mut().pending.map(|signal| signal.value),
        };
        if !self
            .device
            .destroy_settled_sleep_semaphore(semaphore, TEARDOWN_TIMEOUT_NS)
        {
            log::warn!("NVIDIA Reflex sleep is still pending; destroying its semaphore later");
            self.device.retired_sleep_semaphores.lock().push(semaphore);
        }
    }
}

/// A sleep semaphore that has outlived its swapchain because the driver may still signal it.
#[derive(Clone, Copy)]
pub(in crate::vulkan) struct RetiredSleepSemaphore {
    raw: vk::Semaphore,
    pending_value: Option<u64>,
}

impl DeviceShared {
    /// Destroys `semaphore` if the driver is done with it within `timeout_ns`. Returns whether it
    /// was destroyed.
    fn destroy_settled_sleep_semaphore(
        &self,
        semaphore: RetiredSleepSemaphore,
        timeout_ns: u64,
    ) -> bool {
        let settled = semaphore.pending_value.is_none_or(|value| {
            matches!(
                self.wait_for_timeline_semaphore(semaphore.raw, value, timeout_ns),
                Ok(true) | Err(vk::Result::ERROR_DEVICE_LOST)
            )
        });
        if settled {
            unsafe { self.raw.destroy_semaphore(semaphore.raw, None) };
        }
        settled
    }

    /// Destroys every retired sleep semaphore, which must happen before the device is destroyed.
    ///
    /// All swapchains are gone by now, since each keeps the device alive.
    pub(in crate::vulkan) fn destroy_retired_sleep_semaphores(&mut self) {
        let retired = core::mem::take(self.retired_sleep_semaphores.get_mut());
        if retired.is_empty() {
            return;
        }
        // Finish anything the driver has queued to signal them. This call must not overlap with
        // use of the device's queues, which an external owner of the device may be making.
        if self.drop_guard.is_none() {
            let _ = unsafe { self.raw.device_wait_idle() };
        }
        share_teardown_timeout(retired, Instant::now, |semaphore, timeout_ns| {
            if !self.destroy_settled_sleep_semaphore(semaphore, timeout_ns) {
                // The swapchain that was to signal the semaphore is gone, and no submission ever
                // used it, so it is no longer in use. Destroying the device without it is invalid.
                log::warn!("NVIDIA Reflex never signaled a sleep semaphore");
                unsafe { self.raw.destroy_semaphore(semaphore.raw, None) };
            }
        });
    }
}

/// Calls `settle` for each item with what is left of one [`TEARDOWN_TIMEOUT_NS`].
fn share_teardown_timeout<T>(
    items: impl IntoIterator<Item = T>,
    now: impl Fn() -> Instant,
    mut settle: impl FnMut(T, u64),
) {
    let deadline = now() + Duration::from_nanos(TEARDOWN_TIMEOUT_NS);
    for item in items {
        let remaining = deadline.saturating_duration_since(now());
        // This is at most `TEARDOWN_TIMEOUT_NS`.
        settle(item, remaining.as_nanos() as u64);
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

    /// Returns the target if it belongs to `device`.
    fn target(&self, device: &Device) -> Result<&VulkanReflexTarget, ReflexError> {
        match self {
            Self::Supported(target) if Arc::ptr_eq(&target.state.device, &device.shared) => {
                Ok(target)
            }
            Self::Unconfigured | Self::Supported(_) => Err(ReflexError::SurfaceUnconfigured),
            Self::Unsupported => Err(ReflexError::Unsupported),
        }
    }
}

/// Stops Reflex calls from using the surface's swapchain, so that it can be released.
pub(in crate::vulkan) fn clear_target(surface: &Surface) {
    let old = core::mem::replace(
        &mut *surface.reflex_target.write(),
        VulkanReflexSurfaceState::Unconfigured,
    );
    if let VulkanReflexSurfaceState::Supported(target) = old {
        // Let a sleep in progress finish, so that releasing the swapchain drops the last
        // reference to the semaphore. A sleep that takes too long gives up.
        target.state.released.store(true, Ordering::Release);
        drop(surface.reflex_sleep_gate.lock());
    }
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

/// Runs a driver call that needs the swapchain to be externally synchronized.
fn with_synchronized_target<T>(
    surface: &Surface,
    device: &Device,
    call: impl FnOnce(&VulkanReflexTarget) -> Result<T, ReflexError>,
) -> Result<T, ReflexError> {
    // Leave the target unlocked while waiting, so that this never delays `clear_target`.
    let sync = {
        let active = surface.reflex_target.read();
        Arc::clone(&active.target(device)?.state.swapchain_sync)
    };
    let _synchronized = sync
        .try_lock_for(SWAPCHAIN_SYNC_TIMEOUT)
        .ok_or(ReflexError::Timeout)?;
    let active = surface.reflex_target.read();
    let target = active.target(device)?;
    if !Arc::ptr_eq(&target.state.swapchain_sync, &sync) {
        // The surface got a new swapchain in the meantime.
        return Err(ReflexError::SurfaceUnconfigured);
    }
    call(target)
}

fn applied_mode(surface: &Surface, device: &Device) -> Result<ReflexSleepMode, ReflexError> {
    let active = surface.reflex_target.read();
    let mode = active.target(device)?.state.tracker.lock().applied_mode;
    Ok(mode)
}

pub(in crate::vulkan) fn mode(surface: &Surface, device: &Device) -> ReflexSleepMode {
    applied_mode(surface, device).unwrap_or(ReflexSleepMode::OFF)
}

pub(in crate::vulkan) fn set_mode(
    surface: &Surface,
    device: &Device,
    mode: ReflexSleepMode,
) -> Result<(), ReflexError> {
    let active = surface.reflex_target.read();
    let target = active.target(device)?;
    let mut requested = surface.requested_reflex_mode.lock();
    target.state.apply_mode(target.raw_swapchain, mode)?;
    *requested = mode;
    Ok(())
}

pub(in crate::vulkan) fn sleep(surface: &Surface, device: &Device) -> Result<(), ReflexError> {
    let _gate = loop {
        if !applied_mode(surface, device)?.is_enabled() {
            return Ok(());
        }
        let slice = Duration::from_nanos(WAIT_SLICE_NS);
        if let Some(gate) = surface.reflex_sleep_gate.try_lock_for(slice) {
            break gate;
        }
    };
    let reflex = Arc::clone(&surface.reflex_target.read().target(device)?.state);
    let wait = |signal| reflex.wait(signal);
    if !drain_pending(&reflex.tracker, wait)? {
        return Ok(());
    }

    let signal = with_synchronized_target(surface, device, |target| {
        let mut tracker = reflex.tracker.lock();
        if !tracker.applied_mode.is_enabled() {
            return Ok(None);
        }
        tracker
            .issue(|value| {
                let info = vk::LatencySleepInfoNV::default()
                    .signal_semaphore(reflex.sleep_semaphore)
                    .value(value);
                unsafe {
                    reflex
                        .extension()
                        .latency_sleep(target.raw_swapchain, &info)
                }
                .map_err(driver_error)
            })
            .map(Some)
    })?;
    // The swapchain is unlocked again here, so sleeping never blocks an acquire or present.
    match signal {
        Some(signal) => wait_pending(&reflex.tracker, signal, wait),
        None => Ok(()),
    }
}

pub(in crate::vulkan) fn set_marker(
    surface: &Surface,
    device: &Device,
    frame_id: u64,
    marker: ReflexMarker,
) -> Result<(), ReflexError> {
    if frame_id == 0 {
        return Err(ReflexError::InvalidFrameId);
    }
    let active = surface.reflex_target.read();
    let target = active.target(device)?;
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

pub(in crate::vulkan) fn timings(
    surface: &Surface,
    device: &Device,
) -> Result<Vec<ReflexFrameReport>, ReflexError> {
    with_synchronized_target(surface, device, |target| {
        Ok(query_timings(|info| unsafe {
            target
                .state
                .extension()
                .get_latency_timings(target.raw_swapchain, info)
        }))
    })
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
        for revision in [2, 3, 4] {
            assert_eq!(
                capabilities(revision),
                wgt::ReflexCapabilities {
                    supported: true,
                    boost: true,
                    markers: true,
                    timings: true,
                    explicit_submission_ids: false,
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

    fn tracker(mode: ReflexSleepMode) -> Mutex<ReflexSleepTracker> {
        Mutex::new(ReflexSleepTracker {
            next_signal_value: 7,
            pending: None,
            applied_mode: mode,
        })
    }

    #[test]
    fn failed_wait_keeps_the_pending_signal() {
        let tracker = tracker(ReflexSleepMode::new(ReflexMode::On, 5_000_000));
        let issued = tracker.lock().issue(|_| Ok(())).unwrap();
        assert_eq!((issued.value, issued.timeout_ns), (7, 6_000_000_000));
        for result in [
            Err(ReflexError::Timeout),
            Err(ReflexError::DriverError(-1)),
            Ok(()),
        ] {
            assert_eq!(
                wait_pending(&tracker, issued, |signal| {
                    assert_eq!(signal, issued);
                    assert!(tracker.try_lock().is_some());
                    result
                }),
                result
            );
            assert_eq!(tracker.lock().pending, result.is_err().then_some(issued));
        }
        assert_eq!(
            drain_pending(&tracker, |_| panic!("signal was already drained")),
            Ok(true)
        );
    }

    #[test]
    fn rejected_sleep_leaves_nothing_pending() {
        let tracker = tracker(ReflexSleepMode::new(ReflexMode::On, 0));
        let error = ReflexError::DriverError(-1);
        assert_eq!(tracker.lock().issue(|_| Err(error)), Err(error));
        assert_eq!(tracker.lock().pending, None);
    }

    #[test]
    fn mode_changes_keep_the_timeout_of_an_issued_sleep() {
        let tracker = tracker(ReflexSleepMode::new(ReflexMode::On, 5_000_000));
        let issued = tracker.lock().issue(|_| Ok(())).unwrap();

        tracker.lock().applied_mode = ReflexSleepMode::new(ReflexMode::On, 0);
        let drained = drain_pending(&tracker, |signal| {
            assert_eq!(signal, issued);
            Err(ReflexError::Timeout)
        });
        assert_eq!(drained, Err(ReflexError::Timeout));

        // With Reflex off, an earlier sleep is only polled, and doesn't fail the call.
        tracker.lock().applied_mode = ReflexSleepMode::OFF;
        for (result, pending) in [(Err(ReflexError::Timeout), Some(issued)), (Ok(()), None)] {
            let drained = drain_pending(&tracker, |signal| {
                assert_eq!((signal.value, signal.timeout_ns), (issued.value, 0));
                result
            });
            assert_eq!(drained, Ok(false));
            assert_eq!(tracker.lock().pending, pending);
        }
    }

    #[test]
    fn long_waits_end_when_the_swapchain_is_released() {
        let released = AtomicBool::new(false);
        let mut waited = 0;
        let result = wait_in_slices(6 * NS_PER_SECOND + 1, &released, |timeout_ns| {
            assert!(timeout_ns <= WAIT_SLICE_NS);
            waited += timeout_ns;
            Ok(false)
        });
        assert_eq!(result, Err(ReflexError::Timeout));
        assert_eq!(waited, 6 * NS_PER_SECOND + 1);

        let mut polls = 0;
        let result = wait_in_slices(u64::MAX, &released, |_| {
            polls += 1;
            released.store(polls == 3, Ordering::Relaxed);
            Ok(false)
        });
        assert_eq!(result, Err(ReflexError::SurfaceUnconfigured));
        assert_eq!(polls, 3);

        // A sleep that is about to finish still does.
        assert_eq!(wait_in_slices(u64::MAX, &released, |_| Ok(true)), Ok(()));
        // A zero timeout checks once.
        let mut polls = 0;
        let result = wait_in_slices(0, &released, |timeout_ns| {
            polls += 1;
            Ok(timeout_ns != 0)
        });
        assert_eq!(result, Err(ReflexError::Timeout));
        assert_eq!(polls, 1);
    }

    #[test]
    fn teardown_waits_share_one_timeout() {
        let start = Instant::now();
        let elapsed = core::cell::Cell::new(Duration::ZERO);
        let mut timeouts = Vec::new();
        // Each signal arrives late, but before its own wait times out.
        share_teardown_timeout(
            0..5,
            || start + elapsed.get(),
            |_, timeout_ns| {
                timeouts.push(timeout_ns);
                let waited = Duration::from_millis(400).min(Duration::from_nanos(timeout_ns));
                elapsed.set(elapsed.get() + waited);
            },
        );
        assert_eq!(timeouts, [1_000_000_000, 600_000_000, 200_000_000, 0, 0]);
        assert_eq!(elapsed.get(), Duration::from_nanos(TEARDOWN_TIMEOUT_NS));
    }

    #[test]
    fn signal_values_do_not_wrap() {
        let tracker = tracker(ReflexSleepMode::OFF);
        let mut tracker = tracker.lock();
        tracker.next_signal_value = u64::MAX - 1;
        let last = tracker.issue(|_| Ok(())).unwrap();
        assert_eq!(last.value, u64::MAX - 1);
        assert!(tracker
            .issue(|_| panic!("issued a sleep without a signal value"))
            .is_err());
        assert_eq!(tracker.pending, Some(last));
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

#[cfg(test)]
#[path = "reflex_driver_tests.rs"]
mod driver_tests;
