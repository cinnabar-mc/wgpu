use alloc::borrow::ToOwned as _;

use objc2::{
    available,
    rc::{autoreleasepool, Retained},
    runtime::ProtocolObject,
    ClassType, Message,
};
use objc2_core_foundation::{CFString, CGSize};
use objc2_core_graphics::CGColorSpace;
use objc2_foundation::NSObjectProtocol;
use objc2_metal::MTLTextureType;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
#[cfg(target_os = "macos")]
use wgpu_sync::atomic;
use wgpu_sync::{Lazy, Mutex, RwLock};

use super::OsFeatures;

/// Walks up from `start` to the `NSWindow` hosting this layer: the first ancestor
/// layer with a delegate is the backing `NSView`, and we return its `window`.
/// `None` if no ancestor has a delegate.
#[cfg(target_os = "macos")]
fn hosting_window(
    start: Retained<objc2_quartz_core::CALayer>,
) -> Option<Retained<objc2::runtime::NSObject>> {
    let mut current = Some(start);
    while let Some(layer) = current {
        if let Some(delegate) = layer.delegate() {
            return unsafe { objc2::msg_send![&*delegate, window] };
        }
        current = layer.superlayer();
    }
    None
}

impl super::Surface {
    pub fn new(layer: Retained<CAMetalLayer>) -> Self {
        Self {
            render_layer: Mutex::new(layer),
            swapchain_format: RwLock::new(None),
            extent: RwLock::new(wgt::Extent3d::default()),
            #[cfg(target_os = "macos")]
            has_been_visible: atomic::AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            display_link: Mutex::new(None),
            #[cfg(target_os = "macos")]
            mailbox: Mutex::new(None),
            #[cfg(target_os = "macos")]
            async_windowed: false,
        }
    }

