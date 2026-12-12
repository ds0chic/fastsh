//! Bounded byte capture shared by direct builtins, shell pipes and Win32 IOCP.

use std::io::{self, Write};

pub(crate) const MAX_PIPE_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Retain a prefix, but consume every chunk so producers can drain to EOF.
pub(crate) struct CappedWriter {
    buf: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedWriter {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        let take = chunk.len().min(self.cap - self.buf.len());
        self.buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            self.truncated = true;
        }
    }

    /// Raw pipe readers preserve the prefix byte-for-byte, even mid-codepoint.
    pub(crate) fn into_raw_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Before decoding, discard only a partial UTF-8 suffix caused by the cap.
    /// Invalid bytes elsewhere must still reach the legacy/binary decoder.
    pub(crate) fn into_vec(mut self) -> Vec<u8> {
        // A partial UTF-8 code point cannot end in ASCII. Avoid validating
        // the entire capture for the common case of a truncated plain log.
        if self.truncated && self.buf.last().is_some_and(|byte| !byte.is_ascii()) {
            if let Err(err) = std::str::from_utf8(&self.buf) {
                if err.error_len().is_none() {
                    self.buf.truncate(err.valid_up_to());
                }
            }
        }
        self.buf
    }

    #[cfg(test)]
    pub(crate) fn was_truncated(&self) -> bool {
        self.truncated
    }
}

impl Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.push(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_boundaries_do_not_change_raw_or_decoded_prefixes() {
        let text = "aé日🦀z";
        let bytes = text.as_bytes();
        for cap in 0..=bytes.len() + 1 {
            for split in 0..=bytes.len() {
                let mut raw = CappedWriter::new(cap);
                let mut decoded = CappedWriter::new(cap);
                for chunk in [&bytes[..split], &[], &bytes[split..]] {
                    raw.push(chunk);
                    assert_eq!(decoded.write(chunk).unwrap(), chunk.len());
                }
                let end = cap.min(bytes.len());
                assert_eq!(raw.was_truncated(), cap < bytes.len());
                assert_eq!(raw.into_raw_bytes(), &bytes[..end]);
                let valid_end = (0..=end).rev().find(|&i| text.is_char_boundary(i)).unwrap();
                assert_eq!(decoded.into_vec(), &bytes[..valid_end]);
            }
        }
    }

    #[test]
    fn incomplete_input_and_non_utf8_data_are_not_repaired() {
        for (cap, input, expected) in [
            (2, &[b'a', 0xe6][..], &[b'a', 0xe6][..]),
            (2, &[0xff, 0xe6, 0x97][..], &[0xff, 0xe6][..]),
        ] {
            let mut writer = CappedWriter::new(cap);
            writer.push(input);
            assert_eq!(writer.into_vec(), expected);
        }
    }
}
