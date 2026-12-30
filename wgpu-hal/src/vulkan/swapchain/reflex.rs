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
//! 2. [`SurfaceReflex::sleep_gate`] is held by one sleep call at a time, including while it waits
//!    for its semaphore. [`SurfaceReflex::clear`] takes it to let that sleep finish. Other sleep
//!    calls wait for it in slices, so that they return once Reflex is off or the swapchain is
//!    released.
//! 3. [`SwapchainReflexState::swapchain_sync`] externally synchronizes the `VkSwapchainKHR`. It is
//!    held only around the acquire, present, `vkLatencySleepNV` and `vkGetLatencyTimingsNV` driver
//!    calls, and never during a semaphore wait.
//! 4. [`SurfaceReflex::target`] is read during every Reflex call that uses the swapchain. Writing it
//!    therefore waits until none does. After [`SurfaceReflex::clear`], the swapchain can be passed
//!    to `vkCreateSwapchainKHR` or destroyed without taking `swapchain_sync`.
//! 5. [`SurfaceReflex::mode`]
//! 6. [`SwapchainReflexState::tracker`]
//!
//! On Windows, an acquire or present can wait for the window's thread to process a message. That
//! thread may be the one making a Reflex call, so Reflex calls only wait for `swapchain_sync` for
//! [`SWAPCHAIN_SYNC_TIMEOUT_NS`]. Setting a mode or marker doesn't take that lock at all.

use alloc::{sync::Arc, vec::Vec};
use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::time::Instant;

use ash::{nv, vk};
use wgpu_sync::{Mutex, RwLock};
use wgt::{ReflexError, ReflexFrameReport, ReflexMarker, ReflexMode, ReflexSleepMode};

use super::{NativeSwapchain, Swapchain};
use crate::vulkan::{pnext_chain::find_in_chain, DeviceShared};

// Revision 1 used a different vkGetLatencyTimingsNV ABI.
pub(in crate::vulkan) const MIN_REVISION: u32 = 2;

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

/// The device calls that Reflex makes, so that tests can replace them.
///
/// A swapchain may only be used while [`SurfaceReflex::target`] is locked.
pub(in crate::vulkan) trait ReflexDevice {
    fn set_sleep_mode(
        &self,
        swapchain: vk::SwapchainKHR,
        mode: ReflexSleepMode,
    ) -> Result<(), vk::Result>;
    fn set_marker(&self, swapchain: vk::SwapchainKHR, frame_id: u64, marker: ReflexMarker);
    /// Needs `swapchain` to be externally synchronized.
    fn sleep(
        &self,
        swapchain: vk::SwapchainKHR,
        semaphore: vk::Semaphore,
        value: u64,
    ) -> Result<(), vk::Result>;
    /// Needs `swapchain` to be externally synchronized.
    fn timings(&self, swapchain: vk::SwapchainKHR) -> Vec<ReflexFrameReport>;
    fn create_semaphore(&self) -> Result<vk::Semaphore, crate::DeviceError>;
    /// Returns whether the signal arrived within `timeout_ns`.
    fn wait(
        &self,
        semaphore: vk::Semaphore,
        value: u64,
        timeout_ns: u64,
    ) -> Result<bool, vk::Result>;
    fn destroy_semaphore(&self, semaphore: vk::Semaphore);
    fn retired_semaphores(&self) -> &Mutex<Vec<RetiredSleepSemaphore>>;
    /// Finishes anything the driver has queued to signal a semaphore.
    fn wait_idle(&self);
}

impl DeviceShared {
    fn low_latency2(&self) -> &nv::low_latency2::Device {
        self.extension_fns.low_latency2.as_ref().unwrap()
    }
}

impl ReflexDevice for DeviceShared {
    fn set_sleep_mode(
        &self,
        swapchain: vk::SwapchainKHR,
        mode: ReflexSleepMode,
    ) -> Result<(), vk::Result> {
        let info = sleep_mode_info(mode);
        unsafe {
            self.low_latency2()
                .set_latency_sleep_mode(swapchain, Some(&info))
        }
    }

    fn set_marker(&self, swapchain: vk::SwapchainKHR, frame_id: u64, marker: ReflexMarker) {
        let info = vk::SetLatencyMarkerInfoNV::default()
            .present_id(frame_id)
            .marker(latency_marker(marker));
        unsafe { self.low_latency2().set_latency_marker(swapchain, &info) };
    }

    fn sleep(
        &self,
        swapchain: vk::SwapchainKHR,
        semaphore: vk::Semaphore,
        value: u64,
    ) -> Result<(), vk::Result> {
        let info = vk::LatencySleepInfoNV::default()
            .signal_semaphore(semaphore)
            .value(value);
        unsafe { self.low_latency2().latency_sleep(swapchain, &info) }
    }

