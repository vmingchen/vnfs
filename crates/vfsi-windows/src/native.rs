//! Small Win32 boundary for operations without stable std equivalents.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::*;

pub fn attributes(path: &Path, follow: bool, write: bool, resize: bool) -> io::Result<File> {
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let mut access = FILE_READ_ATTRIBUTES;
    if write {
        access |= FILE_WRITE_ATTRIBUTES;
    }
    if resize {
        access |= FILE_WRITE_DATA;
    }
    OpenOptions::new()
        .access_mode(access)
        .custom_flags(flags)
        .open(path)
}

pub fn identity(file: &File) -> io::Result<(u128, u64, u32)> {
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: The borrowed handle stays open and info has the required layout.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful call initialized the entire structure.
    let info = unsafe { info.assume_init() };
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((info.dwVolumeSerialNumber.into(), id, info.nNumberOfLinks))
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut path: Vec<_> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    path.push(0);
    Ok(path)
}

pub fn rename_new(source: &Path, destination: &Path) -> io::Result<()> {
    let source = wide(source)?;
    let destination = wide(destination)?;
    // SAFETY: Both NUL-terminated paths live through the call. No replace or copy flags.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Query the volume directly through the synchronous handle. This also works
/// if its original path was renamed or replaced since the initial open.
pub fn volume(file: &File) -> io::Result<vfsi_core::FilesystemStats> {
    use std::mem::{MaybeUninit, size_of};
    use windows_sys::{
        Wdk::{
            Storage::FileSystem::{FileFsFullSizeInformation, NtQueryVolumeInformationFile},
            System::SystemServices::FILE_FS_FULL_SIZE_INFORMATION,
        },
        Win32::Foundation::RtlNtStatusToDosError,
    };
    let mut status = MaybeUninit::uninit();
    let mut info = MaybeUninit::<FILE_FS_FULL_SIZE_INFORMATION>::uninit();
    let size = size_of::<FILE_FS_FULL_SIZE_INFORMATION>();
    // SAFETY: Backend handles are synchronous. The two output records stay live
    // until the call returns and the length matches the selected information class.
    let result = unsafe {
        NtQueryVolumeInformationFile(
            file.as_raw_handle(),
            status.as_mut_ptr(),
            info.as_mut_ptr().cast(),
            size as u32,
            FileFsFullSizeInformation,
        )
    };
    if result != 0 {
        // SAFETY: Pure translation of the status returned by the query.
        let code = unsafe { RtlNtStatusToDosError(result) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    // SAFETY: STATUS_SUCCESS initializes the I/O status block.
    if unsafe { status.assume_init().Information } < size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: The query wrote the whole fixed-size record.
    let info = unsafe { info.assume_init() };
    let unit = u64::from(info.SectorsPerAllocationUnit) * u64::from(info.BytesPerSector);
    let bytes = |units: i64| u64::try_from(units).ok()?.checked_mul(unit);
    Ok(vfsi_core::FilesystemStats::default()
        .with_fragment_size(Some(unit))
        .with_total_bytes(bytes(info.TotalAllocationUnits))
        .with_free_bytes(bytes(info.ActualAvailableAllocationUnits))
        .with_available_bytes(bytes(info.CallerAvailableAllocationUnits)))
}

pub fn directory(path: &Path, follow: bool) -> io::Result<File> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .custom_flags(flags)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(file)
}

pub fn child(parent: &File, name: &std::ffi::OsStr, access: u32) -> io::Result<File> {
    relative(
        parent,
        name,
        access,
        windows_sys::Wdk::Storage::FileSystem::FILE_OPEN,
        0,
    )
}

pub fn relative(
    parent: &File,
    name: &std::ffi::OsStr,
    access: u32,
    disposition: u32,
    options: u32,
) -> io::Result<File> {
    if Path::new(name).file_name() != Some(name)
        || name
            .as_encoded_bytes()
            .iter()
            .any(|&b| matches!(b, 0 | b':'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    open_relative(parent, name, access, disposition, options)
}

// A duplicated handle would share the enumeration offset with every other
// scan. An empty NT name opens the anchored directory itself independently.
pub fn reopen_directory(parent: &File) -> io::Result<File> {
    use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_OPEN};
    open_relative(
        parent,
        std::ffi::OsStr::new(""),
        FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )
}
fn open_relative(
    parent: &File,
    name: &std::ffi::OsStr,
    access: u32,
    disposition: u32,
    options: u32,
) -> io::Result<File> {
    use std::{mem::MaybeUninit, os::windows::io::FromRawHandle, ptr};
    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
            },
        },
        Win32::Foundation::{RtlNtStatusToDosError, UNICODE_STRING},
    };
    let mut chars: Vec<u16> = name.encode_wide().collect();
    let length = u16::try_from(chars.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
    let unicode = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: chars.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &unicode,
        Attributes: 0x40, // OBJ_CASE_INSENSITIVE
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle = ptr::null_mut();
    let mut ios = MaybeUninit::uninit();
    // SAFETY: The counted name and live parent are borrowed through this synchronous
    // open. Exactly one component is opened without traversing reparse points.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            ios.as_mut_ptr(),
            ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: Pure status translation.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    // SAFETY: A successful open transfers ownership of this new handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub fn read_directory(file: &File, buffer: &mut [u8], restart: bool) -> io::Result<bool> {
    let len = u32::try_from(buffer.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: The exclusive slice is writable for exactly len bytes.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            if restart {
                FileIdBothDirectoryRestartInfo
            } else {
                FileIdBothDirectoryInfo
            },
            buffer.as_mut_ptr().cast(),
            len,
        )
    } != 0
    {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(18) {
        Ok(false)
    } else {
        Err(e)
    }
}

pub fn delete(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: The borrowed handle and fixed-size disposition record remain valid through this call.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// FILE_RENAME_INFORMATION and FILE_LINK_INFORMATION share the same layout.
/// Use a counted basename relative to the destination directory, never a
/// concatenated absolute path that could be redirected after lookup.
pub fn name_operation(
    file: &File,
    dir: &File,
    name: &std::ffi::OsStr,
    link: bool,
    replace: bool,
) -> io::Result<()> {
    use std::mem::{MaybeUninit, offset_of};
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_LINK_INFORMATION, FILE_RENAME_INFORMATION as Header, FileLinkInformation,
        FileRenameInformation, NtSetInformationFile,
    };
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    const START: usize = offset_of!(Header, FileName);
    const _: () = assert!(START == offset_of!(FILE_LINK_INFORMATION, FileName));
    if Path::new(name).file_name() != Some(name)
        || name
            .as_encoded_bytes()
            .iter()
            .any(|&b| matches!(b, 0 | b':'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let chars: Vec<u16> = name.encode_wide().collect();
    let bytes = u16::try_from(chars.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
    let len = (START + bytes as usize).max(size_of::<Header>());
    let mut storage = vec![0usize; len.div_ceil(size_of::<usize>())];
    let mut ios = MaybeUninit::uninit();
    let class = if link {
        FileLinkInformation
    } else {
        FileRenameInformation
    };
    // SAFETY: The pointer-aligned buffer holds the header and the complete
    // counted name. Both handles and the buffer live through this synchronous call.
    let status = unsafe {
        let base = storage.as_mut_ptr().cast::<u8>();
        *base = u8::from(replace);
        let header = base.cast::<Header>();
        (*header).RootDirectory = dir.as_raw_handle();
        (*header).FileNameLength = u32::from(bytes);
        std::ptr::copy_nonoverlapping(chars.as_ptr(), base.add(START).cast::<u16>(), chars.len());
        NtSetInformationFile(
            file.as_raw_handle(),
            ios.as_mut_ptr(),
            base.cast(),
            len as u32,
            class,
        )
    };
    if status < 0 {
        // SAFETY: Convert the returned NT status without changing handle ownership.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(())
}

// Keep each information class paired with its fixed-size Windows record.
macro_rules! query {
    ($file:expr,$class:ident,$record:ty) => {{
        let mut value = std::mem::MaybeUninit::<$record>::uninit();
        // SAFETY: Each invocation pairs the selected class with its output
        // type. The borrowed handle and storage outlive the synchronous call.
        if unsafe {
            GetFileInformationByHandleEx(
                $file.as_raw_handle(),
                $class,
                value.as_mut_ptr().cast(),
                size_of::<$record>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Success initialized the fixed-size record.
        unsafe { value.assume_init() }
    }};
}

pub fn change_time(file: &File) -> io::Result<i64> {
    Ok(query!(file, FileBasicInfo, FILE_BASIC_INFO).ChangeTime)
}
pub fn blocks(file: &File) -> io::Result<u64> {
    let bytes = query!(file, FileStandardInfo, FILE_STANDARD_INFO).AllocationSize;
    Ok(u64::try_from(bytes)
        .map_err(|_| io::ErrorKind::InvalidData)?
        .div_ceil(512))
}
pub fn ignores_case(file: &File) -> io::Result<bool> {
    // FILE_CASE_SENSITIVE_INFO contains one ULONG flags field.
    Ok(query!(file, FileCaseSensitiveInfo, u32) & 1 == 0)
}
pub fn deletion_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

// REPARSE_DATA_BUFFER stores a counted substitute name and print name.
// Resolve only relative symbolic links. Never turn a junction or an NT device
// path into a process-relative lookup.
pub fn relative_target(file: &File, display: bool) -> io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::{
        IO::DeviceIoControl, Ioctl::FSCTL_GET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_SYMLINK,
    };
    let mut bytes = [0u8; 16384];
    let mut n = 0;
    // SAFETY: A synchronous handle borrows the output array and count only
    // until DeviceIoControl returns. No input buffer is required.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            bytes.as_mut_ptr().cast(),
            bytes.len() as u32,
            &mut n,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if n < 20
        || n as usize > bytes.len()
        || bytes[..4] != IO_REPARSE_TAG_SYMLINK.to_le_bytes()
        || bytes[16..20] != 1u32.to_le_bytes()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let word = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]) as usize;
    let field = if display && word(14) > 0 { 12 } else { 8 };
    let start = 20 + word(field);
    let len = word(field + 2);
    if start % 2 != 0
        || len == 0
        || len % 2 != 0
        || start + len > n as usize
        || start + len > 8 + word(4)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let units: Vec<_> = bytes[start..start + len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let path = std::path::PathBuf::from(std::ffi::OsString::from_wide(&units));
    if (!display && path.has_root()) || units.contains(&0) || units.contains(&58) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

pub fn set_relative_target(file: &File, target: &Path, display: &Path) -> io::Result<()> {
    use windows_sys::Win32::System::{
        IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_SYMLINK,
    };
    let name: Vec<_> = target
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    let print: Vec<_> = display
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    if name.is_empty()
        || name.len() + print.len() > 16364
        || target.has_root()
        || target
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|&b| b == 0 || b == 58)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let len = name.len() as u16;
    let mut data = Vec::from(IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    let plen = print.len() as u16;
    for field in [12 + len + plen, 0, 0, len, len, plen, 1, 0] {
        data.extend(field.to_le_bytes());
    }
    data.extend_from_slice(&name);
    data.extend_from_slice(&print);
    let mut n = 0;
    // SAFETY: All counted names lie inside data, which stays alive through
    // the synchronous request. No output buffer is required.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut n,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
