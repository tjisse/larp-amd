//! NR-only loader for RedDukeDev's `dlss5nr_runtime.dll`
//! (github.com/RedDukeDev/dlss5-nr-amd-custom, MIT), tag 1.4.1.
//! The complete externally supplied runtime directory remains outside git.
//!
//! Runtime directory search order:
//! 1. `LARP_DLSS5_DIR` environment variable, if set and non-empty.
//! 2. `<exe_dir>\dlss5nr` (when `dlss5nr_runtime.dll` exists there).
//! 3. `<exe_dir>\OptiScaler\dlss5nr` (when `dlss5nr_runtime.dll` exists there).
//! 4. `<exe_dir>\dlss5nr` (default fallback for error reporting).

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};

pub(crate) type LogFn = unsafe extern "C" fn(*mut c_void, i32, *const c_char);

/// Locates the `dlss5nr` runtime directory.
fn dir() -> PathBuf {
    if let Some(v) = std::env::var_os("LARP_DLSS5_DIR")
        && !v.is_empty()
    {
        let path = PathBuf::from(v);
        return std::fs::canonicalize(&path).unwrap_or(path);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let direct = parent.join("dlss5nr");
        if direct.join("dlss5nr_runtime.dll").is_file() {
            return direct;
        }
        let opti = parent.join("OptiScaler").join("dlss5nr");
        if opti.join("dlss5nr_runtime.dll").is_file() {
            return opti;
        }
        return direct;
    }
    PathBuf::from("dlss5nr")
}

/// Null-terminated UTF-16 path for Win32 / `dlss5nr.h` wide strings.
pub(crate) fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Ensures NVIDIA's libraries see Blackwell (`0x1B0`) via the runtime's NVAPI
/// stand-in unless the user explicitly overrode the arch variables.
pub(crate) fn ensure_arch_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let key = "DLSS5NR_ARCH_NEURAL";
        if std::env::var_os(key).is_none() {
            // SAFETY: called once before loading `dlss5nr_runtime.dll`;
            // on Windows `std::env::set_var` delegates to `SetEnvironmentVariableW`.
            unsafe { std::env::set_var(key, "0x1B0") };
        }
    });
}

/// Loads `dlss5nr_runtime.dll` once for the process.
pub(crate) fn module() -> Option<HMODULE> {
    static MODULE: OnceLock<Option<usize>> = OnceLock::new();
    let raw = *MODULE.get_or_init(|| {
        ensure_arch_env();
        let path = checked_dir()?.join("dlss5nr_runtime.dll");
        let w = wide(&path);
        // SAFETY: loading a DLL by full path with its own directory on the search path.
        match unsafe {
            LoadLibraryExW(
                windows::core::PCWSTR(w.as_ptr()),
                None,
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        } {
            Ok(m) => {
                tracing::info!(path = %path.display(), "DLSS 5 runtime loaded");
                Some(m.0 as usize)
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "DLSS 5 runtime (dlss5nr_runtime.dll) did not load; set LARP_DLSS5_DIR or place the dlss5nr folder beside larp.exe"
                );
                None
            }
        }
    });
    raw.map(|ptr| HMODULE(ptr as *mut c_void))
}

/// Resolves an exported symbol from `dlss5nr_runtime.dll`.
///
/// # Safety
/// `T` must match the exact C ABI signature of `name` in `dlss5nr.h`.
pub(crate) unsafe fn symbol<T>(name: &CStr) -> Option<T> {
    let module = module()?;
    // SAFETY: `module` is a live HMODULE loaded for the lifetime of the process.
    let addr = unsafe { GetProcAddress(module, windows::core::PCSTR(name.as_ptr().cast())) }?;
    // SAFETY: caller guarantees `T` matches the exported function signature.
    Some(unsafe { std::mem::transmute_copy(&addr) })
}

/// Logging callback for DLSS 5 Neural Rendering.
pub(crate) unsafe extern "C" fn log_nr(_user: *mut c_void, level: i32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: C string provided by the runtime for the duration of this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    match level {
        0 => tracing::warn!("DLSS 5 neural rendering: {text}"),
        1 => tracing::warn!("DLSS 5 neural rendering: {text}"),
        2 => tracing::info!("DLSS 5 neural rendering: {text}"),
        _ => tracing::debug!("DLSS 5 neural rendering: {text}"),
    }
}

/// Locate and check the package before starting HIP or loading the runtime.
pub(crate) fn checked_dir() -> Option<&'static Path> {
    static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            let directory = dir();
            if complete(&directory) {
                Some(directory)
            } else {
                tracing::warn!(
                    dir = %directory.display(),
                    "DLSS 5 NR requires the complete external 1.4.1 OptiScaler/dlss5nr folder"
                );
                None
            }
        })
        .as_deref()
}

/// Check the essential package layout without copying or redistributing it.
fn complete(directory: &Path) -> bool {
    ["dlss5nr_runtime.dll", "nvngx_dlssnr.dll"]
        .iter()
        .all(|name| directory.join(name).is_file())
        && ["zluda", "kernels"]
            .iter()
            .all(|name| directory.join(name).is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_single_dll_is_not_a_complete_runtime() {
        let temp = std::env::temp_dir().join(format!(
            "larp-nr-runtime-layout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(temp.as_path().join("dlss5nr_runtime.dll"), []).unwrap();
        assert!(!complete(temp.as_path()));
        std::fs::write(temp.as_path().join("nvngx_dlssnr.dll"), []).unwrap();
        std::fs::create_dir(temp.as_path().join("zluda")).unwrap();
        assert!(!complete(temp.as_path()));
        std::fs::create_dir(temp.as_path().join("kernels")).unwrap();
        assert!(complete(&temp));
        std::fs::remove_dir(temp.join("kernels")).unwrap();
        std::fs::remove_dir(temp.join("zluda")).unwrap();
        std::fs::remove_file(temp.join("nvngx_dlssnr.dll")).unwrap();
        std::fs::remove_file(temp.join("dlss5nr_runtime.dll")).unwrap();
        std::fs::remove_dir(temp).unwrap();
    }
}