    /// Applies instance-specific presentation policy before any surface configuration.
    pub(super) fn with_flags(self, _flags: wgt::InstanceFlags) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                async_windowed: _flags
                    .contains(wgt::InstanceFlags::METAL_ASYNC_WINDOWED_PRESENTATION),
                ..self
            }
        }
        #[cfg(not(target_os = "macos"))]
        self
    }

    /// Whether this surface can present the newest finished frame at each refresh.
    pub(super) fn supports_mailbox(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.presents_asynchronously(&self.render_layer.lock());
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// Whether `layer`, this surface's own, may be presented by another thread.
    #[cfg(target_os = "macos")]
    fn presents_asynchronously(&self, layer: &CAMetalLayer) -> bool {
        self.async_windowed
            && super::display_link_delivery_supported()
            && !layer.presentsWithTransaction()
    }

    pub fn from_layer(layer: &CAMetalLayer) -> Self {
        assert!(layer.isKindOfClass(CAMetalLayer::class()));
        Self::new(layer.retain())
    }

    pub fn render_layer(&self) -> &Mutex<Retained<CAMetalLayer>> {
        &self.render_layer
    }

    /// Returns the EDR headroom of the screen hosting this surface, as a
    /// [`wgt::DisplayHdrInfo`].
    ///
    /// macOS only. Returns `None` on other Apple platforms (iOS, tvOS, visionOS),
    /// when the hosting screen can't be resolved (e.g. an off-screen window), or
    /// when called off the main thread: `NSScreen` and `NSWindow` are
    /// main-thread-only, and off-thread access is undefined behavior.
    ///
    /// Only `headroom` and the coarse `high_dynamic_range` bit are filled: Apple
    /// exposes a relative EDR multiplier (`1.0` == SDR white), no absolute nits,
    /// and no HDR-mode flag. `high_dynamic_range` tracks the live `current`
    /// multiplier (`> 1.0`), so it reports HDR active, not merely capable.
    pub(super) fn display_hdr_info(&self) -> Option<wgt::DisplayHdrInfo> {
        #[cfg(target_os = "macos")]
        {
            use objc2::rc::Retained;
            use objc2::runtime::NSObject;

            // Bail before any message send if we are not on the main thread.
            // `MainThreadMarker::new()` is `None` off the main thread and does no
            // Objective-C work, so it is a cheap, safe gate.
            if objc2::MainThreadMarker::new().is_none() {
                // Of the paths that yield `None`, this is the only one a caller
                // can fix (the others — off-screen window, non-macOS — are
                // environmental), so leave a breadcrumb instead of failing
                // silently. Warn once per process so a caller that polls this
                // per frame is not spammed.
                static WARN_ONCE: wgpu_sync::OnceCell<()> = wgpu_sync::OnceCell::new();
                if WARN_ONCE.set(()).is_ok() {
                    log::warn!(
                        "Surface::display_hdr_info() was called from thread {:?} \
                         and will return None. On the Metal backend, it must be \
                         called from the main thread to succeed.",
                        std::thread::current().id()
                    );
                }
                return None;
            }

            // Take an owned reference to the layer and drop the lock before
            // accessing the window and screen, so a main-thread AppKit callback
            // can never deadlock against this lock.
            let render_layer = {
                let guard = self.render_layer.lock();
                guard.clone()
            };

            // Resolve the hosting `NSScreen` from the hosting window. `NSWindow.screen`
            // is nil when the window is off-screen, so this can legitimately yield `None`.
            let screen: Retained<NSObject> = autoreleasepool(|_| {
                hosting_window(Retained::into_super(render_layer))
                    .and_then(|window| unsafe { objc2::msg_send![&*window, screen] })
            })?;

            // AppKit documents these EDR properties as finite multipliers
            // (`1.0` == SDR white), but guard against a non-finite read anyway so
            // the advisory values stay finite and the coarse `high_dynamic_range`
            // bit reports unknown (`None`) rather than a false `Some(false)`,
            // mirroring the `is_finite` discipline in
            // [`wgt::DisplayHdrInfo::tone_map_headroom`]. The EDR properties return
            // `CGFloat` (`f64` on 64-bit macOS).
            let finite = |v: f64| v.is_finite().then_some(v as f32);

            // `maximumExtendedDynamicRangeColorComponentValue` is macOS 10.11+, so
            // it is safe at our 10.13 minimum.
            let current: f64 = unsafe {
                objc2::msg_send![&*screen, maximumExtendedDynamicRangeColorComponentValue]
            };

            // Apple exposes no discrete HDR-mode flag, so derive the coarse
            // dynamic-range bit from the live `current` EDR multiplier (`> 1.0`),
            // not `potential` (which is `> 1.0` on nearly every Apple display and
            // would conflate "capable" with "active").
            let high_dynamic_range = current.is_finite().then_some(current > 1.0);

            // `maximumPotential...` and `maximumReference...` are macOS 10.15+,
            // below which sending them would raise an unrecognized-selector
            // exception, so only message them where available; otherwise leave
            // them `None`.
            let (potential, reference) = if available!(macos = 10.15) {
                let potential: f64 = unsafe {
                    objc2::msg_send![
                        &*screen,
                        maximumPotentialExtendedDynamicRangeColorComponentValue
                    ]
                };
                let reference: f64 = unsafe {
                    objc2::msg_send![
                        &*screen,
                        maximumReferenceExtendedDynamicRangeColorComponentValue
                    ]
                };
                // AppKit reports `0.0` when there is no reference value; treat that
                // (and any non-finite read) as "unknown" rather than a real `0.0`.
                (finite(potential), finite(reference).filter(|&v| v > 0.0))
            } else {
                (None, None)
            };
            let headroom = wgt::DisplayHeadroom {
                current: finite(current),
                potential,
                reference,
            };

            // `NSScreen.colorSpace` returns generic names on HDR panels
            // post-Monterey, so deriving a gamut bucket from it would lie; leave
            // `gamut` as `None` on macOS.
            let coarse = wgt::DisplayCoarseRange {
                high_dynamic_range,
                gamut: None,
            };

            // Apple exposes no absolute nits, CIE-xy primaries, or panel bit
            // depth, so `luminance` / `chromaticity` / `bits_per_color` stay `None`.
            let info = wgt::DisplayHdrInfo {
                luminance: None,
                headroom: Some(headroom),
                chromaticity: None,
                coarse: Some(coarse),
                bits_per_color: None,
            };
            Some(info)
        }
        #[cfg(not(target_os = "macos"))]
        {
            // TODO: iOS/tvOS/visionOS could report EDR headroom via
            // `UIScreen.currentEDRHeadroom`.
            None
        }
    }

    /// Gets the current dimensions of the `Surface`.
    ///
    /// This function is safe to call off of the main thread. However, note that
    /// `bounds` and `contentsScale` may be modified by the main thread while
    /// this function is running, possibly resulting in the two values being out
    /// of sync. This is sound, as these properties are accessed atomically.
    /// See: <https://github.com/gfx-rs/wgpu/pull/7692>
    pub(super) fn dimensions(&self) -> wgt::Extent3d {
        let (size, scale) = {
            let render_layer = self.render_layer.lock();
            let bounds = render_layer.bounds();
            let contents_scale = render_layer.contentsScale();
            (bounds.size, contents_scale)
        };

        wgt::Extent3d {
            width: (size.width * scale) as u32,
            height: (size.height * scale) as u32,
            depth_or_array_layers: 1,
        }
    }
}

// objc2 strings are not, in general, thread-safe, but these should be constants.
unsafe impl Send for ColorSpaces {}
unsafe impl Sync for ColorSpaces {}

struct ColorSpaces {
    extended_display_p3: &'static CFString,
    itur_bt2100_pq: &'static CFString,
    itur_bt2100_hlg: &'static CFString,
}

/// Reads a dynamically resolved CoreGraphics global.
fn lookup_color_space(
    lib: &libloading::Library,
    name: &core::ffi::CStr,
) -> Result<&'static CFString, crate::SurfaceError> {
    // The symbol is the address of the global holding the `CFString`
    // pointer, so an extra dereference is needed to read it.
    let sym = unsafe { lib.get::<*const &'static CFString>(name.to_bytes_with_nul()) }
        .map_err(|_| crate::SurfaceError::Other("error resolving symbol in CoreGraphics"))?;
    Ok(unsafe { **sym })
}

