//! A fallback only for a bare bash that cwd/PATH do not provide. Not an override for a WSL
//! launcher that can start a distribution, which may be the shell the user wants, or for an
//! explicit executable path. Without a distribution the launcher runs nothing: that is a miss.
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_ANY, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
};

fn registry_path(hive: HKEY, key: &str, name: &str, view: u32) -> Option<PathBuf> {
    let key = super::to_wide_null(OsStr::new(key));
    let name = super::to_wide_null(OsStr::new(name));
    let mut buf = vec![0u16; 32_768];
    let mut bytes = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(hive, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ | view,
            null_mut(), buf.as_mut_ptr().cast(), &mut bytes)
    };
    if rc != 0 || !bytes.is_multiple_of(2) {
        return None;
    }
    let raw = buf.get(..bytes as usize / 2)?.strip_suffix(&[0])?;
    (!raw.is_empty() && !raw.contains(&0)).then(|| PathBuf::from(OsString::from_wide(raw)))
}

/// Only a clear "no such value" counts. Any other answer leaves the launcher in charge.
fn wsl_has_no_distribution() -> bool {
    #[cfg(test)]
    if let Some(installed) = WSL_INSTALLED.get() {
        return !installed;
    }
    let key = super::to_wide_null(OsStr::new(r"Software\Microsoft\Windows\CurrentVersion\Lxss"));
    let name = super::to_wide_null(OsStr::new("DefaultDistribution"));
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_ANY,
            null_mut(), null_mut(), null_mut())
    };
    rc == ERROR_FILE_NOT_FOUND
}

#[cfg(test)]
thread_local! {
    /// Stands in for the registry in tests.
    pub(super) static WSL_INSTALLED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// A `bash.exe` that cannot run anything on this machine.
pub(super) fn unusable(path: &Path) -> bool {
    super::bash_choice::is_wsl_launcher(path) && wsl_has_no_distribution()
}

fn local_file(path: &Path) -> bool {
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        return false;
    }
    let mut part = PathBuf::new();
    for component in path.components() {
        part.push(component);
        match component {
            Component::Prefix(_) | Component::RootDir => continue,
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.ends_with(['.', ' ']) || name.contains(':') {
                    return false;
                }
            }
            _ => return false,
        }
        let Ok(m) = part.symlink_metadata() else { return false };
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || (part == path && !m.is_file()) {
            return false;
        }
    }
    true
}

fn launcher(root: &Path) -> Option<PathBuf> {
    let bash = root.join("bin").join("bash.exe");
    if !local_file(&bash)
        || !["usr/bin/bash.exe", "usr/bin/msys-2.0.dll", "cmd/git.exe"]
            .iter()
            .all(|p| local_file(&root.join(p)))
    {
        return None;
    }
    Some(bash)
}

fn discover() -> Option<PathBuf> {
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for view in [0, RRF_SUBKEY_WOW6432KEY] {
            if let Some(bash) = registry_path(hive, r"Software\GitForWindows", "InstallPath", view)
                .and_then(|root| launcher(&root))
            {
                return Some(bash);
            }
        }
    }
    // Fixed OS installation roots, never a parent of an arbitrary git on PATH.
    for view in [0, RRF_SUBKEY_WOW6432KEY] {
        if let Some(bash) = registry_path(HKEY_LOCAL_MACHINE,
                r"SOFTWARE\Microsoft\Windows\CurrentVersion", "ProgramFilesDir", view)
            .and_then(|root| launcher(&root.join("Git")))
        {
            return Some(bash);
        }
    }
    registry_path(HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders", "Local AppData", 0)
        .and_then(|local| launcher(&local.join("Programs").join("Git")))
}

fn bare_fallback(
    cmd: &OsStr, exts: &[String], find: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if cmd.eq_ignore_ascii_case("bash.exe")
        || (cmd.eq_ignore_ascii_case("bash") && exts.iter().any(|ext| ext == ".exe"))
    {
        find()
    } else {
        None
    }
}

pub(super) fn on_miss(cmd: &OsStr, exts: &[String]) -> Option<PathBuf> {
    bare_fallback(cmd, exts, discover)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_names_only_and_missing_install_is_not_an_error_override() {
        let p = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let exts = vec![".exe".to_owned()];
        for name in ["bash", "BASH.EXE"] {
            assert_eq!(bare_fallback(OsStr::new(name), &exts, || Some(p.clone())), Some(p.clone()));
            assert_eq!(bare_fallback(OsStr::new(name), &exts, || None), None);
        }
        for name in ["sh", "./bash", r".\bash.exe", r"C:\tools\bash.exe", "bash.cmd"] {
            assert_eq!(bare_fallback(OsStr::new(name), &exts, || panic!("unexpected lookup")), None);
        }
    }

    #[test]
    fn bare_bash_observes_effective_pathext_but_explicit_bash_exe_does_not() {
        let exe = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        for (raw, enabled) in [
            (None, true), (Some(""), true), (Some(" cmd ; ExE "), true),
            (Some(".CMD;.BAT"), false), (Some(".JS"), false),
        ] {
            let env = raw.map(|v| (OsString::from("Pathext"), OsString::from(v)))
                .into_iter().collect();
            let exts = super::super::pathext_candidates(&env);
            assert_eq!(
                bare_fallback(OsStr::new("BaSh"), &exts, || {
                    assert!(enabled, "discovery must be skipped");
                    Some(exe.clone())
                }),
                enabled.then(|| exe.clone())
            );
            assert_eq!(bare_fallback(OsStr::new("BaSh.ExE"), &exts, || Some(exe.clone())), Some(exe.clone()));
        }
    }

    #[test]
    fn incomplete_layout_is_skipped_in_favor_of_a_complete_installation() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("fastsh_git_layout_{}_{nonce}", std::process::id()));
        fs::create_dir(&base).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Fixture(base.clone());
        let first = base.join("a");
        let second = base.join("b");
        let parts = ["bin/bash.exe", "usr/bin/bash.exe", "usr/bin/msys-2.0.dll", "cmd/git.exe"];
        for root in [&first, &second] {
            for part in parts {
                let path = root.join(part);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"").unwrap();
            }
        }
        assert_eq!(launcher(&first), Some(first.join(parts[0])));
        for part in parts {
            let path = first.join(part);
            fs::remove_file(&path).unwrap();
            let hit = [&first, &second].into_iter().find_map(|root| launcher(root));
            assert_eq!(hit, Some(second.join(parts[0])), "missing {part}");
            fs::write(path, b"").unwrap();
        }
    }
}
