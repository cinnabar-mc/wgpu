//! Rendering into pooled images, decoupled from drawable availability.
//!
//! Immediate copies the newest frame into each drawable as soon as the layer frees one. Mailbox
//! copies the newest finished frame into the drawable a display link delivers for each refresh.

mod pool;
use pool::{Admission, Key, Pool, SLOTS};

use super::display_link::{DisplayLink, Drawable, Layer, Receiver, Turnstile};
use alloc::{sync::Arc, vec::Vec};
use core::{cell::Cell, ptr::NonNull, time::Duration};
use dispatch2::{
    DispatchGroup, DispatchGroupGuard, DispatchQoS, DispatchQueue, DispatchQueueAttr,
    DispatchRetained, DispatchTime, GlobalQueueIdentifier,
};
use objc2::{
    rc::{autoreleasepool, Retained},
    runtime::{NSObject, ProtocolObject},
    MainThreadMarker,
};
use objc2_foundation::{ns_string, NSQualityOfService, NSThread};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLDrawable, MTLOrigin, MTLSharedEvent, MTLSize, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use std::{thread::JoinHandle, time::Instant};
use wgpu_sync::{Condvar, CondvarMutex as Mutex};

/// How long to wait for a change after the layer refuses a drawable, as a hidden window can.
const DRAWABLE_RETRY: Duration = Duration::from_millis(100);

type CompletedBuffer = NonNull<ProtocolObject<dyn MTLCommandBuffer>>;
type CopyBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;

#[derive(Debug)]
struct Image {
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    /// Counts this image's finished render submissions. Shared, so that a failed render can be
    /// signaled from the CPU instead of leaving a copy waiting for it.
    rendered: Retained<ProtocolObject<dyn MTLSharedEvent>>,
}

#[derive(Debug)]
pub(super) struct Shared {
    images: [Image; SLOTS],
    pool: Mutex<Pool>,
    changed: Condvar,
}

