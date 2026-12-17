use alloc::{borrow::Cow, boxed::Box, string::String, vec::Vec};
use core::{
    ffi::c_void,
    fmt::Write as _,
    hash::Hasher as _,
    ptr::{self, NonNull},
};
use parking_lot::Mutex;
use std::{hash::DefaultHasher, sync::OnceLock};

use super::CompiledStage;

type Register = unsafe extern "C" fn(*const c_void, usize, *const c_void, usize) -> *mut c_void;
type ReplaceData = unsafe extern "C" fn(*mut c_void, *const c_void, usize);

struct Slot {
    handle: NonNull<c_void>,
    data: Option<String>,
}

// SAFETY: Slots are accessed under the pool lock. Android's handles have no thread affinity.
unsafe impl Send for Slot {}

struct Api {
    register: Register,
    replace_data: ReplaceData,
    name: OnceLock<&'static [u8]>,
    slots: Mutex<Vec<Slot>>,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        use libloading::os::unix::{Library, RTLD_NOW};
        // SAFETY: android/crash_detail.h defines these signatures in the process-lifetime libc.
        unsafe {
            let process = Library::open(None::<&str>, RTLD_NOW).ok()?;
            Some(Api {
                register: *process.get(b"android_crash_detail_register\0").ok()?,
                replace_data: *process.get(b"android_crash_detail_replace_data\0").ok()?,
                name: OnceLock::new(),
                slots: Mutex::new(Vec::new()),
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

pub(super) struct Detail<'a> {
    api: &'a Api,
    index: usize,
}

impl Drop for Detail<'_> {
    fn drop(&mut self) {
        let mut slots = self.api.slots.lock();
        let slot = &mut slots[self.index];
        // SAFETY: Disable the slot before releasing its data or making it available again.
        unsafe { (self.api.replace_data)(slot.handle.as_ptr(), ptr::null(), 0) };
        slot.data = None;
    }
}

impl Api {
    fn attach(&self, data: String) -> Option<Detail<'_>> {
        let mut slots = self.slots.lock();
        let index = if let Some(index) = slots.iter().position(|slot| slot.data.is_none()) {
            index
        } else {
            let handle = self.allocate_slot()?;
            if let Some(slot) = slots.iter().find(|slot| slot.handle == handle) {
                // Registration already disabled the live handle. Restore its payload under the lock.
                self.publish(slot);
                return None;
            }
            slots.push(Slot { handle, data: None });
            slots.len() - 1
        };
        let slot = &mut slots[index];
        slot.data = Some(data);
        self.publish(slot);
        Some(Detail { api: self, index })
    }

    fn publish(&self, slot: &Slot) {
        let data = slot.data.as_ref().unwrap();
        // SAFETY: The pool retains the string until the slot is disabled.
        unsafe { (self.replace_data)(slot.handle.as_ptr(), data.as_ptr().cast(), data.len()) };
    }

    fn allocate_slot(&self) -> Option<NonNull<c_void>> {
        // Bionic keeps the name for the life of the process, including after this library unloads.
        let name = self
            .name
            .get_or_init(|| Box::leak(Box::new(*b"vkCreateGraphicsPipelines")));
        // SAFETY: The name is permanent and a null payload leaves the new slot disabled.
        let handle = unsafe { (self.register)(name.as_ptr().cast(), name.len(), ptr::null(), 0) };
        // Keep the slot out of Bionic's process-wide free list once acquired.
        NonNull::new(handle)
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

/// Publish the calling thread’s detail for the duration of the driver call.
pub(super) fn register<'a>(
    label: Option<&str>,
    samples: u32,
    stages: impl IntoIterator<Item = (&'static str, Option<&'a CompiledStage>)>,
) -> Option<Detail<'static>> {
    let api = api()?;
    // SAFETY: gettid takes no arguments and returns a pid_t.
    #[cfg(target_os = "android")]
    let tid = unsafe { libc::gettid() };
    #[cfg(target_os = "linux")]
    let tid = unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t };
    api.attach(describe(tid, label, samples, stages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::ffi::CString;
    use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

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
    fn duplicate_registration_preserves_the_live_payload_and_single_lease() {
        static PAYLOAD: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
        unsafe extern "C" fn register_slot(
            _: *const c_void,
            _: usize,
            data: *const c_void,
            _: usize,
        ) -> *mut c_void {
            PAYLOAD.store(data.cast_mut(), Ordering::SeqCst);
            ptr::from_ref(&PAYLOAD).cast_mut().cast()
        }
        unsafe extern "C" fn replace_data(_: *mut c_void, data: *const c_void, _: usize) {
            PAYLOAD.store(data.cast_mut(), Ordering::SeqCst);
        }
        let api = Api {
            register: register_slot,
            replace_data,
            name: OnceLock::new(),
            slots: Mutex::new(Vec::new()),
        };
        for label in ["first", "reused"] {
            let data = String::from(label);
            let buffer = data.as_ptr().cast_mut().cast();
            let active = api.attach(data).unwrap();
            let duplicate = api.attach(String::from("duplicate"));
            assert_eq!(PAYLOAD.load(Ordering::SeqCst), buffer);
            assert!(duplicate.is_none());
            drop(active);
            assert!(PAYLOAD.load(Ordering::SeqCst).is_null());
        }
    }

    #[test]
    fn active_calls_keep_distinct_slots_and_reuse_them_after_return() {
        static REGISTRATIONS: AtomicUsize = AtomicUsize::new(0);
        static PAYLOADS: [AtomicPtr<c_void>; 2] = [const { AtomicPtr::new(ptr::null_mut()) }; 2];
        unsafe extern "C" fn register_slot(
            _: *const c_void,
            _: usize,
            data: *const c_void,
            _: usize,
        ) -> *mut c_void {
            if !data.is_null() {
                return ptr::null_mut();
            }
            PAYLOADS
                .get(REGISTRATIONS.fetch_add(1, Ordering::SeqCst))
                .map_or(ptr::null_mut(), |slot| {
                    ptr::from_ref(slot).cast_mut().cast()
                })
        }
        unsafe extern "C" fn replace_data(handle: *mut c_void, data: *const c_void, _: usize) {
            // SAFETY: The mock registrar returns pointers into PAYLOADS.
            unsafe { &*handle.cast::<AtomicPtr<c_void>>() }
                .store(data.cast_mut(), Ordering::SeqCst);
        }
        let api = Api {
            register: register_slot,
            replace_data,
            name: OnceLock::new(),
            slots: Mutex::new(Vec::new()),
        };
        let attach = |label| {
            let text = String::from(label);
            let buffer = text.as_ptr().cast_mut().cast();
            (api.attach(text).unwrap(), buffer)
        };

        let (first, first_ptr) = attach("first pipeline");
        let (second, second_ptr) = attach("second pipeline");
        assert_eq!(PAYLOADS[0].load(Ordering::SeqCst), first_ptr);
        assert_eq!(PAYLOADS[1].load(Ordering::SeqCst), second_ptr);

        drop(first);
        assert!(PAYLOADS[0].load(Ordering::SeqCst).is_null());
        assert_eq!(PAYLOADS[1].load(Ordering::SeqCst), second_ptr);
        let (third, third_ptr) = attach("third pipeline");
        assert_eq!(PAYLOADS[0].load(Ordering::SeqCst), third_ptr);
        drop(second);
        assert!(PAYLOADS[1].load(Ordering::SeqCst).is_null());
        assert_eq!(PAYLOADS[0].load(Ordering::SeqCst), third_ptr);
        drop(third);
        assert!(PAYLOADS[0].load(Ordering::SeqCst).is_null());
        assert_eq!(REGISTRATIONS.load(Ordering::SeqCst), 2);
    }
}
