//! FIFO drawable delivery on Metal's display schedule, independent of main-thread work.

mod queue;
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use objc2::{
    define_class, msg_send,
    rc::{autoreleasepool, Retained, Weak as WeakObject},
    runtime::{AnyObject, NSObject, ProtocolObject},
    sel, AnyThread, DefinedClass, MainThreadMarker, Message,
};
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRetained, CFRunLoop};
use objc2_foundation::{
    ns_string, NSNotification, NSNotificationCenter, NSObjectProtocol, NSQualityOfService,
    NSRunLoop, NSRunLoopCommonModes, NSThread,
};
use objc2_metal::MTLDrawable as _;
use objc2_quartz_core::{
    CACurrentMediaTime, CAFrameRateRange, CAMetalDisplayLink, CAMetalDisplayLinkDelegate,
    CAMetalDisplayLinkUpdate, CAMetalDrawable, CAMetalLayer,
};
use queue::{Frame, Inbox};
use std::{thread::JoinHandle, time::Instant};
use wgpu_sync::{Condvar, CondvarMutex as Mutex};

#[derive(Debug)]
pub(super) struct Drawable(pub Retained<ProtocolObject<dyn CAMetalDrawable>>);
// SAFETY: Metal drawables may be retained and transferred between encoding and presentation threads.
unsafe impl Send for Drawable {}

impl Drawable {
    pub fn present(&self) {
        self.0.present();
    }
}

pub(super) struct Layer(pub Retained<CAMetalLayer>);
// SAFETY: workers only acquire this retained layer's drawables; AppKit stays on main.
unsafe impl Send for Layer {}

/// Admits one drawable-consuming worker per layer at a time. A stopped worker can stay inside
/// `nextDrawable` for up to a second, and Metal aborts the process if a display link is attached
/// when that is called.
#[derive(Debug, Default)]
pub(super) struct Turnstile {
    occupied: Mutex<bool>,
    changed: Condvar,
}

/// Every gate in use, by the address of its layer. Whoever is inside a gate keeps its layer alive,
/// so a reused address can only find an idle one.
static TURNSTILES: Mutex<Vec<(usize, Weak<Turnstile>)>> = Mutex::new(Vec::new());

/// Admission through a [`Turnstile`], ended on drop.
#[derive(Debug)]
pub(super) struct Turn(Arc<Turnstile>);

impl Turnstile {
    /// The gate shared by every surface on `layer`, including ones already dropped.
    pub fn of(layer: &CAMetalLayer) -> Arc<Self> {
        let address = core::ptr::from_ref(layer) as usize;
        let mut turnstiles = TURNSTILES.lock();
        turnstiles.retain(|(_, turnstile)| turnstile.strong_count() > 0);
        let known = turnstiles.iter().find(|(known, _)| *known == address);
        known
            .and_then(|(_, turnstile)| turnstile.upgrade())
            .unwrap_or_else(|| {
                let turnstile = Arc::new(Self::default());
                turnstiles.push((address, Arc::downgrade(&turnstile)));
                turnstile
            })
    }

    /// Waits for the previous worker to leave, or returns `None` on timeout or once `cancelled`.
    /// Call [`Self::recheck`] after cancelling.
    pub fn enter(
        self: &Arc<Self>,
        timeout: Option<Duration>,
        cancelled: impl Fn() -> bool,
    ) -> Option<Turn> {
        let until = timeout.map(|timeout| Instant::now() + timeout);
        let mut occupied = self.occupied.lock();
        while *occupied && !cancelled() {
            match until {
                Some(until) => {
                    if self.changed.wait_until(&mut occupied, until).timed_out() {
                        break;
                    }
                }
                None => self.changed.wait(&mut occupied),
            }
        }
        if *occupied || cancelled() {
            return None;
        }
        *occupied = true;
        Some(Turn(self.clone()))
    }

    /// Makes waiting workers check whether they were cancelled.
    pub fn recheck(&self) {
        // Taking the lock keeps the wake-up from falling between a worker's check and its wait.
        drop(self.occupied.lock());
        self.changed.notify_all();
    }

    pub fn is_occupied(&self) -> bool {
        *self.occupied.lock()
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.occupied.lock() = false;
        self.0.changed.notify_all();
    }
}