// SAFETY: Metal textures and events support multiple threads; the pool orders all access.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// Allocates images matching the layer's drawables and `config`.
    fn new(
        layer: &CAMetalLayer,
        device: &ProtocolObject<dyn MTLDevice>,
        config: &crate::SurfaceConfiguration,
        admission: Admission,
    ) -> Option<Arc<Self>> {
        let descriptor = MTLTextureDescriptor::new();
        descriptor.setTextureType(MTLTextureType::Type2D);
        unsafe {
            descriptor.setWidth(config.extent.width as usize);
            descriptor.setHeight(config.extent.height as usize);
        }
        descriptor.setPixelFormat(layer.pixelFormat());
        descriptor.setStorageMode(MTLStorageMode::Private);
        // Frames never rendered to are cleared by a render pass, whatever usage was configured.
        descriptor.setUsage(
            super::conv::map_texture_usage(config.format, config.usage)
                | MTLTextureUsage::PixelFormatView
                | MTLTextureUsage::RenderTarget,
        );
        let images = (0..SLOTS)
            .map(|_| {
                Some(Image {
                    texture: device.newTextureWithDescriptor(&descriptor)?,
                    rendered: device.newSharedEvent()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // The same bound the layer's own drawables would put on unfinished frames.
        let max_rendering = config.maximum_frame_latency as usize + 1;
        Some(Arc::new(Self {
            images: images.try_into().ok()?,
            pool: Mutex::new(Pool::new(admission, max_rendering)),
            changed: Condvar::new(),
        }))
    }

    /// Waits only for bounded rendering/copy work, never for a free display drawable.
    pub(super) fn acquire(self: &Arc<Self>, timeout: Option<Duration>) -> Option<Frame> {
        let until = timeout.map(|timeout| Instant::now() + timeout);
        let mut pool = self.pool.lock();
        loop {
            if let Some(key) = pool.acquire() {
                return Some(Frame {
                    shared: self.clone(),
                    key,
                    published: false,
                });
            }
            let remaining = until.map(|until| until.saturating_duration_since(Instant::now()));
            if pool.stopped || remaining.is_some_and(|remaining| remaining.is_zero()) {
                return None;
            }
            match remaining {
                Some(remaining) => {
                    self.changed.wait_for(&mut pool, remaining);
                }
                None => self.changed.wait(&mut pool),
            }
        }
    }

    /// Sleeps until an image can be presented; `false` once stopped.
    fn wait_for_image(&self) -> bool {
        let mut pool = self.pool.lock();
        while !pool.has_ready() && !pool.stopped {
            self.changed.wait(&mut pool);
        }
        !pool.stopped
    }

    /// Sleeps until something changes or it is time to ask for a drawable again.
    fn back_off(&self) {
        let mut pool = self.pool.lock();
        if !pool.stopped {
            self.changed.wait_for(&mut pool, DRAWABLE_RETRY);
        }
    }

    fn is_stopped(&self) -> bool {
        self.pool.lock().stopped
    }

    fn stop(&self) {
        self.pool.lock().stop();
        self.changed.notify_all();
    }

    /// Encodes a copy of the newest image into `target`, which waits on the GPU for its render.
    /// `None` when there is nothing to copy or `target` has another size or format.
    fn encode_copy(
        self: &Arc<Self>,
        queue: &PresentQueue,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Option<(CopyBuffer, Arc<Reading>)> {
        let (key, rendered) = self.pool.lock().take()?;
        let reading = Arc::new(Reading {
            shared: self.clone(),
            key,
        });
        let image = &self.images[key.index];
        let source = &image.texture;
        if source.width() != target.width()
            || source.height() != target.height()
            || source.pixelFormat() != target.pixelFormat()
        {
            return None;
        }
        let buffer = queue.0.commandBuffer()?;
        buffer.setLabel(Some(ns_string!("(wgpu internal) Latest image present")));
        buffer.encodeWaitForEvent_value(ProtocolObject::from_ref(&*image.rendered), rendered);
        let blit = buffer.blitCommandEncoder()?;
        let origin = MTLOrigin { x: 0, y: 0, z: 0 };
        let size = MTLSize {
            width: source.width(),
            height: source.height(),
            depth: 1,
        };
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                source, 0, 0, origin, size, target, 0, 0, origin);
        }
        blit.endEncoding();
        let copied = Cell::new(Some(reading.clone()));
        let completed = block2::RcBlock::new(move |_: CompletedBuffer| drop(copied.take()));
        // SAFETY: Metal copies this block; retained state outlives its completion callback.
        unsafe { buffer.addCompletedHandler(block2::RcBlock::as_ptr(&completed)) };
        Some((buffer, reading))
    }
}

/// A presenter's hold on the image it copies; dropping the last clone lets it be reused.
#[derive(Debug)]
struct Reading {
    shared: Arc<Shared>,
    key: Key,
}

impl Reading {
    fn is_presentable(&self) -> bool {
        self.shared.pool.lock().is_presentable(self.key)
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.shared.pool.lock().release(self.key);
        self.shared.changed.notify_all();
    }
}

/// An acquired image, returned to the pool on drop unless it was published.
#[derive(Debug)]
pub(super) struct Frame {
    shared: Arc<Shared>,
    key: Key,
    published: bool,
}

impl Frame {
    /// The exact surface-format render target owned by this acquisition.
    pub(super) fn texture(&self) -> &Retained<ProtocolObject<dyn MTLTexture>> {
        &self.shared.images[self.key.index].texture
    }

    /// Makes `buffer`, the last of a submission that uses this image, signal that it finished.
    /// The result must be completed from that buffer's completion handler.
    pub(super) fn signal_rendered(&self, buffer: &ProtocolObject<dyn MTLCommandBuffer>) -> Render {
        let value = self.shared.pool.lock().begin_render(self.key);
        let event = &self.shared.images[self.key.index].rendered;
        buffer.encodeSignalEvent_value(ProtocolObject::from_ref(&**event), value);
        Render {
            shared: self.shared.clone(),
            index: self.key.index,
        }
    }

    /// Offers the image to the presenter; call after submitting all rendering to it.
    pub(super) fn publish(mut self) {
        self.published = true;
        self.shared.pool.lock().publish(self.key);
        self.shared.changed.notify_all();
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        if !self.published {
            self.shared.pool.lock().abandon(self.key);
            self.shared.changed.notify_all();
        }
    }
}

/// One submission that renders to an image.
#[derive(Debug)]
pub(super) struct Render {
    shared: Arc<Shared>,
    index: usize,
}

impl Render {
    /// Lets the image be reused or, for a display link, presented.
    pub(super) fn complete(&self, buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
        self.finish(buffer.status() == MTLCommandBufferStatus::Completed);
    }

    fn finish(&self, success: bool) {
        let mut pool = self.shared.pool.lock();
        if let Some(value) = pool.end_render(self.index, success) {
            log::error!("Metal frame image failed before presentation");
            self.shared.images[self.index]
                .rendered
                .setSignaledValue(value);
        }
        drop(pool);
        self.shared.changed.notify_all();
    }
}

#[derive(Debug)]
struct PresentQueue(Retained<ProtocolObject<dyn MTLCommandQueue>>);
// SAFETY: Metal command queues support encoding and submission from any thread.
unsafe impl Send for PresentQueue {}

impl Drop for PresentQueue {
    /// Waits for every committed presentation; completion handlers take the pool lock, so callers
    /// must not hold it.
    fn drop(&mut self) {
        autoreleasepool(|_| {
            let Some(buffer) = self.0.commandBuffer() else {
                log::error!("Metal presentation queue could not be drained");
                return;
            };
            buffer.setLabel(Some(ns_string!("(wgpu internal) Presentation drain")));
            buffer.commit();
            buffer.waitUntilCompleted();
        });
    }
}

#[derive(Debug)]
pub(super) struct Mailbox {
    pub shared: Arc<Shared>,
    presenter: Presenter,
}

#[derive(Debug)]
enum Presenter {
    /// Its detached worker can be inside `nextDrawable` for up to a second after stopping.
    Immediate(Arc<Turnstile>),
    Display {
        link: Option<DisplayLink>,
        worker: Option<JoinHandle<()>>,
    },
}

impl Mailbox {
    /// Presents the newest submitted frame whenever `layer` has a free drawable, without waiting
    /// for the display. `layer` must allow `nextDrawable` to time out.
    pub(super) fn immediate(
        layer: Retained<CAMetalLayer>,
        device: &ProtocolObject<dyn MTLDevice>,
        config: &crate::SurfaceConfiguration,
        turnstile: Arc<Turnstile>,
    ) -> Option<Self> {
        let shared = Shared::new(&layer, device, config, Admission::Submitted)?;
        let queue = PresentQueue(device.newCommandQueue()?);
        let images = shared.clone();
        let turns = turnstile.clone();
        let layer = Layer(layer);
        spawn(move || present_immediately(images, layer, queue, turns))?;
        Some(Self {
            shared,
            presenter: Presenter::Immediate(turnstile),
        })
    }

    /// Presents the newest finished frame once per refresh of the display hosting `window`.
    pub(super) fn display(
        layer: Retained<CAMetalLayer>,
        window: &NSObject,
        device: &ProtocolObject<dyn MTLDevice>,
        config: &crate::SurfaceConfiguration,
        turnstile: Arc<Turnstile>,
        main: MainThreadMarker,
    ) -> Option<Self> {
        let shared = Shared::new(&layer, device, config, Admission::Rendered)?;
        let queue = PresentQueue(device.newCommandQueue()?);
        let mut link = DisplayLink::new(window, config.maximum_frame_latency, turnstile, main);
        let receiver = link.attach(&layer)?;
        let images = shared.clone();
        let worker = spawn(move || present_on_refresh(images, receiver, queue))?;
        Some(Self {
            shared,
            presenter: Presenter::Display {
                link: Some(link),
                worker: Some(worker),
            },
        })
    }
}

#[cfg(test)]
impl Mailbox {
    /// Keeps finished renders from returning their images.
    pub(super) fn hold_pool(&self) -> impl Drop + '_ {
        self.shared.pool.lock()
    }

    pub(super) fn has_display_link(&self) -> bool {
        matches!(&self.presenter, Presenter::Display { link: Some(link), .. } if link.is_attached())
    }
}

/// Starts a presenter at the priority of work the user is waiting on.
fn spawn(run: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("Metal image presentation".into())
        .spawn(move || {
            autoreleasepool(|_| {
                NSThread::currentThread().setQualityOfService(NSQualityOfService::UserInteractive);
            });
            run();
        })
        .ok()
}

/// Leaves `turnstile` only once nothing it started can still touch the layer.
fn present_immediately(
    shared: Arc<Shared>,
    layer: Layer,
    queue: PresentQueue,
    turnstile: Arc<Turnstile>,
) {
    let presents = DispatchQueue::new_with_target(
        "wgpu.metal.present",
        DispatchQueueAttr::SERIAL,
        Some(&DispatchQueue::global_queue(
            GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInteractive),
        )),
    );
    let unfinished = DispatchGroup::new();
    let turn = turnstile.enter(None, || shared.is_stopped());
    while turn.is_some() && shared.wait_for_image() {
        autoreleasepool(|_| {
            let Some(drawable) = layer.0.nextDrawable() else {
                shared.back_off();
                return;
            };
            // The wait for a drawable is over, so this picks the newest frame, or none if stopped.
            if let Some((buffer, image)) = shared.encode_copy(&queue, &drawable.texture()) {
                let drawable = Drawable(drawable);
                present_when_scheduled(&presents, &buffer, drawable, image, unfinished.enter());
                buffer.commit();
            }
        });
    }
    // Every copy completes, then every present is made or skipped and its drawable released.
    drop(queue);
    let _ = unfinished.wait(DispatchTime::FOREVER);
    drop(turn);
    // This can be the layer's last reference, and layers may only be torn down on main.
    DispatchQueue::main().exec_async(move || drop(layer));
}