static COLOR_SPACES: Lazy<Result<ColorSpaces, crate::SurfaceError>> = Lazy::new(|| {
    // Stable Rust doesn't support weak linkage, so objc2 doesn't
    // offer it. To avoid link errors on old OS versions, resolve
    // these dynamically.
    let lib = unsafe {
        libloading::Library::new("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
            .map_err(|_| crate::SurfaceError::Other("error loading CoreGraphics"))?
    };
    let extended_display_p3 = lookup_color_space(&lib, c"kCGColorSpaceExtendedDisplayP3")?;
    let itur_bt2100_pq = lookup_color_space(&lib, c"kCGColorSpaceITUR_2100_PQ")?;
    let itur_bt2100_hlg = lookup_color_space(&lib, c"kCGColorSpaceITUR_2100_HLG")?;
    Ok(ColorSpaces {
        extended_display_p3,
        itur_bt2100_pq,
        itur_bt2100_hlg,
    })
});

impl crate::Surface for super::Surface {
    type A = super::Api;

    unsafe fn configure(
        &self,
        device: &super::Device,
        config: &crate::SurfaceConfiguration,
    ) -> Result<(), crate::SurfaceError> {
        log::debug!("build swapchain {config:?}");

        // Stop callbacks and release prefetched drawables before changing any layer property.
        #[cfg(target_os = "macos")]
        drop(self.display_link.lock().take());
        #[cfg(target_os = "macos")]
        drop(self.mailbox.lock().take());

        let caps = &device.shared.private_texture_format_caps;
        *self.swapchain_format.write() = Some(config.format);
        *self.extent.write() = config.extent;

        let render_layer = self.render_layer.lock();
        // Looked up each time, because `render_layer` lets callers replace the layer.
        #[cfg(target_os = "macos")]
        let turnstile = super::display_link::Turnstile::of(&render_layer);
        // Metal forbids creating alternate-format views of framebuffer-only textures.
        let framebuffer_only = config.usage == wgt::TextureUses::COLOR_TARGET
            && config
                .view_formats
                .iter()
                .all(|format| *format == config.format);
        let display_sync = match config.present_mode {
            wgt::PresentMode::Fifo | wgt::PresentMode::Mailbox => true,
            wgt::PresentMode::Immediate => false,
            m => unreachable!("Unsupported present mode: {m:?}"),
        };
        // CGFloat is f64 on 64-bit, f32 on 32-bit (arm64_32/ILP32)
        let drawable_size = CGSize::new(config.extent.width as _, config.extent.height as _);

        match config.composite_alpha_mode {
            wgt::CompositeAlphaMode::Opaque => render_layer.setOpaque(true),
            wgt::CompositeAlphaMode::PreMultiplied => render_layer.setOpaque(false),
            m => unreachable!("Unsupported alpha mode: {m:?}"),
        }

        let device_raw = &device.shared.device;
        render_layer.setDevice(Some(device_raw));
        render_layer.setPixelFormat(caps.map_format(config.format));
        render_layer.setFramebufferOnly(framebuffer_only);
        // Opt into Metal EDR for the HDR color spaces (more display power, memory,
        // and bandwidth). The HDR spaces are exactly those `is_hdr()` classifies.
        //
        // `wantsExtendedDynamicRangeContent` is iOS 16+. On older iOS calling it
        // throws an unrecognized selector exception and the app aborts.
        if available!(macos = 10.11, ios = 16.0, visionos = 1.0) {
            let wants_edr = config.color_space.is_hdr();
            if wants_edr != render_layer.wantsExtendedDynamicRangeContent() {
                render_layer.setWantsExtendedDynamicRangeContent(wants_edr);
            }
        }

        let colorspace_name: Option<&'static CFString> = match config.color_space {
            wgt::SurfaceColorSpace::Auto => {
                unreachable!("wgpu-core resolves `Auto` before configuring the surface")
            }
            wgt::SurfaceColorSpace::Srgb => Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }),
            wgt::SurfaceColorSpace::ExtendedSrgbLinear => {
                Some(unsafe { objc2_core_graphics::kCGColorSpaceExtendedLinearSRGB })
            }
            wgt::SurfaceColorSpace::ExtendedSrgb => {
                Some(unsafe { objc2_core_graphics::kCGColorSpaceExtendedSRGB })
            }
            wgt::SurfaceColorSpace::ExtendedDisplayP3 => {
                // Only reported by `surface_capabilities` on macOS 11.0+/iOS 14.0+.
                if !available!(macos = 11.0, ios = 14.0, tvos = 14.0, visionos = 1.0) {
                    unreachable!("ExtendedDisplayP3 color space is only reported on macOS 11.0+/iOS 14.0+/tvOS 14.0+");
                }
                Some(
                    COLOR_SPACES
                        .as_ref()
                        .map_err(|e| e.clone())?
                        .extended_display_p3,
                )
            }
            wgt::SurfaceColorSpace::PassThrough => None,
            wgt::SurfaceColorSpace::DisplayP3 => {
                Some(unsafe { objc2_core_graphics::kCGColorSpaceDisplayP3 })
            }
            wgt::SurfaceColorSpace::Bt2100Pq | wgt::SurfaceColorSpace::Bt2100Hlg => {
                // The ITUR_2100 color space constants require macOS 11.0/iOS 14.0;
                // `surface_capabilities` only reports BT.2100 PQ/HLG on those OS versions.
                if !available!(macos = 11.0, ios = 14.0, tvos = 14.0, visionos = 1.0) {
                    unreachable!(
                        "BT.2100 PQ/HLG color spaces are only reported on macOS 11.0+/iOS 14.0+/tvOS 14.0+"
                    );
                }
                Some(if config.color_space == wgt::SurfaceColorSpace::Bt2100Pq {
                    COLOR_SPACES.as_ref().map_err(|e| e.clone())?.itur_bt2100_pq
                } else {
                    COLOR_SPACES
                        .as_ref()
                        .map_err(|e| e.clone())?
                        .itur_bt2100_hlg
                })
            }
        };
        let colorspace = colorspace_name.and_then(|name| CGColorSpace::with_name(Some(name)));
        render_layer.setColorspace(colorspace.as_deref());

        // this gets ignored on iOS for certain OS/device combinations (iphone5s iOS 10.3)
        render_layer.setMaximumDrawableCount(config.maximum_frame_latency as usize + 1);
        render_layer.setDrawableSize(drawable_size);
        // https://developer.apple.com/documentation/quartzcore/cametallayer/allowsnextdrawabletimeout
        if available!(macos = 10.13, ios = 11.0, tvos = 11.0, visionos = 1.0) {
            // A stopped presenter may be about to call `nextDrawable`, and must not get stuck there.
            #[cfg(target_os = "macos")]
            let retiring = turnstile.is_occupied();
            #[cfg(not(target_os = "macos"))]
            let retiring = false;
            render_layer.setAllowsNextDrawableTimeout(retiring);
        }
        if OsFeatures::display_sync() {
            render_layer.setDisplaySyncEnabled(display_sync);
        }

        #[cfg(target_os = "macos")]
        if config.present_mode != wgt::PresentMode::Fifo {
            let immediate = config.present_mode == wgt::PresentMode::Immediate;
            let eligible = self.presents_asynchronously(&render_layer)
                && config.composite_alpha_mode == wgt::CompositeAlphaMode::Opaque;
            let layer = render_layer.clone();
            let turnstile = turnstile.clone();
            let mailbox = if !eligible {
                None
            } else if immediate {
                layer.setFramebufferOnly(false);
                layer.setAllowsNextDrawableTimeout(true);
                super::mailbox::Mailbox::immediate(layer, device_raw, config, turnstile)
            } else {
                layer.setFramebufferOnly(false);
                // AppKit display properties are read on main.
                objc2::MainThreadMarker::new().and_then(|main| {
                    let window = hosting_window(Retained::into_super(layer.clone()))?;
                    super::mailbox::Mailbox::display(
                        layer, &window, device_raw, config, turnstile, main,
                    )
                })
            };
            if mailbox.is_none() {
                render_layer.setFramebufferOnly(framebuffer_only);
                if !immediate {
                    log::warn!(
                        "Metal Mailbox presentation needs an opaque layer in a window, without \
                         transactions and configured on the main thread; using FIFO"
                    );
                } else if eligible {
                    log::warn!(
                        "Metal asynchronous presentation unavailable; using direct drawables"
                    );
                }
            }
            *self.mailbox.lock() = mailbox;
        }

        #[cfg(target_os = "macos")]
        if let Some(main) = objc2::MainThreadMarker::new()
            .filter(|_| display_sync && self.mailbox.lock().is_none())
            .filter(|_| super::display_link_delivery_supported())
        {
            // AppKit display properties are read on main; the worker only owns Metal callbacks.
            if let Some(window) = hosting_window(Retained::into_super(render_layer.clone())) {
                *self.display_link.lock() = Some(super::display_link::DisplayLink::new(
                    &window,
                    config.maximum_frame_latency,
                    turnstile,
                    main,
                ));
            }
        }

        Ok(())
    }

    unsafe fn unconfigure(&self, _device: &super::Device) {
        #[cfg(target_os = "macos")]
        drop(self.display_link.lock().take());
        #[cfg(target_os = "macos")]
        drop(self.mailbox.lock().take());
        *self.swapchain_format.write() = None;
    }

    unsafe fn acquire_texture(
        &self,
        _timeout: Option<core::time::Duration>, // TODO
        _fence: &super::Fence,
    ) -> Result<crate::AcquiredSurfaceTexture<super::Api>, crate::SurfaceError> {
        let render_layer = self.render_layer.lock();

        #[cfg(target_os = "macos")]
        {
            // Workaround for https://github.com/gfx-rs/wgpu/issues/8309
            // When the window is occluded on macOS, presented drawables get stuck waiting
            // for vsync. Check the window's occlusion state and skip acquisition if
            // the window is not visible - this avoids a 1-second hang in nextDrawable().
            //
            // Only drawables presented while the window was visible get stuck, so this
            // waits until the window has been visible once. Until then, nextDrawable()
            // returns right away, and applications rely on that to render a first frame
            // before the window is shown, or right after, while AppKit hasn't updated the
            // occlusion state yet.
            use objc2::rc::Retained;

            // The CAMetalLayer is typically a sublayer; find the hosting window
            // and skip acquisition while it is occluded.
            if let Some(window) = hosting_window(Retained::into_super(render_layer.clone())) {
                const NS_WINDOW_OCCLUSION_STATE_VISIBLE: usize = 1 << 1;
                let occlusion_state: usize = unsafe { objc2::msg_send![&*window, occlusionState] };
                if occlusion_state & NS_WINDOW_OCCLUSION_STATE_VISIBLE != 0 {
                    self.has_been_visible.store(true, atomic::Ordering::Relaxed);
                } else if self.has_been_visible.load(atomic::Ordering::Relaxed) {
                    return Err(crate::SurfaceError::Occluded);
                }
            }
        }

        #[cfg(target_os = "macos")]
        if let Some(shared) = self
            .mailbox
            .lock()
            .as_ref()
            .map(|mailbox| mailbox.shared.clone())
        {
            let frame = shared
                .acquire(_timeout)
                .ok_or(crate::SurfaceError::Timeout)?;
            return Ok(self.acquired(
                frame.texture().clone(),
                super::SurfaceOutput::Mailbox(frame),
            ));
        }

        // A link can stay silent until the window first appears, but once attached it makes
        // `nextDrawable` abort, so attach it only after that. `render_layer` stays locked to keep
        // another acquisition from attaching it during `nextDrawable`.
        #[cfg(target_os = "macos")]
        let clock = self
            .display_link
            .lock()
            .as_mut()
            .filter(|_| self.has_been_visible.load(atomic::Ordering::Relaxed))
            .and_then(|link| link.attach(&render_layer));
        #[cfg(target_os = "macos")]
        let acquired = if let Some(clock) = clock {
            clock.take(_timeout)
        } else {
            // A stopped presenter, even of an earlier surface, may still be in `nextDrawable`. It
            // needed the timeout that `configure` left enabled; this call must not have one.
            let _turn = super::display_link::Turnstile::of(&render_layer)
                .enter(_timeout, || false)
                .ok_or(crate::SurfaceError::Timeout)?;
            if render_layer.allowsNextDrawableTimeout() {
                render_layer.setAllowsNextDrawableTimeout(false);
            }
            autoreleasepool(|_| {
                render_layer
                    .nextDrawable()
                    .map(|drawable| drawable.to_owned())
            })
        };
        #[cfg(not(target_os = "macos"))]
        let acquired = autoreleasepool(|_| {
            render_layer
                .nextDrawable()
                .map(|drawable| drawable.to_owned())
        });

        let drawable = match acquired {
            Some(pair) => pair,
            None => return Err(crate::SurfaceError::Timeout),
        };
        Ok(self.acquired(
            drawable.texture().to_owned(),
            super::SurfaceOutput::Drawable {
                drawable: ProtocolObject::from_retained(drawable),
                present_with_transaction: render_layer.presentsWithTransaction(),
            },
        ))
    }

    unsafe fn discard_texture(&self, _texture: super::SurfaceTexture) {}
}

