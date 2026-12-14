//! Explicit opt-in self-updater (`fastsh update [--check]`).
//!
//! Security & reliability invariants:
//! - Strictly opt-in via `fastsh update [--check]` (zero background network calls).
//! - Enforces `SsrfPolicy::Strict` + live env/WinINET proxy support via `web::client_for_strict_url`.
//! - Pins HTTPS downloads strictly to official GitHub release hosts on every hop/redirect.
//! - Follows only stable ds0chic/fastsh releases. Check both GitHub asset digests and
//!   the published checksum before replacing the executable (integrity, not a signature).
//! - Refuses to overwrite dev build trees (`target\debug`, `target\release`) or package-manager
//!   managed paths (`scoop`, `winget`, `WindowsApps`).
//! - Performs Windows rename-while-running atomic swap (`exe -> exe.old.<pid>`, `tmp -> exe`)
//!   with automatic rollback on failure, and sweeps leftover `.old.*`/`.tmp.*` files.

use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, LOCATION};
use reqwest::{StatusCode, Url};
use serde::Deserialize;

use crate::{hash_ops, web};

const RELEASES_LATEST_URL: &str = "https://api.github.com/repos/ds0chic/fastsh/releases/latest";
const RELEASES_BASE: &str = "https://github.com/ds0chic/fastsh/releases";
const SUMS: &str = "SHA256SUMS.txt";
// Earlier fork packages still point at upstream. In particular the version
// embedded on main can lag public tags: never install the old channel back.
const LAST_LEGACY_UPDATER: (u64, u64, u64) = (1, 5, 3);
const MAX_METADATA_BYTES: usize = 512 * 1024;
const MAX_BINARY_BYTES: usize = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const UPDATE_TIMEOUT_SECS: u64 = 60;

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    state: String,
    digest: Option<String>,
}

impl GithubRelease {
    fn newer_than(&self, current: (u64, u64, u64)) -> Result<bool, String> {
        let invalid = "expected a stable ds0chic/fastsh release tagged vMAJOR.MINOR.PATCH";
        let (major, minor, patch) = parse_semver(&self.tag_name).ok_or(invalid)?;
        if self.draft || self.prerelease || self.tag_name != format!("v{major}.{minor}.{patch}") {
            return Err(invalid.into());
        }
        Ok((major, minor, patch) > current.max(LAST_LEGACY_UPDATER))
    }

    fn asset(&self, name: &str) -> Result<&GithubAsset, String> {
        let mut matches = self.assets.iter().filter(|a| a.name.eq_ignore_ascii_case(name));
        let Some(asset) = matches.next() else {
            return Err(format!("release {} is missing {name}", self.tag_name));
        };
        let url = format!("{RELEASES_BASE}/download/{}/{name}", self.tag_name);
        if matches.next().is_some() || asset.state != "uploaded" || asset.name != name
            || asset.browser_download_url != url
        {
            return Err(format!("ambiguous or invalid ds0chic/fastsh asset '{name}'"));
        }
        if asset.sha256().is_none() {
            return Err(format!("missing or invalid GitHub SHA-256 for '{name}'"));
        }
        Ok(asset)
    }
}

fn valid_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

impl GithubAsset {
    fn sha256(&self) -> Option<&str> {
        self.digest.as_deref()?.strip_prefix("sha256:").filter(|hex| valid_sha256(hex))
    }

    fn check_digest(&self, actual: &str) -> Result<(), String> {
        if self.sha256().is_some_and(|sha| sha.eq_ignore_ascii_case(actual)) {
            return Ok(());
        }
        Err(format!("mismatched GitHub SHA-256 for '{}'", self.name))
    }
}

fn current_asset_name() -> Result<&'static str, String> {
    if cfg!(target_arch = "x86_64") {
        Ok("fastsh-windows-x86_64.exe")
    } else if cfg!(target_arch = "aarch64") {
        Ok("fastsh-windows-arm64.exe")
    } else {
        Err(format!(
            "unsupported CPU architecture '{}' for prebuilt Windows release assets",
            std::env::consts::ARCH
        ))
    }
}

