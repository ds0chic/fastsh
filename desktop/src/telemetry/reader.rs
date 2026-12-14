use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::telemetry::{MetricEvent, now_unix_ms};

/// Result of polling `metrics.jsonl` for changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    Unchanged,
    Appended(usize),
    Reloaded,
}

/// Incremental byte-offset tailer for `metrics.jsonl` with reset on replacement, truncation or detectable rewrite.
pub struct LedgerReader {
    path: PathBuf,
    last_offset: u64,
    last_len: Option<u64>,
    last_mod: Option<SystemTime>,
    last_file: Option<FileIdentity>,
    cached: Vec<MetricEvent>,
}

type FileIdentity = (u64, u64);

#[cfg(windows)]
fn opened_file_identity(file: &File, _meta: &Metadata) -> Option<FileIdentity> {
    let info = winapi_util::file::information(winapi_util::HandleRef::from_file(file)).ok()?;
    let index = info.file_index();
    (index != 0).then_some((info.volume_serial_number(), index))
}

#[cfg(unix)]
fn opened_file_identity(_file: &File, meta: &Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(any(windows, unix)))]
fn opened_file_identity(_file: &File, _meta: &Metadata) -> Option<FileIdentity> {
    None
}

impl LedgerReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_offset: 0,
            last_len: None,
            last_mod: None,
            last_file: None,
            cached: Vec::new(),
        }
    }

    pub fn events(&self) -> &[MetricEvent] {
        &self.cached
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("metrics.jsonl")
            .to_owned()
    }

    /// Reads newly appended complete JSONL lines since `last_offset`, resetting if truncated/rewritten.
    pub fn poll(&mut self) -> PollOutcome {
        let Ok(mut file) = File::open(&self.path) else {
            return PollOutcome::Unchanged;
        };
        let Ok(meta) = file.metadata() else {
            return PollOutcome::Unchanged;
        };
        let len = meta.len();
        let modified = meta.modified().ok();
        // Compare the file we actually opened, not path metadata that can race a rename.
        // If this filesystem cannot provide identity, keep the existing size/time checks.
        let opened = opened_file_identity(&file, &meta);
        let replaced = self
            .last_file
            .zip(opened)
            .is_some_and(|(last, current)| last != current);
        if !replaced
            && self.last_len == Some(len)
            && self.last_mod == modified
            && self.last_offset == len
        {
            if let Some(opened) = opened {
                self.last_file = Some(opened);
            }
            return PollOutcome::Unchanged;
        }

        let same_len_rewritten = self.last_len == Some(len) && self.last_mod != modified;
        let reset = replaced || len < self.last_offset || same_len_rewritten;
        let offset = if reset { 0 } else { self.last_offset };

        if file.seek(SeekFrom::Start(offset)).is_err() {
            return PollOutcome::Unchanged;
        }
        if reset {
            self.cached.clear();
            self.last_offset = 0;
        }
        if let Some(opened) = opened {
            self.last_file = Some(opened);
        }
        let mut reader = BufReader::new(file);
        let mut buf = Vec::with_capacity(512);
        let mut added = 0usize;

        loop {
            buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut buf) else {
                break;
            };
            if n == 0 {
                break;
            }
            let has_newline = buf.ends_with(b"\n");
            let mut slice = buf.as_slice();
            if self.last_offset == 0 && slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
                slice = &slice[3..];
            }
            let trimmed = trim_ascii_bytes(slice);
            if has_newline {
                self.last_offset += n as u64;
                if !trimmed.is_empty()
                    && let Ok(ev) = serde_json::from_slice::<MetricEvent>(trimmed)
                {
                    self.cached.push(ev);
                    added += 1;
                }
            } else if !trimmed.is_empty()
                && let Ok(ev) = serde_json::from_slice::<MetricEvent>(trimmed)
            {
                self.cached.push(ev);
                added += 1;
                self.last_offset += n as u64;
            } else {
                // Incomplete trailing line (or split UTF-8 bytes) — hold offset until `\n` flushes.
                break;
            }
        }

        self.last_len = Some(len);
        self.last_mod = modified;

        if reset {
            PollOutcome::Reloaded
        } else if added > 0 {
            PollOutcome::Appended(added)
        } else {
            PollOutcome::Unchanged
        }
    }

    /// Clears cache and forces a full re-read from byte 0.
    pub fn force_reload(&mut self) -> PollOutcome {
        self.cached.clear();
        self.last_offset = 0;
        self.last_len = None;
        self.last_mod = None;
        self.last_file = None;
        self.poll();
        PollOutcome::Reloaded
    }

    /// Same marker file fastsh writes: `<ledger>.alerts-cleared`.
    pub fn alerts_cleared_path(&self) -> PathBuf {
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("metrics.jsonl");
        self.path.with_file_name(format!("{name}.alerts-cleared"))
    }

    pub fn read_alerts_cleared_ms(&self) -> u64 {
        fs::read_to_string(self.alerts_cleared_path())
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }

    pub fn clear_alerts_now(&self) -> std::io::Result<u64> {
        let ts = now_unix_ms();
        let path = self.alerts_cleared_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = fs::File::create(path)?;
        writeln!(f, "{ts}")?;
        Ok(ts)
    }
}

