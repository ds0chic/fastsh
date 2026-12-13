//! Win32 cross-volume moves: acquire permission and identify the copied file
//! before publishing the destination. Never unlink a reopened pathname.

use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::{from_mut, from_ref, null_mut};

use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, SetFileInformationByHandle, DELETE,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ,
};

fn identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the file stays open and the class, buffer and size agree.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(), FileIdInfo, from_mut(&mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.FileId.Identifier == [0; 16] {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "missing source file identity"));
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn supports_posix_unlink(file: &File) -> io::Result<bool> {
    // FILE_FS_ATTRIBUTE_INFORMATION, also returned by GetVolumeInformationByHandleW.
    const FILE_SUPPORTS_POSIX_UNLINK_RENAME: u32 = 0x0000_0400;
    let mut flags = 0;
    // SAFETY: only the file system flags output is requested.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(), null_mut(), 0, null_mut(), null_mut(), &mut flags, null_mut(), 0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & FILE_SUPPORTS_POSIX_UNLINK_RENAME != 0)
}

// No delete-on-close: dropping this after a failed publication leaves the source intact.
pub(super) struct PendingRemoval {
    file: File,
    readonly: bool,
}

impl PendingRemoval {
    pub(super) fn prepare(src: &Path, input: File) -> io::Result<Self> {
        let expected = identity(&input)?;
        let verify = |file: &File| {
            if identity(file)? != expected {
                return Err(io::Error::other("source changed during move"));
            }
            Ok(())
        };
        // Native CopyFile needs a source without DELETE access. Transition
        // through a second read lease so there is never a gap for writers.
        // Renames are possible during the handoff, so check the full ID at
        // both transitions. All failures happen before destination rename.
        let bridge = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(src)?;
        verify(&bridge)?;
        drop(input);
        let file = File::options()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ)
            .open(src)?;
        verify(&file)?;
        let readonly = file.metadata()?.permissions().readonly();
        if readonly && !supports_posix_unlink(&bridge)? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "source volume cannot remove a read-only file by handle",
            ));
        }
        Ok(Self { file, readonly })
    }

    pub(super) fn remove(self) -> io::Result<()> {
        let handle = self.file.as_raw_handle();
        // SAFETY: both forms use their matching class, typed buffer and size.
        // The DELETE handle is live through the call and closes on return.
        let ok = if self.readonly {
            // As in Rust's Windows unlink, don't change source attributes.
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                    | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            unsafe {
                SetFileInformationByHandle(
                    handle, FileDispositionInfoEx, from_ref(&info).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            }
        } else {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    handle, FileDispositionInfo, from_ref(&info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            }
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::other(format!(
                "destination committed but source could not be removed: {error}"
            )));
        }
        Ok(())
    }
}