    fn timings(&self, swapchain: vk::SwapchainKHR) -> Vec<ReflexFrameReport> {
        query_timings(|info| unsafe { self.low_latency2().get_latency_timings(swapchain, info) })
    }

    fn create_semaphore(&self) -> Result<vk::Semaphore, crate::DeviceError> {
        self.new_timeline_semaphore("Reflex sleep")
    }

    fn wait(
        &self,
        semaphore: vk::Semaphore,
        value: u64,
        timeout_ns: u64,
    ) -> Result<bool, vk::Result> {
        self.wait_for_timeline_semaphore(semaphore, value, timeout_ns)
    }

    fn destroy_semaphore(&self, semaphore: vk::Semaphore) {
        unsafe { self.raw.destroy_semaphore(semaphore, None) };
    }

    fn retired_semaphores(&self) -> &Mutex<Vec<RetiredSleepSemaphore>> {
        &self.retired_sleep_semaphores
    }

    fn wait_idle(&self) {
        // This must not overlap with use of the device's queues, which an external owner of the
        // device may be making.
        if self.drop_guard.is_none() {
            let _ = unsafe { self.raw.device_wait_idle() };
        }
    }
}

/// The driver signal that ends an issued sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingSignal {
    value: u64,
    /// How long to wait for the signal, from the mode that was set when the sleep was issued.
    /// A later mode change doesn't affect when the driver signals.
    timeout_ns: u64,
}

struct ReflexSleepTracker {
    next_signal_value: u64,
    pending: Option<PendingSignal>,
}