fn is_pinned_github_url(url: &Url) -> bool {
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let low = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        low.as_str(),
        "api.github.com"
            | "github.com"
            | "release-assets.githubusercontent.com"
            | "objects.githubusercontent.com"
    )
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    // Strip pre-release / build metadata only for checking strict stable releases:
    // reject pre-releases (`-rc.1`, `-beta`) from auto-updating stable builds.
    if trimmed.contains('-') {
        return None;
    }
    let core = trimmed.split('+').next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Result<String, String> {
    let sums_text = sums_text.strip_prefix('\u{FEFF}').unwrap_or(sums_text);
    let mut found = None;
    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hex) = parts.next() else { continue };
        let Some(name_raw) = parts.next() else { continue };
        let name = name_raw.trim_start_matches('*');
        if name.eq_ignore_ascii_case(asset_name) {
            if found.is_some() || parts.next().is_some() || !valid_sha256(hex) {
                return Err(format!(
                    "invalid SHA-256 entry for '{asset_name}' in SHA256SUMS.txt"
                ));
            }
            found = Some(hex.to_ascii_lowercase());
        }
    }
    found.ok_or_else(|| format!("SHA256SUMS.txt does not contain a checksum entry for '{asset_name}'"))
}

fn check_updatable_exe_path(exe_path: &Path) -> Result<(), String> {
    let lower = exe_path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    if lower.contains("\\target\\debug\\") || lower.contains("\\target\\release\\") {
        return Err(format!(
            "refusing to self-update a Cargo build artifact ({}). Install via `fastsh install` or rebuild with `cargo build --release --locked`.",
            exe_path.display()
        ));
    }
    if lower.contains("\\scoop\\") {
        return Err(format!(
            "fastsh appears to be managed by Scoop ({}). Run `scoop update fastsh` instead.",
            exe_path.display()
        ));
    }
    if lower.contains("\\windowsapps\\") || lower.contains("\\winget\\") {
        return Err(format!(
            "fastsh appears to be managed by winget/MSIX ({}). Run `winget upgrade fastsh` instead.",
            exe_path.display()
        ));
    }
    Ok(())
}

fn regular_binary(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_file() && !crate::shell::fence::is_reparse_or_symlink(&m)
    })
}

// The legacy .exe.tmp.<pid> / .exe.old.<pid> naming convention belongs
// only to an .exe destination; a differently named sibling must not claim it.
fn owns_pid_names(exe_path: &Path) -> bool {
    exe_path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("exe")))
        && regular_binary(exe_path)
}

fn remove_unlocked_artifact(path: &Path) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    // Do not remove a running image, active staging file, or link. Even an
    // existing reader that permits shared deletion should block this sweep.
    let Ok(file) = File::options().access_mode(DELETE | FILE_READ_ATTRIBUTES).share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path) else { return };
    if !file.metadata().is_ok_and(|m| m.is_file() && !crate::shell::fence::is_reparse_or_symlink(&m)) {
        return;
    }
    // Retire exactly the checked file. Do not reopen the name or override
    // read-only/image protection; any failure leaves replacement fail-closed.
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(), FileDispositionInfo, std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        );
    }
}

/// Only retire the colliding backup from a previous use of our PID. The new
/// temporary file is already staged and must not be included in this sweep.
pub(crate) fn prepare_install_swap(exe_path: &Path) {
    if owns_pid_names(exe_path) {
        remove_unlocked_artifact(&exe_path.with_extension(format!("exe.old.{}", std::process::id())));
    }
}

/// Best-effort sweep of leftover `fastsh.exe.old.<pid>` and `fastsh.exe.tmp.<pid>` artifacts.
pub(crate) fn cleanup_stale_exe_artifacts(exe_path: &Path) {
    // A failed rollback can leave the backup as the only recoverable binary.
    if !regular_binary(exe_path) {
        return;
    }
    let Some(dir) = exe_path.parent() else {
        return;
    };
    let Some(stem_file) = exe_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix_old = format!("{}.old.", stem_file.to_ascii_lowercase());
    let prefix_tmp = format!("{}.tmp.", stem_file.to_ascii_lowercase());
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let Some(suffix) = name.strip_prefix(&prefix_old).or_else(|| name.strip_prefix(&prefix_tmp)) else {
            continue;
        };
        if suffix.starts_with('0') || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = suffix.parse::<u32>() else { continue };
        if pid == std::process::id() || owner_exited(pid) {
            remove_unlocked_artifact(&entry.path());
        }
    }
}

