use alloc::{string::String, vec::Vec};
use core::ffi::CStr;
use std::{
    fs::File,
    path::{Path, PathBuf},
};

use super::disk_cache::{self, DiskCache};
use crate::auxil::dxgi::result::HResult;
use thiserror::Error;
use windows::{
    core::{Interface, PCSTR, PCWSTR},
    Win32::{
        Foundation::{FreeLibrary, HMODULE, MAX_PATH},
        Graphics::Direct3D::{Dxc, Fxc, ID3DBlob, D3D_SHADER_MACRO},
        System::LibraryLoader,
    },
};

pub(super) enum CompilerContainer {
    Fxc(CompilerFxc),
    DynamicDxc(CompilerDynamicDxc),
    #[cfg_attr(not(static_dxc), allow(unused))]
    StaticDxc(CompilerStaticDxc),
}

pub(super) struct CompilerFxc {
    fxc: FxcLib,
    disk_cache: Option<DiskCache>,
}

pub(super) struct CompilerDynamicDxc {
    max_shader_model: wgt::DxcShaderModel,
    compiler: Dxc::IDxcCompiler3,
    // Has to be held onto for the lifetime of the device otherwise shaders will fail to compile.
    // Only needed when using dynamic linking.
    dxc: DxcLib,
    disk_cache: Option<DiskCache>,
}

pub(super) struct CompilerStaticDxc {
    max_shader_model: wgt::DxcShaderModel,
    compiler: Dxc::IDxcCompiler3,
}

#[derive(Debug, Error)]
pub(super) enum GetContainerError {
    #[error(transparent)]
    Device(#[from] crate::DeviceError),
    #[error("Failed to load {0}: {1}")]
    FailedToLoad(&'static str, libloading::Error),
}

impl CompilerContainer {
    pub(super) fn new_fxc() -> Result<Self, GetContainerError> {
        FxcLib::new_dynamic().map(|fxc| {
            Self::Fxc(CompilerFxc {
                fxc,
                disk_cache: None,
            })
        })
    }

    pub(super) fn new_dynamic_dxc(dxc_path: PathBuf) -> Result<Self, GetContainerError> {
        let dxc = DxcLib::new_dynamic(dxc_path)
            .map_err(|e| GetContainerError::FailedToLoad("dxcompiler.dll", e))?;

        let compiler = dxc.create_instance::<Dxc::IDxcCompiler3>()?;

        let (mut major, mut minor) = (1, 0);
        // DXC 1.0 didn't support this. If the cast fails assume it is DXC 1.0.
        if let Ok(version_info) = compiler.cast::<Dxc::IDxcVersionInfo>() {
            unsafe {
                version_info.GetVersion(&mut major, &mut minor).unwrap();
            }
        }

        Ok(Self::DynamicDxc(CompilerDynamicDxc {
            max_shader_model: wgt::DxcShaderModel::from_dxc_version(major, minor),
            compiler,
            dxc,
            disk_cache: None,
        }))
    }

    /// Creates a [`CompilerContainer`] that delegates to the statically-linked version of DXC.
    pub(super) fn new_static_dxc() -> Result<CompilerContainer, crate::DeviceError> {
        #[cfg(static_dxc)]
        {
            unsafe {
                let compiler = dxc_create_instance::<Dxc::IDxcCompiler3>(|clsid, iid, ppv| {
                    windows_core::HRESULT(mach_dxcompiler_rs::DxcCreateInstance(
                        clsid.cast(),
                        iid.cast(),
                        ppv,
                    ))
                })?;

                Ok(CompilerContainer::StaticDxc(CompilerStaticDxc {
                    max_shader_model: wgt::DxcShaderModel::V6_7,
                    compiler,
                }))
            }
        }
        #[cfg(not(static_dxc))]
        {
            panic!("Attempted to create a static DXC shader compiler, but the static-dxc feature was not enabled")
        }
    }

    /// Keeps compiled shaders in `dir` across runs. On failure, logs and stays disabled.
    ///
    /// Static DXC has no library file to identify it by, so it is never cached.
    pub(super) fn enable_disk_cache(&mut self, dir: &Path) {
        let (kind, libraries, disk_cache) = match self {
            Self::Fxc(CompilerFxc { fxc, disk_cache }) => (
                "fxc",
                LoadedLibrary::containing(fxc.d3dcompile_fn as *const _)
                    .map(|library| (library, None)),
                disk_cache,
            ),
            Self::DynamicDxc(CompilerDynamicDxc {
                dxc, disk_cache, ..
            }) => ("dxc", dxc.libraries(), disk_cache),
            Self::StaticDxc(..) => {
                log::warn!("The DX12 shader disk cache does not support static DXC");
                return;
            }
        };
        let opened = libraries.and_then(|(library, validator)| {
            let validator = validator.as_ref().map(LoadedLibrary::open).transpose()?;
            let limits = disk_cache::Limits::default();
            DiskCache::open(dir, kind, library.open()?, validator, limits)
        });
        match opened {
            Ok(cache) => *disk_cache = Some(cache),
            Err(e) => log::warn!("Not caching DX12 shaders in '{}': {e}", dir.display()),
        }
    }

    pub(super) fn max_shader_model(&self) -> Option<wgt::DxcShaderModel> {
        match self {
            CompilerContainer::Fxc(..) => None,
            CompilerContainer::DynamicDxc(CompilerDynamicDxc {
                max_shader_model, ..
            })
            | CompilerContainer::StaticDxc(CompilerStaticDxc {
                max_shader_model, ..
            }) => Some(max_shader_model.clone()),
        }
    }

    pub(super) fn compile(
        &self,
        device: &super::Device,
        source: &str,
        source_name: Option<&CStr>,
        raw_ep: &str,
        stage_bit: wgt::ShaderStages,
        full_stage: &str,
    ) -> Result<super::CompiledShader, crate::PipelineError> {
        match self {
            CompilerContainer::Fxc(CompilerFxc { fxc, disk_cache }) => compile_fxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                fxc,
                disk_cache.as_ref(),
            ),
            CompilerContainer::DynamicDxc(CompilerDynamicDxc {
                compiler,
                disk_cache,
                ..
            }) => compile_dxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                compiler,
                disk_cache.as_ref(),
            ),
            CompilerContainer::StaticDxc(CompilerStaticDxc { compiler, .. }) => compile_dxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                compiler,
                None,
            ),
        }
    }
}