impl ReflexSleepTracker {
    /// Runs `issue` with the value the next sleep must signal, and records the signal as pending
    /// if the driver accepts the sleep.
    fn issue(
        &mut self,
        mode: ReflexSleepMode,
        issue: impl FnOnce(u64) -> Result<(), vk::Result>,
    ) -> Result<PendingSignal, ReflexError> {
        let value = self.next_signal_value;
        self.next_signal_value = value
            .checked_add(1)
            .ok_or_else(|| driver_error(vk::Result::ERROR_UNKNOWN))?;
        issue(value).map_err(driver_error)?;
        let signal = PendingSignal {
            value,
            timeout_ns: wait_timeout_ns(mode),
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

/// Waits for the signal of an earlier sleep that timed out.
///
/// With Reflex off there is nothing to pace, so this only checks whether the signal has arrived.
fn drain_pending(
    tracker: &Mutex<ReflexSleepTracker>,
    enabled: bool,
    wait: impl FnOnce(PendingSignal) -> Result<(), ReflexError>,
) -> Result<(), ReflexError> {
    let pending = tracker.lock().pending;
    let Some(mut signal) = pending else {
        return Ok(());
    };
    if !enabled {
        signal.timeout_ns = 0;
    }
    match wait_pending(tracker, signal, wait) {
        Err(ReflexError::Timeout) if !enabled => Ok(()),
        result => result,
    }
}

/// How long a sleep call can take to notice that its swapchain is being released, or while it
/// waits for another one, that Reflex is off.
const WAIT_SLICE_NS: u64 = NS_PER_SECOND / 10;

/// Polls for a semaphore signal or lock until the timeout elapses or the wait is cancelled.
/// Each poll waits up to the given number of nanoseconds, returning None on timeout.
fn wait_in_slices<T>(
    timeout_ns: u64,
    cancelled: impl Fn() -> bool,
    mut poll: impl FnMut(u64) -> Result<Option<T>, ReflexError>,
) -> Result<T, ReflexError> {
    let mut remaining = timeout_ns;
    loop {
        if cancelled() {
            return Err(ReflexError::SurfaceUnconfigured);
        }
        let slice = remaining.min(WAIT_SLICE_NS);
        if let Some(value) = poll(slice)? {
            return Ok(value);
        }
        remaining -= slice;
        if remaining == 0 {
            return Err(ReflexError::Timeout);
        }
    }
}

/// How long to wait for the last sleep's signal when destroying a sleep semaphore.
///
/// The frame interval is up to the application and can exceed an hour, so it doesn't extend this.
const TEARDOWN_TIMEOUT_NS: u64 = NS_PER_SECOND;

/// How long a Reflex call waits for an acquire or present to finish with the swapchain.
const SWAPCHAIN_SYNC_TIMEOUT_NS: u64 = NS_PER_SECOND;

pub(in crate::vulkan) struct SwapchainReflexState<D: ReflexDevice = DeviceShared> {
    device: Arc<D>,
    swapchain: vk::SwapchainKHR,
    sleep_semaphore: vk::Semaphore,
    tracker: Mutex<ReflexSleepTracker>,
    /// Externally synchronizes `swapchain`. See the [module docs](self).
    swapchain_sync: Arc<Mutex<()>>,
    /// Set when the surface lets go of the swapchain, to end a long sleep early.
    released: AtomicBool,
}

impl<D: ReflexDevice> SwapchainReflexState<D> {
    pub(super) fn new(
        device: &Arc<D>,
        swapchain: vk::SwapchainKHR,
    ) -> Result<Arc<Self>, crate::DeviceError> {
        device
            .retired_semaphores()
            .lock()
            .retain(|retired| !retired.destroy_if_settled(&**device, 0));
        Ok(Arc::new(Self {
            device: Arc::clone(device),
            swapchain,
            sleep_semaphore: device.create_semaphore()?,
            tracker: Mutex::new(ReflexSleepTracker {
                next_signal_value: 1,
                pending: None,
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

    fn wait(&self, signal: PendingSignal, closing: &AtomicBool) -> Result<(), ReflexError> {
        let cancelled = || closing.load(Ordering::Acquire) || self.released.load(Ordering::Acquire);
        wait_in_slices(signal.timeout_ns, cancelled, |timeout_ns| {
            self.device
                .wait(self.sleep_semaphore, signal.value, timeout_ns)
                .map(|signaled| signaled.then_some(()))
                .map_err(driver_error)
        })
    }
}

impl<D: ReflexDevice> Drop for SwapchainReflexState<D> {
    fn drop(&mut self) {
        let semaphore = RetiredSleepSemaphore {
            raw: self.sleep_semaphore,
            pending_value: self.tracker.get_mut().pending.map(|signal| signal.value),
        };
        if !semaphore.destroy_if_settled(&*self.device, TEARDOWN_TIMEOUT_NS) {
            log::warn!("NVIDIA Reflex sleep is still pending; destroying its semaphore later");
            self.device.retired_semaphores().lock().push(semaphore);
        }
    }
}

/// A sleep semaphore that has outlived its swapchain because the driver may still signal it.
#[derive(Clone, Copy)]
pub(in crate::vulkan) struct RetiredSleepSemaphore {
    raw: vk::Semaphore,
    pending_value: Option<u64>,
}

impl RetiredSleepSemaphore {
    /// Destroys the semaphore if the driver is done with it within `timeout_ns`. Returns whether
    /// it was destroyed.
    fn destroy_if_settled(&self, device: &impl ReflexDevice, timeout_ns: u64) -> bool {
        let settled = self.pending_value.is_none_or(|value| {
            matches!(
                device.wait(self.raw, value, timeout_ns),
                Ok(true) | Err(vk::Result::ERROR_DEVICE_LOST)
            )
        });
        if settled {
            device.destroy_semaphore(self.raw);
        }
        settled
    }
}

/// Destroys every retired sleep semaphore, which must happen before the device is destroyed.
///
/// All swapchains must be gone. Each keeps its device alive.
pub(in crate::vulkan) fn destroy_retired_semaphores(device: &impl ReflexDevice) {
    let retired = core::mem::take(&mut *device.retired_semaphores().lock());
    if retired.is_empty() {
        return;
    }
    device.wait_idle();
    share_teardown_timeout(retired, Instant::now, |semaphore, timeout_ns| {
        if !semaphore.destroy_if_settled(device, timeout_ns) {
            // The swapchain that was to signal the semaphore is gone, and no submission ever
            // used it, so it is no longer in use. Destroying the device without it is invalid.
            log::warn!("NVIDIA Reflex never signaled a sleep semaphore");
            device.destroy_semaphore(semaphore.raw);
        }
    });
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

enum VulkanReflexSurfaceState<D: ReflexDevice> {
    Unconfigured,
    Unsupported(Arc<D>),
    Supported(Arc<SwapchainReflexState<D>>),
}

impl<D: ReflexDevice> VulkanReflexSurfaceState<D> {
    /// Returns the state of the swapchain if it belongs to `device`.
    fn get(&self, device: &Arc<D>) -> Result<&Arc<SwapchainReflexState<D>>, ReflexError> {
        match self {
            Self::Supported(state) if Arc::ptr_eq(&state.device, device) => Ok(state),
            Self::Unsupported(owner) if Arc::ptr_eq(owner, device) => Err(ReflexError::Unsupported),
            _ => Err(ReflexError::SurfaceUnconfigured),
        }
    }
}

/// Returns the Reflex state of a swapchain, unless it doesn't support Reflex.
pub(in crate::vulkan) fn swapchain_state(
    swapchain: &dyn Swapchain,
) -> Option<&Arc<SwapchainReflexState>> {
    swapchain
        .as_any()
        .downcast_ref::<NativeSwapchain>()?
        .reflex
        .as_ref()
}

/// The Reflex state of a surface. See the [module docs](self) for its locks.
pub(in crate::vulkan) struct SurfaceReflex<D: ReflexDevice = DeviceShared> {
    target: RwLock<VulkanReflexSurfaceState<D>>,
    sleep_gate: Mutex<()>,
    /// The mode of the current swapchain, which [`Self::attach`] hands on to the next one.
    mode: Mutex<ReflexSleepMode>,
}

impl<D: ReflexDevice> SurfaceReflex<D> {
    pub(in crate::vulkan) fn new() -> Self {
        Self {
            target: RwLock::new(VulkanReflexSurfaceState::Unconfigured),
            sleep_gate: Mutex::new(()),
            mode: Mutex::new(ReflexSleepMode::OFF),
        }
    }

    /// Stops Reflex calls from using the surface's swapchain, so that it can be released.
    pub(in crate::vulkan) fn clear(&self) {
        let old = core::mem::replace(
            &mut *self.target.write(),
            VulkanReflexSurfaceState::Unconfigured,
        );
        if let VulkanReflexSurfaceState::Supported(state) = old {
            // Let a sleep in progress finish, so that releasing the swapchain drops the last
            // reference to the semaphore. A sleep that takes too long gives up.
            state.released.store(true, Ordering::Release);
            drop(self.sleep_gate.lock());
        }
    }

    /// Lets Reflex calls use a new swapchain of `device`, after setting the surface's mode on it.
    ///
    /// `state` is `None` if the swapchain doesn't support Reflex. The surface must be clear.
    pub(in crate::vulkan) fn attach(
        &self,
        device: &Arc<D>,
        state: Option<&Arc<SwapchainReflexState<D>>>,
    ) -> Result<(), crate::DeviceError> {
        let target = match state {
            Some(state) => {
                let mut mode = self.mode.lock();
                if mode.is_enabled() {
                    match device.set_sleep_mode(state.swapchain, *mode) {
                        Ok(()) => {}
                        Err(vk::Result::ERROR_DEVICE_LOST) => return Err(crate::DeviceError::Lost),
                        Err(err) => {
                            log::warn!("Failed to restore NVIDIA Reflex mode: {err}");
                            *mode = ReflexSleepMode::OFF;
                        }
                    }
                }
                VulkanReflexSurfaceState::Supported(Arc::clone(state))
            }
            None => VulkanReflexSurfaceState::Unsupported(Arc::clone(device)),
        };
        *self.target.write() = target;
        Ok(())
    }

    /// Runs a driver call that needs the swapchain to be externally synchronized.
    fn with_synchronized_target<T>(
        &self,
        device: &Arc<D>,
        closing: Option<&AtomicBool>,
        call: impl FnOnce(&SwapchainReflexState<D>) -> Result<T, ReflexError>,
    ) -> Result<T, ReflexError> {
        // Leave the target unlocked while waiting, so that this never delays `clear`.
        let sync = Arc::clone(&self.target.read().get(device)?.swapchain_sync);
        let _synchronized = if let Some(closing) = closing {
            wait_in_slices(
                SWAPCHAIN_SYNC_TIMEOUT_NS,
                || closing.load(Ordering::Acquire),
                |ns| Ok(sync.try_lock_for(Duration::from_nanos(ns))),
            )?
        } else {
            sync.try_lock_for(Duration::from_nanos(SWAPCHAIN_SYNC_TIMEOUT_NS))
                .ok_or(ReflexError::Timeout)?
        };
        let target = self.target.read();
        let state = target.get(device)?;
        if !Arc::ptr_eq(&state.swapchain_sync, &sync) {
            // The surface got a new swapchain in the meantime.
            return Err(ReflexError::SurfaceUnconfigured);
        }
        call(state)
    }

    pub(in crate::vulkan) fn mode(&self, device: &Arc<D>) -> Result<ReflexSleepMode, ReflexError> {
        let target = self.target.read();
        target.get(device)?;
        let mode = *self.mode.lock();
        Ok(mode)
    }

    pub(in crate::vulkan) fn set_mode(
        &self,
        device: &Arc<D>,
        mode: ReflexSleepMode,
    ) -> Result<(), ReflexError> {
        let target = self.target.read();
        let state = target.get(device)?;
        let mut current = self.mode.lock();
        device
            .set_sleep_mode(state.swapchain, mode)
            .map_err(driver_error)?;
        *current = mode;
        Ok(())
    }

    pub(in crate::vulkan) fn sleep(&self, device: &Arc<D>) -> Result<(), ReflexError> {
        self.sleep_cancellable(device, &AtomicBool::new(false))
    }

    pub(in crate::vulkan) fn sleep_cancellable(
        &self,
        device: &Arc<D>,
        closing: &AtomicBool,
    ) -> Result<(), ReflexError> {
        let check_open = || {
            if closing.load(Ordering::Acquire) {
                return Err(ReflexError::SurfaceUnconfigured);
            }
            Ok(())
        };
        let _gate = loop {
            check_open()?;
            if !self.mode(device)?.is_enabled() {
                return Ok(());
            }
            let slice = Duration::from_nanos(WAIT_SLICE_NS);
            if let Some(gate) = self.sleep_gate.try_lock_for(slice) {
                break gate;
            }
        };
        check_open()?;
        let enabled = self.mode(device)?.is_enabled();
        // `clear` waits for the gate, so this stays the surface's swapchain.
        let state = Arc::clone(self.target.read().get(device)?);
        drain_pending(&state.tracker, enabled, |signal| {
            state.wait(signal, closing)
        })?;
        if !enabled {
            return Ok(());
        }

        let signal = self.with_synchronized_target(device, Some(closing), |state| {
            check_open()?;
            // Holding the mode keeps it from being turned off before the sleep is issued.
            let mode = self.mode.lock();
            if !mode.is_enabled() {
                return Ok(None);
            }
            let sleep = |value| device.sleep(state.swapchain, state.sleep_semaphore, value);
            state.tracker.lock().issue(*mode, sleep).map(Some)
        })?;
        // The swapchain is unlocked again here, so sleeping never blocks an acquire or present.
        match signal {
            Some(signal) => {
                wait_pending(&state.tracker, signal, |signal| state.wait(signal, closing))
            }
            None => Ok(()),
        }
    }

    pub(in crate::vulkan) fn set_marker(
        &self,
        device: &Arc<D>,
        frame_id: u64,
        marker: ReflexMarker,
    ) -> Result<(), ReflexError> {
        if frame_id == 0 {
            return Err(ReflexError::InvalidFrameId);
        }
        let target = self.target.read();
        device.set_marker(target.get(device)?.swapchain, frame_id, marker);
        Ok(())
    }

    pub(in crate::vulkan) fn timings(
        &self,
        device: &Arc<D>,
    ) -> Result<Vec<ReflexFrameReport>, ReflexError> {
        self.with_synchronized_target(device, None, |state| Ok(device.timings(state.swapchain)))
    }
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
    use alloc::boxed::Box;
    use std::{sync::mpsc, thread};

    use wgpu_sync::atomic::AtomicU64;

    use super::*;

    const ON: ReflexSleepMode = ReflexSleepMode::new(ReflexMode::On, 0);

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

    fn tracker() -> Mutex<ReflexSleepTracker> {
        Mutex::new(ReflexSleepTracker {
            next_signal_value: 7,
            pending: None,
        })
    }

    #[test]
    fn failed_wait_keeps_the_pending_signal() {
        let tracker = tracker();
        let mode = ReflexSleepMode::new(ReflexMode::On, 5_000_000);
        let issued = tracker.lock().issue(mode, |_| Ok(())).unwrap();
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
            drain_pending(&tracker, true, |_| panic!("signal was already drained")),
            Ok(())
        );
    }

    #[test]
    fn rejected_sleep_leaves_nothing_pending() {
        let tracker = tracker();
        let result = tracker
            .lock()
            .issue(ON, |_| Err(vk::Result::ERROR_DEVICE_LOST));
        assert_eq!(result, Err(ReflexError::DeviceLost));
        assert_eq!(tracker.lock().pending, None);
    }

    #[test]
    fn mode_changes_keep_the_timeout_of_an_issued_sleep() {
        let tracker = tracker();
        let mode = ReflexSleepMode::new(ReflexMode::On, 5_000_000);
        let issued = tracker.lock().issue(mode, |_| Ok(())).unwrap();

        let drained = drain_pending(&tracker, true, |signal| {
            assert_eq!(signal, issued);
            Err(ReflexError::Timeout)
        });
        assert_eq!(drained, Err(ReflexError::Timeout));

        // With Reflex off, an earlier sleep is only polled, and doesn't fail the call.
        for (result, pending) in [(Err(ReflexError::Timeout), Some(issued)), (Ok(()), None)] {
            let drained = drain_pending(&tracker, false, |signal| {
                assert_eq!((signal.value, signal.timeout_ns), (issued.value, 0));
                result
            });
            assert_eq!(drained, Ok(()));
            assert_eq!(tracker.lock().pending, pending);
        }
    }

    #[test]
    fn long_waits_end_when_the_swapchain_is_released() {
        let released = AtomicBool::new(false);
        let cancelled = || released.load(Ordering::Acquire);
        let mut waited = 0;
        let result = wait_in_slices::<()>(6 * NS_PER_SECOND + 1, cancelled, |timeout_ns| {
            assert!(timeout_ns <= WAIT_SLICE_NS);
            waited += timeout_ns;
            Ok(None)
        });
        assert_eq!(result, Err(ReflexError::Timeout));
        assert_eq!(waited, 6 * NS_PER_SECOND + 1);

        let mut polls = 0;
        let result = wait_in_slices::<()>(u64::MAX, cancelled, |_| {
            polls += 1;
            released.store(polls == 3, Ordering::Relaxed);
            Ok(None)
        });
        assert_eq!(result, Err(ReflexError::SurfaceUnconfigured));
        assert_eq!(polls, 3);

        // Nothing waits once the swapchain has been released.
        let result =
            wait_in_slices::<()>(u64::MAX, cancelled, |_| panic!("waited after the release"));
        assert_eq!(result, Err(ReflexError::SurfaceUnconfigured));

        // A zero timeout checks once.
        released.store(false, Ordering::Relaxed);
        let mut polls = 0;
        let result = wait_in_slices::<()>(0, cancelled, |timeout_ns| {
            polls += 1;
            Ok((timeout_ns != 0).then_some(()))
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
        let tracker = tracker();
        let mut tracker = tracker.lock();
        tracker.next_signal_value = u64::MAX - 1;
        let last = tracker.issue(ON, |_| Ok(())).unwrap();
        assert_eq!(last.value, u64::MAX - 1);
        assert!(tracker
            .issue(ON, |_| panic!("issued a sleep without a signal value"))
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

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        SetMode(ReflexSleepMode),
        SetMarker(u64, ReflexMarker),
        Sleep,
        Timings,
        Wait,
        WaitIdle,
        DestroySemaphore(u64),
    }

    /// Records the device calls, and checks which of them lock the swapchain.
    #[derive(Default)]
    struct FakeDevice {
        calls: Mutex<Vec<Call>>,
        /// The lock of the current swapchain.
        swapchain_sync: Mutex<Arc<Mutex<()>>>,
        semaphores: AtomicU64,
        retired: Mutex<Vec<RetiredSleepSemaphore>>,
        /// Whether to never signal sleeps.
        stuck: AtomicBool,
        /// The result of setting a mode.
        mode_error: Mutex<Option<vk::Result>>,
        /// Runs in the next wait.
        on_wait: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl FakeDevice {
        fn log(&self, call: Call, synchronized: bool) {
            let locked = self.swapchain_sync.lock().try_lock().is_none();
            assert!(locked || !synchronized, "{call:?} needs the swapchain");
            self.calls.lock().push(call);
        }

        fn take_calls(&self) -> Vec<Call> {
            core::mem::take(&mut *self.calls.lock())
        }
    }

    impl ReflexDevice for FakeDevice {
        fn set_sleep_mode(
            &self,
            _swapchain: vk::SwapchainKHR,
            mode: ReflexSleepMode,
        ) -> Result<(), vk::Result> {
            self.log(Call::SetMode(mode), false);
            self.mode_error.lock().map_or(Ok(()), Err)
        }
        fn set_marker(&self, _swapchain: vk::SwapchainKHR, frame_id: u64, marker: ReflexMarker) {
            self.log(Call::SetMarker(frame_id, marker), false);
        }
        fn sleep(
            &self,
            _swapchain: vk::SwapchainKHR,
            _semaphore: vk::Semaphore,
            _value: u64,
        ) -> Result<(), vk::Result> {
            self.log(Call::Sleep, true);
            Ok(())
        }
        fn timings(&self, _swapchain: vk::SwapchainKHR) -> Vec<ReflexFrameReport> {
            self.log(Call::Timings, true);
            Vec::new()
        }
        fn create_semaphore(&self) -> Result<vk::Semaphore, crate::DeviceError> {
            let id = self.semaphores.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(vk::Handle::from_raw(id))
        }
        fn wait(
            &self,
            _semaphore: vk::Semaphore,
            _value: u64,
            _timeout_ns: u64,
        ) -> Result<bool, vk::Result> {
            self.log(Call::Wait, false);
            let sync = Arc::clone(&*self.swapchain_sync.lock());
            assert!(
                sync.try_lock().is_some(),
                "waited with the swapchain locked"
            );
            let hook = self.on_wait.lock().take();
            if let Some(hook) = hook {
                hook();
            }
            Ok(!self.stuck.load(Ordering::Relaxed))
        }
        fn destroy_semaphore(&self, semaphore: vk::Semaphore) {
            self.log(Call::DestroySemaphore(vk::Handle::as_raw(semaphore)), false);
        }
        fn retired_semaphores(&self) -> &Mutex<Vec<RetiredSleepSemaphore>> {
            &self.retired
        }
        fn wait_idle(&self) {
            self.log(Call::WaitIdle, false);
        }
    }

    type State = Arc<SwapchainReflexState<FakeDevice>>;

    /// A surface and a device. The returned state stands for the swapchain that owns it.
    fn fixture() -> (Arc<FakeDevice>, Arc<SurfaceReflex<FakeDevice>>, State) {
        let device = Arc::<FakeDevice>::default();
        let reflex = Arc::new(SurfaceReflex::new());
        let state = swapchain(&device);
        reflex.attach(&device, Some(&state)).unwrap();
        (device, reflex, state)
    }

    fn swapchain(device: &Arc<FakeDevice>) -> State {
        let state = SwapchainReflexState::new(device, vk::SwapchainKHR::null()).unwrap();
        *device.swapchain_sync.lock() = Arc::clone(&state.swapchain_sync);
        state
    }

    #[test]
    fn only_sleep_and_timings_need_the_swapchain() {
        const MARKER: ReflexMarker = ReflexMarker::SimulationStart;
        let (device, reflex, state) = fixture();
        reflex.set_mode(&device, ON).unwrap();
        reflex.set_marker(&device, 7, MARKER).unwrap();
        reflex.sleep(&device).unwrap();
        reflex.timings(&device).unwrap();
        assert_eq!(
            device.take_calls(),
            [
                Call::SetMode(ON),
                Call::SetMarker(7, MARKER),
                Call::Sleep,
                Call::Wait,
                Call::Timings,
            ]
        );

        // An acquire or present that never returns.
        let _acquire = state.synchronize_swapchain();
        reflex.set_mode(&device, ON).unwrap();
        reflex.set_marker(&device, 8, MARKER).unwrap();
        assert_eq!(reflex.timings(&device), Err(ReflexError::Timeout));
        assert_eq!(
            reflex.set_marker(&device, 0, MARKER),
            Err(ReflexError::InvalidFrameId)
        );
        assert_eq!(
            device.take_calls(),
            [Call::SetMode(ON), Call::SetMarker(8, MARKER)]
        );
    }

    #[test]
    fn waiting_for_another_sleep_ends_with_reflex_or_the_swapchain() {
        let (device, reflex, _state) = fixture();
        let off = || reflex.set_mode(&device, ReflexSleepMode::OFF).unwrap();
        let release = || *reflex.target.write() = VulkanReflexSurfaceState::Unconfigured;
        let closing = AtomicBool::new(false);
        let cancel = || closing.store(true, Ordering::Release);
        let steps: [(&dyn Fn(), _); 3] = [
            (&off, Ok(())),
            (&cancel, Err(ReflexError::SurfaceUnconfigured)),
            (&release, Err(ReflexError::SurfaceUnconfigured)),
        ];
        for (end, expected) in steps {
            closing.store(false, Ordering::Release);
            reflex.set_mode(&device, ON).unwrap();
            let (sender, results) = mpsc::channel();
            thread::scope(|scope| {
                // Dropped before the waiter is joined, so that a failure doesn't hang.
                let _other_sleep = reflex.sleep_gate.lock();
                scope.spawn(|| {
                    sender.send(None).unwrap();
                    sender
                        .send(Some(reflex.sleep_cancellable(&device, &closing)))
                        .unwrap();
                });
                assert_eq!(results.recv(), Ok(None));
                // The call waits for longer than a slice.
                let slice = Duration::from_nanos(WAIT_SLICE_NS);
                assert!(results.recv_timeout(slice * 3 / 2).is_err());
                end();
                let result = results.recv_timeout(Duration::from_secs(10));
                assert_eq!(result, Ok(Some(expected)));
            });
        }
        assert!(!device.take_calls().contains(&Call::Sleep));
    }

    #[test]
    fn cancelling_a_sleep_preserves_its_pending_signal() {
        let (device, reflex, state) = fixture();
        reflex.set_mode(&device, ON).unwrap();
        device.stuck.store(true, Ordering::Relaxed);
        let closing = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&closing);
        *device.on_wait.lock() = Some(Box::new(move || cancel.store(true, Ordering::Release)));
        assert_eq!(
            reflex.sleep_cancellable(&device, &closing),
            Err(ReflexError::SurfaceUnconfigured)
        );
        assert_eq!(
            device.take_calls(),
            [Call::SetMode(ON), Call::Sleep, Call::Wait]
        );
        assert!(state.tracker.lock().pending.is_some());

        // Another caller must retire the old signal before issuing a new sleep.
        device.stuck.store(false, Ordering::Relaxed);
        reflex.sleep(&device).unwrap();
        assert_eq!(device.take_calls(), [Call::Wait, Call::Sleep, Call::Wait]);
    }

    #[test]
    fn turning_reflex_off_during_a_wait_issues_no_sleep() {
        let (device, reflex, _state) = fixture();
        reflex.set_mode(&device, ON).unwrap();
        device.stuck.store(true, Ordering::Relaxed);
        assert_eq!(reflex.sleep(&device), Err(ReflexError::Timeout));
        device.stuck.store(false, Ordering::Relaxed);
        device.take_calls();

        let hook = {
            let (device, reflex) = (Arc::clone(&device), Arc::clone(&reflex));
            move || reflex.set_mode(&device, ReflexSleepMode::OFF).unwrap()
        };
        *device.on_wait.lock() = Some(Box::new(hook));
        assert_eq!(reflex.sleep(&device), Ok(()));
        assert_eq!(
            device.take_calls(),
            [Call::Wait, Call::SetMode(ReflexSleepMode::OFF)]
        );
    }

    /// The driver only signals sleeps of a live swapchain, so the swapchain has to outlive its
    /// semaphore.
    #[test]
    fn clearing_leaves_the_swapchain_with_the_last_reference() {
        let (device, reflex, state) = fixture();
        reflex
            .set_mode(&device, ReflexSleepMode::new(ReflexMode::On, u32::MAX))
            .unwrap();
        device.stuck.store(true, Ordering::Relaxed);
        let (sender, waiting) = mpsc::channel();
        let sleeping = Arc::downgrade(&state);
        *device.on_wait.lock() = Some(Box::new(move || {
            sender.send(()).unwrap();
            let state = sleeping.upgrade().unwrap();
            while !state.released.load(Ordering::Acquire) {
                thread::yield_now();
            }
        }));
        thread::scope(|scope| {
            let sleep = scope.spawn(|| reflex.sleep(&device));
            waiting.recv().unwrap();
            reflex.clear();
            assert_eq!(Arc::strong_count(&state), 1);
            assert_eq!(sleep.join().unwrap(), Err(ReflexError::SurfaceUnconfigured));
        });
        assert_eq!(reflex.sleep(&device), Err(ReflexError::SurfaceUnconfigured));
    }

    #[test]
    fn unsignaled_semaphores_are_destroyed_before_the_device() {
        let (device, reflex, mut state) = fixture();
        let destroyed = || {
            let mut calls = device.take_calls();
            calls.retain(|call| matches!(call, Call::WaitIdle | Call::DestroySemaphore(_)));
            calls
        };
        // Each swapchain is released with a sleep that the driver never finished.
        reflex.set_mode(&device, ON).unwrap();
        device.stuck.store(true, Ordering::Relaxed);
        for retired in 1..=2 {
            assert_eq!(reflex.sleep(&device), Err(ReflexError::Timeout));
            reflex.clear();
            drop(state);
            assert_eq!(device.retired.lock().len(), retired);
            state = swapchain(&device);
            reflex.attach(&device, Some(&state)).unwrap();
        }
        assert_eq!(destroyed(), []);

        // The next swapchain destroys those that finished late.
        device.stuck.store(false, Ordering::Relaxed);
        reflex.clear();
        drop(state);
        assert_eq!(destroyed(), [Call::DestroySemaphore(3)]);
        state = swapchain(&device);
        assert_eq!(
            destroyed(),
            [Call::DestroySemaphore(1), Call::DestroySemaphore(2)]
        );

        // The device destroys the rest, even if they never finish.
        reflex.attach(&device, Some(&state)).unwrap();
        device.stuck.store(true, Ordering::Relaxed);
        assert_eq!(reflex.sleep(&device), Err(ReflexError::Timeout));
        reflex.clear();
        drop(state);
        destroy_retired_semaphores(&*device);
        assert_eq!(destroyed(), [Call::WaitIdle, Call::DestroySemaphore(4)]);
        destroy_retired_semaphores(&*device);
        assert_eq!(destroyed(), []);
    }

    #[test]
    fn the_mode_moves_to_the_next_swapchain() {
        let (device, reflex, state) = fixture();
        reflex.set_mode(&device, ON).unwrap();
        // A swapchain without support doesn't lose the mode.
        for next in [Some(&state), None, Some(&state)] {
            device.take_calls();
            reflex.clear();
            reflex.attach(&device, next).unwrap();
            let expected = next.map(|_| Call::SetMode(ON));
            assert_eq!(device.take_calls(), expected.as_slice());
        }
        assert_eq!(reflex.mode(&device), Ok(ON));

        let attach_with = |error| {
            *device.mode_error.lock() = Some(error);
            reflex.clear();
            reflex.attach(&device, Some(&state))
        };
        let lost = attach_with(vk::Result::ERROR_DEVICE_LOST);
        assert_eq!(lost, Err(crate::DeviceError::Lost));
        assert_eq!(reflex.mode(&device), Err(ReflexError::SurfaceUnconfigured));
        attach_with(vk::Result::ERROR_INITIALIZATION_FAILED).unwrap();
        assert_eq!(reflex.mode(&device), Ok(ReflexSleepMode::OFF));
    }

    #[test]
    fn calls_for_another_device_are_rejected() {
        let (device, reflex, state) = fixture();
        let other = Arc::<FakeDevice>::default();
        let call = |device| {
            [
                reflex.mode(device).map(|_| ()),
                reflex.set_mode(device, ON),
                reflex.sleep(device),
                reflex.set_marker(device, 1, ReflexMarker::InputSample),
                reflex.timings(device).map(|_| ()),
            ]
        };
        for (state, expected) in [
            (Some(&state), Ok(())),
            (None, Err(ReflexError::Unsupported)),
        ] {
            reflex.attach(&device, state).unwrap();
            assert_eq!(call(&other), [Err(ReflexError::SurfaceUnconfigured); 5]);
            assert_eq!(call(&device), [expected; 5]);
        }
        assert_eq!(other.take_calls(), []);
    }
}
