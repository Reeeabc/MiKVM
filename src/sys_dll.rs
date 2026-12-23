//! Safe System32-only dynamic DLL loader (prevents DLL sideloading from exe_dir/CWD
//! and automatically frees the module handle if any symbol lookup fails).

use crate::config::to_wide;
use std::ffi::c_void;
use std::ptr;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

pub struct SystemDll {
    hmod: HMODULE,
}

impl SystemDll {
    /// Loads a Windows system DLL strictly from `%SystemRoot%\System32`.
    pub fn load(name: &str) -> Option<Self> {
        let wide = to_wide(name);
        let hmod =
            unsafe { LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if hmod.is_null() {
            None
        } else {
            Some(Self { hmod })
        }
    }

    /// Resolves a NUL-terminated ASCII export symbol from the loaded module.
    pub fn symbol(&self, nul_terminated_name: &[u8]) -> Option<*const c_void> {
        debug_assert!(nul_terminated_name.ends_with(b"\0"));
        let proc = unsafe { GetProcAddress(self.hmod, nul_terminated_name.as_ptr()) }?;
        Some(proc as *const c_void)
    }

    /// Keeps the DLL loaded for process lifetime once all required exports succeeded.
    pub fn leak(mut self) {
        self.hmod = ptr::null_mut();
    }
}

impl Drop for SystemDll {
    fn drop(&mut self) {
        if !self.hmod.is_null() {
            unsafe {
                FreeLibrary(self.hmod);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_system32_dll_and_rejects_missing_exports() {
        let dll = SystemDll::load("kernel32.dll").expect("kernel32 should load from System32");
        assert!(dll.symbol(b"GetCurrentProcessId\0").is_some());
        assert!(dll.symbol(b"__MiKVM_NonExistent_Symbol__\0").is_none());
        // Dropping `dll` calls FreeLibrary cleanly without panicking.
        drop(dll);
        assert!(SystemDll::load("__mikvm_nonexistent_system_dll__.dll").is_none());
    }
}