/// Presents off Metal's callback thread, where a slow window server would delay other callbacks.
///
/// Metal was observed to schedule a copy only after the event it waits for is signaled. A render
/// that fails to signal is recorded before the CPU signals for it, so its image is skipped here.
fn present_when_scheduled(
    presents: &DispatchRetained<DispatchQueue>,
    buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    drawable: Drawable,
    image: Arc<Reading>,
    unfinished: DispatchGroupGuard,
) {
    let presents = presents.clone();
    // Taken by the only call, because Metal can keep the block itself alive for longer.
    let pending = Cell::new(Some((drawable, image, unfinished)));
    let scheduled = block2::RcBlock::new(move |buffer: CompletedBuffer| {
        let Some((drawable, image, unfinished)) = pending.take() else {
            return;
        };
        // SAFETY: Metal passes the live command buffer to its handler.
        let failed = unsafe { buffer.as_ref() }.status() == MTLCommandBufferStatus::Error;
        presents.exec_async(move || {
            autoreleasepool(|_| {
                let drawable = drawable;
                if !failed && image.is_presentable() {
                    drawable.present();
                }
            });
            drop(image);
            // Last, after the pool has released every reference to the drawable.
            drop(unfinished);
        });
    });
    // SAFETY: Metal copies this block; retained state outlives its scheduling callback.
    unsafe { buffer.addScheduledHandler(block2::RcBlock::as_ptr(&scheduled)) };
}

