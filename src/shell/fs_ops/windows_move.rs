//! Win32 copy identity and cross-volume moves: acquire permission and identify
//! the copied file before publishing. Never unlink a reopened pathname.

use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::{from_mut, from_ref, null_mut};

use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, SetFileInformationByHandle, DELETE,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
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

/// For ordinary copies only, identity can be unavailable on some providers.
/// Compare two live handles; do not substitute size, timestamps or a 64-bit ID.
pub(super) fn same_file(src: &Path, dst: &Path) -> io::Result<bool> {
    let open = |path: &Path| File::options().access_mode(FILE_READ_ATTRIBUTES).open(path);
    let input = open(src)?;
    let output = open(dst)?;
    Ok(identity(&input)? == identity(&output)?)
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

/// Prove source capabilities before creating a directory on the destination
/// volume. A writable file may use the original handle-based disposition on
/// older volumes, but never weaken the identity requirement for a move.
pub(super) struct RemovalPlan {
    expected: (u64, [u8; 16]),
    posix: bool,
}

fn unsupported_readonly() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "source volume cannot remove a read-only file by handle",
    )
}

impl RemovalPlan {
    pub(super) fn probe(input: &File, readonly: bool) -> io::Result<Self> {
        let expected = identity(input).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot verify source file identity: {e}"))
        })?;
        let posix = match supports_posix_unlink(input) {
            Ok(supported) => supported,
            Err(e) if readonly => return Err(e),
            Err(_) => false,
        };
        if readonly && !posix {
            return Err(unsupported_readonly());
        }
        Ok(Self { expected, posix })
    }

    pub(super) fn prepare(self, src: &Path, input: File) -> io::Result<PendingRemoval> {
        let verify = |file: &File| {
            if identity(file)? != self.expected {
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
        // Attributes can change even when data writes are denied by sharing.
        if !self.posix && file.metadata()?.permissions().readonly() {
            return Err(unsupported_readonly());
        }
        Ok(PendingRemoval { file, posix: self.posix })
    }
}

// No delete-on-close: dropping this after a failed publication leaves the source intact.
pub(super) struct PendingRemoval {
    file: File,
    posix: bool,
}

#[derive(Debug)]
pub(super) struct CommittedBeforeCancellation;

impl std::fmt::Display for CommittedBeforeCancellation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("destination committed before cancellation; source was left intact")
    }
}

impl std::error::Error for CommittedBeforeCancellation {}

impl PendingRemoval {
    pub(super) fn remove(self, cancelled: bool) -> io::Result<()> {
        if cancelled {
            return Err(io::Error::other(CommittedBeforeCancellation));
        }
        let handle = self.file.as_raw_handle();
        // SAFETY: both forms use their matching class, typed buffer and size.
        // The DELETE handle is live through the call and closes on return.
        let ok = if self.posix {
            // Use the same DELETE-authorized handle even if the read-only
            // attribute changed. Keep the legacy protection for mapped images.
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                    | FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK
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
