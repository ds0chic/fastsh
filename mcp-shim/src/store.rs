//! Local, already trusted engines. No fetch, install hooks, self-update or GC.
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const ACTIVE: &str = "active.json";
const CANDIDATE: &str = "candidate.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub revision: u64,
    pub version: String,
    pub sha256: String,
}

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.revision > 0
                && self.version.split('.').count() == 3
                && self.version.split('.').all(|p| !p.is_empty()
                    && p.len() <= 10
                    && p.bytes().all(|c| c.is_ascii_digit())),
            "expected a stable major.minor.patch version"
        );
        ensure!(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "expected a SHA-256 digest"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Promotion {
    Activated,
    Busy,
    Superseded,
}

#[derive(Clone)]
pub struct Store(pub PathBuf);

impl Store {
    pub fn open(path: &Path, create: bool) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "choose an absolute, private store directory"
        );
        private_dir(path, create)?;
        Ok(Self(path.to_owned()))
    }

    fn open_lock(&self) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.0.join("store.lock"))
    }

    fn read(&self, name: &str) -> Result<Option<Record>> {
        let path = self.0.join(name);
        if !path.try_exists()? {
            return Ok(None);
        }
        let file = regular(&path)?;
        ensure!(file.metadata()?.len() <= 1024, "oversized engine record");
        let record: Record = serde_json::from_reader(file.take(1025))?;
        record.validate()?;
        Ok(Some(record))
    }

    fn publish(&self, name: &str, record: &Record) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(&self.0)?;
        serde_json::to_writer(&mut tmp, record)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.0.join(name))?;
        Ok(())
    }

    pub fn active(&self) -> Result<Record> {
        self.read(ACTIVE)?
            .context("stage a trusted fastsh binary first")
    }

    pub fn desired(&self) -> Result<Record> {
        let current = self.active()?;
        Ok(self
            .read(CANDIDATE)?
            .filter(|r| r.revision > current.revision)
            .unwrap_or(current))
    }

    pub fn promote(&self, expected: &Record) -> Result<Promotion> {
        let guard = self.open_lock()?;
        match guard.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Promotion::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        if &self.desired()? != expected {
            return Ok(Promotion::Superseded);
        }
        if &self.active()? != expected {
            self.publish(ACTIVE, expected)?;
        }
        Ok(Promotion::Activated)
    }

    fn path(&self, record: &Record, create: bool) -> Result<PathBuf> {
        record.validate()?;
        let engines = self.0.join("engines");
        private_dir(&engines, create)?;
        let dir = engines.join(&record.sha256);
        private_dir(&dir, create)?;
        Ok(dir.join(if cfg!(windows) {
            "fastsh.exe"
        } else {
            "fastsh"
        }))
    }

    pub fn verified(&self, record: &Record) -> Result<PathBuf> {
        let path = self.path(record, false)?;
        let mut file = regular(&path)?;
        native_image(&mut file)?;
        file.rewind()?;
        ensure!(
            digest_hex(&mut file)? == record.sha256,
            "engine SHA-256 mismatch"
        );
        Ok(path)
    }

    pub fn stage(&self, version: &str, digest: &str, source: &Path) -> Result<Record> {
        ensure!(source.is_absolute(), "choose an absolute binary path");
        let mut record = Record {
            version: version.to_owned(),
            sha256: digest.to_ascii_lowercase(),
            revision: 1,
        };
        let path = self.path(&record, true)?;
        let mut src = regular(source)?;
        let mut tmp = NamedTempFile::new_in(path.parent().context("engine directory")?)?;
        io::copy(&mut src, &mut tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        tmp.as_file().sync_all()?;
        // Validate the supplied copy even if this digest is already installed.
        tmp.as_file_mut().rewind()?;
        native_image(tmp.as_file_mut())?;
        tmp.as_file_mut().rewind()?;
        ensure!(
            digest_hex(tmp.as_file_mut())? == record.sha256,
            "selected binary SHA-256 mismatch"
        );
        if !path.try_exists()? {
            if let Err(err) = tmp.persist_noclobber(&path) {
                if err.error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err.into());
                }
            }
        }
        check_version(&self.verified(&record)?, version, &self.0)?;

        let guard = self.open_lock()?;
        guard.lock()?;
        if let Some(active) = self.read(ACTIVE)? {
            let prior = self.read(CANDIDATE)?.map_or(0, |r| r.revision);
            record.revision = prior
                .max(active.revision)
                .checked_add(1)
                .context("revision overflow")?;
            self.publish(CANDIDATE, &record)?;
        } else {
            ensure!(self.read(CANDIDATE)?.is_none(), "missing active record");
            self.publish(ACTIVE, &record)?;
        }
        Ok(record)
    }
}

