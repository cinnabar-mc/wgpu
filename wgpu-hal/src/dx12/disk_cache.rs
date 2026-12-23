//! Persistent cache of compiled DXBC/DXIL containers.
//!
//! Free of Windows APIs so its tests run on every native platform. Every failure is a miss: callers
//! compile as if there were no cache.

use alloc::{string::String, vec::Vec};
use core::{
    fmt::Write as _,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

use sha2::{Digest as _, Sha256};

/// Bump the trailing version whenever the key or entry layout changes.
const MAGIC: [u8; 12] = *b"WGPUDXBC\x01\0\0\0";
/// Magic, key, payload length, payload SHA-256.
const HEADER_LEN: usize = MAGIC.len() + 32 + 8 + 32;
const ENTRY_EXTENSION: &str = "dxbc";
const TEMP_EXTENSION: &str = "tmp";
/// Hits refresh an entry's modification time, the eviction order, at most this often.
const TOUCH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Age after which a temporary file must belong to a process that died while writing it.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

type Hash = [u8; 32];

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub max_entries: usize,
    pub max_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 8192,
            max_bytes: 256 << 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key(Hash);

impl Key {
    fn to_hex(self) -> String {
        self.0.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    entries: usize,
    bytes: u64,
}

impl Usage {
    fn exceeds(&self, limits: &Limits) -> bool {
        self.entries > limits.max_entries || self.bytes > limits.max_bytes
    }
}

#[derive(Debug)]
pub(super) struct DiskCache {
    dir: PathBuf,
    compiler: Hash,
    limits: Limits,
    /// Files this process believes are in `dir`. Unknown until the first store.
    usage: Mutex<Option<Usage>>,
}

impl DiskCache {
    /// Opens `dir`, creating it if needed. `kind` and the bytes of `library` identify the compiler.
    /// `validator` is the separate library that validates and signs its output, if it uses one.
    ///
    /// Relative directories are rejected so the working directory never decides which bytecode
    /// is loaded.
    pub(super) fn open(
        dir: &Path,
        kind: &str,
        library: impl io::Read,
        validator: Option<impl io::Read>,
        limits: Limits,
    ) -> io::Result<Self> {
        if !dir.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the shader cache directory must be an absolute path",
            ));
        }
        let mut compiler = Sha256::new();
        hash_field(&mut compiler, kind.as_bytes());
        hash_field(&mut compiler, &hash_contents(library)?);
        match validator {
            Some(validator) => {
                hash_field(&mut compiler, b"external validator");
                hash_field(&mut compiler, &hash_contents(validator)?);
            }
            None => hash_field(&mut compiler, b"no external validator"),
        }
        fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            compiler: compiler.finalize().into(),
            limits,
            usage: Mutex::new(None),
        })
    }

    /// Identifies one compilation. `arguments` must hold everything passed to the compiler
    /// besides `source`.
    pub(super) fn key(&self, arguments: &[&[u8]], source: &str) -> Key {
        let mut hasher = Sha256::new();
        hasher.update(MAGIC);
        hasher.update(self.compiler);
        hasher.update((arguments.len() as u64).to_le_bytes());
        for argument in arguments {
            hash_field(&mut hasher, argument);
        }
        hash_field(&mut hasher, source.as_bytes());
        Key(hasher.finalize().into())
    }

    /// Returns the container stored for `key`. Deletes the entry if it is damaged.
    pub(super) fn get(&self, key: Key) -> Option<Vec<u8>> {
        let path = self.entry_path(key);
        let bytes = match self.read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    log::debug!("Failed to read shader cache entry {}: {e}", path.display());
                }
                if e.kind() == io::ErrorKind::InvalidData {
                    let _ = fs::remove_file(&path);
                }
                return None;
            }
        };
        let container = decode(key, bytes);
        if container.is_none() {
            log::debug!("Discarding damaged shader cache entry {}", path.display());
            let _ = fs::remove_file(&path);
        } else {
            log::debug!("Using shader cache entry {}", path.display());
        }
        container
    }

    /// Stores `container` for `key`. Unsigned containers are skipped: D3D12 only accepts them in
    /// developer mode.
    pub(super) fn put(&self, key: Key, container: &[u8]) {
        if !is_signed_container(container) || container.len() as u64 > self.limits.max_bytes / 4 {
            return;
        }
        if let Err(e) = self.write(key, container) {
            log::debug!("Failed to store a shader in {}: {e}", self.dir.display());
        }
    }

    fn entry_path(&self, key: Key) -> PathBuf {
        self.dir.join(key.to_hex()).with_extension(ENTRY_EXTENSION)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        let limit = HEADER_LEN as u64 + self.limits.max_bytes / 4;
        let bytes = read_at_most(file, metadata.len(), limit)?;

        let is_old = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > TOUCH_INTERVAL);
        if is_old {
            let _ = OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
        Ok(bytes)
    }

    fn write(&self, key: Key, container: &[u8]) -> io::Result<()> {
        // Unique across threads, live processes and dead processes whose id was reused.
        static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let temp_path = self.dir.join(format!(
            "{}.{}-{}-{}.{TEMP_EXTENSION}",
            key.to_hex(),
            std::process::id(),
            started.as_nanos(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
        ));

        self.write_through(&temp_path, key, container)?;
        self.record_store((HEADER_LEN + container.len()) as u64)
    }

    /// Writes the entry to `temp_path`, which must not exist yet, and renames it into place.
    fn write_through(&self, temp_path: &Path, key: Key, container: &[u8]) -> io::Result<()> {
        // Failing here leaves the path alone: whatever is there is not ours to delete.
        let mut file = File::create_new(temp_path)?;
        // Not synced to disk: the checksum catches a rename that outlived its data in a power cut.
        let written = file
            .write_all(&encode_header(key, container))
            .and_then(|()| file.write_all(container));
        drop(file);
        let result = written.and_then(|()| fs::rename(temp_path, self.entry_path(key)));
        if result.is_err() {
            let _ = fs::remove_file(temp_path);
        }
        result
    }

    /// Counts a stored entry and prunes once the cache is over its limits.
    fn record_store(&self, bytes: u64) -> io::Result<()> {
        let mut usage = self.usage.lock().unwrap_or_else(PoisonError::into_inner);
        let within_limits = usage.as_mut().is_some_and(|usage| {
            usage.entries += 1;
            usage.bytes += bytes;
            !usage.exceeds(&self.limits)
        });
        if !within_limits {
            // Rescans the directory, which also picks up what other processes stored.
            *usage = Some(self.prune()?);
        }
        Ok(())
    }

    /// Deletes abandoned temporary files and, when over the limits, the least recently used entries
    /// until a quarter of each limit is free. Files the cache did not name are left alone.
    fn prune(&self) -> io::Result<Usage> {
        let mut usage = Usage::default();
        let mut entries = Vec::new();
        for file in fs::read_dir(&self.dir)? {
            let file = file?;
            let path = file.path();
            let Some(kind) = classify(&path) else {
                continue;
            };
            // Another process may have deleted it since it was listed.
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let modified = metadata.modified()?;
            match kind {
                FileKind::Entry => {
                    usage.entries += 1;
                    usage.bytes += metadata.len();
                    entries.push((modified, metadata.len(), path));
                }
                FileKind::Temp => {
                    if modified.elapsed().is_ok_and(|age| age > STALE_TEMP_AGE) {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }

        if usage.exceeds(&self.limits) {
            let target = Limits {
                max_entries: self.limits.max_entries / 4 * 3,
                max_bytes: self.limits.max_bytes / 4 * 3,
            };
            entries.sort_unstable_by_key(|&(modified, ..)| modified);
            for (_, len, path) in entries {
                if !usage.exceeds(&target) {
                    break;
                }
                let gone = match fs::remove_file(path) {
                    Ok(()) => true,
                    Err(e) => e.kind() == io::ErrorKind::NotFound,
                };
                if gone {
                    usage.entries -= 1;
                    usage.bytes -= len;
                }
            }
        }
        Ok(usage)
    }
}

/// Length-prefixes `field` so adjacent fields cannot trade bytes and hash the same.
fn hash_field(hasher: &mut Sha256, field: &[u8]) {
    hasher.update((field.len() as u64).to_le_bytes());
    hasher.update(field);
}

fn hash_contents(mut contents: impl io::Read) -> io::Result<Hash> {
    let mut hasher = Sha256::new();
    io::copy(&mut contents, &mut hasher)?;
    Ok(hasher.finalize().into())
}

/// Reads all of `file`, or fails with `InvalidData` if it holds more than `limit` bytes. `len` is
/// its expected length, checked before allocating.
fn read_at_most(file: impl io::Read, len: u64, limit: u64) -> io::Result<Vec<u8>> {
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "the entry is too large");
    if len > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(len as usize + 1);
    // The file may have grown since `len` was read. One extra byte is enough to notice.
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

fn encode_header(key: Key, container: &[u8]) -> Vec<u8> {
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(&MAGIC);
    header.extend_from_slice(&key.0);
    header.extend_from_slice(&(container.len() as u64).to_le_bytes());
    header.extend_from_slice(&Sha256::digest(container));
    header
}

fn decode(key: Key, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let (header, container) = bytes.split_at_checked(HEADER_LEN)?;
    if header != encode_header(key, container) || !is_signed_container(container) {
        return None;
    }
    bytes.drain(..HEADER_LEN);
    Some(bytes)
}

/// Whether `bytes` is a complete DXBC container, the format of both FXC and DXC output, with a
/// digest. The layout is a `DXBC` tag, a 16-byte digest, a version and the total size.
fn is_signed_container(bytes: &[u8]) -> bool {
    bytes.len() >= 32
        && bytes.starts_with(b"DXBC")
        && bytes[4..20] != [0; 16]
        && bytes[24..28] == (bytes.len() as u32).to_le_bytes()
}

enum FileKind {
    Entry,
    Temp,
}

/// Recognizes the names this cache gives its files.
fn classify(path: &Path) -> Option<FileKind> {
    let (key, rest) = path.file_name()?.to_str()?.split_once('.')?;
    if key.len() != 64 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    if rest == ENTRY_EXTENSION {
        return Some(FileKind::Entry);
    }
    // `<process id>-<timestamp>-<counter>.tmp`
    let (unique, extension) = rest.split_once('.')?;
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (extension == TEMP_EXTENSION
        && unique.split('-').count() == 3
        && unique.split('-').all(is_number))
    .then_some(FileKind::Temp)
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use super::*;

    const ARGUMENTS: [&[u8]; 5] = [b"-E", b"main", b"-T", b"vs_6_0", b"-Ges"];
    const SOURCE: &str = "float4 main() : SV_Position { return 0; }";
    const NO_VALIDATOR: Option<&[u8]> = None;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "wgpu-hal-disk-cache-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn open(&self) -> DiskCache {
            self.open_with("dxc", b"compiler", Limits::default())
        }

        fn open_with(&self, kind: &str, library: &[u8], limits: Limits) -> DiskCache {
            DiskCache::open(&self.0, kind, library, NO_VALIDATOR, limits).unwrap()
        }

        fn open_validated(&self, validator: Option<&[u8]>) -> DiskCache {
            DiskCache::open(
                &self.0,
                "dxc",
                &b"compiler"[..],
                validator,
                Limits::default(),
            )
            .unwrap()
        }

        fn file_names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn container(len: usize, fill: u8) -> Vec<u8> {
        assert!(len >= 32);
        let mut bytes = vec![fill; len];
        bytes[..4].copy_from_slice(b"DXBC");
        bytes[4..20].fill(0xAB);
        bytes[24..28].copy_from_slice(&(len as u32).to_le_bytes());
        bytes
    }

    fn set_age(path: &Path, age: Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn age(path: &Path) -> Duration {
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        modified.elapsed().unwrap_or_default()
    }

    #[test]
    fn stored_bytes_survive_reopening() {
        let dir = TestDir::new();
        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        assert_eq!(cache.get(key), None);

        let stored = container(4096, 7);
        cache.put(key, &stored);
        assert_eq!(cache.get(key), Some(stored.clone()));

        let reopened = dir.open();
        assert_eq!(reopened.key(&ARGUMENTS, SOURCE), key);
        assert_eq!(reopened.get(key), Some(stored));
    }

    #[test]
    fn every_compile_input_changes_the_key() {
        let dir = TestDir::new();
        let cache = dir.open();
        let limits = Limits::default();
        let with = |index: usize, value: &'static [u8]| {
            let mut arguments = ARGUMENTS;
            arguments[index] = value;
            cache.key(&arguments, SOURCE)
        };
        let keys = [
            cache.key(&ARGUMENTS, SOURCE),
            cache.key(&ARGUMENTS, "float4 main() : SV_Position { return 1; }"),
            with(1, b"other"),
            with(3, b"ps_6_0"),
            with(3, b"vs_6_1"),
            with(4, b"-Od"),
            cache.key(&ARGUMENTS[..4], SOURCE),
            // The same bytes split differently between arguments.
            cache.key(&[b"-Em", b"ain", b"-T", b"vs_6_0", b"-Ges"], SOURCE),
            dir.open_with("fxc", b"compiler", limits)
                .key(&ARGUMENTS, SOURCE),
            dir.open_with("dxc", b"compiles", limits)
                .key(&ARGUMENTS, SOURCE),
        ];
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[..i] {
                assert_ne!(a, b);
            }
        }

        cache.put(keys[0], &container(64, 1));
        assert!(keys[1..].iter().all(|&key| cache.get(key).is_none()));
    }

    #[test]
    fn changing_or_removing_the_validator_misses() {
        let dir = TestDir::new();
        let validators = [Some(&b"dxil 1"[..]), Some(b"dxil 2"), Some(b""), None];
        let caches = validators.map(|validator| dir.open_validated(validator));
        for (i, writer) in caches.iter().enumerate() {
            let key = writer.key(&ARGUMENTS, SOURCE);
            writer.put(key, &container(64, i as u8));
            for (j, reader) in caches.iter().enumerate() {
                let same = i == j;
                let reader_key = reader.key(&ARGUMENTS, SOURCE);
                assert_eq!(reader_key == key, same);
                assert_eq!(reader.get(reader_key).is_some(), same);
            }
            fs::remove_file(writer.entry_path(key)).unwrap();
        }
    }

    #[test]
    fn damaged_entries_miss_and_can_be_rewritten() {
        let dir = TestDir::new();
        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        let path = cache.entry_path(key);
        let stored = container(256, 3);
        cache.put(key, &stored);
        let valid = fs::read(&path).unwrap();

        let mut damaged: Vec<Vec<u8>> = [0, 1, HEADER_LEN - 1, HEADER_LEN, valid.len() - 1]
            .iter()
            .map(|&len| valid[..len].to_vec())
            .collect();
        // One flipped bit in the magic, version, key, length, checksum and payload.
        for offset in [0, 8, 12, 44, 52, HEADER_LEN, valid.len() - 1] {
            let mut bytes = valid.clone();
            bytes[offset] ^= 1;
            damaged.push(bytes);
        }
        damaged.push(vec![0; valid.len()]);
        damaged.push([&valid[..], b"x"].concat());

        for bytes in damaged {
            fs::write(&path, bytes).unwrap();
            assert_eq!(cache.get(key), None);
            assert!(!path.exists());
            cache.put(key, &stored);
            assert_eq!(cache.get(key), Some(stored.clone()));
        }
    }

    #[test]
    fn an_entry_under_another_key_misses() {
        let dir = TestDir::new();
        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        let other = cache.key(&ARGUMENTS, "");
        cache.put(key, &container(64, 1));
        fs::copy(cache.entry_path(key), cache.entry_path(other)).unwrap();
        assert_eq!(cache.get(other), None);
        assert!(cache.get(key).is_some());
    }

    #[test]
    fn unsigned_and_malformed_containers_are_not_stored() {
        let dir = TestDir::new();
        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        let mut unsigned = container(64, 1);
        unsigned[4..20].fill(0);
        let mut wrong_size = container(64, 1);
        wrong_size[24] += 1;
        for bytes in [&unsigned[..], &wrong_size, b"DXBC", b""] {
            cache.put(key, bytes);
        }
        assert!(dir.file_names().is_empty());
    }

    #[test]
    fn oversized_containers_are_not_stored() {
        let dir = TestDir::new();
        let limits = Limits {
            max_entries: 8,
            max_bytes: 1024,
        };
        let cache = dir.open_with("dxc", b"compiler", limits);
        cache.put(cache.key(&ARGUMENTS, "small"), &container(256, 1));
        cache.put(cache.key(&ARGUMENTS, "large"), &container(257, 1));
        assert_eq!(dir.file_names().len(), 1);
        assert!(cache.get(cache.key(&ARGUMENTS, "small")).is_some());
    }

    #[test]
    fn an_oversized_entry_misses_even_if_it_is_consistent() {
        let dir = TestDir::new();
        let limits = Limits {
            max_entries: 8,
            max_bytes: 1024,
        };
        let cache = dir.open_with("dxc", b"compiler", limits);
        let key = cache.key(&ARGUMENTS, SOURCE);
        let path = cache.entry_path(key);
        for (len, fits) in [(256, true), (257, false)] {
            let container = container(len, 1);
            let entry = [encode_header(key, &container), container].concat();
            assert!(decode(key, entry.clone()).is_some());
            fs::write(&path, entry).unwrap();
            assert_eq!(cache.get(key).is_some(), fits);
            assert_eq!(path.exists(), fits);
        }
    }

    #[test]
    fn a_file_that_grows_while_being_read_is_rejected() {
        assert_eq!(read_at_most(&[1; 8][..], 4, 8).unwrap(), [1; 8]);
        let error = read_at_most(&[1; 9][..], 4, 8).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_taken_temporary_path_is_left_alone() {
        let dir = TestDir::new();
        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        let taken = dir.0.join("taken.tmp");
        fs::write(&taken, b"data").unwrap();
        let error = cache
            .write_through(&taken, key, &container(64, 1))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&taken).unwrap(), b"data");
        assert!(!cache.entry_path(key).exists());
    }

    #[test]
    fn eviction_drops_the_least_recently_used_entries() {
        let dir = TestDir::new();
        let limits = Limits {
            max_entries: 8,
            max_bytes: 1 << 20,
        };
        let cache = dir.open_with("dxc", b"compiler", limits);
        let keys: Vec<_> = (0..9)
            .map(|i| cache.key(&ARGUMENTS, &format!("{i}")))
            .collect();
        for (i, &key) in keys[..8].iter().enumerate() {
            cache.put(key, &container(64, 1));
            let days = 20 - i as u32;
            set_age(&cache.entry_path(key), TOUCH_INTERVAL * days);
        }
        // Reading the oldest entry makes it recent.
        assert!(cache.get(keys[0]).is_some());
        assert!(age(&cache.entry_path(keys[0])) < TOUCH_INTERVAL);

        cache.put(keys[8], &container(64, 1));
        let kept: Vec<_> = (0..9)
            .filter(|&i| cache.entry_path(keys[i]).exists())
            .collect();
        assert_eq!(kept, [0, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn eviction_bounds_total_bytes_across_instances() {
        let dir = TestDir::new();
        let limits = Limits {
            max_entries: 1000,
            max_bytes: 8192,
        };
        for i in 0..40 {
            // A new instance knows nothing about the files its predecessors left.
            let cache = dir.open_with("dxc", b"compiler", limits);
            let key = cache.key(&ARGUMENTS, &format!("{i}"));
            cache.put(key, &container(1024, 1));
            assert!(cache.get(key).is_some());
            let total: u64 = fs::read_dir(&dir.0)
                .unwrap()
                .map(|file| file.unwrap().metadata().unwrap().len())
                .sum();
            assert!(total <= limits.max_bytes, "{total}");
        }
    }

    #[test]
    fn pruning_only_deletes_files_the_cache_named() {
        let dir = TestDir::new();
        let limits = Limits {
            max_entries: 0,
            max_bytes: 1 << 20,
        };
        let cache = dir.open_with("dxc", b"compiler", limits);
        let stem = cache.key(&ARGUMENTS, SOURCE).to_hex();
        let stale_temp = format!("{stem}.1-2-3.tmp");
        let live_temp = format!("{stem}.4-5-6.tmp");
        let mut expected = ["notes.tmp", "save.dxbc", "readme"]
            .map(String::from)
            .to_vec();
        // Names that only resemble the cache's temporary files.
        for rest in [
            "backup", "1", "1-2", "1-2-3-4", "1--3", "-2-3", "1-2-", "1-b-3", "1-2-3.4",
        ] {
            expected.push(format!("{stem}.{rest}.tmp"));
        }
        expected.push(format!("{}.1-2-3.tmp", "A".repeat(64)));
        for name in expected.iter().chain([&stale_temp, &live_temp]) {
            fs::write(dir.0.join(name), b"data").unwrap();
            if *name != live_temp {
                set_age(&dir.0.join(name), STALE_TEMP_AGE * 2);
            }
        }

        cache.put(cache.key(&ARGUMENTS, SOURCE), &container(64, 1));
        expected.push(live_temp);
        expected.sort();
        assert_eq!(dir.file_names(), expected);
    }

    #[test]
    fn concurrent_writers_never_expose_a_partial_entry() {
        let dir = TestDir::new();
        let caches = [Arc::new(dir.open()), Arc::new(dir.open())];
        let key = caches[0].key(&ARGUMENTS, SOURCE);
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let cache = caches[i % 2].clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        cache.put(key, &container(64 << 10, i as u8));
                        if let Ok(bytes) = cache.read(&cache.entry_path(key)) {
                            let stored = decode(key, bytes).expect("a partial entry was visible");
                            assert_eq!(stored, container(64 << 10, stored[40]));
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(caches[0].get(key).is_some());
        assert_eq!(dir.file_names().len(), 1);
    }

    #[test]
    fn an_unusable_directory_never_fails_a_caller() {
        let dir = TestDir::new();
        let limits = Limits::default();
        let open = |path: &Path| DiskCache::open(path, "dxc", &b""[..], NO_VALIDATOR, limits);
        assert!(open(Path::new("relative")).is_err());

        let cache = dir.open();
        let key = cache.key(&ARGUMENTS, SOURCE);
        fs::remove_dir_all(&dir.0).unwrap();
        cache.put(key, &container(64, 1));
        assert_eq!(cache.get(key), None);

        fs::write(&dir.0, b"a file").unwrap();
        assert!(open(&dir.0).is_err());
        cache.put(key, &container(64, 1));
        assert_eq!(cache.get(key), None);
        fs::remove_file(&dir.0).unwrap();
    }
}
