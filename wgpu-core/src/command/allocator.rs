use alloc::{boxed::Box, vec::Vec};

use crate::{
    command::pass_recorder::PassRecorder,
    lock::{rank, Mutex},
    track::Tracker,
};

#[derive(Default)]
struct FreeEncoders {
    raw: Vec<Box<dyn hal::DynCommandEncoder>>,
    trackers: Vec<Tracker>,
}

/// A pool of free [`wgpu_hal::CommandEncoder`]s, owned by a `Device`.
///
/// Each encoder in this list is in the "closed" state.
///
/// Since a raw [`CommandEncoder`][ce] is itself a pool for allocating
/// raw [`CommandBuffer`][cb]s, this is a pool of pools.
///
/// It also pools the [`PassRecorder`]s used while encoding passes.
///
/// [`wgpu_hal::CommandEncoder`]: hal::CommandEncoder
/// [ce]: hal::CommandEncoder
/// [cb]: hal::Api::CommandBuffer
pub(crate) struct CommandAllocator {
    free_encoders: Mutex<FreeEncoders>,
    /// Empty [`PassRecorder`]s, kept to reuse their allocations.
    free_pass_recorders: Mutex<Vec<PassRecorder>>,
}

impl CommandAllocator {
    pub(crate) fn new() -> Self {
        Self {
            free_encoders: Mutex::new(
                rank::COMMAND_ALLOCATOR_FREE_ENCODERS,
                FreeEncoders::default(),
            ),
            free_pass_recorders: Mutex::new(
                rank::COMMAND_ALLOCATOR_FREE_PASS_RECORDERS,
                Vec::new(),
            ),
        }
    }

    /// Return a fresh [`wgpu_hal::CommandEncoder`] in the "closed" state.
    ///
    /// If we have free encoders in the pool, take one of those. Otherwise,
    /// create a new one on `device`.
    ///
    /// [`wgpu_hal::CommandEncoder`]: hal::CommandEncoder
    pub(crate) fn acquire_encoder(
        &self,
        device: &dyn hal::DynDevice,
        queue: &dyn hal::DynQueue,
    ) -> Result<Box<dyn hal::DynCommandEncoder>, hal::DeviceError> {
        let mut free_encoders = self.free_encoders.lock();
        match free_encoders.raw.pop() {
            Some(encoder) => Ok(encoder),
            None => unsafe {
                let hal_desc = hal::CommandEncoderDescriptor { label: None, queue };
                device.create_command_encoder(&hal_desc)
            },
        }
    }

    /// Add `encoder` back to the free pool.
    pub(crate) fn release_encoder(&self, encoder: Box<dyn hal::DynCommandEncoder>) {
        let mut free_encoders = self.free_encoders.lock();
        free_encoders.raw.push(encoder);
    }

    /// Reuse only trackers from this device, with its backend's ordering masks.
    pub(crate) fn acquire_tracker(&self, device: &crate::device::Device) -> Tracker {
        self.free_encoders.lock().trackers.pop().unwrap_or_else(|| {
            Tracker::new(device.ordered_buffer_usages, device.ordered_texture_usages)
        })
    }

    /// Drop references outside the allocator lock before caching empty storage.
    pub(crate) fn release_tracker(&self, mut tracker: Tracker) {
        tracker.clear();
        self.free_encoders.lock().trackers.push(tracker);
    }

    /// Return an empty [`PassRecorder`], reusing a released one if there is one.
    pub(crate) fn acquire_pass_recorder(&self) -> PassRecorder {
        self.free_pass_recorders.lock().pop().unwrap_or_default()
    }

    /// Add `recorder` back to the free pool, dropping any recording it still holds.
    pub(crate) fn release_pass_recorder(&self, mut recorder: PassRecorder) {
        recorder.clear();
        self.free_pass_recorders.lock().push(recorder);
    }
}
