use alloc::{borrow::Cow, string::String};
use core::{ffi::c_void, fmt::Write as _, hash::Hasher as _, ptr::NonNull};
use std::{hash::DefaultHasher, sync::OnceLock};

use super::CompiledStage;

// Bionic can recycle a live slot if its free-list head changes and changes back during registration.
static CRASH_DETAIL_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

type Register = unsafe extern "C" fn(*const c_void, usize, *const c_void, usize) -> *mut c_void;
type Unregister = unsafe extern "C" fn(*mut c_void);

struct Api {
    register: Register,
    unregister: Unregister,
}

/// Resolve both API 35 symbols together so older Android releases keep working.
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        use libloading::os::unix::{Library, RTLD_NOW};
        // SAFETY: android/crash_detail.h defines these signatures in the process-lifetime libc.
        unsafe {
            let process = Library::open(None::<&str>, RTLD_NOW).ok()?;
            Some(Api {
                register: *process.get(b"android_crash_detail_register\0").ok()?,
                unregister: *process.get(b"android_crash_detail_unregister\0").ok()?,
            })
        }
    })
    .as_ref()
}

pub(super) fn available() -> bool {
    api().is_some()
}

/// Distinguish generated variants sharing a label and entry point within this build.
pub(super) fn fingerprint(words: &[u32]) -> u64 {
    let mut hash = DefaultHasher::new();
    hash.write(bytemuck::cast_slice(words));
    hash.finish()
}

pub(super) struct Detail {
    handle: NonNull<c_void>,
    unregister: Unregister,
    _data: String,
}

impl Drop for Detail {
    fn drop(&mut self) {
        let _guard = CRASH_DETAIL_LOCK.lock();
        // SAFETY: Android stops borrowing the string before its allocation is released.
        unsafe { (self.unregister)(self.handle.as_ptr()) };
    }
}

impl Api {
    fn attach(&self, data: String) -> Option<Detail> {
        const NAME: &[u8] = b"vkCreateGraphicsPipelines";
        let _guard = CRASH_DETAIL_LOCK.lock();
        // SAFETY: NAME is static and Detail owns the unmodified data until unregister.
        let handle = unsafe {
            (self.register)(
                NAME.as_ptr().cast(),
                NAME.len(),
                data.as_ptr().cast(),
                data.len(),
            )
        };
        Some(Detail {
            handle: NonNull::new(handle)?,
            unregister: self.unregister,
            _data: data,
        })
    }
}

/// Preserve both ends of long names and fingerprint the full text.
fn name(text: &str) -> Cow<'_, str> {
    const HALF: usize = 40;
    let mut chars = text.char_indices();
    let (Some((prefix_end, _)), Some((suffix_start, _))) =
        (chars.nth(HALF), chars.nth_back(HALF - 1))
    else {
        return Cow::Borrowed(text);
    };
    let mut hash = DefaultHasher::new();
    hash.write(text.as_bytes());
    Cow::Owned(format!(
        "{}...{:016x}...{}",
        &text[..prefix_end],
        hash.finish(),
        &text[suffix_start..]
    ))
}

fn describe<'a>(
    tid: i32,
    label: Option<&str>,
    samples: u32,
    stages: impl IntoIterator<Item = (&'static str, Option<&'a CompiledStage>)>,
) -> String {
    let mut data = format!(
        "tid={tid} samples={samples} label={:?}",
        name(label.unwrap_or(""))
    );
    for (kind, stage) in stages {
        if let Some(stage) = stage {
            let entry = stage._entry_point.to_str().unwrap_or_default();
            let _ = write!(data, " {kind}={:?}", name(entry));
            if let Some(hash) = stage.spirv_hash {
                let _ = write!(data, "@{hash:016x}");
            }
        }
    }
    data
}

/// Register only for the duration of the driver call, including on parallel devices.
pub(super) fn register<'a>(
    label: Option<&str>,
    samples: u32,
    stages: impl IntoIterator<Item = (&'static str, Option<&'a CompiledStage>)>,
) -> Option<Detail> {
    let api = api()?;
    // SAFETY: gettid has no preconditions and matches the tombstone thread id.
    api.attach(describe(unsafe { libc::gettid() }, label, samples, stages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::ffi::CString;
    use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    #[test]
    fn identifies_the_worker_and_each_active_shader_variant() {
        let stage = |entry: &str, hash| CompiledStage {
            create_info: Default::default(),
            _entry_point: CString::new(entry).unwrap(),
            temp_raw_module: None,
            spirv_hash: hash,
        };
        let vs = stage("vertex", Some(fingerprint(&[1, 2])));
        let fs = stage("fragment", Some(fingerprint(&[1, 3])));
        let data = describe(
            123,
            Some("terrain\nsolid"),
            4,
            [("vs", Some(&vs)), ("ts", None), ("fs", Some(&fs))],
        );
        assert!(data.contains(r#"tid=123 samples=4 label="terrain\nsolid""#));
        assert!(data.contains(&format!("vs=\"vertex\"@{:016x}", vs.spirv_hash.unwrap())));
        assert!(data.contains(&format!("fs=\"fragment\"@{:016x}", fs.spirv_hash.unwrap())));
        assert_ne!(vs.spirv_hash, fs.spirv_hash);
        assert!(!data.contains("ts="));

        let raw = stage("raw", None);
        let long = "界".repeat(1000);
        let data = describe(7, Some(&long), 1, [("vs", Some(&raw))]);
        assert!(data.ends_with("vs=\"raw\""));
        assert!(!data.contains('@'));
        assert!(data.len() < 512);

        let pass = |suffix: &str| {
            describe(
                7,
                Some(&format!("{long}/{suffix}")),
                1,
                [("vs", Some(&raw))],
            )
        };
        let solid = pass("solid");
        assert_ne!(solid, pass("shadow"));
        assert!(solid.contains("/solid"));
        assert_ne!(solid, pass(&format!("extra/{long}/solid")));
    }

    #[test]
    fn detail_is_live_only_until_driver_returns() {
        static ACTIVE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
        static REGISTER_LOCKED: AtomicBool = AtomicBool::new(false);
        static UNREGISTER_LOCKED: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn attach(
            _: *const c_void,
            _: usize,
            data: *const c_void,
            _: usize,
        ) -> *mut c_void {
            REGISTER_LOCKED.store(CRASH_DETAIL_LOCK.is_locked(), Ordering::SeqCst);
            ACTIVE.store(data.cast_mut(), Ordering::SeqCst);
            data.cast_mut()
        }
        unsafe extern "C" fn detach(handle: *mut c_void) {
            UNREGISTER_LOCKED.store(CRASH_DETAIL_LOCK.is_locked(), Ordering::SeqCst);
            let _ = ACTIVE.compare_exchange(
                handle,
                core::ptr::null_mut(),
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
        let api = Api {
            register: attach,
            unregister: detach,
        };
        let text = String::from("pipeline");
        let buffer = text.as_ptr().cast_mut().cast();
        {
            let _detail = api.attach(text).unwrap();
            assert_eq!(ACTIVE.load(Ordering::SeqCst), buffer);
            assert!(!CRASH_DETAIL_LOCK.is_locked());
        }
        assert!(ACTIVE.load(Ordering::SeqCst).is_null());
        assert!(REGISTER_LOCKED.load(Ordering::SeqCst));
        assert!(UNREGISTER_LOCKED.load(Ordering::SeqCst));
    }
}