#[derive(Debug)]
struct Wake(CFRetained<CFRunLoop>);
// SAFETY: this handle is used only to stop/wake its run loop, which Core Foundation permits cross-thread.
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

/// The latest display rate awaiting the link's thread; zero bits mean none is pending.
#[derive(Debug, Default)]
struct RateRequest(AtomicU32);

impl RateRequest {
    fn request(&self, hz: f32) {
        self.0.store(hz.to_bits(), Ordering::Release);
    }

    fn take(&self) -> Option<f32> {
        let bits = self.0.swap(0, Ordering::Acquire);
        (bits != 0).then(|| f32::from_bits(bits))
    }
}

/// A screen's reported maximum refresh as the link's cadence; unknown screens report zero.
fn frame_rate(maximum_frames_per_second: isize) -> Option<f32> {
    (maximum_frames_per_second > 0).then_some(maximum_frames_per_second as f32)
}

/// Pins the link to `hz`, so the system cannot pick a lower cadence for a FIFO surface.
fn exact_range(hz: f32) -> CAFrameRateRange {
    CAFrameRateRange {
        minimum: hz,
        maximum: hz,
        preferred: hz,
    }
}

/// The native render budget for a surface's configured latency; the link accepts one or two.
fn preferred_frame_latency(maximum_frame_latency: u32) -> f32 {
    maximum_frame_latency.clamp(1, 2) as f32
}

/// The maximum refresh of the screen hosting `window`; AppKit requires the main thread.
fn screen_rate(window: &NSObject, _main: MainThreadMarker) -> Option<f32> {
    // SAFETY: `window` is an `NSWindow`, and both properties are read on the main thread.
    let screen: Option<Retained<NSObject>> = unsafe { msg_send![window, screen] };
    frame_rate(unsafe { msg_send![&*screen?, maximumFramesPerSecond] })
}

#[derive(Debug, Default)]
pub(super) struct Receiver {
    inbox: Mutex<Inbox<Drawable>>,
    ready: Condvar,
    requested: Condvar,
    wake: Mutex<Option<Wake>>,
    rate: RateRequest,
}

impl Receiver {
    /// Waits for a display update whose submission deadline has not passed, releasing the lock
    /// while callbacks publish.
    pub fn take(
        &self,
        timeout: Option<Duration>,
    ) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
        let until = timeout.map(|timeout| Instant::now() + timeout);
        let mut inbox = self.inbox.lock();
        loop {
            match inbox.take(CACurrentMediaTime()) {
                Some(Ok(drawable)) => return Some(drawable.0),
                Some(Err(expired)) => {
                    drop(inbox);
                    drop(expired);
                    inbox = self.inbox.lock();
                    continue;
                }
                None if inbox.is_stopped() => return None,
                None => {}
            }
            let remaining = until.map(|until| until.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                inbox.cancel_request();
                drop(inbox);
                self.wake_worker();
                return None;
            }
            inbox.request();
            self.requested.notify_one();
            match remaining {
                Some(remaining) => {
                    self.ready.wait_for(&mut inbox, remaining);
                }
                None => self.ready.wait(&mut inbox),
            }
        }
    }

    /// Cancels acquisition and releases prefetched handles before surface reconfiguration.
    fn stop(&self) {
        let discarded = self.inbox.lock().stop();
        self.ready.notify_all();
        self.requested.notify_one();
        drop(discarded);
        self.wake_worker();
    }

    /// Interrupts the run loop after timeout or cancellation; native link changes stay on its worker.
    fn wake_worker(&self) {
        if let Some(wake) = &*self.wake.lock() {
            wake.0.stop();
            wake.0.wake_up();
        }
    }
}

define_class!(
    // SAFETY: NSObject has no subclass requirements; the delegate owns its shared state.
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = Arc<Receiver>]
    struct Target;
    unsafe impl NSObjectProtocol for Target {}
    unsafe impl CAMetalDisplayLinkDelegate for Target {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn display_update(&self, link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            let receiver = self.ivars();
            let discarded = receiver.inbox.lock().publish(Frame {
                drawable: Drawable(update.drawable()),
                deadline: update.targetTimestamp(),
            });
            link.setPaused(true);
            receiver.wake_worker();
            receiver.ready.notify_one();
            drop(discarded);
        }
    }
);

