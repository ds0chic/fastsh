//! Only this user may read engine records or scratch files. Do not rewrite an
//! existing directory's ACL. A job contains each child before any MCP request.
use std::{
    ffi::c_void,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    process::Child,
    ptr::{addr_of_mut, null, null_mut},
};

use anyhow::{ensure, Result};
use windows_sys::Win32::{
    Foundation::{LocalFree, ERROR_INSUFFICIENT_BUFFER},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        EqualSid, GetAce, GetTokenInformation, TokenUser, ACCESS_ALLOWED_ACE,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    },
    Storage::FileSystem::CreateDirectoryW,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: only initialized with LocalAlloc-backed Windows results.
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub fn private_dir(path: &Path, create: bool) -> Result<()> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: TOKEN_USER and its SID point into aligned storage kept alive
    // throughout the ACL check. Temporary descriptors own their inner pointers.
    unsafe {
        let mut handle = null_mut();
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut handle,
        ))?;
        let token = OwnedHandle::from_raw_handle(handle);
        let mut size = 0;
        let query = GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        ensure!(
            query == 0
                && io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_INSUFFICIENT_BUFFER as i32)
        );
        let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        let sid = (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid;

        if create && !path.try_exists()? {
            let mut text = null_mut();
            check(ConvertSidToStringSidW(sid, &mut text))?;
            let _text = Local(text.cast());
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            let id = String::from_utf16(std::slice::from_raw_parts(text, len))?;
            let rule: Vec<u16> = format!("O:{id}D:P(A;OICI;FA;;;{id})")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut descriptor = null_mut();
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rule.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ))?;
            let _descriptor = Local(descriptor);
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            if let Err(error) = check(CreateDirectoryW(name.as_ptr(), &attrs)) {
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
        }
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut descriptor = null_mut();
        let error = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32).into());
        }
        let _descriptor = Local(descriptor);
        ensure!(
            !owner.is_null() && EqualSid(owner, sid) != 0,
            "store owner differs"
        );
        ensure!(
            !acl.is_null() && (*acl).AceCount == 1,
            "expected private directory ACL"
        );
        let mut entry = null_mut();
        check(GetAce(acl, 0, &mut entry))?;
        let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
        ensure!(
            (*ace).Header.AceType as u32 == ACCESS_ALLOWED_ACE_TYPE
                && EqualSid(addr_of_mut!((*ace).SidStart).cast(), sid) != 0,
            "expected user-only ACL"
        );
    }
    Ok(())
}

pub fn contain(child: &Child) -> io::Result<OwnedHandle> {
    // SAFETY: the job is owned here; the child handle is only borrowed.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        check(AssignProcessToJobObject(raw, child.as_raw_handle()))?;
        Ok(job)
    }
}
