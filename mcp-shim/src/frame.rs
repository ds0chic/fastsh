//! Receive one complete newline-terminated frame before releasing any bytes.
//! Large results are validated and copied from an anonymous private file: no
//! Value tree, no re-encoding of tool results, no unbounded Vec or frame queue.
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, Write},
    path::Path,
    str,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use crate::protocol::Envelope;

pub const INLINE: usize = 256 * 1024;
const REQUEST_LIMIT: u64 = 16 * 1024 * 1024;

pub fn request(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> Result<bool> {
    bytes.clear();
    if io::Read::take(reader, REQUEST_LIMIT + 1).read_until(b'\n', bytes)? == 0 {
        return Ok(false);
    }
    ensure!(
        bytes.len() as u64 <= REQUEST_LIMIT && bytes.ends_with(b"\n"),
        "invalid or incomplete client frame"
    );
    Ok(true)
}

pub struct Frame {
    bytes: Vec<u8>,
    spill: Option<File>,
    length: u64,
}

impl Frame {
    pub fn receive(
        reader: &mut impl BufRead,
        mut bytes: Vec<u8>,
        dir: &Path,
        dirty: &AtomicBool,
    ) -> Result<Option<Self>> {
        bytes.clear();
        let mut frame = Self {
            bytes,
            spill: None,
            length: 0,
        };
        let mut utf8 = Utf8::default();
        let mut budget = Budget::default();
        loop {
            let buf = reader.fill_buf()?;
            dirty.store(true, Ordering::Release);
            if buf.is_empty() {
                ensure!(
                    frame.length == 0,
                    "worker stdout ended before a complete reply"
                );
                return Ok(None);
            }
            let end = buf.iter().position(|&b| b == b'\n');
            let n = end.map_or(buf.len(), |i| i + 1);
            let part = &buf[..n];
            utf8.push(part)?;
            frame.length += n as u64;
            if frame.spill.is_none() && frame.length > INLINE as u64 {
                budget.check(&frame.bytes)?;
                let mut file = tempfile::tempfile_in(dir)?;
                file.write_all(&frame.bytes)?;
                frame.bytes.clear();
                frame.spill = Some(file);
            }
            if let Some(file) = &mut frame.spill {
                budget.check(part)?;
                file.write_all(part)?;
            } else {
                frame.bytes.extend_from_slice(part);
            }
            reader.consume(n);
            if end.is_some() {
                ensure!(utf8.used == 0, "truncated UTF-8");
                return Ok(Some(frame));
            }
        }
    }

    pub fn inspect(&mut self) -> Result<Envelope> {
        let envelope: Envelope = if let Some(file) = &mut self.spill {
            file.rewind()?;
            serde_json::from_reader(BufReader::with_capacity(64 * 1024, file))?
        } else {
            serde_json::from_slice(&self.bytes)?
        };
        envelope.validate()?;
        Ok(envelope)
    }

    // Only initialize and tools/list are materialized, never a tools/call result.
    pub fn control_result(&self) -> Result<Value> {
        ensure!(self.spill.is_none(), "control reply exceeds inline limit");
        let mut msg: Value = serde_json::from_slice(&self.bytes)?;
        msg.as_object_mut()
            .and_then(|o| o.remove("result"))
            .context("expected successful control reply")
    }

    pub fn replace_list(&mut self, id: &crate::protocol::Id, view: &Value) -> Result<()> {
        self.bytes.clear();
        serde_json::to_writer(
            &mut self.bytes,
            &serde_json::json!({"jsonrpc":"2.0", "id":id, "result":view}),
        )?;
        self.bytes.push(b'\n');
        self.length = self.bytes.len() as u64;
        self.spill = None;
        Ok(())
    }

    pub fn forward(&mut self, writer: &mut impl Write) -> Result<()> {
        if let Some(file) = &mut self.spill {
            file.rewind()?;
            ensure!(io::copy(file, writer)? == self.length, "incomplete spill");
        } else {
            writer.write_all(&self.bytes)?;
        }
        writer.flush()?;
        Ok(())
    }

    pub fn recycle(self) -> Vec<u8> {
        self.bytes
    }
}

// On spilled frames, bound parser scratch space as well as the transport
// buffer. Count envelope bytes and keys, not tool text. serde remains the
// authority for JSON validity; this scanner only enforces resource limits.
#[derive(Default)]
struct Budget {
    depth: u16,
    quoted: bool,
    escaped: bool,
    key: bool,
    metadata: usize,
}

impl Budget {
    fn check(&mut self, part: &[u8]) -> Result<()> {
        for &b in part {
            if self.depth <= 1 || (self.depth == 2 && self.key) {
                self.metadata += 1;
                ensure!(self.metadata <= INLINE, "oversized response envelope");
            }
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            match b {
                b'"' => self.quoted = true,
                b'{' | b'[' => {
                    self.depth += 1;
                    ensure!(self.depth <= 128, "response nested too deeply");
                    if self.depth == 2 {
                        self.key = b == b'{';
                    }
                }
                b'}' | b']' => {
                    self.depth = self
                        .depth
                        .checked_sub(1)
                        .context("invalid response nesting")?
                }
                b':' if self.depth == 2 => self.key = false,
                b',' if self.depth == 2 => self.key = true,
                _ => {}
            }
        }
        Ok(())
    }
}

// serde's ignored values can skip byte validation when parsing a reader.
// Keep at most the suffix of one UTF-8 code point across reads.
#[derive(Default)]
struct Utf8 {
    carry: [u8; 4],
    used: usize,
}

impl Utf8 {
    fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        while self.used > 0 && !bytes.is_empty() {
            self.carry[self.used] = bytes[0];
            bytes = &bytes[1..];
            self.used += 1;
            match str::from_utf8(&self.carry[..self.used]) {
                Ok(_) => self.used = 0,
                Err(e) if e.error_len().is_none() && self.used < 4 => {}
                Err(e) => return Err(e.into()),
            }
        }
        if let Err(e) = str::from_utf8(bytes) {
            ensure!(e.error_len().is_none(), "invalid UTF-8");
            let tail = &bytes[e.valid_up_to()..];
            self.used = tail.len();
            self.carry[..self.used].copy_from_slice(tail);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Id;

    #[test]
    fn byte_exact_spill_id_last_utf8_boundaries_and_crlf() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let raw = format!(
            "{{\"result\":{{\"text\":\"{}\"}}, \"jsonrpc\":\"2.0\", \"id\":\"7\"}}\r\n",
            "a中🙂".repeat(INLINE / 4)
        );
        let mut input = BufReader::with_capacity(509, raw.as_bytes());
        let mut frame = Frame::receive(&mut input, vec![], dir.path(), &AtomicBool::new(false))?
            .context("missing complete frame")?;
        assert!(frame.spill.is_some());
        assert_eq!(frame.inspect()?.id, Some(Id::Text("7".into())));
        let mut output = vec![];
        frame.forward(&mut output)?;
        assert_eq!(output, raw.as_bytes());
        drop(frame);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn never_release_a_partial_or_invalid_frame() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dirty = AtomicBool::new(false);
        let mut cut = &b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":"[..];
        assert!(Frame::receive(&mut cut, vec![], dir.path(), &dirty).is_err());
        assert!(dirty.load(Ordering::Acquire));
        let mut bad = &b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":}\n"[..];
        let mut frame = Frame::receive(&mut bad, vec![], dir.path(), &dirty)?
            .context("missing malformed frame")?;
        assert!(frame.inspect().is_err());
        Ok(())
    }
}