fn trim_ascii_bytes(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};

    use super::*;
    use crate::telemetry::ExternalSummary;

    fn mk_line(ts: u64, proj: &str) -> String {
        let ev = MetricEvent {
            v: 1,
            ts,
            client: "antigravity".to_owned(),
            project: proj.to_owned(),
            tool: "run".to_owned(),
            ops: vec!["rg".to_owned()],
            op_sig: "deadbeef".to_owned(),
            jobs: 1,
            builtin: 1,
            external: 0,
            failed: 0,
            timed_out: 0,
            reaped: 0,
            dag: false,
            web_hits: 0,
            web_cached: 0,
            effective_raw_b: 1000,
            web_raw_b: 0,
            sent_b: 200,
            spilled: false,
            host_spill_risk: false,
            ms: 10,
            slowest_ms: 10,
            slowest_op: None,
            ext: ExternalSummary::default(),
        };
        serde_json::to_string(&ev).unwrap()
    }

    #[test]
    #[ignore = "uses a synthetic ledger emitted by the packaged CLI in CI"]
    fn reads_packaged_cli_ledger() {
        let path = std::env::var_os("FASTSH_DESKTOP_CLI_FIXTURE")
            .expect("CI must provide the packaged CLI's temporary ledger");
        let mut reader = LedgerReader::new(PathBuf::from(path));
        assert_eq!(reader.poll(), PollOutcome::Appended(1));
        let [event] = reader.events() else {
            panic!("expected exactly one event from the synthetic CLI command");
        };
        assert_eq!(event.v, 1);
        assert_eq!(event.tool, "cli");
        assert_eq!(event.client, "cli");
        assert_eq!(event.jobs, 1);
        assert_eq!(event.failed, 0);
        assert!(!event.spilled);
        assert!(event.sent_b > 0);
        assert_eq!(reader.poll(), PollOutcome::Unchanged);
    }

    #[test]
    fn atomic_replacement_reloads_larger_ledger_and_still_tails_an_append() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh-tail-replacement-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("metrics.jsonl");
        let replacement_path = dir.join("replacement.jsonl");
        let old = format!("{}\n", mk_line(1000, "old-project"));
        fs::write(&path, &old).unwrap();
        let mut reader = LedgerReader::new(path.clone());
        assert_eq!(reader.poll(), PollOutcome::Appended(1));
        assert_eq!(reader.events()[0].project, "old-project");
        assert_eq!(reader.poll(), PollOutcome::Unchanged);

        let replacement = format!(
            "{}\n{}\n",
            mk_line(2000, "new-one"),
            mk_line(3000, "new-two")
        );
        assert!(replacement.len() > old.len());
        fs::write(&replacement_path, replacement).unwrap();
        fs::rename(replacement_path, &path).unwrap();
        assert_eq!(reader.poll(), PollOutcome::Reloaded);
        assert_eq!(
            reader.events().iter().map(|e| e.project.as_str()).collect::<Vec<_>>(),
            ["new-one", "new-two"]
        );

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", mk_line(4000, "after-append")).unwrap();
        drop(file);
        assert_eq!(reader.poll(), PollOutcome::Appended(1));
        assert_eq!(
            reader.events().iter().map(|e| e.project.as_str()).collect::<Vec<_>>(),
            ["new-one", "new-two", "after-append"]
        );
        assert_eq!(reader.poll(), PollOutcome::Unchanged);
        drop(reader);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incremental_tail_holds_partial_line_and_resets_on_truncate() {
        let dir = std::env::temp_dir().join(format!("fastsh_tail_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metrics.jsonl");
        let l1 = mk_line(1000, "项目A");
        let l2 = mk_line(2000, "项目B");
        // UTF-8 BOM + CRLF + incomplete trailing line
        let mut initial = vec![0xEF, 0xBB, 0xBF];
        initial.extend_from_slice(format!("{l1}\r\n{{\"v\":1,\"ts\":2").as_bytes());
        fs::write(&path, &initial).unwrap();

        let mut reader = LedgerReader::new(path.clone());
        assert_eq!(reader.poll(), PollOutcome::Appended(1));
        assert_eq!(reader.events().len(), 1);
        assert_eq!(reader.events()[0].project, "项目A");

        // Append rest of line 2 after truncating partial bytes? Rewrite cleanly as append:
        let rest_start = format!("{l1}\r\n{l2}\r\n").into_bytes();
        let mut full = vec![0xEF, 0xBB, 0xBF];
        full.extend_from_slice(&rest_start);
        fs::write(&path, &full).unwrap();
        assert_eq!(reader.poll(), PollOutcome::Appended(1));
        assert_eq!(reader.events().len(), 2);
        assert_eq!(reader.events()[1].project, "项目B");

        // Truncate/shrink resets cached events
        fs::write(&path, format!("{}\n", mk_line(3000, "新项目"))).unwrap();
        assert_eq!(reader.poll(), PollOutcome::Reloaded);
        assert_eq!(reader.events().len(), 1);
        assert_eq!(reader.events()[0].project, "新项目");

        // Force reload preserves events
        let _ = OpenOptions::new().read(true).open(&path);
        assert_eq!(reader.force_reload(), PollOutcome::Reloaded);
        assert_eq!(reader.events().len(), 1);

        let _ = fs::remove_dir_all(dir);
    }
}