/// Copies the freshest finished image; a slow display never queues historical images.
/// Dropping `queue` on exit drains it, so joining this worker also waits for its GPU work.
fn present_on_refresh(shared: Arc<Shared>, receiver: Arc<Receiver>, queue: PresentQueue) {
    while shared.wait_for_image() {
        autoreleasepool(|_| {
            let Some(drawable) = receiver.take(None) else {
                return;
            };
            if let Some((buffer, _)) = shared.encode_copy(&queue, &drawable.texture()) {
                let drawable: Retained<ProtocolObject<dyn MTLDrawable>> =
                    ProtocolObject::from_retained(drawable);
                buffer.presentDrawable(&drawable);
                buffer.commit();
            }
        });
    }
}

impl Drop for Mailbox {
    /// Never waits for `nextDrawable`, which can block for a second while the window is hidden.
    fn drop(&mut self) {
        self.shared.stop();
        match &mut self.presenter {
            Presenter::Immediate(turnstile) => turnstile.recheck(),
            Presenter::Display { link, worker } => {
                drop(link.take());
                if let Some(worker) = worker.take() {
                    let _ = worker.join();
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use objc2::{define_class, msg_send, AnyThread, DefinedClass, Message};
    use objc2_metal::{
        MTLClearColor, MTLCreateSystemDefaultDevice, MTLLoadAction, MTLPixelFormat,
        MTLRenderPassDescriptor, MTLStoreAction,
    };
    use std::sync::mpsc::{channel, RecvTimeoutError};

    const SIZE: usize = 64;

    #[derive(Debug, Default)]
    pub struct Door {
        calls: Mutex<(usize, bool)>, // how many arrived, and whether they may pass
        changed: Condvar,
    }

    define_class!(
        /// A layer whose `nextDrawable` blocks until opened, as it can in a hidden window.
        // SAFETY: only `nextDrawable` is overridden, and it returns what the superclass does.
        #[unsafe(super(CAMetalLayer))]
        #[thread_kind = AnyThread]
        #[ivars = Door]
        pub struct StuckLayer;
        impl StuckLayer {
            #[unsafe(method_id(nextDrawable))]
            fn next_drawable(&self) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
                let door = self.ivars();
                let mut calls = door.calls.lock();
                calls.0 += 1;
                door.changed.notify_all();
                while !calls.1 {
                    door.changed.wait(&mut calls);
                }
                drop(calls);
                unsafe { msg_send![super(self), nextDrawable] }
            }
        }
    );

    impl StuckLayer {
        pub fn new() -> Retained<Self> {
            let layer = Self::alloc().set_ivars(Door::default());
            // SAFETY: `CAMetalLayer` initialization accepts the initialized allocation.
            unsafe { msg_send![super(layer), init] }
        }

        pub fn wait_until_stuck(&self) {
            let mut calls = self.ivars().calls.lock();
            while calls.0 == 0 {
                self.ivars().changed.wait(&mut calls);
            }
        }

        pub fn open(&self) {
            self.ivars().calls.lock().1 = true;
            self.ivars().changed.notify_all();
        }

        pub fn calls(&self) -> usize {
            self.ivars().calls.lock().0
        }
    }

    struct Gpu {
        device: Retained<ProtocolObject<dyn MTLDevice>>,
        renders: Retained<ProtocolObject<dyn MTLCommandQueue>>,
        copies: PresentQueue,
        gate: Retained<ProtocolObject<dyn MTLSharedEvent>>, // opens at 1
        shared: Arc<Shared>,
    }

    fn config() -> crate::SurfaceConfiguration {
        crate::SurfaceConfiguration {
            maximum_frame_latency: 2,
            present_mode: wgt::PresentMode::Immediate,
            composite_alpha_mode: wgt::CompositeAlphaMode::Opaque,
            format: wgt::TextureFormat::Bgra8Unorm,
            color_space: wgt::SurfaceColorSpace::Srgb,
            extent: wgt::Extent3d {
                width: SIZE as u32,
                height: SIZE as u32,
                depth_or_array_layers: 1,
            },
            usage: wgt::TextureUses::COLOR_TARGET,
            view_formats: alloc::vec![],
        }
    }

    impl Gpu {
        fn new() -> Option<Self> {
            let Some(device) = MTLCreateSystemDefaultDevice() else {
                eprintln!("missing fixture: this test requires a Metal device");
                return None;
            };
            let layer = CAMetalLayer::new();
            layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            Some(Self {
                renders: device.newCommandQueue().unwrap(),
                copies: PresentQueue(device.newCommandQueue().unwrap()),
                gate: device.newSharedEvent().unwrap(),
                shared: Shared::new(&layer, &device, &config(), Admission::Submitted).unwrap(),
                device,
            })
        }

        /// Publishes a frame filled with `red`, optionally held back by the gate. An empty buffer
        /// carries the signal, as in many submissions, so it must also cover the one before it.
        fn render(&self, red: f64, gated: bool) -> Key {
            self.render_in(&self.shared, red, gated)
        }

        fn render_in(&self, shared: &Arc<Shared>, red: f64, gated: bool) -> Key {
            let frame = shared.acquire(None).unwrap();
            let key = frame.key;
            let buffer = self.renders.commandBuffer().unwrap();
            if gated {
                buffer.encodeWaitForEvent_value(ProtocolObject::from_ref(&*self.gate), 1);
            }
            let pass = MTLRenderPassDescriptor::new();
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(frame.texture()));
            color.setLoadAction(MTLLoadAction::Clear);
            color.setStoreAction(MTLStoreAction::Store);
            color.setClearColor(MTLClearColor {
                red,
                green: 0.0,
                blue: 0.0,
                alpha: 1.0,
            });
            buffer
                .renderCommandEncoderWithDescriptor(&pass)
                .unwrap()
                .endEncoding();
            buffer.commit();
            let buffer = self.renders.commandBuffer().unwrap();
            let render = frame.signal_rendered(&buffer);
            let completed = block2::RcBlock::new(move |buffer: CompletedBuffer| {
                render.complete(unsafe { buffer.as_ref() });
            });
            unsafe { buffer.addCompletedHandler(block2::RcBlock::as_ptr(&completed)) };
            buffer.commit();
            frame.publish();
            key
        }

        /// A stand-in for a drawable's texture that the CPU can read.
        fn target(&self) -> Retained<ProtocolObject<dyn MTLTexture>> {
            let descriptor = MTLTextureDescriptor::new();
            descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            unsafe {
                descriptor.setWidth(SIZE);
                descriptor.setHeight(SIZE);
            }
            descriptor.setStorageMode(MTLStorageMode::Shared);
            self.device.newTextureWithDescriptor(&descriptor).unwrap()
        }
    }

    fn last_red(texture: &ProtocolObject<dyn MTLTexture>) -> u8 {
        let mut pixel = [0u8; 4];
        let region = objc2_metal::MTLRegion {
            origin: MTLOrigin {
                x: SIZE - 1,
                y: SIZE - 1,
                z: 0,
            },
            size: MTLSize {
                width: 1,
                height: 1,
                depth: 1,
            },
        };
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(pixel.as_mut_ptr().cast()).unwrap(),
                4,
                region,
                0,
            );
        }
        pixel[2]
    }