impl super::Surface {
    /// Wraps a direct drawable or a pooled image with the configured surface's exact format.
    fn acquired(
        &self,
        raw: Retained<ProtocolObject<dyn objc2_metal::MTLTexture>>,
        output: super::SurfaceOutput,
    ) -> crate::AcquiredSurfaceTexture<super::Api> {
        let extent = self.extent.read();
        crate::AcquiredSurfaceTexture {
            texture: super::SurfaceTexture {
                texture: super::Texture {
                    raw,
                    plane1: None,
                    format: self.swapchain_format.read().unwrap(),
                    raw_type: MTLTextureType::Type2D,
                    array_layers: 1,
                    mip_levels: 1,
                    copy_size: crate::CopyExtent {
                        width: extent.width,
                        height: extent.height,
                        depth: 1,
                    },
                    _drop_guard: None,
                },
                output,
            },
            suboptimal: false,
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod color_space_tests {
    use super::*;
    use objc2_core_foundation::{CFGetTypeID, ConcreteType};

    /// Dynamic lookups must return the CFString object stored in each global.
    #[test]
    fn resolved_color_spaces_are_valid_strings() {
        if !available!(macos = 11.0) {
            eprintln!("missing fixture: HDR color-space globals require macOS 11");
            return;
        }
        let spaces = COLOR_SPACES.as_ref().unwrap();
        let lib = unsafe {
            libloading::Library::new(
                "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics",
            )
        }
        .unwrap();
        for (name, symbol) in [
            (
                spaces.extended_display_p3,
                c"kCGColorSpaceExtendedDisplayP3",
            ),
            (spaces.itur_bt2100_pq, c"kCGColorSpaceITUR_2100_PQ"),
            (spaces.itur_bt2100_hlg, c"kCGColorSpaceITUR_2100_HLG"),
        ] {
            let native = unsafe {
                let global = lib
                    .get::<*const *const CFString>(symbol.to_bytes_with_nul())
                    .unwrap();
                (*global).read()
            };
            // Check the address before passing the object to CoreFoundation.
            assert!(core::ptr::eq(name, native));
            assert_eq!(CFGetTypeID(Some(name.as_ref())), CFString::type_id());
            assert!(CGColorSpace::with_name(Some(name)).is_some());
        }
    }

    /// An unavailable global must remain a recoverable surface error.
    #[test]
    fn missing_color_space_is_recoverable() {
        let lib = unsafe {
            libloading::Library::new(
                "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics",
            )
        }
        .unwrap();
        assert!(matches!(
            lookup_color_space(&lib, c"wgpuMissingColorSpaceForTest"),
            Err(crate::SurfaceError::Other(
                "error resolving symbol in CoreGraphics"
            ))
        ));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod display_link_tests {
    use super::*;
    use crate::metal::{display_link::Turnstile, mailbox::tests::StuckLayer};
    use crate::{
        metal::command::tests::open_device, CommandEncoder as _, Device as _, Queue as _,
        Surface as _,
    };
    use core::{borrow::Borrow as _, sync::atomic, time::Duration};
    use objc2::{define_class, msg_send, runtime::NSObject, AnyThread, DefinedClass};
    use objc2_metal::{MTLDevice as _, MTLSharedEvent as _};
    use objc2_quartz_core::CALayerDelegate;

    define_class!(
        /// Stands in for the hosting view and its window, so tests never open one.
        // SAFETY: NSObject has no subclass requirements.
        #[unsafe(super(NSObject))]
        #[thread_kind = AnyThread]
        #[ivars = atomic::AtomicBool]
        struct Host;
        unsafe impl NSObjectProtocol for Host {}
        unsafe impl CALayerDelegate for Host {}
        impl Host {
            #[unsafe(method_id(window))]
            fn window(&self) -> Retained<Self> {
                self.retain()
            }

            #[unsafe(method_id(screen))]
            fn screen(&self) -> Option<Retained<NSObject>> {
                None
            }

            #[unsafe(method(occlusionState))]
            fn occlusion_state(&self) -> usize {
                usize::from(self.ivars().load(atomic::Ordering::Relaxed)) << 1
            }
        }
    );

    impl Host {
        /// Hosts `layer` in a window that has not appeared yet.
        fn hidden(layer: &CAMetalLayer) -> Retained<Self> {
            let object = Self::alloc().set_ivars(atomic::AtomicBool::new(false));
            // SAFETY: NSObject initialization accepts the initialized allocation.
            let host: Retained<Self> = unsafe { msg_send![super(object), init] };
            layer.setDelegate(Some(ProtocolObject::from_ref(&*host)));
            host
        }

        fn set_visible(&self, visible: bool) {
            self.ivars().store(visible, atomic::Ordering::Relaxed);
        }
    }

    fn config(present_mode: wgt::PresentMode) -> crate::SurfaceConfiguration {
        crate::SurfaceConfiguration {
            maximum_frame_latency: 2,
            present_mode,
            composite_alpha_mode: wgt::CompositeAlphaMode::Opaque,
            format: wgt::TextureFormat::Bgra8Unorm,
            color_space: wgt::SurfaceColorSpace::Srgb,
            extent: wgt::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
            usage: wgt::TextureUses::COLOR_TARGET,
            view_formats: alloc::vec![],
        }
    }

    /// Configures FIFO presentation as `configure` does on the main thread, where tests cannot run.
    fn configure(surface: &super::super::Surface, device: &super::super::Device, host: &Host) {
        let config = config(wgt::PresentMode::Fifo);
        unsafe { surface.configure(device, &config) }.unwrap();
        // SAFETY: the marker only guards AppKit reads, and `Host` is not an AppKit object.
        let main = unsafe { objc2::MainThreadMarker::new_unchecked() };
        *surface.display_link.lock() = Some(super::super::display_link::DisplayLink::new(
            host,
            config.maximum_frame_latency,
            Turnstile::of(&surface.render_layer.lock()),
            main,
        ));
    }

    fn attached(surface: &super::super::Surface) -> bool {
        let link = surface.display_link.lock();
        link.as_ref().is_some_and(|link| link.is_attached())
    }

    /// Metal raises an uncatchable exception if a layer vends a drawable with a link attached.
    #[test]
    fn fifo_attaches_the_display_link_once_the_window_has_been_visible() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: display link delivery requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let timeout = Some(Duration::from_secs(5));
        let layer = CAMetalLayer::new();
        let host = Host::hidden(&layer);
        let surface = super::super::Surface::from_layer(&layer);
        unsafe {
            let fence = device.create_fence().unwrap();
            let acquire = || surface.acquire_texture(timeout, &fence);

            // Nothing scans out this layer, so each presented drawable stays out of its pool.
            configure(&surface, &device, &host);
            let first = acquire().unwrap().texture;
            queue.present(&surface, first, &[]).unwrap();
            drop(acquire().unwrap());
            assert!(!attached(&surface));

            host.set_visible(true);
            drop(acquire().unwrap());
            drop(acquire().unwrap());
            assert!(attached(&surface));
            host.set_visible(false);
            assert!(matches!(acquire(), Err(crate::SurfaceError::Occluded)));

            // Both cleanup paths must detach the link before returning.
            surface.unconfigure(&device);
            layer.setAllowsNextDrawableTimeout(true);
            assert!(layer.nextDrawable().is_some());

            configure(&surface, &device, &host);
            host.set_visible(true);
            drop(acquire().unwrap());
            assert!(attached(&surface));
            drop(surface);
            layer.setAllowsNextDrawableTimeout(true);
            assert!(layer.nextDrawable().is_some());
            device.destroy_fence(fence);
        }
    }

    fn async_surface(layer: &CAMetalLayer) -> super::super::Surface {
        super::super::Surface::from_layer(layer)
            .with_flags(wgt::InstanceFlags::METAL_ASYNC_WINDOWED_PRESENTATION)
    }

    /// What a submission uses, which must outlast its GPU work.
    struct Rendering {
        encoder: super::super::CommandEncoder,
        commands: alloc::vec::Vec<super::super::CommandBuffer>,
        view: super::super::TextureView,
    }

    /// Clears `frame` in one buffer followed by an empty one, as wgpu-core often submits.
    unsafe fn render(
        device: &super::super::Device,
        queue: &super::super::Queue,
        fence: &super::super::Fence,
        value: crate::FenceValue,
        frame: &super::super::SurfaceTexture,
    ) -> Rendering {
        let texture: &super::super::Texture = frame.borrow();
        let extent = config(wgt::PresentMode::Fifo).extent;
        unsafe {
            let view = device
                .create_texture_view(
                    texture,
                    &crate::TextureViewDescriptor {
                        label: None,
                        format: wgt::TextureFormat::Bgra8Unorm,
                        dimension: wgt::TextureViewDimension::D2,
                        usage: wgt::TextureUses::COLOR_TARGET,
                        range: wgt::ImageSubresourceRange::default(),
                        swizzle: wgt::TextureComponentSwizzle::default(),
                    },
                )
                .unwrap();
            let mut encoder = device
                .create_command_encoder(&crate::CommandEncoderDescriptor { label: None, queue })
                .unwrap();
            encoder.begin_encoding(None).unwrap();
            encoder
                .begin_render_pass(&crate::RenderPassDescriptor {
                    label: None,
                    extent,
                    sample_count: 1,
                    color_attachments: &[Some(crate::ColorAttachment {
                        target: crate::Attachment {
                            view: &view,
                            usage: wgt::TextureUses::COLOR_TARGET,
                        },
                        depth_slice: None,
                        resolve_target: None,
                        ops: crate::AttachmentOps::LOAD_CLEAR | crate::AttachmentOps::STORE,
                        clear_value: wgt::Color::RED,
                    })],
                    depth_stencil_attachment: None,
                    multiview_mask: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                })
                .unwrap();
            encoder.end_render_pass();
            let mut commands = alloc::vec![encoder.end_encoding().unwrap()];
            encoder.begin_encoding(None).unwrap();
            commands.push(encoder.end_encoding().unwrap());
            let submitted = [&commands[0], &commands[1]];
            queue.submit(&submitted, &[frame], (fence, value)).unwrap();
            Rendering {
                encoder,
                commands,
                view,
            }
        }
    }

    /// Waits for `renderings`, the last of which signals `value`, and destroys what they used.
    unsafe fn finish(
        device: &super::super::Device,
        fence: &super::super::Fence,
        value: crate::FenceValue,
        renderings: alloc::vec::Vec<Rendering>,
    ) {
        unsafe {
            let done = device.wait(fence, value, Some(Duration::from_secs(5)));
            assert!(done.unwrap());
            for mut rendering in renderings {
                rendering.encoder.reset_all(rendering.commands.into_iter());
                drop(rendering.encoder);
                device.destroy_texture_view(rendering.view);
            }
        }
    }

    /// Metal aborts if a link is attached while a stopped presenter may still call `nextDrawable`,
    /// including one left behind by an earlier surface on the same layer.
    #[test]
    fn display_links_attach_only_after_a_stuck_presenter_leaves() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: asynchronous presentation requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        for new_surface in [false, true] {
            let stuck = StuckLayer::new();
            let layer: &CAMetalLayer = &stuck;
            let host = Host::hidden(layer);
            host.set_visible(true);
            let mut surface = async_surface(layer);
            unsafe {
                let fence = device.create_fence().unwrap();
                surface
                    .configure(&device, &config(wgt::PresentMode::Immediate))
                    .unwrap();
                let frame = surface.acquire_texture(None, &fence).unwrap().texture;
                queue.present(&surface, frame, &[]).unwrap();
                stuck.wait_until_stuck();

                if new_surface {
                    drop(surface);
                    surface = async_surface(layer);
                }
                configure(&surface, &device, &host);
                assert!(
                    layer.allowsNextDrawableTimeout(),
                    "the stopped presenter must still be able to time out"
                );
                let early = surface.acquire_texture(Some(Duration::from_millis(100)), &fence);
                assert!(matches!(early, Err(crate::SurfaceError::Timeout)));

                stuck.open();
                let timeout = Some(Duration::from_secs(5));
                drop(surface.acquire_texture(timeout, &fence).unwrap());
                device.destroy_fence(fence);
            }
        }
    }

    /// Without a link, drawables come from `nextDrawable` directly, which must neither overlap a
    /// stopped presenter's call nor keep the timeout that one needed.
    #[test]
    fn direct_drawables_wait_for_a_stuck_presenter_to_leave() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: asynchronous presentation requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let stuck = StuckLayer::new();
        let surface = async_surface(&stuck);
        unsafe {
            let fence = device.create_fence().unwrap();
            surface
                .configure(&device, &config(wgt::PresentMode::Immediate))
                .unwrap();
            let frame = surface.acquire_texture(None, &fence).unwrap().texture;
            queue.present(&surface, frame, &[]).unwrap();
            stuck.wait_until_stuck();

            surface
                .configure(&device, &config(wgt::PresentMode::Fifo))
                .unwrap();
            assert!(surface.display_link.lock().is_none());
            let early = surface.acquire_texture(Some(Duration::from_millis(100)), &fence);
            assert!(matches!(early, Err(crate::SurfaceError::Timeout)));
            assert_eq!(stuck.calls(), 1);

            stuck.open();
            let timeout = Some(Duration::from_secs(5));
            drop(surface.acquire_texture(timeout, &fence).unwrap());
            assert_eq!(stuck.calls(), 2);
            assert!(!stuck.allowsNextDrawableTimeout());
            device.destroy_fence(fence);
        }
    }

    /// Whoever a fence wakes must find the images of that submission already returned.
    #[test]
    fn fences_signal_only_after_images_are_returned() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: asynchronous presentation requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let surface = async_surface(&CAMetalLayer::new());
        unsafe {
            let fence = device.create_fence().unwrap();
            surface
                .configure(&device, &config(wgt::PresentMode::Immediate))
                .unwrap();
            let gate = device.shared.device.newSharedEvent().unwrap();
            queue.add_wait_event(gate.clone(), 1);
            let frame = surface.acquire_texture(None, &fence).unwrap().texture;
            let rendering = render(&device, &queue, &fence, 1, &frame);
            {
                let mailbox = surface.mailbox.lock();
                let _pool = mailbox.as_ref().unwrap().hold_pool();
                gate.setSignaledValue(1);
                let early = device.wait(&fence, 1, Some(Duration::from_millis(100)));
                assert!(!early.unwrap());
            }
            finish(&device, &fence, 1, alloc::vec![rendering]);
            drop(frame);
            drop(surface);
            device.destroy_fence(fence);
        }
    }

    /// Repeated switches between both presenters keep delivering frames.
    #[test]
    fn immediate_presents_without_a_link_and_hands_the_layer_over() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: asynchronous presentation requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let timeout = Some(Duration::from_secs(5));
        let layer = CAMetalLayer::new();
        let host = Host::hidden(&layer);
        host.set_visible(true);
        let surface = async_surface(&layer);
        unsafe {
            let fence = device.create_fence().unwrap();
            let mut value = 0;
            for _ in 0..3 {
                surface
                    .configure(&device, &config(wgt::PresentMode::Immediate))
                    .unwrap();
                assert!(surface.mailbox.lock().is_some());
                assert!(surface.display_link.lock().is_none());
                assert!(!layer.displaySyncEnabled() && layer.allowsNextDrawableTimeout());
                let mut renderings = alloc::vec::Vec::new();
                for _ in 0..20 {
                    let frame = surface.acquire_texture(timeout, &fence).unwrap().texture;
                    value += 1;
                    renderings.push(render(&device, &queue, &fence, value, &frame));
                    queue.present(&surface, frame, &[]).unwrap();
                }
                finish(&device, &fence, value, renderings);
                configure(&surface, &device, &host);
                assert!(surface.mailbox.lock().is_none() && layer.displaySyncEnabled());
                drop(surface.acquire_texture(timeout, &fence).unwrap());
                assert!(attached(&surface));
            }
            drop(surface);
            device.destroy_fence(fence);
        }
    }

