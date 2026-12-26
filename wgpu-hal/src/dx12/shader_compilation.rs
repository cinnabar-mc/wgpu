use alloc::{string::String, vec::Vec};
use core::ffi::CStr;
use std::{
    io,
    path::{Path, PathBuf},
};

use super::disk_cache::{self, DiskCache};
use crate::auxil::dxgi::result::HResult;
use crate::auxil::dyn_lib::DynLib;
use thiserror::Error;
use windows::{
    core::{Interface, PCSTR, PCWSTR},
    Win32::{
        Foundation::{FreeLibrary, HMODULE, MAX_PATH},
        Graphics::Direct3D::{Dxc, Fxc, ID3DBlob, D3D_SHADER_MACRO},
        System::{Diagnostics::Debug::ReadProcessMemory, LibraryLoader, Threading},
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
            let library = library.read()?;
            let validator = validator.as_ref().map(LoadedLibrary::read).transpose()?;
            let limits = disk_cache::Limits::default();
            DiskCache::open(dir, kind, &library[..], validator.as_deref(), limits)
        });
        match opened {
            Ok(cache) => *disk_cache = Some(cache),
            Err(e) => log::warn!("Not caching DX12 shaders in '{}': {e}", dir.display()),
        }
    }

    pub(super) fn max_shader_model(&self) -> Option<wgt::DxcShaderModel> {
        match *self {
            CompilerContainer::Fxc(..) => None,
            CompilerContainer::DynamicDxc(CompilerDynamicDxc {
                max_shader_model, ..
            })
            | CompilerContainer::StaticDxc(CompilerStaticDxc {
                max_shader_model, ..
            }) => Some(max_shader_model),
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
    fn containing(address: *const core::ffi::c_void) -> io::Result<Self> {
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

    /// Reads the file the library was loaded from.
    ///
    /// Fails if another file has taken its path: a loaded library can be renamed and replaced.
    fn read(&self) -> io::Result<Vec<u8>> {
        let path = self.path()?;
        // Read once, so the bytes checked are the bytes returned.
        let file = std::fs::read(&path)?;
        if matches_image(&file, |offset, len| self.read_memory(offset, len)) != Some(true) {
            return Err(io::Error::other(format!(
                "'{}' is not the library that was loaded from there",
                path.display()
            )));
        }
        Ok(file)
    }

    /// Returns the path the library was loaded from, even if the file has moved since.
    fn path(&self) -> io::Result<PathBuf> {
        use std::os::windows::ffi::OsStringExt as _;

        let mut path = vec![0; MAX_PATH as usize];
        loop {
            let len =
                unsafe { LibraryLoader::GetModuleFileNameW(Some(self.0), &mut path) } as usize;
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            // A full buffer means the path was truncated.
            if len < path.len() {
                return Ok(std::ffi::OsString::from_wide(&path[..len]).into());
            }
            path.resize(path.len() * 2, 0);
        }
    }

    /// Copies `len` bytes at `offset` in the loaded image, or returns `None` if any is unreadable.
    fn read_memory(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; len];
        // Unlike a dereference, this fails instead of faulting on an unmapped address.
        unsafe {
            ReadProcessMemory(
                Threading::GetCurrentProcess(),
                self.0 .0.wrapping_byte_add(offset),
                bytes.as_mut_ptr().cast(),
                len,
                None,
            )
        }
        .ok()?;
        Some(bytes)
    }
}

impl Drop for LoadedLibrary {
    fn drop(&mut self) {
        if let Err(e) = unsafe { FreeLibrary(self.0) } {
            log::warn!("Failed to release a library handle: {e}");
        }
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<usize> {
    let field = bytes.get(offset..)?.first_chunk()?;
    Some(u16::from_le_bytes(*field).into())
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<usize> {
    let field = bytes.get(offset..)?.first_chunk()?;
    Some(u32::from_le_bytes(*field) as usize)
}

/// Whether the PE file `file` is the build that was loaded. `None` if it is malformed.
///
/// `read_image` copies a range of the loaded image. Compares all headers, which hold the timestamp,
/// checksum and section table, and the debug records, which hold the CodeView GUID. Code and data
/// are not compared, because the loader modifies them.
fn matches_image(
    file: &[u8],
    read_image: impl Fn(usize, usize) -> Option<Vec<u8>>,
) -> Option<bool> {
    const DEBUG_DIRECTORY: usize = 6;

    let nt_headers = u32_at(file, 0x3c)?;
    if !file.starts_with(b"MZ") || !file.get(nt_headers..)?.starts_with(b"PE\0\0") {
        return None;
    }
    let optional_header = nt_headers + 24;
    let (image_base, directories) = match u16_at(file, optional_header)? {
        0x10b => (optional_header + 28..optional_header + 32, 96),
        0x20b => (optional_header + 24..optional_header + 32, 112),
        _ => return None,
    };
    let directories = optional_header + directories;

    let mut headers = file.get(..u32_at(file, optional_header + 60)?)?.to_vec();
    let mut loaded_headers = read_image(0, headers.len())?;
    // The loader stores the address it chose here.
    headers.get_mut(image_base.clone())?.fill(0);
    loaded_headers.get_mut(image_base)?.fill(0);
    if headers != loaded_headers {
        return Some(false);
    }

    let section_count = u16_at(&headers, nt_headers + 6)?;
    let sections = optional_header + u16_at(&headers, nt_headers + 20)?;
    let sections = headers.get(sections..sections + section_count * 40)?;

    let debug_directory = directories + DEBUG_DIRECTORY * 8;
    let address = u32_at(&headers, debug_directory)?;
    let len = u32_at(&headers, debug_directory + 4)?;
    if u32_at(&headers, directories - 4)? <= DEBUG_DIRECTORY || len == 0 {
        return Some(true);
    }
    let offset = sections.chunks_exact(40).find_map(|section| {
        let offset = address.checked_sub(u32_at(section, 12)?)?;
        (offset < u32_at(section, 16)?).then_some(u32_at(section, 20)?.checked_add(offset)?)
    })?;
    let file_range = |offset: usize, len| file.get(offset..offset.checked_add(len)?);
    let records = file_range(offset, len)?;
    if records != read_image(address, len)? {
        return Some(false);
    }
    for record in records.chunks_exact(28) {
        let len = u32_at(record, 16)?;
        let address = u32_at(record, 20)?;
        let offset = u32_at(record, 24)?;
        // Records without an address are not loaded.
        if address != 0 && file_range(offset, len)? != read_image(address, len)? {
            return Some(false);
        }
    }
    Some(true)
}

/// Returns the library whose image contains `address`, or `None` if that is `compiler`.
fn library_outside(
    compiler: &LoadedLibrary,
    address: *const core::ffi::c_void,
) -> io::Result<Option<LoadedLibrary>> {
    let library = LoadedLibrary::containing(address)?;
    Ok((library.0 != compiler.0).then_some(library))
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
    _lib: DynLib,
    d3dcompile_fn: D3DCompileFn,
}

impl FxcLib {
    const PATH: &str = "d3dcompiler_47.dll";

    fn new_dynamic() -> Result<Self, GetContainerError> {
        unsafe {
            let lib = DynLib::new(Self::PATH)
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
        return Ok(shader.as_slice().into());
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
            let shader_data = super::D3DBlob(shader_data.unwrap());
            let bytecode = unsafe { shader_data.as_slice() };
            if let Some((cache, key)) = cache_slot {
                cache.put(key, bytecode);
            }
            Ok(bytecode.into())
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
    lib: DynLib,
}

impl DxcLib {
    fn new_dynamic(lib_path: PathBuf) -> Result<Self, libloading::Error> {
        unsafe { DynLib::new(lib_path).map(|lib| Self { lib }) }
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
    fn libraries(&self) -> io::Result<(LoadedLibrary, Option<LoadedLibrary>)> {
        let func = self.create_instance_fn().map_err(io::Error::other)?;
        let library = LoadedLibrary::containing(*func as *const _)?;
        let validator = self
            .create_instance::<Dxc::IDxcValidator>()
            .map_err(io::Error::other)?;
        // A COM object starts with a pointer to its vtable, which is in the implementing library.
        let vtable = unsafe { *validator.as_raw().cast::<*const core::ffi::c_void>() };
        let validator = library_outside(&library, vtable)?;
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

    let source_name = source_name
        .and_then(|cstr| cstr.to_str().ok())
        .and_then(sanitize_source_name);
    let source_name = source_name.as_deref().map(OPCWSTR::new);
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
        return Ok(shader.as_slice().into());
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

    let bytecode = unsafe {
        core::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    if let Some((cache, key)) = cache_slot {
        cache.put(key, bytecode);
    }
    Ok(bytecode.into())
}

/// Prepare a shader module label for use as DXC's input file name.
///
/// `compile_dxc` passes this as the first positional argument, which DXC reads
/// as the input file's path. Characters that it would misread there are mapped
/// to `-`: control characters and exotic whitespace, path separators, and
/// colons, which DXC takes for a drive designator when the name has no
/// separator.
///
/// The result is anchored to the current directory, so that a label starting
/// with `-` cannot be parsed as a command-line flag. An empty label would leave
/// a bare `./`, which would error since it is a directory, so we drop those.
fn sanitize_source_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }

    let name: String = name
        .chars()
        .map(|c| {
            let unsafe_char = c.is_control()
                || std::path::is_separator(c)
                || c == ':'
                || (c.is_whitespace() && c != ' ');
            if unsafe_char {
                '-'
            } else {
                c
            }
        })
        .collect();

    Some(format!("./{name}"))
}

#[cfg(test)]
mod tests {
    use super::sanitize_source_name;

    #[test]
    fn sanitize_source_name_anchors_to_current_dir() {
        assert_eq!(sanitize_source_name("shader").as_deref(), Some("./shader"));
        assert_eq!(
            sanitize_source_name("shader with spaces").as_deref(),
            Some("./shader with spaces")
        );
    }

    #[test]
    fn sanitize_source_name_replaces_path_syntax() {
        assert_eq!(
            sanitize_source_name("Renderer::shader").as_deref(),
            Some("./Renderer--shader")
        );
        assert_eq!(
            sanitize_source_name("renderer/shader").as_deref(),
            Some("./renderer-shader")
        );
        assert_eq!(
            sanitize_source_name("renderer\\shader").as_deref(),
            Some("./renderer-shader")
        );
        assert_eq!(
            sanitize_source_name("C:/shader").as_deref(),
            Some("./C--shader")
        );
    }

    #[test]
    fn sanitize_source_name_defuses_command_line_flags() {
        assert_eq!(sanitize_source_name("-foo").as_deref(), Some("./-foo"));
        assert_eq!(sanitize_source_name("/foo").as_deref(), Some("./-foo"));
    }

    #[test]
    fn sanitize_source_name_replaces_control_chars() {
        assert_eq!(
            sanitize_source_name("shader\twith\ttabs").as_deref(),
            Some("./shader-with-tabs")
        );
        assert_eq!(sanitize_source_name("a\nb").as_deref(), Some("./a-b"));
        assert_eq!(sanitize_source_name("a\u{7}b").as_deref(), Some("./a-b"));
    }

    #[test]
    fn sanitize_source_name_drops_empty() {
        assert_eq!(sanitize_source_name(""), None);
    }
}

#[cfg(test)]
mod disk_cache_tests {
    use super::*;

    fn system_library(name: &str) -> PathBuf {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        system.join(name)
    }

    /// Copies a system library to `path` and loads it.
    fn load_copy(path: &Path) -> DynLib {
        std::fs::copy(system_library("version.dll"), path).unwrap();
        unsafe { DynLib::new(path) }.unwrap()
    }

    fn address_in(library: &DynLib) -> *const core::ffi::c_void {
        *unsafe { library.get(b"GetFileVersionInfoW") }.unwrap()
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
        pinned.read().unwrap();
        drop(pinned);
        assert!(!is_loaded());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The path still names a valid library, but not the one this process runs.
    #[test]
    fn library_replaced_after_loading_is_rejected() {
        let dir = test_dir("replaced");
        let path = dir.join("wgpu-hal-replaced.dll");
        let library = load_copy(&path);
        let loaded = LoadedLibrary::containing(address_in(&library)).unwrap();
        let original = loaded.read().unwrap();

        let moved = dir.join("moved.dll");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::copy(system_library("winmm.dll"), &path).unwrap();
        assert_eq!(loaded.path().unwrap(), path);
        assert!(loaded.read().is_err());

        // The same library, built at another time.
        let mut rebuilt = original.clone();
        let timestamp = u32_at(&rebuilt, 0x3c).unwrap() + 8;
        rebuilt[timestamp] ^= 1;
        std::fs::write(&path, rebuilt).unwrap();
        assert!(loaded.read().is_err());

        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&moved, &path).unwrap();
        assert!(loaded.read().unwrap() == original);

        drop((loaded, library));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Returns a PE32+ file with one section, which holds a CodeView record at `CODE_VIEW`.
    fn pe_file() -> Vec<u8> {
        let mut file = vec![0; 0x400];
        let mut put = |offset: usize, bytes: &[u8]| {
            file[offset..offset + bytes.len()].copy_from_slice(bytes);
        };
        put(0, b"MZ");
        put(0x3c, &0x40u32.to_le_bytes());
        put(0x40, b"PE\0\0");
        put(0x46, &1u16.to_le_bytes()); // Section count.
        put(0x54, &240u16.to_le_bytes()); // Optional header size.
        put(0x58, &0x20bu16.to_le_bytes());
        put(0x94, &0x200u32.to_le_bytes()); // Size of headers.
        put(0xc4, &16u32.to_le_bytes()); // Directory count.
        put(0xf8, &0x1000u32.to_le_bytes()); // Debug directory.
        put(0xfc, &28u32.to_le_bytes());
        for (offset, value) in [(12, 0x1000u32), (16, 0x200), (20, 0x200)] {
            put(0x148 + offset, &value.to_le_bytes());
        }
        for (offset, value) in [(12, 2u32), (16, 24), (20, 0x1040), (24, 0x240)] {
            put(0x200 + offset, &value.to_le_bytes());
        }
        put(CODE_VIEW, b"RSDS");
        file
    }
    const CODE_VIEW: usize = 0x240;

    #[test]
    fn only_the_loaded_build_matches_its_image() {
        let loaded = pe_file();
        let read_image = |offset: usize, len: usize| {
            let start = if offset < 0x1000 {
                offset
            } else {
                offset - 0xe00
            };
            loaded.get(start..start + len).map(<[u8]>::to_vec)
        };
        let changed = |offset: usize| {
            let mut file = loaded.clone();
            file[offset] ^= 1;
            matches_image(&file, read_image)
        };

        assert_eq!(matches_image(&loaded, read_image), Some(true));
        assert_eq!(changed(0x70), Some(true), "image base");
        assert_eq!(changed(0x48), Some(false), "timestamp");
        assert_eq!(changed(0x98), Some(false), "checksum");
        assert_eq!(changed(0x148), Some(false), "section table");
        assert_eq!(changed(0x204), Some(false), "debug directory");
        assert_eq!(changed(CODE_VIEW + 4), Some(false), "CodeView GUID");
        assert_eq!(changed(0), None, "DOS signature");
        assert_eq!(changed(0x40), None, "PE signature");
        for len in 0..CODE_VIEW + 24 {
            assert_eq!(matches_image(&loaded[..len], read_image), None, "{len}");
        }
    }

    #[test]
    fn validator_is_external_only_outside_the_compiler() {
        let dir = test_dir("validator");
        let library = load_copy(&dir.join("validator.dll"));
        let address = address_in(&library);

        let own = LoadedLibrary::containing(address).unwrap();
        assert!(library_outside(&own, address).unwrap().is_none());
        let other = LoadedLibrary::containing(load_copy as *const _).unwrap();
        let external = library_outside(&other, address).unwrap().unwrap();
        assert_eq!(external.0, own.0);

        drop((own, external, library));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validator_outside_any_library_is_an_error() {
        let on_stack = 0u8;
        let compiler = LoadedLibrary::containing(load_copy as *const _).unwrap();
        assert!(library_outside(&compiler, (&raw const on_stack).cast()).is_err());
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
            let CompilerContainer::DynamicDxc(dxc) = &mut dxc else {
                unreachable!()
            };
            // Taken, so the next call cannot pass by leaving this cache in place.
            dxc.disk_cache.take().unwrap().key(&[], "")
        };

        let before = key();
        let library = load_copy(&dir.join("dxil.dll"));
        let after = key();

        drop(library);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(before, after);
    }
}