    /// A copy taken before its frame finishes must neither read early nor free the image early.
    #[test]
    fn copies_wait_on_the_gpu_for_the_frame_they_read() {
        let Some(gpu) = Gpu::new() else { return };
        let taken = gpu.render(1.0, true);
        let target = gpu.target();
        let (copy, reading) = gpu.shared.encode_copy(&gpu.copies, &target).unwrap();
        drop(reading);
        copy.commit();

        // Newer frames queue behind the gate, and none may land in the image being copied.
        let next = gpu.render(0.0, false);
        assert_ne!(next.index, taken.index);
        std::thread::sleep(Duration::from_millis(50));
        assert_ne!(copy.status(), MTLCommandBufferStatus::Completed);

        gpu.gate.setSignaledValue(1);
        copy.waitUntilCompleted();
        assert_eq!(copy.status(), MTLCommandBufferStatus::Completed);
        assert_eq!(last_red(&target), 255);
    }

    /// Every copy must show exactly the frame it took while images are recycled underneath it.
    #[test]
    fn recycled_images_never_leak_into_an_earlier_copy() {
        let Some(gpu) = Gpu::new() else { return };
        let mut copies = Vec::new();
        for frame in 0..200u32 {
            autoreleasepool(|_| {
                let red = (frame % 251) as u8;
                gpu.render(f64::from(red) / 255.0, false);
                let target = gpu.target();
                let (copy, _) = gpu.shared.encode_copy(&gpu.copies, &target).unwrap();
                copy.commit();
                copies.push((copy, target, red));
            });
        }
        for (copy, target, red) in copies {
            copy.waitUntilCompleted();
            assert_eq!(last_red(&target), red);
        }
    }