    /// Mailbox stays on the tear-free display link, and is offered only where that exists.
    #[test]
    fn mailbox_presents_through_the_display_link() {
        if !super::super::display_link_delivery_supported() {
            eprintln!("missing fixture: display link delivery requires macOS 14");
            return;
        }
        let Some(crate::OpenDevice { device, queue }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let timeout = Some(Duration::from_secs(5));
        let layer = CAMetalLayer::new();
        assert!(!super::super::Surface::from_layer(&layer).supports_mailbox());
        let host = Host::hidden(&layer);
        host.set_visible(true);
        let surface = async_surface(&layer);
        layer.setPresentsWithTransaction(true);
        assert!(!surface.supports_mailbox());
        layer.setPresentsWithTransaction(false);
        assert!(surface.supports_mailbox());
        let config = config(wgt::PresentMode::Mailbox);
        unsafe {
            let fence = device.create_fence().unwrap();
            surface.configure(&device, &config).unwrap();
            assert!(layer.displaySyncEnabled());
            assert!(
                surface.mailbox.lock().is_none(),
                "display properties cannot be read off the main thread"
            );
            layer.setFramebufferOnly(false);
            // SAFETY: the marker only guards AppKit reads, and `Host` is not an AppKit object.
            let main = objc2::MainThreadMarker::new_unchecked();
            let mailbox = super::super::mailbox::Mailbox::display(
                layer.clone(),
                &host,
                &device.shared.device,
                &config,
                Turnstile::of(&layer),
                main,
            )
            .unwrap();
            assert!(mailbox.has_display_link());
            *surface.mailbox.lock() = Some(mailbox);
            let mut renderings = alloc::vec::Vec::new();
            for value in 1..=20 {
                let frame = surface.acquire_texture(timeout, &fence).unwrap().texture;
                renderings.push(render(&device, &queue, &fence, value, &frame));
                queue.present(&surface, frame, &[]).unwrap();
            }
            finish(&device, &fence, 20, renderings);
            surface.unconfigure(&device);
            assert!(!Turnstile::of(&layer).is_occupied(), "the link is detached");
            layer.setAllowsNextDrawableTimeout(true);
            drop(layer.nextDrawable());
            device.destroy_fence(fence);
        }
    }

    /// An occluded window stops rendering instead of filling the pool behind it.
    #[test]
    fn hidden_windows_are_occluded_for_asynchronous_surfaces() {
        let Some(crate::OpenDevice { device, .. }) = open_device() else {
            eprintln!("missing fixture: this test requires a Metal device");
            return;
        };
        let layer = CAMetalLayer::new();
        let host = Host::hidden(&layer);
        host.set_visible(true);
        let surface = async_surface(&layer);
        unsafe {
            let fence = device.create_fence().unwrap();
            surface
                .configure(&device, &config(wgt::PresentMode::Immediate))
                .unwrap();
            drop(surface.acquire_texture(None, &fence).unwrap());
            host.set_visible(false);
            let hidden = surface.acquire_texture(None, &fence);
            assert!(matches!(hidden, Err(crate::SurfaceError::Occluded)));
            host.set_visible(true);
            drop(surface.acquire_texture(None, &fence).unwrap());
            device.destroy_fence(fence);
        }
    }
}