impl Target {
    /// Creates the delegate that delivers requested updates to the receiver.
    fn new(receiver: Arc<Receiver>) -> Retained<Self> {
        let object = Self::alloc().set_ivars(receiver);
        // SAFETY: NSObject initialization accepts the initialized delegate allocation.
        unsafe { msg_send![super(object), init] }
    }
}

struct ScreenState {
    receiver: Arc<Receiver>,
    window: WeakObject<NSObject>,
}

define_class!(
    // SAFETY: NSObject has no subclass requirements; AppKit posts screen changes on main.
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = ScreenState]
    struct ScreenObserver;
    unsafe impl NSObjectProtocol for ScreenObserver {}
    impl ScreenObserver {
        /// Requests the new hosting screen's rate after a move or a display mode change.
        #[unsafe(method(screenChanged:))]
        fn screen_changed(&self, _notification: &NSNotification) {
            let state = self.ivars();
            let Some(main) = MainThreadMarker::new() else {
                return;
            };
            if let Some(hz) = state.window.load().and_then(|window| screen_rate(&window, main)) {
                state.receiver.rate.request(hz);
            }
        }
    }
);

/// A notification registration, removed on drop; removal is safe from any thread.
struct Observer(Retained<ScreenObserver>);

impl core::fmt::Debug for Observer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Observer")
    }
}

impl Observer {
    /// Follows `window` across screens and display mode changes.
    fn new(receiver: Arc<Receiver>, window: &NSObject) -> Self {
        let state = ScreenState {
            receiver,
            window: WeakObject::new(window),
        };
        let object = ScreenObserver::alloc().set_ivars(state);
        // SAFETY: NSObject initialization accepts the initialized observer allocation.
        let observer: Retained<ScreenObserver> = unsafe { msg_send![super(object), init] };
        let center = NSNotificationCenter::defaultCenter();
        let window: &AnyObject = window;
        // AppKit notification names are string constants equal to their identifiers.
        let registrations = [
            (
                ns_string!("NSWindowDidChangeScreenNotification"),
                Some(window),
            ),
            (
                ns_string!("NSApplicationDidChangeScreenParametersNotification"),
                None,
            ),
        ];
        for (name, object) in registrations {
            // SAFETY: the selector takes one notification argument; `Drop` removes the observer.
            unsafe {
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(screenChanged:),
                    Some(name),
                    object,
                );
            }
        }
        Self(observer)
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: removes every registration made for this observer in `new`.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.0) };
    }
}

#[derive(Debug)]
pub(super) struct DisplayLink {
    receiver: Arc<Receiver>,
    turnstile: Arc<Turnstile>,
    latency: f32,
    worker: Option<JoinHandle<()>>, // `None` until attached
    _observer: Observer,
}

impl DisplayLink {
    /// Prepares delivery at the hosting screen's maximum rate, following screen changes.
    /// The layer is untouched until [`Self::attach`].
    pub fn new(
        window: &NSObject,
        maximum_frame_latency: u32,
        turnstile: Arc<Turnstile>,
        main: MainThreadMarker,
    ) -> Self {
        let receiver = Arc::new(Receiver::default());
        if let Some(hz) = screen_rate(window, main) {
            receiver.rate.request(hz);
        }
        let observer = Observer::new(receiver.clone(), window);
        Self {
            receiver,
            turnstile,
            latency: preferred_frame_latency(maximum_frame_latency),
            worker: None,
            _observer: observer,
        }
    }

    /// Attaches the native link to `layer` on first use and returns its drawables, or `None` if
    /// its thread cannot start. Until `self` is dropped, `nextDrawable` on `layer` aborts.
    pub fn attach(&mut self, layer: &CAMetalLayer) -> Option<Arc<Receiver>> {
        if self.worker.is_none() {
            let shared = self.receiver.clone();
            let turnstile = self.turnstile.clone();
            let layer = Layer(layer.retain());
            let latency = self.latency;
            let worker = std::thread::Builder::new()
                .name("Metal display link".into())
                .spawn(move || {
                    autoreleasepool(|_| {
                        NSThread::currentThread()
                            .setQualityOfService(NSQualityOfService::UserInteractive);
                        // Keep the wrapper intact so the closure transfers its Send owner, not the raw field.
                        run(layer, shared, turnstile, latency);
                    });
                })
                .ok()?;
            self.worker = Some(worker);
        }
        Some(self.receiver.clone())
    }