    /// A failed render never signals from the GPU, which would hang the copy and later teardown.
    /// By the time the copy is scheduled, its image must already count as not presentable.
    #[test]
    fn a_failed_render_releases_the_copy_waiting_for_it_without_presenting() {
        let Some(gpu) = Gpu::new() else { return };
        let frame = gpu.shared.acquire(None).unwrap();
        let abandoned = gpu.renders.commandBuffer().unwrap();
        let render = frame.signal_rendered(&abandoned); // never committed
        frame.publish();
        let target = gpu.target();
        let (copy, reading) = gpu.shared.encode_copy(&gpu.copies, &target).unwrap();
        assert!(reading.is_presentable());
        let (sender, scheduled) = channel();
        let handler = block2::RcBlock::new(move |_: CompletedBuffer| {
            sender.send(reading.is_presentable()).unwrap();
        });
        unsafe { copy.addScheduledHandler(block2::RcBlock::as_ptr(&handler)) };
        copy.commit();
        render.finish(false);
        copy.waitUntilCompleted();
        assert_eq!(copy.status(), MTLCommandBufferStatus::Completed);
        assert_eq!(scheduled.recv(), Ok(false));
    }

    /// A drawable from before a reconfiguration must not be written, or cost the pool an image.
    #[test]
    fn mismatched_drawables_release_the_image() {
        let Some(gpu) = Gpu::new() else { return };
        let descriptor = MTLTextureDescriptor::new();
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let small = gpu.device.newTextureWithDescriptor(&descriptor).unwrap();
        unsafe {
            descriptor.setWidth(SIZE);
            descriptor.setHeight(SIZE);
        }
        descriptor.setPixelFormat(MTLPixelFormat::RGBA16Float);
        let wide = gpu.device.newTextureWithDescriptor(&descriptor).unwrap();
        for _ in 0..SLOTS {
            for target in [&small, &wide] {
                gpu.render(1.0, false);
                assert!(gpu.shared.encode_copy(&gpu.copies, target).is_none());
            }
        }
    }

