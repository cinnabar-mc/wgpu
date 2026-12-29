use core::fmt;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// NVIDIA Reflex low-latency mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum ReflexMode {
    /// Disable low-latency scheduling.
    #[default]
    Off,
    /// Enable low-latency scheduling.
    On,
    /// Enable low-latency scheduling and request higher GPU clocks.
    OnBoost,
}

/// NVIDIA Reflex scheduling and frame pacing settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReflexSleepMode {
    /// Low-latency scheduling mode.
    pub mode: ReflexMode,
    /// Minimum interval between frames in microseconds, or zero for no limit.
    pub minimum_interval_us: u32,
}

impl ReflexSleepMode {
    /// Disable both low-latency scheduling and frame rate limiting.
    pub const OFF: Self = Self::new(ReflexMode::Off, 0);

    /// Select a scheduling mode and minimum frame interval in microseconds.
    pub const fn new(mode: ReflexMode, minimum_interval_us: u32) -> Self {
        Self {
            mode,
            minimum_interval_us,
        }
    }

    /// Whether low-latency scheduling or frame rate limiting is enabled.
    pub const fn is_enabled(self) -> bool {
        !matches!(self.mode, ReflexMode::Off) || self.minimum_interval_us > 0
    }
}

/// A point in a frame's lifetime reported to NVIDIA Reflex.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum ReflexMarker {
    /// Simulation begins.
    SimulationStart,
    /// Simulation ends.
    SimulationEnd,
    /// Submission of rendering work begins.
    RenderSubmitStart,
    /// Submission of rendering work ends.
    RenderSubmitEnd,
    /// Presentation begins.
    PresentStart,
    /// Presentation ends.
    PresentEnd,
    /// The application samples input.
    InputSample,
    /// Trigger a flash for latency measurement.
    TriggerFlash,
}

/// NVIDIA Reflex support for a surface and adapter pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReflexCapabilities {
    /// Low-latency scheduling is available.
    pub supported: bool,
    /// The adapter supports [`ReflexMode::OnBoost`].
    pub boost: bool,
    /// The application can report frame markers.
    pub markers: bool,
    /// The driver can return frame timing reports.
    pub timings: bool,
    /// Queue submissions can be associated with explicit frame IDs.
    ///
    /// This is always false for now, because there is no API to tag a submission with a frame ID.
    /// The driver attributes submissions to frames from the markers around them.
    pub explicit_submission_ids: bool,
}

/// Driver-reported NVIDIA Reflex timestamps and durations in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReflexFrameReport {
    /// Application-provided frame identifier.
    pub frame_id: u64,
    /// Input sampling timestamp.
    pub input_sample_time_us: u64,
    /// Simulation start timestamp.
    pub sim_start_time_us: u64,
    /// Simulation end timestamp.
    pub sim_end_time_us: u64,
    /// Rendering submission start timestamp.
    pub render_submit_start_time_us: u64,
    /// Rendering submission end timestamp.
    pub render_submit_end_time_us: u64,
    /// Presentation start timestamp.
    pub present_start_time_us: u64,
    /// Presentation end timestamp.
    pub present_end_time_us: u64,
    /// Driver processing start timestamp.
    pub driver_start_time_us: u64,
    /// Driver processing end timestamp.
    pub driver_end_time_us: u64,
    /// OS render queue entry timestamp.
    pub os_render_queue_start_time_us: u64,
    /// OS render queue exit timestamp.
    pub os_render_queue_end_time_us: u64,
    /// GPU rendering start timestamp.
    pub gpu_render_start_time_us: u64,
    /// GPU rendering end timestamp.
    pub gpu_render_end_time_us: u64,
    /// Time spent actively rendering on the GPU.
    pub gpu_active_render_time_us: u32,
    /// Total GPU frame duration.
    pub gpu_frame_time_us: u32,
}

/// An error from an NVIDIA Reflex operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReflexError {
    /// The requested Reflex operation is unavailable.
    Unsupported,
    /// The surface has no presentation configuration, or is being reconfigured on another thread.
    SurfaceUnconfigured,
    /// The frame identifier is zero.
    InvalidFrameId,
    /// The operation timed out.
    Timeout,
    /// The device was lost.
    DeviceLost,
    /// A native driver error code.
    DriverError(i32),
}

impl fmt::Display for ReflexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("NVIDIA Reflex operation is unsupported"),
            Self::SurfaceUnconfigured => f.write_str("Surface is not configured for presentation"),
            Self::InvalidFrameId => f.write_str("NVIDIA Reflex frame ID must be nonzero"),
            Self::Timeout => f.write_str("NVIDIA Reflex operation timed out"),
            Self::DeviceLost => f.write_str("Device was lost"),
            Self::DriverError(code) => write!(f, "NVIDIA Reflex driver error {code}"),
        }
    }
}

impl core::error::Error for ReflexError {}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn sleep_mode() {
        assert_eq!(ReflexSleepMode::default(), ReflexSleepMode::OFF);
        assert!(!ReflexSleepMode::OFF.is_enabled());
        assert!(ReflexSleepMode::new(ReflexMode::Off, 1).is_enabled());
        assert!(ReflexSleepMode::new(ReflexMode::On, 0).is_enabled());
        assert!(ReflexSleepMode::new(ReflexMode::OnBoost, 0).is_enabled());
    }

    #[test]
    fn error_messages() {
        assert_eq!(
            ReflexError::InvalidFrameId.to_string(),
            "NVIDIA Reflex frame ID must be nonzero"
        );
        assert_eq!(
            ReflexError::DriverError(-42).to_string(),
            "NVIDIA Reflex driver error -42"
        );
    }
}
