use alloc::{boxed::Box, vec::Vec};
use core::time::Duration;

use crate::{
    DynDevice, DynFence, DynResource, DynSurfaceTexture, Surface, SurfaceConfiguration,
    SurfaceError,
};

use super::DynResourceExt as _;

#[derive(Debug)]
pub struct DynAcquiredSurfaceTexture {
    pub texture: Box<dyn DynSurfaceTexture>,
    /// The presentation configuration no longer matches
    /// the surface properties exactly, but can still be used to present
    /// to the surface successfully.
    pub suboptimal: bool,
}

pub trait DynSurface: DynResource {
    /// Dynamic version of [Surface::configure]
    unsafe fn configure(
        &self,
        device: &dyn DynDevice,
        config: &SurfaceConfiguration,
    ) -> Result<(), SurfaceError>;

    /// Dynamic version of [Surface::unconfigure]
    unsafe fn unconfigure(&self, device: &dyn DynDevice);

    /// Dynamic version of [Surface::acquire_texture]
    unsafe fn acquire_texture(
        &self,
        timeout: Option<Duration>,
        fence: &dyn DynFence,
    ) -> Result<DynAcquiredSurfaceTexture, SurfaceError>;

    /// Dynamic version of [Surface::discard_texture]
    unsafe fn discard_texture(&self, texture: Box<dyn DynSurfaceTexture>);

    /// Dynamic version of [Surface::set_reflex_sleep_mode]
    fn set_reflex_sleep_mode(
        &self,
        device: &dyn DynDevice,
        mode: wgt::ReflexSleepMode,
    ) -> Result<(), wgt::ReflexError>;

    /// Dynamic version of [Surface::reflex_sleep_mode]
    fn reflex_sleep_mode(&self, device: &dyn DynDevice) -> wgt::ReflexSleepMode;

    /// Dynamic version of [Surface::reflex_sleep]
    fn reflex_sleep(&self, device: &dyn DynDevice) -> Result<(), wgt::ReflexError>;

    /// Dynamic version of [Surface::reflex_sleep_cancellable]
    fn reflex_sleep_cancellable(
        &self,
        device: &dyn DynDevice,
        _closing: &wgpu_sync::atomic::AtomicBool,
    ) -> Result<(), wgt::ReflexError> {
        self.reflex_sleep(device)
    }

    /// Dynamic version of [Surface::set_reflex_marker]
    fn set_reflex_marker(
        &self,
        device: &dyn DynDevice,
        frame_id: u64,
        marker: wgt::ReflexMarker,
    ) -> Result<(), wgt::ReflexError>;

    /// Dynamic version of [Surface::reflex_timings]
    fn reflex_timings(
        &self,
        device: &dyn DynDevice,
    ) -> Result<Vec<wgt::ReflexFrameReport>, wgt::ReflexError>;
}

impl<S: Surface + DynResource> DynSurface for S {
    unsafe fn configure(
        &self,
        device: &dyn DynDevice,
        config: &SurfaceConfiguration,
    ) -> Result<(), SurfaceError> {
        let device = device.expect_downcast_ref();
        unsafe { S::configure(self, device, config) }
    }

    unsafe fn unconfigure(&self, device: &dyn DynDevice) {
        let device = device.expect_downcast_ref();
        unsafe { S::unconfigure(self, device) }
    }

    unsafe fn acquire_texture(
        &self,
        timeout: Option<Duration>,
        fence: &dyn DynFence,
    ) -> Result<DynAcquiredSurfaceTexture, SurfaceError> {
        let fence = fence.expect_downcast_ref();
        unsafe { S::acquire_texture(self, timeout, fence) }.map(|ast| {
            let texture = Box::new(ast.texture);
            let suboptimal = ast.suboptimal;
            DynAcquiredSurfaceTexture {
                texture,
                suboptimal,
            }
        })
    }

    unsafe fn discard_texture(&self, texture: Box<dyn DynSurfaceTexture>) {
        unsafe { S::discard_texture(self, texture.unbox()) }
    }

    fn set_reflex_sleep_mode(
        &self,
        device: &dyn DynDevice,
        mode: wgt::ReflexSleepMode,
    ) -> Result<(), wgt::ReflexError> {
        S::set_reflex_sleep_mode(self, device.expect_downcast_ref(), mode)
    }

    fn reflex_sleep_mode(&self, device: &dyn DynDevice) -> wgt::ReflexSleepMode {
        S::reflex_sleep_mode(self, device.expect_downcast_ref())
    }

    fn reflex_sleep(&self, device: &dyn DynDevice) -> Result<(), wgt::ReflexError> {
        S::reflex_sleep(self, device.expect_downcast_ref())
    }

    fn reflex_sleep_cancellable(
        &self,
        device: &dyn DynDevice,
        closing: &wgpu_sync::atomic::AtomicBool,
    ) -> Result<(), wgt::ReflexError> {
        S::reflex_sleep_cancellable(self, device.expect_downcast_ref(), closing)
    }

    fn set_reflex_marker(
        &self,
        device: &dyn DynDevice,
        frame_id: u64,
        marker: wgt::ReflexMarker,
    ) -> Result<(), wgt::ReflexError> {
        S::set_reflex_marker(self, device.expect_downcast_ref(), frame_id, marker)
    }

    fn reflex_timings(
        &self,
        device: &dyn DynDevice,
    ) -> Result<Vec<wgt::ReflexFrameReport>, wgt::ReflexError> {
        S::reflex_timings(self, device.expect_downcast_ref())
    }
}
