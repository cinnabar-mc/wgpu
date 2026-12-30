//! Revocable access to a surface without owning its window.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    borrow::Borrow,
    sync::atomic::{AtomicBool, Ordering},
};
use wgpu_sync::{Condvar, CondvarMutex};
use wgt::{ReflexError, ReflexFrameReport, ReflexMarker, ReflexSleepMode};

use super::{Device, ReflexFailure, Surface};

struct State {
    surface: Weak<Surface>,
    active_calls: usize,
}

struct Endpoint {
    state: CondvarMutex<State>,
    drained: Condvar,
    // Set under the state lock. HAL waits can observe it without taking any surface locks.
    closing: AtomicBool,
}

// Keep downstream Send + Sync checks from recursing through the entire surface graph.
type SharedEndpoint = Arc<dyn Borrow<Endpoint> + Send + Sync>;

/// Drop this before releasing the surface or its window.
pub struct ReflexOwner(SharedEndpoint);

impl ReflexOwner {
    pub fn new(surface: &Arc<Surface>) -> Self {
        Self(Arc::new(Endpoint {
            state: CondvarMutex::new(State {
                surface: Arc::downgrade(surface),
                active_calls: 0,
            }),
            drained: Condvar::new(),
            closing: AtomicBool::new(false),
        }))
    }

    pub fn handle(&self) -> ReflexHandle {
        ReflexHandle(Arc::clone(&self.0))
    }
}

impl Drop for ReflexOwner {
    fn drop(&mut self) {
        let endpoint = self.0.as_ref().borrow();
        let mut state = endpoint.state.lock();
        endpoint.closing.store(true, Ordering::Release);
        state.surface = Weak::new();
        while state.active_calls != 0 {
            endpoint.drained.wait(&mut state);
        }
    }
}

/// Fields drop in order, including during unwinding. Release the surface before
/// telling its owner that the window can be destroyed.
struct Lease<'a> {
    surface: Arc<Surface>,
    _active: ActiveCall<'a>,
}

struct ActiveCall<'a>(&'a Endpoint);

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.active_calls -= 1;
        if state.active_calls == 0 {
            self.0.drained.notify_one();
        }
    }
}

/// A non-owning reference to the Reflex operations of one surface.
#[derive(Clone)]
pub struct ReflexHandle(SharedEndpoint);

impl ReflexHandle {
    pub fn is_same_surface(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn endpoint(&self) -> &Endpoint {
        self.0.as_ref().borrow()
    }

    fn lease(&self) -> Result<Lease<'_>, ReflexError> {
        let endpoint = self.endpoint();
        let mut state = endpoint.state.lock();
        // Revocation clears the weak reference under this same lock.
        let surface = state
            .surface
            .upgrade()
            .ok_or(ReflexError::SurfaceUnconfigured)?;
        state.active_calls += 1;
        Ok(Lease {
            surface,
            _active: ActiveCall(endpoint),
        })
    }

    fn call<T>(
        &self,
        operation: impl for<'a> FnOnce(&Surface, Option<&'a Device>) -> Result<T, ReflexFailure<'a>>,
    ) -> Result<T, ReflexError> {
        // Even destroying an uncalled device-lost closure may drop the owner. Keep
        // the device outside the lease scope, including when the HAL unwinds.
        let device;
        let result = {
            let lease = self.lease()?;
            device = lease.surface.configured_device();
            operation(&lease.surface, device.as_deref())
        };
        result.map_err(ReflexFailure::report)
    }

    pub fn set_reflex_sleep_mode(&self, mode: ReflexSleepMode) -> Result<(), ReflexError> {
        self.call(|s, device| {
            s.with_reflex_surface(device, |surface, device| {
                surface.set_reflex_sleep_mode(device, mode)
            })
        })
    }

    pub fn reflex_sleep_mode(&self) -> ReflexSleepMode {
        self.call(|s, device| {
            s.with_reflex_surface(device, |surface, device| {
                Ok(surface.reflex_sleep_mode(device))
            })
        })
        .unwrap_or(ReflexSleepMode::OFF)
    }

    pub fn reflex_sleep(&self) -> Result<(), ReflexError> {
        self.call(|s, device| {
            s.with_reflex_surface(device, |surface, device| {
                surface.reflex_sleep_cancellable(device, &self.endpoint().closing)
            })
        })
    }

    pub fn set_reflex_marker(
        &self,
        frame_id: u64,
        marker: ReflexMarker,
    ) -> Result<(), ReflexError> {
        self.call(|s, device| s.reflex_marker_deferred(device, frame_id, marker))
    }

    pub fn reflex_timings(&self) -> Result<Vec<ReflexFrameReport>, ReflexError> {
        self.call(|s, device| {
            s.with_reflex_surface(device, |surface, device| surface.reflex_timings(device))
        })
    }
}