/// A library loaded in this process. It stays loaded while this exists.
#[derive(Debug)]
struct LoadedLibrary(HMODULE);

impl LoadedLibrary {
    /// Finds the library whose image contains `address`.
    fn containing(address: *const core::ffi::c_void) -> std::io::Result<Self> {
        let mut module = HMODULE::default();
        // Takes a reference to the module, which `drop` releases.
        unsafe {
            LibraryLoader::GetModuleHandleExW(
                LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                PCWSTR(address.cast()),
                &mut module,
            )?;
        }
        Ok(Self(module))
    }

    /// Opens the file the library was loaded from.
    fn open(&self) -> std::io::Result<File> {
        use std::os::windows::ffi::OsStringExt as _;

        let mut path = vec![0; MAX_PATH as usize];
        loop {
            let len =
                unsafe { LibraryLoader::GetModuleFileNameW(Some(self.0), &mut path) } as usize;
            if len == 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A full buffer means the path was truncated.
            if len < path.len() {
                return File::open(std::ffi::OsString::from_wide(&path[..len]));
            }
            path.resize(path.len() * 2, 0);
        }
    }
}

impl Drop for LoadedLibrary {
    fn drop(&mut self) {
        if let Err(e) = unsafe { FreeLibrary(self.0) } {
            log::warn!("Failed to release a library handle: {e}");
        }
    }
}

/// Returns the library that implements `validator`, or `None` if that is `compiler` itself.
fn external_validator(
    validator: &Dxc::IDxcValidator,
    compiler: &LoadedLibrary,
) -> std::io::Result<Option<LoadedLibrary>> {
    // A COM object starts with a pointer to its vtable, which is in the implementing library.
    let vtable = unsafe { *validator.as_raw().cast::<*const core::ffi::c_void>() };
    let library = LoadedLibrary::containing(vtable)?;
    Ok((library.0 != compiler.0).then_some(library))
}