fn metadata(path: &Path) -> Result<fs::Metadata> {
    let attr = fs::symlink_metadata(path)?;
    ensure!(!attr.is_symlink(), "expected a direct local path");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(
            attr.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "expected a local path"
        );
    }
    Ok(attr)
}

fn regular(path: &Path) -> Result<File> {
    ensure!(metadata(path)?.is_file(), "expected a regular local file");
    Ok(File::open(path)?)
}

fn private_dir(path: &Path, create: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        if create {
            if let Err(err) = fs::DirBuilder::new().mode(0o700).create(path) {
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err.into());
                }
            }
        }
        let attr = metadata(path)?;
        // SAFETY: geteuid takes no arguments and returns the effective uid.
        ensure!(
            attr.uid() == unsafe { libc::geteuid() } && attr.mode() & 0o077 == 0,
            "expected a private user directory"
        );
    }
    #[cfg(windows)]
    crate::windows::private_dir(path, create)?;
    ensure!(metadata(path)?.is_dir(), "expected an engine directory");
    Ok(())
}

fn digest_hex(file: &mut File) -> Result<String> {
    use std::fmt::Write as _;
    let mut hash = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut hex, "{byte:02x}")?;
    }
    Ok(hex)
}

fn native_image(file: &mut File) -> Result<()> {
    let mut head = [0u8; 64];
    file.read_exact(&mut head)?;
    let arm = cfg!(target_arch = "aarch64");
    ensure!(arm || cfg!(target_arch = "x86_64"), "unsupported CPU");
    let matches = if cfg!(windows) {
        let offset = u32::from_le_bytes(head[60..64].try_into()?);
        file.seek(SeekFrom::Start(u64::from(offset)))?;
        let mut pe = [0u8; 6];
        file.read_exact(&mut pe)?;
        head.starts_with(b"MZ")
            && pe.starts_with(b"PE\0\0")
            && u16::from_le_bytes(pe[4..6].try_into()?) == if arm { 0xaa64 } else { 0x8664 }
    } else if cfg!(target_os = "macos") {
        head.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
            && u32::from_le_bytes(head[4..8].try_into()?)
                == if arm { 0x0100000c } else { 0x01000007 }
    } else {
        head.starts_with(b"\x7fELF\x02\x01")
            && u16::from_le_bytes(head[18..20].try_into()?) == if arm { 183 } else { 62 }
    };
    ensure!(matches, "engine does not match the platform and CPU");
    Ok(())
}

fn check_version(path: &Path, version: &str, dir: &Path) -> Result<()> {
    let mut output = tempfile::tempfile_in(dir)?;
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("engine version probe did not complete");
            }
        }
    };
    ensure!(
        status.success() && output.metadata()?.len() < 128,
        "engine version probe failed"
    );
    output.rewind()?;
    let mut data = String::new();
    output.take(128).read_to_string(&mut data)?;
    ensure!(
        data.trim_end() == format!("fastsh {version}"),
        "unexpected fastsh version"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_only_the_latest_verified_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("state"), true)?;
        let first = Record {
            revision: 1,
            version: "1.5.7".into(),
            sha256: "a".repeat(64),
        };
        let next = Record {
            revision: 2,
            ..first.clone()
        };
        let newest = Record {
            revision: 3,
            ..first.clone()
        };
        store.publish(ACTIVE, &first)?;
        store.publish(CANDIDATE, &next)?;
        store.publish(CANDIDATE, &newest)?;
        let lock = store.open_lock()?;
        lock.lock()?;
        assert_eq!(store.promote(&newest)?, Promotion::Busy);
        assert_eq!(store.active()?, first);
        drop(lock);

        assert_eq!(store.promote(&next)?, Promotion::Superseded);
        assert_eq!(store.active()?, first);
        assert_eq!(store.promote(&newest)?, Promotion::Activated);
        assert_eq!(store.active()?, newest);
        assert_eq!(store.promote(&newest)?, Promotion::Activated);
        Ok(())
    }
}