    /// Frames that were never rendered to are cleared by a render pass before presenting.
    #[test]
    fn images_are_renderable_whatever_usage_is_configured() {
        let Some(gpu) = Gpu::new() else { return };
        let layer = CAMetalLayer::new();
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let mut config = config();
        config.usage = wgt::TextureUses::COPY_DST;
        let shared = Shared::new(&layer, &gpu.device, &config, Admission::Submitted).unwrap();
        let frame = shared.acquire(None).unwrap();
        assert!(frame
            .texture()
            .usage()
            .contains(MTLTextureUsage::RenderTarget));
    }

    /// The next presenter must not start while an old copy can still write to a drawable.
    #[test]
    fn a_stopped_presenter_holds_the_layer_until_its_copies_finish() {
        let Some(gpu) = Gpu::new() else { return };
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&gpu.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(false);
        layer.setDrawableSize(objc2_core_foundation::CGSize::new(SIZE as _, SIZE as _));
        let turnstile = Turnstile::of(&layer);
        let mailbox = Mailbox::immediate(layer, &gpu.device, &config(), turnstile.clone()).unwrap();
        gpu.render_in(&mailbox.shared, 1.0, true);
        while mailbox.shared.pool.lock().has_ready() {
            std::thread::yield_now();
        }
        drop(mailbox);
        let early = turnstile.enter(Some(Duration::from_millis(100)), || false);
        gpu.gate.setSignaledValue(1);
        assert!(early.is_none());
        assert!(turnstile
            .enter(Some(Duration::from_secs(5)), || false)
            .is_some());
    }

    /// Dropping must return while the presenter is stuck in `nextDrawable`, as in a hidden window.
    #[test]
    fn immediate_teardown_never_waits_for_a_drawable() {
        let Some(gpu) = Gpu::new() else { return };
        let layer = StuckLayer::new();
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let turnstile = Turnstile::of(&layer);
        let start = || {
            let layer = Retained::into_super(layer.retain());
            Mailbox::immediate(layer, &gpu.device, &config(), turnstile.clone()).unwrap()
        };

        let first = start();
        first.shared.acquire(None).unwrap().publish();
        layer.wait_until_stuck();
        // Rendering continues although no frame can be presented.
        for _ in 0..SLOTS * 4 {
            first.shared.acquire(None).unwrap().publish();
        }
        drop(first);
        assert!(turnstile.is_occupied(), "teardown waited for the presenter");

        // A successor waits for its turn, and can itself be torn down while waiting.
        let second = start();
        second.shared.acquire(None).unwrap().publish();
        drop(second);
        assert!(turnstile.is_occupied());

        layer.open();
        let turn = turnstile.enter(None, || false);
        assert!(turn.is_some(), "the stopped presenter leaves by itself");
        assert_eq!(layer.calls(), 1, "no stopped presenter asks again");
    }

    /// Teardown must not return while a committed presentation can still use the layer.
    #[test]
    fn dropping_the_presentation_queue_waits_for_committed_work() {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let queue = PresentQueue(device.newCommandQueue().unwrap());
        let gate = device.newSharedEvent().unwrap();
        let buffer = queue.0.commandBuffer().unwrap();
        buffer.encodeWaitForEvent_value(ProtocolObject::from_ref(&*gate), 1);
        buffer.commit();

        let (sender, drained) = channel();
        let teardown = std::thread::spawn(move || {
            drop(queue);
            sender.send(()).unwrap();
        });
        let early = drained.recv_timeout(Duration::from_millis(100));
        gate.setSignaledValue(1);
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        teardown.join().unwrap();
        assert_eq!(buffer.status(), MTLCommandBufferStatus::Completed);
    }
}
