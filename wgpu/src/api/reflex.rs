use alloc::vec::Vec;
use core::fmt;

use crate::{ReflexError, ReflexFrameReport, ReflexMarker, ReflexSleepMode};

/// Shareable access to NVIDIA Reflex, obtained from [`Surface::reflex_handle`](crate::Surface::reflex_handle).
///
/// Once the surface is dropped, calls return [`ReflexError::SurfaceUnconfigured`]
/// and the mode is [`ReflexSleepMode::OFF`]. Web, custom and noop handles are
/// inert and return [`ReflexError::Unsupported`] instead.
#[derive(Clone)]
#[non_exhaustive]
pub struct ReflexHandle {
    #[cfg(native)]
    pub(super) inner: Option<wgc::present::ReflexHandle>,
}

static_assertions::assert_impl_all!(ReflexHandle: Clone, Send, Sync, core::fmt::Debug);

impl fmt::Debug for ReflexHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReflexHandle").finish_non_exhaustive()
    }
}

impl ReflexHandle {
    /// Whether both handles refer to the same surface, even after it is dropped.
    /// Inert handles always compare false.
    pub fn is_same_surface(&self, other: &Self) -> bool {
        #[cfg(native)]
        if let (Some(a), Some(b)) = (&self.inner, &other.inner) {
            return a.is_same_surface(b);
        }
        #[cfg(not(native))]
        let _ = other;
        false
    }

    /// Sets pacing as in [`Surface::set_reflex_sleep_mode`](crate::Surface::set_reflex_sleep_mode).
    pub fn set_reflex_sleep_mode(&self, mode: ReflexSleepMode) -> Result<(), ReflexError> {
        #[cfg(native)]
        if let Some(inner) = &self.inner {
            return inner.set_reflex_sleep_mode(mode);
        }
        #[cfg(not(native))]
        let _ = mode;
        Err(ReflexError::Unsupported)
    }

    /// Returns the current mode, or [`ReflexSleepMode::OFF`] if unavailable.
    pub fn reflex_sleep_mode(&self) -> ReflexSleepMode {
        #[cfg(native)]
        if let Some(inner) = &self.inner {
            return inner.reflex_sleep_mode();
        }
        ReflexSleepMode::OFF
    }

    /// Blocks until NVIDIA Reflex allows the next frame to begin.
    pub fn reflex_sleep(&self) -> Result<(), ReflexError> {
        #[cfg(native)]
        if let Some(inner) = &self.inner {
            return inner.reflex_sleep();
        }
        Err(ReflexError::Unsupported)
    }

    /// Records a marker as in [`Surface::set_reflex_marker`](crate::Surface::set_reflex_marker).
    pub fn set_reflex_marker(
        &self,
        frame_id: u64,
        marker: ReflexMarker,
    ) -> Result<(), ReflexError> {
        #[cfg(native)]
        if let Some(inner) = &self.inner {
            return inner.set_reflex_marker(frame_id, marker);
        }
        #[cfg(not(native))]
        let _ = (frame_id, marker);
        Err(ReflexError::Unsupported)
    }

    /// Returns recent frame timings reported by the NVIDIA driver.
    pub fn reflex_timings(&self) -> Result<Vec<ReflexFrameReport>, ReflexError> {
        #[cfg(native)]
        if let Some(inner) = &self.inner {
            return inner.reflex_timings();
        }
        Err(ReflexError::Unsupported)
    }
}