    #[cfg(test)]
    pub fn is_attached(&self) -> bool {
        self.worker.is_some()
    }
}

/// Owns the native link and registration on one run loop until cancellation.
fn run(layer: Layer, receiver: Arc<Receiver>, turnstile: Arc<Turnstile>, latency: f32) {
    let Some(_turn) = turnstile.enter(None, || receiver.inbox.lock().is_stopped()) else {
        return;
    };
    let target = Target::new(receiver.clone());
    let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), &layer.0);
    link.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    link.setPreferredFrameLatency(latency);
    link.setPaused(true);
    if let Some(hz) = receiver.rate.take() {
        link.setPreferredFrameRateRange(exact_range(hz));
    }
    *receiver.wake.lock() = CFRunLoop::current().map(Wake);
    // SAFETY: creation, registration, callbacks and invalidation share this worker's run loop.
    unsafe {
        link.addToRunLoop_forMode(&NSRunLoop::currentRunLoop(), NSRunLoopCommonModes);
    }
    loop {
        let mut inbox = receiver.inbox.lock();
        while !inbox.needs_update() && !inbox.is_stopped() {
            receiver.requested.wait(&mut inbox);
        }
        if inbox.is_stopped() {
            break;
        }
        drop(inbox);
        if let Some(hz) = receiver.rate.take() {
            link.setPreferredFrameRateRange(exact_range(hz));
        }
        link.setPaused(false);
        autoreleasepool(|_| {
            // SAFETY: the constant is supplied by Core Foundation; the worker runs its own loop.
            unsafe {
                CFRunLoop::run_in_mode(kCFRunLoopDefaultMode, 0.1, true);
            }
        });
        link.setPaused(true);
    }
    link.invalidate();
    link.setDelegate(None);
    receiver.wake.lock().take();
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.receiver.stop();
        self.turnstile.recheck();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indefinite_acquisition_waits_until_stopped() {
        let receiver = Receiver::default();
        std::thread::scope(|scope| {
            let acquisition = scope.spawn(|| receiver.take(None).is_none());
            let mut inbox = receiver.inbox.lock();
            while !inbox.needs_update() {
                receiver.requested.wait(&mut inbox);
            }
            drop(inbox);
            receiver.stop();
            assert!(acquisition.join().unwrap());
        });
    }

    #[test]
    fn zero_timeout_leaves_the_receiver_idle() {
        let receiver = Receiver::default();
        assert!(receiver.take(Some(Duration::ZERO)).is_none());
        assert!(!receiver.inbox.lock().needs_update());
    }

    #[test]
    fn screen_rates_apply_once_and_the_latest_change_wins() {
        let rate = RateRequest::default();
        assert_eq!(rate.take(), None);
        rate.request(60.0);
        rate.request(120.0);
        assert_eq!(rate.take(), Some(120.0));
        assert_eq!(
            rate.take(),
            None,
            "an applied rate is not reapplied every update"
        );
    }

    #[test]
    fn screens_without_a_reported_rate_keep_the_current_cadence() {
        assert_eq!(frame_rate(0), None);
        assert_eq!(frame_rate(-1), None);
        assert_eq!(frame_rate(120), Some(120.0));
        let range = exact_range(120.0);
        assert_eq!(
            (range.minimum, range.maximum, range.preferred),
            (120.0, 120.0, 120.0)
        );
    }

    #[test]
    fn configured_latency_sets_the_native_render_budget() {
        assert_eq!(
            preferred_frame_latency(1),
            1.0,
            "one-frame latency is honoured"
        );
        assert_eq!(preferred_frame_latency(2), 2.0);
        assert_eq!(preferred_frame_latency(0), 1.0);
        assert_eq!(preferred_frame_latency(3), 2.0);
    }
}