/// Copies compiler output into the disk cache. Empty output is ignored.
///
/// # Safety
///
/// `ptr` must be null or valid for reads of `len` bytes.
unsafe fn store_shader(
    cache: &DiskCache,
    key: disk_cache::Key,
    ptr: *const core::ffi::c_void,
    len: usize,
) {
    if !ptr.is_null() && len != 0 {
        cache.put(key, unsafe { core::slice::from_raw_parts(ptr.cast(), len) });
    }
}

type D3DCompileFn = unsafe extern "system" fn(
    psrcdata: *const core::ffi::c_void,
    srcdatasize: usize,
    psourcename: PCSTR,
    pdefines: *const D3D_SHADER_MACRO,
    pinclude: *mut core::ffi::c_void,
    pentrypoint: PCSTR,
    ptarget: PCSTR,
    flags1: u32,
    flags2: u32,
    ppcode: *mut *mut core::ffi::c_void,
    pperrormsgs: *mut *mut core::ffi::c_void,
) -> windows_core::HRESULT;

#[derive(Debug)]
struct FxcLib {
    // `d3dcompile_fn` points into `_lib`, so `_lib` must be held for as long
    // as we want to keep compiling shaders with FXC.
    _lib: crate::dx12::DynLib,
    d3dcompile_fn: D3DCompileFn,
}

impl FxcLib {
    const PATH: &str = "d3dcompiler_47.dll";

