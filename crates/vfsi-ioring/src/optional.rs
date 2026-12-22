//! Older Windows 11 installations may expose only the original read API.
//! Resolve newer entry points at runtime so importing the crate still works.
use windows_sys::Win32::{
    Storage::FileSystem::*,
    System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
};
use windows_sys::core::{HRESULT, s, w};

type WriteFile = unsafe extern "system" fn(
    HIORING,
    IORING_HANDLE_REF,
    IORING_BUFFER_REF,
    u32,
    u64,
    FILE_WRITE_FLAGS,
    usize,
    IORING_SQE_FLAGS,
) -> HRESULT;
type FlushFile = unsafe extern "system" fn(
    HIORING,
    IORING_HANDLE_REF,
    FILE_FLUSH_MODE,
    usize,
    IORING_SQE_FLAGS,
) -> HRESULT;

#[derive(Default)]
pub(super) struct Extensions {
    pub write: Option<WriteFile>,
    pub flush: Option<FlushFile>,
}
impl Extensions {
    pub fn load(handle: HIORING) -> Self {
        // SAFETY: kernel32 is a process-lifetime system dependency. The
        // module name and both export names are nul-terminated constants.
        let module = unsafe { GetModuleHandleW(w!("kernel32.dll")) };
        if module.is_null() {
            return Self::default();
        }
        let mut result = Self::default();
        // SAFETY: The caller owns a live ring. Each symbol is converted to
        // the exact system ABI declared in the Windows SDK for that export.
        unsafe {
            if IsIoRingOpSupported(handle, IORING_OP_WRITE) != 0 {
                result.write = GetProcAddress(module, s!("BuildIoRingWriteFile")).map(|p| {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, WriteFile>(p)
                });
            }
            if IsIoRingOpSupported(handle, IORING_OP_FLUSH) != 0 {
                result.flush = GetProcAddress(module, s!("BuildIoRingFlushFile")).map(|p| {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, FlushFile>(p)
                });
            }
        }
        result
    }
}
