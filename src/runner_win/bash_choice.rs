//! Which `bash.exe` a bare `bash` means. No Windows calls, so the tests run on every system.
use std::path::{Path, PathBuf};

/// The WSL launcher of Windows itself or of the Store package. It carries no shell: without an
/// installed distribution it can only print that there is none.
pub(super) fn is_wsl_launcher(path: &Path) -> bool {
    let path = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    [r"\system32\bash.exe", r"\microsoft\windowsapps\bash.exe"]
        .iter()
        .any(|end| path.ends_with(end))
}

/// The first hit that `unusable` does not refuse, and the first one refused before it.
pub(super) fn first_usable(
    hits: impl Iterator<Item = PathBuf>,
    unusable: impl Fn(&Path) -> bool,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut refused = None;
    for hit in hits {
        if !unusable(&hit) {
            return (Some(hit), refused);
        }
        refused.get_or_insert(hit);
    }
    (None, refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &str = r"C:\Windows\system32\bash.exe";
    const STORE: &str = r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.EXE";
    const MSYS: &str = r"C:\msys64\usr\bin\bash.exe";
    const GIT: &str = r"C:\Program Files\Git\bin\bash.exe";

    #[test]
    fn only_the_wsl_launchers_are_recognized() {
        for path in [SYSTEM, STORE, "c:/windows/System32/BASH.exe"] {
            assert!(is_wsl_launcher(Path::new(path)), "{path}");
        }
        for path in [
            MSYS, GIT, r"C:\Windows\system32\wsl.exe", r"C:\Windows\system32\bash.cmd",
            r"C:\Windows\system32\sub\bash.exe", r"C:\Program Files\WindowsApps\Tool\bash.exe",
            r"C:\my-system32\bash.exe", r"bash.exe",
        ] {
            assert!(!is_wsl_launcher(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_launcher_counts_only_with_a_distribution() {
        let choose = |hits: &[&str], installed: bool| {
            let (used, refused) = first_usable(hits.iter().map(PathBuf::from), |path| {
                is_wsl_launcher(path) && !installed
            });
            let text = |p: Option<PathBuf>| p.map(|p| p.to_str().unwrap().to_owned());
            (text(used), text(refused))
        };
        let some = |path: &str| Some(path.to_owned());
        // With a distribution the order of PATH decides, as for every other program.
        assert_eq!(choose(&[SYSTEM, MSYS], true), (some(SYSTEM), None));
        assert_eq!(choose(&[SYSTEM, MSYS], false), (some(MSYS), some(SYSTEM)));
        assert_eq!(choose(&[MSYS, SYSTEM], false), (some(MSYS), None));
        assert_eq!(choose(&[SYSTEM, STORE], false), (None, some(SYSTEM)));
        assert_eq!(choose(&[], false), (None, None));
    }
}