    fn new_dynamic() -> Result<Self, GetContainerError> {
        unsafe {
            let lib = crate::dx12::DynLib::new(Self::PATH)
                .map_err(|e| GetContainerError::FailedToLoad(FxcLib::PATH, e))?;
            let d3dcompile_fn: D3DCompileFn = *lib.get::<D3DCompileFn>(c"D3DCompile".to_bytes())?;

            Ok(Self {
                _lib: lib,
                d3dcompile_fn,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile(
        &self,
        source: &str,
        source_name: Option<&CStr>,
        raw_ep: &str,
        full_stage: &str,
        compile_flags: u32,
        shader_data: &mut Option<ID3DBlob>,
        error: &mut Option<ID3DBlob>,
    ) -> Result<windows_core::Result<()>, crate::DeviceError> {
        unsafe {
            let raw_ep = alloc::ffi::CString::new(raw_ep).unwrap();
            let full_stage = alloc::ffi::CString::new(full_stage).unwrap();

            // If no name has been set, D3DCompile wants the null pointer.
            let source_name = source_name
                .map(|cstr| cstr.as_ptr().cast())
                .unwrap_or(core::ptr::null());

            let shader_data: *mut Option<ID3DBlob> = shader_data;
            let error: *mut Option<ID3DBlob> = error;

            {
                profiling::scope!("Fxc::D3DCompile");
                Ok((self.d3dcompile_fn)(
                    source.as_ptr().cast(),
                    source.len(),
                    PCSTR(source_name),
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    PCSTR(raw_ep.as_ptr().cast()),
                    PCSTR(full_stage.as_ptr().cast()),
                    compile_flags,
                    0,
                    shader_data.cast(),
                    error.cast(),
                )
                .ok())
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn compile_fxc(
    device: &super::Device,
    source: &str,
    source_name: Option<&CStr>,
    raw_ep: &str,
    stage_bit: wgt::ShaderStages,
    full_stage: &str,
    fxc: &FxcLib,
    disk_cache: Option<&DiskCache>,
) -> Result<super::CompiledShader, crate::PipelineError> {
    profiling::scope!("compile_fxc");
    let mut compile_flags = Fxc::D3DCOMPILE_ENABLE_STRICTNESS;
    if device
        .shared
        .private_caps
        .instance_flags
        .contains(wgt::InstanceFlags::DEBUG)
    {
        compile_flags |= Fxc::D3DCOMPILE_DEBUG | Fxc::D3DCOMPILE_SKIP_OPTIMIZATION;
    }

    let cache_slot = disk_cache.map(|cache| {
        let flags = compile_flags.to_le_bytes();
        let mut arguments = vec![raw_ep.as_bytes(), full_stage.as_bytes(), &flags];
        arguments.extend(source_name.map(CStr::to_bytes));
        (cache, cache.key(&arguments, source))
    });
    if let Some(shader) = cache_slot.and_then(|(cache, key)| cache.get(key)) {
        return Ok(super::CompiledShader::Precompiled(shader));
    }

    let mut shader_data = None;
    let mut error = None;
    let hr = fxc.compile(
        source,
        source_name,
        raw_ep,
        full_stage,
        compile_flags,
        &mut shader_data,
        &mut error,
    )?;

    match hr {
        Ok(()) => {
            let shader_data = shader_data.unwrap();
            if let Some((cache, key)) = cache_slot {
                unsafe {
                    store_shader(
                        cache,
                        key,
                        shader_data.GetBufferPointer(),
                        shader_data.GetBufferSize(),
                    )
                };
            }
            Ok(super::CompiledShader::Fxc(shader_data))
        }
        Err(e) => {
            let mut full_msg = format!("FXC D3DCompile error ({e})");
            if let Some(error) = error {
                use core::fmt::Write as _;
                let message = unsafe {
                    core::slice::from_raw_parts(
                        error.GetBufferPointer().cast(),
                        error.GetBufferSize(),
                    )
                };
                let _ = write!(full_msg, ": {}", String::from_utf8_lossy(message));
            }
            Err(crate::PipelineError::Linkage(stage_bit, full_msg))
        }
    }
}

trait DxcObj: Interface {
    const CLSID: windows::core::GUID;
}
impl DxcObj for Dxc::IDxcCompiler3 {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcCompiler;
}
impl DxcObj for Dxc::IDxcUtils {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcUtils;
}
impl DxcObj for Dxc::IDxcValidator {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcValidator;
}

type DxcCreateInstanceFn = unsafe extern "system" fn(
    rclsid: *const windows_core::GUID,
    riid: *const windows_core::GUID,
    ppv: *mut *mut core::ffi::c_void,
) -> windows_core::HRESULT;

#[derive(Debug)]
struct DxcLib {
    lib: crate::dx12::DynLib,
}

impl DxcLib {
    fn new_dynamic(lib_path: PathBuf) -> Result<Self, libloading::Error> {
        unsafe { crate::dx12::DynLib::new(lib_path).map(|lib| Self { lib }) }
    }

    fn create_instance_fn(
        &self,
    ) -> Result<libloading::Symbol<'_, DxcCreateInstanceFn>, crate::DeviceError> {
        unsafe { self.lib.get(c"DxcCreateInstance".to_bytes()) }
    }

    pub fn create_instance<T: DxcObj>(&self) -> Result<T, crate::DeviceError> {
        let func = self.create_instance_fn()?;
        unsafe { dxc_create_instance::<T>(|clsid, iid, ppv| func(clsid, iid, ppv)) }
    }

    /// Returns the library DXC was loaded from and the one it validates with, if separate.
    ///
    /// DXC before 1.8.2505 uses `dxil.dll` only if it finds it while loading, so ask DXC for its
    /// validator: a `dxil.dll` in the process may be unrelated.
    fn libraries(&self) -> std::io::Result<(LoadedLibrary, Option<LoadedLibrary>)> {
        let func = self.create_instance_fn().map_err(std::io::Error::other)?;
        let library = LoadedLibrary::containing(*func as *const _)?;
        let validator = self
            .create_instance::<Dxc::IDxcValidator>()
            .map_err(std::io::Error::other)?;
        let validator = external_validator(&validator, &library)?;
        Ok((library, validator))
    }
}

/// Invokes the provided library function to create a DXC object.
unsafe fn dxc_create_instance<T: DxcObj>(
    f: impl Fn(
        *const windows_core::GUID,
        *const windows_core::GUID,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
) -> Result<T, crate::DeviceError> {
    let mut result__ = None;
    f(&T::CLSID, &T::IID, <*mut _>::cast(&mut result__))
        .ok()
        .into_device_result("DxcCreateInstance")?;
    result__.ok_or(crate::DeviceError::Unexpected)
}

/// Owned PCWSTR
#[allow(clippy::upper_case_acronyms)]
struct OPCWSTR {
    inner: Vec<u16>,
}

impl OPCWSTR {
    fn new(s: &str) -> Self {
        let mut inner: Vec<_> = s.encode_utf16().collect();
        inner.push(0);
        Self { inner }
    }

    fn ptr(&self) -> PCWSTR {
        PCWSTR(self.inner.as_ptr())
    }
}

fn get_output<T: Interface>(
    res: &Dxc::IDxcResult,
    kind: Dxc::DXC_OUT_KIND,
) -> Result<T, crate::DeviceError> {
    let mut result__: Option<T> = None;
    unsafe { res.GetOutput::<T>(kind, &mut None, <*mut _>::cast(&mut result__)) }
        .into_device_result("GetOutput")?;
    result__.ok_or(crate::DeviceError::Unexpected)
}

fn as_err_str(blob: &Dxc::IDxcBlobUtf8) -> Result<&str, crate::DeviceError> {
    let ptr = unsafe { blob.GetStringPointer() };
    let len = unsafe { blob.GetStringLength() };
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(ptr.0, len) })
        .map_err(|_| crate::DeviceError::Unexpected)
}

#[expect(clippy::too_many_arguments)]
fn compile_dxc(
    device: &crate::dx12::Device,
    source: &str,
    source_name: Option<&CStr>,
    raw_ep: &str,
    stage_bit: wgt::ShaderStages,
    full_stage: &str,
    compiler: &Dxc::IDxcCompiler3,
    disk_cache: Option<&DiskCache>,
) -> Result<crate::dx12::CompiledShader, crate::PipelineError> {
    profiling::scope!("compile_dxc");

    let source_name = source_name.and_then(|cstr| cstr.to_str().ok());

    let source_name = source_name.map(OPCWSTR::new);
    let raw_ep = OPCWSTR::new(raw_ep);
    let full_stage = OPCWSTR::new(full_stage);

    let mut compile_args = arrayvec::ArrayVec::<PCWSTR, 13>::new_const();

    if let Some(source_name) = source_name.as_ref() {
        compile_args.push(source_name.ptr())
    }

    compile_args.extend([
        windows::core::w!("-E"),
        raw_ep.ptr(),
        windows::core::w!("-T"),
        full_stage.ptr(),
        windows::core::w!("-HV"),
        windows::core::w!("2018"), // Use HLSL 2018, Naga doesn't supported 2021 yet.
        windows::core::w!("-no-warnings"),
        Dxc::DXC_ARG_ENABLE_STRICTNESS,
    ]);

    if device
        .shared
        .private_caps
        .instance_flags
        .contains(wgt::InstanceFlags::DEBUG)
        && !device
            .shared
            .private_caps
            .workarounds
            .avoid_shader_debug_info
    {
        compile_args.push(Dxc::DXC_ARG_DEBUG);
        compile_args.push(Dxc::DXC_ARG_SKIP_OPTIMIZATIONS);
    }

    if device
        .features
        .intersects(wgt::Features::SHADER_F16 | wgt::Features::SHADER_I16)
    {
        compile_args.push(windows::core::w!("-enable-16bit-types"));
    }

    let cache_slot = disk_cache.map(|cache| {
        let arguments: Vec<&[u8]> = compile_args
            .iter()
            .map(|argument| bytemuck::cast_slice(unsafe { argument.as_wide() }))
            .collect();
        (cache, cache.key(&arguments, source))
    });
    if let Some(shader) = cache_slot.and_then(|(cache, key)| cache.get(key)) {
        return Ok(crate::dx12::CompiledShader::Precompiled(shader));
    }

    let buffer = Dxc::DxcBuffer {
        Ptr: source.as_ptr().cast(),
        Size: source.len(),
        Encoding: Dxc::DXC_CP_UTF8.0,
    };

    let compile_res: Dxc::IDxcResult =
        unsafe { compiler.Compile(&buffer, Some(&compile_args), None) }
            .into_device_result("Compile")?;

    drop(compile_args);
    drop(source_name);
    drop(raw_ep);
    drop(full_stage);

    let err_blob = get_output::<Dxc::IDxcBlobUtf8>(&compile_res, Dxc::DXC_OUT_ERRORS)?;

    let len = unsafe { err_blob.GetStringLength() };
    if len != 0 {
        let err = as_err_str(&err_blob)?;
        return Err(crate::PipelineError::Linkage(
            stage_bit,
            format!("DXC compile error: {err}"),
        ));
    }

    let blob = get_output::<Dxc::IDxcBlob>(&compile_res, Dxc::DXC_OUT_OBJECT)?;

    if let Some((cache, key)) = cache_slot {
        unsafe { store_shader(cache, key, blob.GetBufferPointer(), blob.GetBufferSize()) };
    }

    Ok(crate::dx12::CompiledShader::Dxc(blob))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copies a system library to `path` and loads it.
    fn load_copy(path: &Path) -> crate::dx12::DynLib {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(system.join("version.dll"), path).unwrap();
        unsafe { crate::dx12::DynLib::new(path) }.unwrap()
    }

    fn address_in(library: &crate::dx12::DynLib) -> *const core::ffi::c_void {
        type Function = unsafe extern "system" fn();
        *unsafe { library.get::<Function>(b"GetFileVersionInfoW") }.unwrap() as *const _
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wgpu-hal-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn library_stays_loaded_until_released() {
        let dir = test_dir("pin");
        let library = load_copy(&dir.join("wgpu-hal-pinned.dll"));
        let is_loaded = || {
            let name = windows::core::w!("wgpu-hal-pinned.dll");
            unsafe { LibraryLoader::GetModuleHandleW(name) }.is_ok()
        };

        let pinned = LoadedLibrary::containing(address_in(&library)).unwrap();
        drop(library);
        assert!(is_loaded());
        assert!(pinned.open().is_ok());
        drop(pinned);
        assert!(!is_loaded());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validator_is_external_only_outside_the_compiler() {
        let dir = test_dir("validator");
        let library = load_copy(&dir.join("validator.dll"));
        // Only the vtable's address is read, so any address in the library will do.
        let mut vtable = address_in(&library);
        let object = (&raw mut vtable).cast();
        let validator = unsafe { Dxc::IDxcValidator::from_raw_borrowed(&object) }.unwrap();

        let own = LoadedLibrary::containing(address_in(&library)).unwrap();
        assert!(external_validator(validator, &own).unwrap().is_none());
        let other = LoadedLibrary::containing(load_copy as *const _).unwrap();
        let external = external_validator(validator, &other).unwrap().unwrap();
        assert_eq!(external.0, own.0);

        drop((own, external, library));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validator_outside_any_library_is_an_error() {
        let on_stack = 0u8;
        let mut vtable: *const core::ffi::c_void = (&raw const on_stack).cast();
        let object = (&raw mut vtable).cast();
        let validator = unsafe { Dxc::IDxcValidator::from_raw_borrowed(&object) }.unwrap();
        let compiler = LoadedLibrary::containing(load_copy as *const _).unwrap();
        assert!(external_validator(validator, &compiler).is_err());
    }

    /// DXC picks its validator while loading, so a `dxil.dll` loaded later must not join the key.
    #[test]
    fn dxil_loaded_after_dxc_does_not_change_the_key() {
        let Ok(mut dxc) = CompilerContainer::new_dynamic_dxc("dxcompiler.dll".into()) else {
            std::eprintln!("skipped: dxcompiler.dll is not on the library search path");
            return;
        };
        let dir = test_dir("dxil");
        let mut key = || {
            dxc.enable_disk_cache(&dir);
            let CompilerContainer::DynamicDxc(dxc) = &dxc else {
                unreachable!()
            };
            dxc.disk_cache.as_ref().unwrap().key(&[], "")
        };

        let before = key();
        let library = load_copy(&dir.join("dxil.dll"));
        let after = key();

        drop(library);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(before, after);
    }
}