fn owner_exited(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // An active peer can briefly close a staged file during verification.
    // Skip it on access denied or any other inconclusive result.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return unsafe { GetLastError() } == ERROR_INVALID_PARAMETER;
    }
    drop(crate::runner_win::OwnedHandle(handle));
    false
}

async fn pinned_get(url_str: &str, accept: &str) -> Result<reqwest::Response, String> {
    let metadata = url_str == RELEASES_LATEST_URL;
    let token = if metadata {
        std::env::var("GITHUB_TOKEN")
            .ok()
            .or_else(|| std::env::var("GH_TOKEN").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let mut cur_url = Url::parse(url_str).map_err(|e| format!("invalid URL '{url_str}': {e}"))?;
    let timeout = Duration::from_secs(UPDATE_TIMEOUT_SECS);
    for hops in 0..=MAX_REDIRECTS {
        if !is_pinned_github_url(&cur_url) {
            return Err(format!(
                "refusing non-GitHub update URL '{}'",
                cur_url.as_str()
            ));
        }
        let (_, client) = web::client_for_strict_url(cur_url.as_str(), None).await?;
        let mut req = client
            .get(cur_url.clone())
            .header(ACCEPT, accept)
            .timeout(timeout);
        // Only the fixed API endpoint accepts credentials, never signed asset URLs.
        if let Some(ref tok) = token {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("GitHub update request failed: {}", e.without_url()))?;
        if resp.status().is_redirection() && resp.status() != StatusCode::NOT_MODIFIED {
            if hops >= MAX_REDIRECTS {
                return Err("too many redirects while fetching update".to_string());
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err("redirect missing Location header".to_string());
            };
            // Repository renames/transfers must not silently change our channel.
            if metadata {
                return Err("refusing a redirected ds0chic/fastsh release feed".into());
            }
            cur_url = cur_url.join(loc).map_err(|e| format!("invalid redirect: {e}"))?;
            if !matches!(cur_url.host_str(), Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")) {
                return Err("refusing non-release download redirect".into());
            }
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!(
                "GitHub returned HTTP {} for the fastsh update",
                resp.status().as_u16()
            ));
        }
        return Ok(resp);
    }
    Err("too many redirects while fetching update".to_string())
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("download read error: {}", e.without_url()))?
    {
        if buf.len() + chunk.len() > max_bytes {
            return Err(format!("download exceeded safety cap ({max_bytes} bytes)"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

// Never open a pre-existing sibling for writing. Keep the new handle
// exclusive until verification is complete.
fn create_download(dst: &Path) -> io::Result<File> {
    File::options().read(true).write(true).create_new(true).share_mode(0).open(dst)
}

// Only a modifying update can get here. If a prior process reused our PID,
// retire just that exact unlocked staging name, then retry exclusive creation
// once. An in-use file, link or unexpected replacement is never opened to write.
fn stage_download(exe_path: &Path) -> io::Result<(PathBuf, File)> {
    let tmp = exe_path.with_extension(format!("exe.tmp.{}", std::process::id()));
    let file = match create_download(&tmp) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && owns_pid_names(exe_path) => {
            remove_unlocked_artifact(&tmp);
            create_download(&tmp)?
        }
        result => result?,
    };
    Ok((tmp, file))
}

fn verify_download(file: &mut File, expected: &str) -> Result<(), String> {
    file.sync_all().map_err(|e| format!("failed flushing temp file: {e}"))?;
    file.rewind().map_err(|e| format!("failed to rewind temp file: {e}"))?;
    let actual = hash_ops::sha256_reader(file)
        .map_err(|e| format!("failed to hash downloaded binary: {e}"))?;
    if actual != expected {
        return Err(format!("SHA-256 verification failed (expected {expected}, got {actual})"));
    }
    Ok(())
}

async fn stream_download_to_file(
    mut resp: reqwest::Response,
    file: &mut File,
    expected: &str,
) -> Result<usize, String> {
    let mut total = 0usize;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("download read error: {}", e.without_url()))? {
        total += chunk.len();
        if total > MAX_BINARY_BYTES {
            return Err(format!("download exceeded safety cap ({MAX_BINARY_BYTES} bytes)"));
        }
        file.write_all(&chunk).map_err(|e| format!("failed writing temp file: {e}"))?;
    }
    if total == 0 {
        return Err("empty fastsh binary".into());
    }
    verify_download(file, expected)?;
    Ok(total)
}

/// The running Windows executable may be renamed but not overwritten in place.
/// Both install and update stage a complete sibling before calling this helper.
pub(crate) fn replace_exe_atomic(tmp_exe: &Path, target_exe: &Path) -> Result<(), String> {
    let backup = target_exe.with_extension(format!("exe.old.{}", std::process::id()));
    let moved_old = match fs::symlink_metadata(target_exe) {
        Ok(meta) if meta.is_file() && !crate::shell::fence::is_reparse_or_symlink(&meta) => {
            match fs::symlink_metadata(&backup) {
                Ok(_) => return Err(format!("refusing to overwrite an existing backup '{}'", backup.display())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot check '{}': {e}", backup.display())),
            }
            fs::rename(target_exe, &backup).map_err(|e| {
                format!("failed to rotate existing binary '{}': {e}", target_exe.display())
            })?;
            Some(backup.as_path())
        }
        Ok(_) => return Err(format!("not a regular binary: '{}'", target_exe.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot inspect binary '{}': {e}", target_exe.display())),
    };
    finish_exe_swap(tmp_exe, target_exe, moved_old)
}

fn finish_exe_swap(tmp_exe: &Path, target_exe: &Path, backup: Option<&Path>) -> Result<(), String> {
    if let Err(e) = fs::rename(tmp_exe, target_exe) {
        let failure = format!("failed to install new binary '{}': {e}", target_exe.display());
        if let Some(old) = backup {
            if let Err(restore) = fs::rename(old, target_exe) {
                return Err(format!(
                    "{failure}; rollback failed: {restore}. Restore the previous binary from '{}'.",
                    old.display()
                ));
            }
        }
        return Err(failure);
    }
    if let Some(old) = backup {
        // An older process may still hold its image open. A later sweep retries cleanup.
        let _ = fs::remove_file(old);
    }
    Ok(())
}

pub async fn run_update(check_only: bool) -> Result<String, String> {
    let current_str = env!("CARGO_PKG_VERSION");
    let current_ver = parse_semver(current_str)
        .ok_or_else(|| format!("invalid current package version '{current_str}'"))?;
    let asset_name = current_asset_name()?;
    let rel_resp = pinned_get(RELEASES_LATEST_URL, "application/vnd.github+json").await?;
    let rel_bytes = read_bounded_bytes(rel_resp, MAX_METADATA_BYTES).await?;
    let release: GithubRelease = serde_json::from_slice(&rel_bytes)
        .map_err(|e| format!("failed to parse GitHub release metadata: {e}"))?;

    let latest_clean = release.tag_name.trim_start_matches('v');
    if !release.newer_than(current_ver)? {
        return Ok(format!(
            "No eligible ds0chic/fastsh update (current: v{current_str}, latest: v{latest_clean}; requires a newer release after v1.5.3).\n"
        ));
    }

    let sums_asset = release.asset(SUMS)?;
    let bin_asset = release.asset(asset_name)?;
    if check_only {
        let link = format!("{RELEASES_BASE}/tag/{}", release.tag_name);
        return Ok(format!(
            "Update available: fastsh v{current_str} -> v{latest_clean}\nRelease: {link}\nRun `fastsh update` to download, verify SHA-256, and replace the binary.\n"
        ));
    }

    let exe_path = std::env::current_exe()
        .map_err(|e| format!("failed to locate current fastsh executable: {e}"))?;
    check_updatable_exe_path(&exe_path)?;
    let sums_resp = pinned_get(&sums_asset.browser_download_url, "text/plain").await?;
    let sums_bytes = read_bounded_bytes(sums_resp, MAX_METADATA_BYTES).await?;
    let sums_sha = hash_ops::sha256_bytes(&sums_bytes)
        .map_err(|e| format!("failed to hash {SUMS}: {e}"))?;
    sums_asset.check_digest(&sums_sha)?;
    let sums_text = std::str::from_utf8(&sums_bytes)
        .map_err(|_| "SHA256SUMS.txt is not valid UTF-8".to_string())?;
    let expected_sha = parse_sha256_for_asset(sums_text, asset_name)?;
    bin_asset.check_digest(&expected_sha)?;

    let bin_resp = pinned_get(&bin_asset.browser_download_url, "application/octet-stream").await?;
    let (tmp_exe, mut file) = stage_download(&exe_path)
        .map_err(|e| format!("failed to stage update for '{}': {e}", exe_path.display()))?;
    let downloaded = stream_download_to_file(bin_resp, &mut file, &expected_sha).await;
    drop(file);
    let dl_bytes = downloaded.inspect_err(|_| remove_unlocked_artifact(&tmp_exe))?;
    // Leave any rollback copy alone until a verified replacement is ready.
    prepare_install_swap(&exe_path);
    if let Err(e) = replace_exe_atomic(&tmp_exe, &exe_path) {
        remove_unlocked_artifact(&tmp_exe);
        return Err(e);
    }
    cleanup_stale_exe_artifacts(&exe_path);

    Ok(format!(
        "Updated fastsh v{current_str} -> v{latest_clean} ({dl_bytes} bytes, SHA-256 verified: {expected_sha})\nBinary: {}\nNote: restart any running MCP clients/sessions to load the updated binary.\n",
        exe_path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_pinned_hosts_sha256sums_and_managed_paths() {
        assert_eq!(parse_semver("v1.4.2"), Some((1, 4, 2)));
        assert_eq!(parse_semver("1.5.0"), Some((1, 5, 0)));
        assert!(parse_semver("v1.5.0") > parse_semver("v1.4.2"));
        assert_eq!(parse_semver("v1.5.0-rc.1"), None);

        assert!(is_pinned_github_url(&Url::parse(RELEASES_LATEST_URL).unwrap()));
        assert!(is_pinned_github_url(
            &Url::parse("https://release-assets.githubusercontent.com/fastsh.exe").unwrap()
        ));
        assert!(!is_pinned_github_url(
            &Url::parse("http://api.github.com/repos/ds0chic/fastsh/releases/latest").unwrap()
        ));
        assert!(!is_pinned_github_url(
            &Url::parse("https://evil.example.com/fastsh.exe").unwrap()
        ));

        let sha_good = "a".repeat(64);
        let sums = format!(
            "{sha_good}  fastsh-windows-x86_64.exe\n{}  fastsh-windows-arm64.exe\n",
            "b".repeat(64)
        );
        assert_eq!(
            parse_sha256_for_asset(&sums, "fastsh-windows-x86_64.exe").unwrap(),
            sha_good
        );
        assert!(parse_sha256_for_asset(&sums, "missing.exe").is_err());

        assert!(check_updatable_exe_path(Path::new(r"C:\repo\target\release\fastsh.exe")).is_err());
        assert!(check_updatable_exe_path(Path::new(r"C:\Users\u\scoop\apps\fastsh\fastsh.exe")).is_err());
        assert!(check_updatable_exe_path(Path::new(r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\fastsh.exe")).is_err());
        assert!(check_updatable_exe_path(Path::new(r"C:\Users\u\AppData\Local\fastsh\fastsh.exe")).is_ok());
    }

    #[test]
    fn fork_updates_only_follow_strictly_newer_stable_channel_tags() {
        let mut release: GithubRelease = serde_json::from_str(
            r#"{"tag_name":"v1.5.4","draft":false,"prerelease":false}"#,
        ).unwrap();
        assert_eq!(RELEASES_LATEST_URL, "https://api.github.com/repos/ds0chic/fastsh/releases/latest");
        assert!(release.newer_than((1, 5, 3)).unwrap());
        assert!(!release.newer_than((1, 5, 4)).unwrap());
        assert!(!release.newer_than((1, 5, 5)).unwrap());
        release.draft = true;
        assert!(release.newer_than((1, 5, 0)).is_err());
        release.draft = false;
        release.prerelease = true;
        assert!(release.newer_than((1, 5, 0)).is_err());
        release.prerelease = false;
        release.tag_name = "v1.5.3".into();
        assert!(!release.newer_than((1, 5, 0)).unwrap());
        for tag in ["v1.5.4-rc.1", "v01.5.4", "v1.5.4+build", "1.5.4", "preview"] {
            release.tag_name = tag.into();
            assert!(release.newer_than((1, 5, 0)).is_err(), "{tag}");
        }
    }

    #[test]
    fn fork_release_binds_both_digests_to_the_named_assets_and_tag() {
        let name = current_asset_name().unwrap();
        let hex = hash_ops::sha256_bytes(b"sample").unwrap();
        let manifest = format!("{hex}  {name}\n");
        let manifest_digest = hash_ops::sha256_bytes(manifest.as_bytes()).unwrap();
        let make_asset = |name: &str, sha: &str| GithubAsset {
            name: name.into(),
            browser_download_url: format!("https://github.com/ds0chic/fastsh/releases/download/v1.5.4/{name}"),
            digest: Some(format!("sha256:{sha}")),
            state: "uploaded".into(),
        };
        let mut release = GithubRelease {
            tag_name: "v1.5.4".into(), draft: false, prerelease: false,
            assets: vec![make_asset(name, &hex), make_asset(SUMS, &manifest_digest)],
        };
        let checksum = parse_sha256_for_asset(&manifest, name).unwrap();
        release.asset(SUMS).unwrap().check_digest(&manifest_digest).unwrap();
        release.asset(name).unwrap().check_digest(&checksum).unwrap();
        assert!(release.asset(name).unwrap().check_digest(&manifest_digest).is_err());
        assert!(parse_sha256_for_asset(&manifest.repeat(2), name).is_err());
        release.assets.push(make_asset(name, &hex));
        assert!(release.asset(name).is_err());
        let _ = release.assets.pop();
        release.tag_name = "v1.5.5".into();
        assert!(release.asset(name).is_err());
        release.tag_name = "v1.5.4".into();
        release.assets[0].browser_download_url = format!("https://github.com/another/fastsh/releases/download/v1.5.4/{name}");
        assert!(release.asset(name).is_err());
        release.assets[1].digest = None;
        assert!(release.asset(SUMS).is_err());
    }

    #[test]
    fn staging_is_exclusive_and_verifies_the_open_file_without_truncating_a_collision() {
        let dir = std::env::temp_dir().join(format!("fastsh_update_exclusive_{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let tmp = dir.join("fastsh.exe.tmp.123");
        {
            let mut file = create_download(&tmp).unwrap();
            file.write_all(b"kept").unwrap();
            assert!(File::open(&tmp).is_err());
            assert!(verify_download(&mut file, &"0".repeat(64)).is_err());
            verify_download(&mut file, &hash_ops::sha256_bytes(b"kept").unwrap()).unwrap();
        }
        assert!(create_download(&tmp).is_err());
        assert_eq!(fs::read(&tmp).unwrap(), b"kept");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn modifying_update_recovers_only_unlocked_current_pid_collisions() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("fastsh_update_reuse_{pid}"));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("fastsh.exe");
        let tmp = dir.join(format!("fastsh.exe.tmp.{pid}"));
        let backup = dir.join(format!("fastsh.exe.old.{pid}"));
        let other = dir.join(format!("fastsh.exe.tmp.{}", pid.wrapping_add(1)));
        fs::write(&tmp, b"stale").unwrap();
        fs::write(&backup, b"rollback").unwrap();
        fs::write(&other, b"peer").unwrap();

        // Preserve recoverable files when there is no live target.
        assert!(stage_download(&exe).is_err());
        prepare_install_swap(&exe);
        assert_eq!(fs::read(&backup).unwrap(), b"rollback");
        let unrelated = dir.join("fastsh.bin");
        fs::write(&unrelated, b"other").unwrap();
        assert!(stage_download(&unrelated).is_err());
        prepare_install_swap(&unrelated);
        assert_eq!(fs::read(&backup).unwrap(), b"rollback");
        fs::write(&exe, b"installed").unwrap();
        let held = File::open(&tmp).unwrap();
        assert!(stage_download(&exe).is_err());
        drop(held);
        assert_eq!(fs::read(&tmp).unwrap(), b"stale");

        let (path, mut staged) = stage_download(&exe).unwrap();
        assert_eq!(path, tmp);
        assert_eq!(staged.metadata().unwrap().len(), 0);
        staged.write_all(b"replacement").unwrap();
        verify_download(&mut staged, &hash_ops::sha256_bytes(b"replacement").unwrap()).unwrap();
        drop(staged);
        let held = File::open(&backup).unwrap();
        prepare_install_swap(&exe);
        assert!(replace_exe_atomic(&path, &exe).is_err());
        drop(held);
        assert_eq!(fs::read(&exe).unwrap(), b"installed");
        assert_eq!(fs::read(&backup).unwrap(), b"rollback");
        prepare_install_swap(&exe);
        replace_exe_atomic(&path, &exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"replacement");
        assert_eq!(fs::read(&other).unwrap(), b"peer");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_exe_atomic_swaps_and_cleans_stale_artifacts() {
        let dir = std::env::temp_dir().join(format!("fastsh_update_swap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("fastsh.exe");
        let tmp = dir.join("fastsh.exe.tmp.999");
        let stale_tmp = dir.join(format!("fastsh.exe.tmp.{}", std::process::id()));
        let keep_backup = dir.join("fastsh.exe.old.personal");
        let keep_other = dir.join("other.txt");
        fs::write(&target, b"old_bin").unwrap();
        fs::write(&tmp, b"new_bin").unwrap();
        fs::write(&keep_backup, b"not an installer artifact").unwrap();
        fs::write(&keep_other, b"keep").unwrap();

        replace_exe_atomic(&tmp, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new_bin");
        assert!(!tmp.exists());

        fs::write(&stale_tmp, b"stale").unwrap();
        cleanup_stale_exe_artifacts(&target);
        assert!(!stale_tmp.exists(), "stale .tmp.<pid> artifact must be swept");
        assert!(keep_backup.exists(), "non-PID backups are not installer artifacts");
        assert!(keep_other.exists(), "unrelated files must remain untouched");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_swap_restores_the_binary_or_reports_the_recovery_path() {
        let dir = std::env::temp_dir().join(format!("fastsh_rollback_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("fastsh.exe");
        let backup = dir.join(format!("fastsh.exe.old.{}", std::process::id()));
        let missing = dir.join("missing.tmp");
        fs::write(&target, b"previous").unwrap();

        let error = replace_exe_atomic(&missing, &target).unwrap_err();
        assert!(error.contains("failed to install new binary"));
        assert!(!error.contains("rollback failed"));
        assert_eq!(fs::read(&target).unwrap(), b"previous");

        // A directory at the destination makes rollback fail deterministically.
        fs::rename(&target, &backup).unwrap();
        prepare_install_swap(&target);
        assert_eq!(fs::read(&backup).unwrap(), b"previous");
        fs::create_dir(&target).unwrap();
        let error = finish_exe_swap(&missing, &target, Some(&backup)).unwrap_err();
        assert!(error.contains("failed to install new binary"));
        assert!(error.contains("rollback failed"));
        assert!(error.contains(backup.to_str().unwrap()));
        cleanup_stale_exe_artifacts(&target);
        assert_eq!(fs::read(&backup).unwrap(), b"previous");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_sha256_for_asset_strips_utf8_bom() {
        let hex = "a".repeat(64);
        let sums = format!("\u{FEFF}{hex}  fastsh-windows-x86_64.exe\n");
        let parsed = parse_sha256_for_asset(&sums, "fastsh-windows-x86_64.exe").unwrap();
        assert_eq!(parsed, hex);
    }
}
