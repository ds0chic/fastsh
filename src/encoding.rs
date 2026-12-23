use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::Ordering;

use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext, ShellPipeReader};
use encoding_rs::{CoderResult, DecoderResult, Encoder, EncoderResult, Encoding, UTF_16BE, UTF_16LE, UTF_8};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_searcher::Encoding as GrepEncoding;

use crate::args::{FlagSpec, ParseOptions, PosixArgParser};
use crate::atomic_fs::SafeAtomicFile;
use crate::shell::fence::{is_stdin, std_stream, StdStream};
use crate::shell::{arg_strings, ExecCtx, PathAccess, ShellPipeWriterAdapter, ShellWriteLine};

/// Adapters bridging `deno_task_shell` pipe handles (which expose inherent `read`/`write_all`)
/// to `std::io::Read` / `std::io::Write` for true streaming without buffering.
pub(crate) struct PipeReaderAdapter(pub(crate) ShellPipeReader);

impl Read for PipeReaderAdapter {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}


/// Bounded prefix size used to sniff UTF-8 vs fallback encodings without reading whole files.
pub(crate) const FALLBACK_PROBE_BYTES: usize = 64 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IconvTargetFlags {
    ignore: bool,
    translit: bool,
}

fn split_encoding_suffixes(label: &str) -> (&str, IconvTargetFlags) {
    let mut base = label.trim();
    let mut flags = IconvTargetFlags::default();
    loop {
        let lower = base.to_ascii_lowercase();
        if lower.ends_with("//ignore") {
            flags.ignore = true;
            base = base[..base.len() - "//ignore".len()].trim_end();
        } else if lower.ends_with("//translit") {
            flags.translit = true;
            base = base[..base.len() - "//translit".len()].trim_end();
        } else {
            break;
        }
    }
    (base, flags)
}

/// Explicit encoding mode requested by `-E/--encoding` or defaulted to automatic handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodingMode {
    /// Default UTF-8 search with BOM sniffing and optional `FASTSH_FALLBACK_ENCODING`.
    Auto,
    /// Disable BOM sniffing and fallback transcoding (`-E none`).
    None,
    /// Force transcoding (or strict UTF-8 without fallback) using a concrete encoding.
    Explicit(&'static Encoding),
}

impl EncodingMode {
    pub(crate) fn bom_sniffing(self) -> bool {
        matches!(self, Self::Auto) || matches!(self, Self::Explicit(enc) if enc == UTF_8)
    }
}

/// Resolves an `-E/--encoding` label (WHATWG labels plus common Windows code-page aliases).
///
/// Supports optional `iconv`-style `//IGNORE` / `//TRANSLIT` suffixes and rejects
/// `"replacement"` / `"iso-2022-kr"` replacement encodings to match `grep-searcher`.
pub(crate) fn resolve_encoding_mode(label: &str) -> Result<EncodingMode, String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Ok(EncodingMode::Auto);
    }
    let (base, _) = split_encoding_suffixes(trimmed);
    let norm = base.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return Err(format!("unsupported encoding '{label}'"));
    }
    if norm == "auto" {
        return Ok(EncodingMode::Auto);
    }
    if norm == "none" {
        return Ok(EncodingMode::None);
    }
    let mapped = match norm.as_str() {
        "cp932" | "ms932" | "windows-31j" | "sjis" | "shift_jis" | "shift-jis" => {
            Some(encoding_rs::SHIFT_JIS)
        }
        "cp936" | "ms936" | "gbk" | "gb2312" => Some(encoding_rs::GBK),
        "gb18030" => Some(encoding_rs::GB18030),
        "cp949" | "ms949" | "euc-kr" | "euckr" => Some(encoding_rs::EUC_KR),
        "cp950" | "ms950" | "big5" => Some(encoding_rs::BIG5),
        "euc-jp" | "eucjp" => Some(encoding_rs::EUC_JP),
        "cp1252" | "latin1" | "iso-8859-1" => Some(encoding_rs::WINDOWS_1252),
        "utf8" | "utf-8" => Some(UTF_8),
        "utf16le" | "utf-16le" => Some(UTF_16LE),
        "utf16be" | "utf-16be" => Some(UTF_16BE),
        other => Encoding::for_label_no_replacement(other.as_bytes()),
    };
    mapped
        .map(EncodingMode::Explicit)
        .ok_or_else(|| format!("unsupported encoding '{label}'"))
}

/// Resolves a concrete encoding for `iconv -f`/`-t` (rejects `"auto"` and `"none"`).
pub(crate) fn resolve_concrete_encoding(label: &str) -> Result<&'static Encoding, String> {
    match resolve_encoding_mode(label)? {
        EncodingMode::Explicit(enc) => Ok(enc),
        EncodingMode::Auto | EncodingMode::None => Err(format!("unsupported encoding '{label}'")),
    }
}

/// Converts a concrete `encoding_rs` encoding into a `grep_searcher::Encoding`.
///
/// Returns `None` for UTF-8 because `grep_searcher` searches UTF-8 natively without transcoding.
pub(crate) fn to_grep_encoding(enc: &'static Encoding) -> Option<GrepEncoding> {
    if enc == UTF_8 {
        None
    } else {
        GrepEncoding::new(enc.name()).ok()
    }
}

/// Reads the search fallback encoding from a shell env map or process env fallback.
///
/// An explicit `FASTSH_FALLBACK_ENCODING` wins, an explicitly disabled value stays disabled,
/// and an unset value uses the active Windows console/OEM/CJK-ACP code page, matching
/// [`decode_bytes_smart`].
///
/// When `env` is `Some(map)`, only the shell env map is consulted so `unset` / `env -i`
/// cannot resurrect a host `FASTSH_FALLBACK_ENCODING`. When `env` is `None`, the process
/// environment is consulted directly.
pub(crate) fn fallback_encoding_from_env_map(
    env: Option<&HashMap<OsString, OsString>>,
) -> Option<&'static Encoding> {
    let pref = fallback_preference_from_env_map(env);
    let sys = if matches!(pref, FallbackPreference::Unset) {
        system_console_encoding()
    } else {
        None
    };
    fallback_encoding_with_system(pref, sys)
}

/// Maps a [`FallbackPreference`] to the streaming line decoder plan: explicit preferences
/// force their encoding, unset uses the active Windows code page as fallback, and disabled
/// keeps raw bytes. This only maps the preference. It does not mirror
/// [`decode_bytes_smart`] decoding. That path returns valid UTF-8 input before any
/// explicit encoding applies. The streaming decoder forces the explicit encoding
/// even when the input is valid UTF-8.
pub(crate) fn streaming_encoding_plan(
    pref: FallbackPreference,
) -> (EncodingMode, Option<&'static Encoding>) {
    match pref {
        FallbackPreference::Explicit(enc) => (EncodingMode::Explicit(enc), None),
        FallbackPreference::Unset => (EncodingMode::Auto, system_console_encoding()),
        FallbackPreference::Disabled => (EncodingMode::None, None),
    }
}

/// Counts invalid UTF-8 sequences with the same per-error walk as
/// `decode_utf8_lossy_counted`, for callers that stream decoded lines instead of
/// materializing the whole text.
pub(crate) fn count_invalid_utf8_sequences(bytes: &[u8]) -> usize {
    let mut rest = bytes;
    let mut invalid = 0usize;
    loop {
        match std::str::from_utf8(rest) {
            Ok(_) => break,
            Err(err) => {
                invalid += 1;
                match err.error_len() {
                    Some(len) => rest = &rest[err.valid_up_to() + len..],
                    None => break,
                }
            }
        }
    }
    invalid
}

/// Converts one streamed line segment to text, stripping a single trailing `\r` when the
/// segment was newline-terminated. This matches `str::lines` segmentation exactly.
pub(crate) fn line_segment_lossy(seg: &[u8], terminated: bool) -> std::borrow::Cow<'_, str> {
    let seg = if terminated && seg.last() == Some(&b'\r') {
        &seg[..seg.len() - 1]
    } else {
        seg
    };
    String::from_utf8_lossy(seg)
}

/// Maps `pref` to a fallback encoding, using `sys_fallback` only when the preference is unset.
fn fallback_encoding_with_system(
    pref: FallbackPreference,
    sys_fallback: Option<&'static Encoding>,
) -> Option<&'static Encoding> {
    match pref {
        FallbackPreference::Explicit(enc) => Some(enc),
        FallbackPreference::Unset => sys_fallback,
        FallbackPreference::Disabled => None,
    }
}

/// Tri-state fallback encoding preference resolved from `FASTSH_FALLBACK_ENCODING`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallbackPreference {
    /// Explicit non-UTF-8 fallback encoding requested via `FASTSH_FALLBACK_ENCODING`.
    Explicit(&'static Encoding),
    /// Explicitly disabled (`none`, `utf-8`, empty, or invalid value in env).
    Disabled,
    /// Not set in the effective environment — callers may apply active Windows codepage fallback.
    Unset,
}

/// Resolves `FASTSH_FALLBACK_ENCODING` into a tri-state [`FallbackPreference`].
pub(crate) fn fallback_preference_from_env_map(
    env: Option<&HashMap<OsString, OsString>>,
) -> FallbackPreference {
    if let Some(map) = env {
        fallback_preference_from_env_with_host(Some(map), None)
    } else {
        let host = std::env::var("FASTSH_FALLBACK_ENCODING").ok();
        fallback_preference_from_env_with_host(None, host.as_deref())
    }
}

fn fallback_preference_from_env_with_host(
    env: Option<&HashMap<OsString, OsString>>,
    host_fallback: Option<&str>,
) -> FallbackPreference {
    let raw = match env {
        Some(map) => match find_env_var_ci(map, "FASTSH_FALLBACK_ENCODING") {
            Some(v) => v,
            None => return FallbackPreference::Unset,
        },
        None => match host_fallback {
            Some(v) => v.to_string(),
            None => return FallbackPreference::Unset,
        },
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FallbackPreference::Disabled;
    }
    match resolve_encoding_mode(trimmed) {
        Ok(EncodingMode::Explicit(enc)) if enc != UTF_8 => FallbackPreference::Explicit(enc),
        Ok(EncodingMode::Auto) => FallbackPreference::Unset,
        _ => FallbackPreference::Disabled,
    }
}

#[cfg(test)]
fn fallback_encoding_from_env_with_host(
    env: Option<&HashMap<OsString, OsString>>,
    host_fallback: Option<&str>,
) -> Option<&'static Encoding> {
    match fallback_preference_from_env_with_host(env, host_fallback) {
        FallbackPreference::Explicit(enc) => Some(enc),
        FallbackPreference::Disabled | FallbackPreference::Unset => None,
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleOutputCP() -> u32;
    fn GetOEMCP() -> u32;
    fn GetACP() -> u32;
}

/// Maps a Windows code page identifier to its corresponding `encoding_rs` encoding.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_codepage_to_encoding(cp: u32) -> Option<&'static Encoding> {
    match cp {
        866 => Some(encoding_rs::IBM866),
        874 => Some(encoding_rs::WINDOWS_874),
        932 => Some(encoding_rs::SHIFT_JIS),
        936 => Some(encoding_rs::GBK),
        949 => Some(encoding_rs::EUC_KR),
        950 => Some(encoding_rs::BIG5),
        1250 => Some(encoding_rs::WINDOWS_1250),
        1251 => Some(encoding_rs::WINDOWS_1251),
        1252 => Some(encoding_rs::WINDOWS_1252),
        1253 => Some(encoding_rs::WINDOWS_1253),
        1254 => Some(encoding_rs::WINDOWS_1254),
        1255 => Some(encoding_rs::WINDOWS_1255),
        1256 => Some(encoding_rs::WINDOWS_1256),
        1257 => Some(encoding_rs::WINDOWS_1257),
        1258 => Some(encoding_rs::WINDOWS_1258),
        54936 => Some(encoding_rs::GB18030),
        _ => None,
    }
}

/// Picks an automatic Windows fallback encoding from `(GetConsoleOutputCP, GetOEMCP, GetACP)`.
///
/// - Attached non-UTF-8 console code page wins first (e.g. `chcp 936`, `932`, `949`, `950`, `1252`).
/// - Detached MCP stdio (`console_cp == 0`) or UTF-8 consoles (`65001`) fall back to a mapped
///   OEM code page (`932`/`936`/`949`/`950`/`866`/`874`) or a CJK MBCS ANSI code page, avoiding
///   blindly treating invalid UTF-8 as single-byte Windows-1252 on Western CP437/65001 hosts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn detect_windows_codepage_encoding(
    console_cp: u32,
    oem_cp: u32,
    acp: u32,
) -> Option<&'static Encoding> {
    if console_cp != 0 && console_cp != 65001 {
        if let Some(enc) = windows_codepage_to_encoding(console_cp) {
            return Some(enc);
        }
    }
    if oem_cp != 0 && oem_cp != 65001 {
        if let Some(enc) = windows_codepage_to_encoding(oem_cp) {
            return Some(enc);
        }
    }
    if matches!(acp, 932 | 936 | 949 | 950 | 54936) {
        return windows_codepage_to_encoding(acp);
    }
    None
}

/// Returns the active Windows console/OEM/CJK-ACP fallback encoding, if any.
pub(crate) fn system_console_encoding() -> Option<&'static Encoding> {
    #[cfg(windows)]
    {
        let (console_cp, oem_cp, acp) = unsafe { (GetConsoleOutputCP(), GetOEMCP(), GetACP()) };
        detect_windows_codepage_encoding(console_cp, oem_cp, acp)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Decoded UTF-8 text together with lossy-replacement diagnostics.
pub(crate) struct DecodedText {
    pub text: String,
    /// Number of invalid UTF-8 byte sequences replaced with `U+FFFD` (excluding binary NUL streams
    /// and literal `U+FFFD` sequences already present in the input).
    pub invalid_sequences: usize,
    /// `true` when the raw payload was non-UTF-8, non-UTF-16 binary data (contains NUL bytes)
    /// and had to fall back to lossy UTF-8 replacement.
    pub is_binary: bool,
}

fn decode_utf8_lossy_counted(
    bytes: &[u8],
    report_replacements: bool,
    is_binary: bool,
) -> DecodedText {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    let mut invalid_sequences = 0usize;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let (valid, after) = rest.split_at(err.valid_up_to());
                // SAFETY: `valid_up_to()` is guaranteed to be a valid UTF-8 prefix.
                out.push_str(unsafe { std::str::from_utf8_unchecked(valid) });
                out.push('\u{FFFD}');
                if report_replacements {
                    invalid_sequences += 1;
                }
                match err.error_len() {
                    Some(len) => rest = &after[len..],
                    None => break,
                }
            }
        }
    }
    DecodedText {
        text: out,
        invalid_sequences,
        is_binary,
    }
}

fn decode_utf16_bom_body(body: &[u8], enc: &'static Encoding) -> Option<String> {
    if body.is_empty() {
        return Some(String::new());
    }
    let probe = &body[..body.len().min(FALLBACK_PROBE_BYTES)];
    let complete = body.len() <= FALLBACK_PROBE_BYTES;
    let mut decoder = enc.new_decoder_without_bom_handling();
    let mut src = probe;
    let mut scratch = String::with_capacity(probe.len().clamp(16, 8192));
    loop {
        scratch.clear();
        let (res, read) = decoder.decode_to_string_without_replacement(src, &mut scratch, complete);
        if memchr::memchr(0, scratch.as_bytes()).is_some() {
            return None;
        }
        src = &src[read..];
        match res {
            encoding_rs::DecoderResult::InputEmpty => break,
            encoding_rs::DecoderResult::OutputFull if read == 0 => return None,
            encoding_rs::DecoderResult::OutputFull => continue,
            encoding_rs::DecoderResult::Malformed(_, _) => return None,
        }
    }
    let (cow, _) = enc.decode_without_bom_handling(body);
    Some(cow.into_owned())
}

fn decode_utf16_if_text(body: &[u8], enc: &'static Encoding) -> Option<String> {
    if !probe_needs_fallback(
        &body[..body.len().min(FALLBACK_PROBE_BYTES)],
        body.len() <= FALLBACK_PROBE_BYTES,
        enc,
        false,
    ) {
        return None;
    }
    let (cow, _) = enc.decode_without_bom_handling(body);
    Some(cow.into_owned())
}

/// Whether `line` is UTF-8 beyond reasonable doubt. Text in `fallback` can be valid
/// UTF-8 by accident: "目录" in GBK, "羞恥" in Shift_JIS, "только" in IBM866.
///
/// Those accidents hardly ever have continuation bytes 80-9F: GB2312, EUC-KR and Big5
/// have no such trail bytes, and single-byte code pages keep capitals or symbols there.
/// Most CJK, Cyrillic, Greek and Arabic characters have one in UTF-8. So one of them is
/// taken as proof if there is another, or another character of three bytes. The other
/// proof is that `fallback` cannot decode the line.
fn is_surely_utf8(line: &str, fallback: &'static Encoding) -> bool {
    !line.is_ascii()
        && (looks_only_like_utf8(line)
            || fallback
                .decode_without_bom_handling_and_without_replacement(line.as_bytes())
                .is_none())
}

fn looks_only_like_utf8(text: &str) -> bool {
    let mut low = false;
    let mut count = 0;
    text.chars().any(|c| {
        let has_low = c.encode_utf8(&mut [0; 4]).bytes().any(|b| (0x80..=0x9F).contains(&b));
        low |= has_low;
        count += usize::from(has_low || c >= '\u{800}');
        low && count >= 2
    })
}

/// Whether `line` is UTF-8 whose last character is incomplete, as after a cut at a
/// fixed byte count. A line that merely might be is not one.
fn is_cut_utf8(line: &[u8]) -> bool {
    match std::str::from_utf8(line) {
        Ok(_) => false,
        Err(e) => {
            e.error_len().is_none()
                && std::str::from_utf8(&line[..e.valid_up_to()]).is_ok_and(looks_only_like_utf8)
        }
    }
}

/// Number of bytes at the end of `bytes` that begin a UTF-8 character which is still to
/// be completed. Zero unless the last line is UTF-8 for certain. `starts_in_utf8` says that
/// `bytes` go on with such a line.
pub(crate) fn open_utf8_tail(bytes: &[u8], starts_in_utf8: bool) -> usize {
    let start = memchr::memrchr(b'\n', bytes).map_or(0, |pos| pos + 1);
    let line = &bytes[start..];
    let is_utf8 = starts_in_utf8 && start == 0;
    match std::str::from_utf8(line) {
        Err(e) if is_cut_utf8(line) || (is_utf8 && e.error_len().is_none()) => line.len() - e.valid_up_to(),
        _ => 0,
    }
}

/// Splits text into runs of whole valid UTF-8 lines (`Ok`) and single lines that are
/// not valid UTF-8 (`Err`). No supported encoding uses 0x0A inside a character.
struct Utf8Runs<'a>(&'a [u8]);

impl<'a> Iterator for Utf8Runs<'a> {
    type Item = Result<&'a str, &'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.0;
        let valid = match std::str::from_utf8(bytes) {
            Ok("") => return None,
            Ok(text) => {
                self.0 = &[];
                return Some(Ok(text));
            }
            Err(e) => &bytes[..e.valid_up_to()],
        };
        let start = memchr::memrchr(b'\n', valid).map_or(0, |pos| pos + 1);
        if start > 0 {
            self.0 = &bytes[start..];
            // SAFETY: a prefix of `valid` that ends after an ASCII byte.
            return Some(Ok(unsafe { std::str::from_utf8_unchecked(&bytes[..start]) }));
        }
        let end = memchr::memchr(b'\n', bytes).map_or(bytes.len(), |pos| pos + 1);
        let (line, rest) = bytes.split_at(end);
        self.0 = rest;
        Some(Err(line))
    }
}

/// The lines of `text` that are not plain ASCII, without searching for all the others.
fn non_ascii_lines(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let bytes = text.as_bytes();
        let at = Encoding::ascii_valid_up_to(bytes);
        if at == bytes.len() {
            return None;
        }
        let start = memchr::memrchr(b'\n', &bytes[..at]).map_or(0, |pos| pos + 1);
        let end = memchr::memchr(b'\n', &bytes[at..]).map_or(bytes.len(), |pos| at + pos);
        let line = &text[start..end];
        text = &text[end..];
        Some(line)
    })
}

fn without_line_end(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Whether text that is not valid UTF-8 as a whole holds lines that surely are, and
/// so has to be decoded line by line. One such line or a byte order mark decides for the
/// whole text; a text without any is wholly in `fallback`, whatever single lines look like.
fn has_utf8_lines(bytes: &[u8], fallback: &'static Encoding) -> bool {
    has_bom(bytes) == Some(3)
        || Utf8Runs(bytes).any(|run| match run {
            Ok(text) => non_ascii_lines(text).any(|line| is_surely_utf8(line, fallback)),
            Err(line) => is_cut_utf8(without_line_end(line)),
        })
}

/// Decodes raw bytes to UTF-8 text strictly first, falling back to UTF-16 BOM, explicit
/// `FASTSH_FALLBACK_ENCODING`, or an optional system console/OEM/MBCS encoding before
/// resorting to lossy `U+FFFD` replacement. Text that mixes UTF-8 lines with lines in
/// the fallback encoding is decoded line by line, see [`has_utf8_lines`].
pub(crate) fn decode_bytes_with_system_fallback(
    bytes: &[u8],
    pref: FallbackPreference,
    sys_fallback: Option<&'static Encoding>,
) -> DecodedText {
    decode_bytes_with_system_fallback_and_encoding(bytes, pref, sys_fallback).0
}

/// Detected source text encoding for lossless in-place round-trips (e.g. `sed -i`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceEncoding {
    Utf8,
    Utf16Le { bom: bool },
    Utf16Be { bom: bool },
    Codepage(&'static Encoding),
    /// Lines in UTF-8 next to lines in a code page. Cannot be encoded back.
    Mixed,
}

/// Decodes raw bytes with `pref` and optional live Windows console/OEM/CJK-ACP fallback,
/// also returning the detected `SourceEncoding` so in-place editors can re-encode back
/// without silently changing file encoding or stripping BOMs.
pub(crate) fn decode_bytes_smart_with_encoding(
    bytes: &[u8],
    pref: FallbackPreference,
    allow_os_codepage: bool,
) -> (DecodedText, SourceEncoding) {
    let sys = if allow_os_codepage && matches!(pref, FallbackPreference::Unset) {
        system_console_encoding()
    } else {
        None
    };
    decode_bytes_with_system_fallback_and_encoding(bytes, pref, sys)
}

fn decode_bytes_with_system_fallback_and_encoding(
    bytes: &[u8],
    pref: FallbackPreference,
    sys_fallback: Option<&'static Encoding>,
) -> (DecodedText, SourceEncoding) {
    if bytes.is_empty() {
        return (
            DecodedText {
                text: String::new(),
                invalid_sequences: 0,
                is_binary: false,
            },
            SourceEncoding::Utf8,
        );
    }

    if let FallbackPreference::Explicit(enc) = pref {
        if is_utf16_encoding(enc)
            && !bytes.starts_with(&[0xFF, 0xFE])
            && !bytes.starts_with(&[0xFE, 0xFF])
            && memchr::memchr(0, &bytes[..bytes.len().min(FALLBACK_PROBE_BYTES)]).is_some()
        {
            if let Some(decoded) = decode_utf16_if_text(bytes, enc) {
                let src_enc = if std::ptr::eq(enc, UTF_16LE) {
                    SourceEncoding::Utf16Le { bom: false }
                } else {
                    SourceEncoding::Utf16Be { bom: false }
                };
                return (
                    DecodedText {
                        text: decoded,
                        invalid_sequences: 0,
                        is_binary: false,
                    },
                    src_enc,
                );
            }
        }
    }

    let err_offset = match std::str::from_utf8(bytes) {
        Ok(valid) => {
            return (
                DecodedText {
                    text: valid.to_string(),
                    invalid_sequences: 0,
                    is_binary: false,
                },
                SourceEncoding::Utf8,
            );
        }
        Err(err) => err.valid_up_to(),
    };

    if bytes.starts_with(&[0xFF, 0xFE]) {
        if let Some(decoded) = decode_utf16_bom_body(&bytes[2..], UTF_16LE) {
            return (
                DecodedText {
                    text: decoded,
                    invalid_sequences: 0,
                    is_binary: false,
                },
                SourceEncoding::Utf16Le { bom: true },
            );
        }
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        if let Some(decoded) = decode_utf16_bom_body(&bytes[2..], UTF_16BE) {
            return (
                DecodedText {
                    text: decoded,
                    invalid_sequences: 0,
                    is_binary: false,
                },
                SourceEncoding::Utf16Be { bom: true },
            );
        }
    }

    if let FallbackPreference::Explicit(enc) = pref {
        if is_utf16_encoding(enc) {
            let (cow, had_errors) = enc.decode_without_bom_handling(bytes);
            return (
                DecodedText {
                    text: cow.into_owned(),
                    invalid_sequences: usize::from(had_errors && !has_nul_near(bytes, err_offset)),
                    is_binary: false,
                },
                if enc == UTF_16LE {
                    SourceEncoding::Utf16Le { bom: false }
                } else {
                    SourceEncoding::Utf16Be { bom: false }
                },
            );
        }
    }

    let mut decoder = BlockDecoder::with_system_fallback(pref, sys_fallback);
    let decoded = decoder.decode_from_error(bytes, err_offset);
    let src_enc = match (decoder.fallback, decoder.other_lines) {
        (Some(_), _) if decoder.has_utf8 => SourceEncoding::Mixed,
        (Some(enc), Some(OtherLines::Fallback)) => SourceEncoding::Codepage(enc),
        _ => SourceEncoding::Utf8,
    };
    (decoded, src_enc)
}

/// Whether there is a NUL byte in the first bytes or after the first error.
fn has_nul_near(bytes: &[u8], err_offset: usize) -> bool {
    memchr::memchr(0, &bytes[..bytes.len().min(FALLBACK_PROBE_BYTES)]).is_some()
        || memchr::memchr(0, error_window(bytes, err_offset)).is_some()
}

fn error_window(bytes: &[u8], err_offset: usize) -> &[u8] {
    &bytes[err_offset..err_offset.saturating_add(FALLBACK_PROBE_BYTES).min(bytes.len())]
}

/// Encodes edited text back into its detected `SourceEncoding` without silent lossy conversion.
pub(crate) fn encode_text_for_source(text: &str, enc: SourceEncoding) -> Result<Vec<u8>, String> {
    match enc {
        SourceEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        SourceEncoding::Mixed => Err("text mixes UTF-8 lines with another encoding".to_string()),
        SourceEncoding::Utf16Le { bom } => {
            let mut out = Vec::with_capacity(text.len() * 2 + if bom { 2 } else { 0 });
            if bom {
                out.extend_from_slice(&[0xFF, 0xFE]);
            }
            for u in text.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            Ok(out)
        }
        SourceEncoding::Utf16Be { bom } => {
            let mut out = Vec::with_capacity(text.len() * 2 + if bom { 2 } else { 0 });
            if bom {
                out.extend_from_slice(&[0xFE, 0xFF]);
            }
            for u in text.encode_utf16() {
                out.extend_from_slice(&u.to_be_bytes());
            }
            Ok(out)
        }
        SourceEncoding::Codepage(cp) => {
            let (cow, _, had_unmappable) = cp.encode(text);
            if had_unmappable {
                return Err(format!(
                    "edited text contains characters unrepresentable in {}",
                    cp.name()
                ));
            }
            Ok(cow.into_owned())
        }
    }
}

/// Proves that `decoded` + `src_enc` form a lossless byte-exact round-trip of `raw_bytes`
/// before any in-place text editor (`sed -i`) mutates a file on disk.
pub(crate) fn verify_lossless_source_roundtrip(
    raw_bytes: &[u8],
    decoded: &DecodedText,
    src_enc: SourceEncoding,
) -> Result<(), String> {
    if decoded.is_binary {
        return Err("refusing to edit binary file in-place".to_string());
    }
    if src_enc == SourceEncoding::Mixed {
        return Err(
            "refusing to edit file in-place: it mixes UTF-8 lines with lines in another encoding"
                .to_string(),
        );
    }
    let roundtrip_exact = decoded.invalid_sequences == 0
        && match src_enc {
            SourceEncoding::Utf8 => decoded.text.as_bytes() == raw_bytes,
            _ => encode_text_for_source(&decoded.text, src_enc)
                .is_ok_and(|reencoded| reencoded == raw_bytes),
        };
    if !roundtrip_exact {
        return Err(
            "refusing to edit non-UTF-8 file in-place without lossless encoding (set FASTSH_FALLBACK_ENCODING=<enc>)"
                .to_string(),
        );
    }
    Ok(())
}

/// Decodes raw bytes with `pref` and optional live Windows console/OEM/CJK-ACP fallback.
pub(crate) fn decode_bytes_smart(
    bytes: &[u8],
    pref: FallbackPreference,
    allow_os_codepage: bool,
) -> DecodedText {
    let sys = if allow_os_codepage && matches!(pref, FallbackPreference::Unset) {
        system_console_encoding()
    } else {
        None
    };
    decode_bytes_with_system_fallback(bytes, pref, sys)
}

/// What the lines that are not UTF-8 turned out to be.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OtherLines {
    Fallback,
    /// Not text in the fallback encoding, or there is none: replaced with `U+FFFD`.
    Lossy,
    Binary,
}

/// Decodes piped input that arrives block by block, for builtins that print
/// before end of file. A block holds whole lines, apart from the last one.
///
/// The result is the same as decoding all blocks at once, except that a block cannot
/// know what comes after it: valid UTF-8 without proof (see [`is_surely_utf8`]) follows
/// what has been seen before it, and is UTF-8 if nothing has. 64 KiB of such lines with
/// nothing else before them are taken as proof. The checks on the 64 KiB
/// after the first error end with the block.
#[derive(Clone)]
pub(crate) struct BlockDecoder {
    pref: FallbackPreference,
    fallback: Option<&'static Encoding>,
    /// Some line was surely UTF-8, so every valid line is.
    has_utf8: bool,
    /// Bytes in lines with characters that may be UTF-8, before any that are not.
    unproven: usize,
    /// Decided by the first line that is not valid UTF-8.
    other_lines: Option<OtherLines>,
    reported_error: bool,
    /// NUL bytes do not make the input binary.
    text_mode: bool,
}

impl BlockDecoder {
    /// For `rg` and `grep` without `-E`. `None` if there is no fallback, or one that
    /// cannot be decoded line by line.
    pub(crate) fn for_search(env: Option<&HashMap<OsString, OsString>>, text_mode: bool) -> Option<Self> {
        let decoder = Self::new(fallback_preference_from_env_map(env));
        decoder.fallback.filter(|enc| !is_utf16_encoding(enc))?;
        Some(Self { text_mode, ..decoder })
    }

    pub(crate) fn new(pref: FallbackPreference) -> Self {
        let sys = match pref {
            FallbackPreference::Unset => system_console_encoding(),
            _ => None,
        };
        Self::with_system_fallback(pref, sys)
    }

    fn with_system_fallback(pref: FallbackPreference, sys: Option<&'static Encoding>) -> Self {
        Self {
            pref,
            fallback: fallback_encoding_with_system(pref, sys),
            has_utf8: false,
            unproven: 0,
            other_lines: None,
            reported_error: false,
            text_mode: false,
        }
    }

    /// Whether `first`, the first block, shows input that cannot be decoded line
    /// by line, such as UTF-16. The caller must then read everything first.
    pub(crate) fn needs_whole_input(&self, first: &[u8]) -> bool {
        self.fallback.is_some_and(is_utf16_encoding)
            || memchr::memchr(0, first).is_some()
            || matches!(has_bom(first), Some(2))
    }

    pub(crate) fn decode(&mut self, block: &[u8]) -> DecodedText {
        match self.plain_text(block) {
            Ok(text) => DecodedText {
                text: text.to_string(),
                invalid_sequences: 0,
                is_binary: false,
            },
            Err(err_offset) => self.decode_from_error(block, err_offset),
        }
    }

    /// Decodes a block to be searched. `None` leaves it as it is, because it is UTF-8 or
    /// nothing that can be decoded.
    pub(crate) fn decode_for_search(&mut self, block: &[u8]) -> Option<String> {
        let err_offset = self.plain_text(block).err()?;
        let decoded = self.decode_from_error(block, err_offset);
        match self.other_lines {
            Some(OtherLines::Binary) => None,
            Some(OtherLines::Lossy) if !self.has_utf8 => None,
            _ => Some(decoded.text),
        }
    }

    /// `block` if it is UTF-8, or else where to start decoding.
    fn plain_text<'b>(&mut self, block: &'b [u8]) -> Result<&'b str, usize> {
        // Several times as fast as the standard library if there is much but ASCII.
        let valid_len = Encoding::utf8_valid_up_to(block);
        if valid_len < block.len() || (self.other_lines.is_some() && !self.has_utf8) {
            return Err(valid_len);
        }
        // SAFETY: it has just been checked.
        let text = unsafe { std::str::from_utf8_unchecked(block) };
        if let Some(enc) = self.fallback.filter(|_| !self.has_utf8) {
            // Only valid lines for so long are proof as well, and save the slow search
            // for a better one.
            self.has_utf8 = has_bom(block) == Some(3)
                || non_ascii_lines(text).any(|line| {
                    self.unproven += line.len();
                    self.unproven >= FALLBACK_PROBE_BYTES || is_surely_utf8(line, enc)
                });
        }
        Ok(text)
    }

    fn look_for_utf8(&mut self, block: &[u8]) {
        self.has_utf8 =
            self.has_utf8 || self.fallback.is_some_and(|enc| has_utf8_lines(block, enc));
    }

    /// Decodes a block that is not valid UTF-8 from `err_offset` on, or that follows one.
    fn decode_from_error(&mut self, block: &[u8], err_offset: usize) -> DecodedText {
        if self.other_lines.is_none() && !self.text_mode && has_nul_near(block, err_offset) {
            self.other_lines = Some(OtherLines::Binary);
        }
        let is_binary = self.other_lines == Some(OtherLines::Binary);
        let Some(enc) = self.fallback.filter(|_| !is_binary) else {
            let report = !is_binary && self.pref != FallbackPreference::Disabled;
            return decode_utf8_lossy_counted(block, report, is_binary);
        };
        self.look_for_utf8(block);
        // A guessed encoding has to prove itself on the text after the first error.
        let guessed = self.pref == FallbackPreference::Unset;
        let other_lines = *self.other_lines.get_or_insert_with(|| {
            let window = error_window(block, err_offset);
            let complete = err_offset + window.len() == block.len();
            if guessed && !self.has_utf8 && !probe_needs_fallback(window, complete, enc, self.text_mode) {
                OtherLines::Lossy
            } else {
                OtherLines::Fallback
            }
        });
        if self.has_utf8 {
            return decode_mixed(block, enc, guessed);
        }
        if other_lines == OtherLines::Lossy {
            return decode_utf8_lossy_counted(block, true, false);
        }
        let (cow, had_errors) = enc.decode_without_bom_handling(block);
        let first_error = had_errors && !self.reported_error;
        self.reported_error |= had_errors;
        DecodedText {
            text: cow.into_owned(),
            invalid_sequences: usize::from(first_error),
            is_binary: false,
        }
    }
}

/// Keeps the lines of `bytes` that are UTF-8 and decodes the others with `enc`. A line
/// that is neither is replaced lossily as UTF-8 if `enc` is only a guess.
fn decode_mixed(bytes: &[u8], enc: &'static Encoding, guessed: bool) -> DecodedText {
    let mut text = String::with_capacity(bytes.len());
    let mut invalid_sequences = 0;
    for run in Utf8Runs(bytes) {
        let line = match run {
            Ok(valid) => {
                text.push_str(valid);
                continue;
            }
            Err(line) => line,
        };
        let is_cut = is_cut_utf8(without_line_end(line));
        let (cow, had_errors) = enc.decode_without_bom_handling(line);
        if is_cut || (guessed && had_errors) {
            let lossy = decode_utf8_lossy_counted(line, true, false);
            text.push_str(&lossy.text);
            invalid_sequences += lossy.invalid_sequences;
        } else {
            text.push_str(&cow);
            invalid_sequences += usize::from(had_errors);
        }
    }
    DecodedText {
        text,
        invalid_sequences,
        is_binary: false,
    }
}

/// Zero-copy fast path for owned `Vec<u8>` when already valid UTF-8.
pub(crate) fn decode_vec_smart(
    bytes: Vec<u8>,
    pref: FallbackPreference,
    allow_os_codepage: bool,
) -> DecodedText {
    decode_vec_smart_keeping_raw(bytes, pref, allow_os_codepage, false).0
}

/// Whether `raw` is UTF-16 with a BOM that holds exactly `text`. Then a `U+FFFD` in
/// it was in the file and replaces nothing.
fn is_utf16_of(text: &str, raw: &[u8]) -> bool {
    let (units, to_bytes): (_, fn(u16) -> [u8; 2]) = match raw {
        [0xFF, 0xFE, units @ ..] => (units, u16::to_le_bytes),
        [0xFE, 0xFF, units @ ..] => (units, u16::to_be_bytes),
        _ => return false,
    };
    text.encode_utf16().flat_map(to_bytes).eq(units.iter().copied())
}

/// Like `decode_vec_smart`. With `keep_raw` it also returns the untouched bytes if
/// decoding replaced any with `U+FFFD`, for a redirected CLI stdout to pass on.
/// Those replacements do not count as loss.
pub(crate) fn decode_vec_smart_keeping_raw(
    bytes: Vec<u8>,
    pref: FallbackPreference,
    allow_os_codepage: bool,
    keep_raw: bool,
) -> (DecodedText, Option<Vec<u8>>) {
    if bytes.is_empty() {
        return (
            DecodedText {
                text: String::new(),
                invalid_sequences: 0,
                is_binary: false,
            },
            None,
        );
    }
    let decode = |raw: Vec<u8>| {
        let mut dec = decode_bytes_smart(&raw, pref, allow_os_codepage);
        let kept = (keep_raw
            && dec.text.contains(char::REPLACEMENT_CHARACTER)
            && !is_utf16_of(&dec.text, &raw))
        .then_some(raw);
        if kept.is_some() {
            dec.invalid_sequences = 0;
        }
        (dec, kept)
    };
    let explicit_utf16 =
        matches!(pref, FallbackPreference::Explicit(enc) if is_utf16_encoding(enc));
    if !explicit_utf16 {
        match String::from_utf8(bytes) {
            Ok(text) => {
                return (
                    DecodedText {
                        text,
                        invalid_sequences: 0,
                        is_binary: false,
                    },
                    None,
                );
            }
            Err(err) => return decode(err.into_bytes()),
        }
    }
    decode(bytes)
}

/// Appends a single actionable stderr diagnostic when invalid non-UTF-8 text bytes were
/// lossily replaced with `U+FFFD` at the command boundary.
pub(crate) fn append_lossy_encoding_warning(stderr: &mut String, invalid_sequences: usize) {
    if invalid_sequences == 0 {
        return;
    }
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    let hint = system_console_encoding()
        .map(|e| e.name().to_ascii_lowercase())
        .unwrap_or_else(|| "gbk".to_string());
    stderr.push_str(&format!(
        "[encoding: {invalid_sequences} invalid UTF-8 sequence(s) replaced — set FASTSH_FALLBACK_ENCODING={hint}]\n"
    ));
}

fn find_env_var_ci(map: &HashMap<OsString, OsString>, target: &str) -> Option<String> {
    if let Some(v) = map.get(std::ffi::OsStr::new(target)) {
        return Some(v.to_string_lossy().into_owned());
    }
    map.iter()
        .find(|(k, _)| k.to_str().is_some_and(|s| s.eq_ignore_ascii_case(target)))
        .map(|(_, v)| v.to_string_lossy().into_owned())
}

fn has_bom(bytes: &[u8]) -> Option<usize> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        Some(2)
    } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        Some(3)
    } else {
        None
    }
}

fn is_valid_utf8_prefix(bytes: &[u8], complete: bool) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(e) => !complete && e.error_len().is_none(),
    }
}

pub(crate) fn is_utf16_encoding(enc: &'static Encoding) -> bool {
    enc == UTF_16LE || enc == UTF_16BE
}

/// Returns `true` when `probe` is non-UTF-8 (and non-BOM) text decodable cleanly with `fallback`.
///
/// Only the bounded prefix (`<= FALLBACK_PROBE_BYTES`) needs inspection:
/// - Files starting with a UTF-8/UTF-16 BOM return `false` so `grep-searcher` handles them natively.
/// - Valid UTF-8 prefixes (including truncated multi-byte sequences when `!complete`) return `false`.
/// - Binary files with NUL bytes (for ASCII-compatible fallbacks, or decoded NULs for UTF-16)
///   and inputs with invalid sequences under `fallback` return `false`.
pub(crate) fn probe_needs_fallback(
    probe: &[u8],
    complete: bool,
    fallback: &'static Encoding,
    text_mode: bool,
) -> bool {
    if probe.is_empty() || fallback == UTF_8 || has_bom(probe).is_some() {
        return false;
    }
    let utf16 = is_utf16_encoding(fallback);
    if !utf16 {
        if is_valid_utf8_prefix(probe, complete) {
            return false;
        }
        if !text_mode && memchr::memchr(0, probe).is_some() {
            return false;
        }
    } else if memchr::memchr(0, probe).is_none() && is_valid_utf8_prefix(probe, complete) {
        // Pure UTF-8 without NUL bytes should stay UTF-8, while BOM-less ASCII UTF-16LE/BE
        // contains NUL bytes and must proceed to UTF-16 validation.
        return false;
    }

    let mut decoder = fallback.new_decoder_without_bom_handling();
    let mut src = probe;
    let mut scratch = String::with_capacity(probe.len().clamp(16, 8192));
    loop {
        scratch.clear();
        let (res, read) = decoder.decode_to_string_without_replacement(src, &mut scratch, complete);
        if !text_mode && utf16 && memchr::memchr(0, scratch.as_bytes()).is_some() {
            return false;
        }
        src = &src[read..];
        match res {
            DecoderResult::InputEmpty => return true,
            DecoderResult::OutputFull => {
                if read == 0 {
                    return false;
                }
            }
            DecoderResult::Malformed(_, _) => return false,
        }
    }
}

pub(crate) fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

struct LinePlan {
    active_enc: Option<&'static Encoding>,
    bom_skip: usize,
    skip_binary: bool,
}

fn plan_line_decoding(
    probe: &[u8],
    complete: bool,
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
) -> LinePlan {
    match mode {
        EncodingMode::None => LinePlan {
            active_enc: None,
            bom_skip: 0,
            skip_binary: !text_mode && memchr::memchr(0, probe).is_some(),
        },
        EncodingMode::Explicit(enc) => {
            let bom_skip = if (enc == UTF_16LE && probe.starts_with(&[0xFF, 0xFE]))
                || (enc == UTF_16BE && probe.starts_with(&[0xFE, 0xFF]))
            {
                2
            } else if enc == UTF_8 && probe.starts_with(&[0xEF, 0xBB, 0xBF]) {
                3
            } else {
                0
            };
            let body_probe = &probe[bom_skip..];
            if enc == UTF_8 {
                LinePlan {
                    active_enc: None,
                    bom_skip,
                    skip_binary: !text_mode && memchr::memchr(0, body_probe).is_some(),
                }
            } else {
                let skip_binary =
                    !text_mode && !is_utf16_encoding(enc) && memchr::memchr(0, body_probe).is_some();
                LinePlan {
                    active_enc: Some(enc),
                    bom_skip,
                    skip_binary,
                }
            }
        }
        EncodingMode::Auto => {
            // Gate a UTF-16 BOM on the same probe the pre-streaming decode path
            // used in decode_utf16_if_text, run over the body after the BOM.
            // That path always passed text_mode false, so a clean decode that
            // contains U+0000 also fails here and stays raw. An empty body,
            // a plain UTF-8 body with no NUL byte, and a malformed body fail
            // the probe and stay raw. A lone BOM then counts as one raw line
            // instead of vanishing at EOF. Real UTF-16 text without a decoded
            // NUL passes the probe and still decodes.
            let body_complete = complete || probe.len() < FALLBACK_PROBE_BYTES;
            if probe.starts_with(&[0xFF, 0xFE])
                && probe_needs_fallback(&probe[2..], body_complete, UTF_16LE, false)
            {
                return LinePlan {
                    active_enc: Some(UTF_16LE),
                    bom_skip: 2,
                    skip_binary: false,
                };
            }
            if probe.starts_with(&[0xFE, 0xFF])
                && probe_needs_fallback(&probe[2..], body_complete, UTF_16BE, false)
            {
                return LinePlan {
                    active_enc: Some(UTF_16BE),
                    bom_skip: 2,
                    skip_binary: false,
                };
            }
            if probe.starts_with(&[0xEF, 0xBB, 0xBF]) {
                return LinePlan {
                    active_enc: None,
                    bom_skip: 3,
                    skip_binary: !text_mode && memchr::memchr(0, &probe[3..]).is_some(),
                };
            }
            if let Some(fb) = fallback {
                if probe_needs_fallback(probe, complete, fb, text_mode) {
                    return LinePlan {
                        active_enc: Some(fb),
                        bom_skip: 0,
                        skip_binary: false,
                    };
                }
            }
            LinePlan {
                active_enc: None,
                bom_skip: 0,
                skip_binary: !text_mode && memchr::memchr(0, probe).is_some(),
            }
        }
    }
}

/// `fallback` if the whole lines in `probe` mix UTF-8 with that encoding. Only the lines
/// that are not UTF-8 are to be decoded then, see [`emit_line`].
fn mixed_line_encoding(
    probe: &[u8],
    complete: bool,
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
) -> Option<&'static Encoding> {
    let enc = fallback.filter(|enc| mode == EncodingMode::Auto && !is_utf16_encoding(enc))?;
    let end = if complete {
        probe.len()
    } else {
        memchr::memrchr(b'\n', probe).map_or(0, |pos| pos + 1)
    };
    let lines = &probe[..end];
    let mixed = !is_valid_utf8_prefix(probe, complete)
        && (text_mode || memchr::memchr(0, probe).is_none())
        && has_utf8_lines(lines, enc);
    mixed.then_some(enc)
}

/// Hands `line` on as UTF-8, decoded with `mixed_enc` if it is not UTF-8 already.
fn emit_line<F>(line: &[u8], terminated: bool, mixed_enc: Option<&'static Encoding>, on_line: &mut F)
where
    F: FnMut(&[u8], bool),
{
    if let Some(enc) = mixed_enc {
        if std::str::from_utf8(line).is_err() && !is_cut_utf8(without_line_end(line)) {
            if let Some(text) = enc.decode_without_bom_handling_and_without_replacement(line) {
                return on_line(text.as_bytes(), terminated);
            }
        }
    }
    on_line(line, terminated);
}

fn emit_chunk_lines<F>(chunk: &[u8], line_buf: &mut Vec<u8>, on_line: &mut F)
where
    F: FnMut(&[u8], bool),
{
    let mut start = 0;
    while let Some(pos) = memchr::memchr(b'\n', &chunk[start..]) {
        let end = start + pos;
        let seg = &chunk[start..end];
        if line_buf.is_empty() {
            on_line(seg, true);
        } else {
            line_buf.extend_from_slice(seg);
            on_line(line_buf, true);
            line_buf.clear();
        }
        start = end + 1;
    }
    if start < chunk.len() {
        line_buf.extend_from_slice(&chunk[start..]);
    }
}

/// Streams raw lines as UTF-8 bytes from an in-memory slice (zero allocation on plain UTF-8).
pub(crate) fn for_each_decoded_slice_line<F>(
    slice: &[u8],
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    mut on_line: F,
) where
    F: FnMut(&[u8]),
{
    for_each_decoded_slice_line_impl(slice, mode, fallback, text_mode, |line, _terminated| {
        on_line(line)
    });
}

/// Like [`for_each_decoded_slice_line`], but also reports whether each line was
/// newline-terminated. The final line is unterminated when the input does not end
/// with `\n`, which lets callers reproduce `str::lines` segmentation exactly.
pub(crate) fn for_each_decoded_slice_line_terminated<F>(
    slice: &[u8],
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    on_line: F,
) where
    F: FnMut(&[u8], bool),
{
    for_each_decoded_slice_line_impl(slice, mode, fallback, text_mode, on_line);
}

fn for_each_decoded_slice_line_impl<F>(
    slice: &[u8],
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    mut on_line: F,
) where
    F: FnMut(&[u8], bool),
{
    if slice.is_empty() {
        return;
    }
    let probe = &slice[..slice.len().min(FALLBACK_PROBE_BYTES)];
    let complete = slice.len() <= FALLBACK_PROBE_BYTES;
    let mixed_enc = mixed_line_encoding(probe, complete, mode, fallback, text_mode);
    let fallback = fallback.filter(|_| mixed_enc.is_none());
    let plan = plan_line_decoding(probe, complete, mode, fallback, text_mode);
    if plan.skip_binary {
        return;
    }
    let body = &slice[plan.bom_skip..];
    let Some(enc) = plan.active_enc else {
        let mut start = 0;
        while let Some(pos) = memchr::memchr(b'\n', &body[start..]) {
            let end = start + pos;
            emit_line(&body[start..end], true, mixed_enc, &mut on_line);
            start = end + 1;
        }
        if start < body.len() {
            emit_line(&body[start..], false, mixed_enc, &mut on_line);
        }
        return;
    };

    let mut decoder = enc.new_decoder_without_bom_handling();
    let mut decoded = String::with_capacity(STREAM_CHUNK_BYTES);
    let mut line_buf = Vec::new();
    let mut checked_utf16_bin = text_mode || !is_utf16_encoding(enc);
    for (idx, chunk) in body.chunks(STREAM_CHUNK_BYTES).enumerate() {
        let is_last = (idx + 1) * STREAM_CHUNK_BYTES >= body.len();
        if !feed_decoded_chunk(
            &mut decoder,
            chunk,
            is_last,
            &mut decoded,
            &mut checked_utf16_bin,
            &mut line_buf,
            &mut on_line,
        ) {
            return;
        }
    }
    if !line_buf.is_empty() {
        on_line(&line_buf, false);
    }
}

/// Streams raw lines as UTF-8 bytes from any `Read` source in bounded 64 KiB chunks.
pub(crate) fn for_each_decoded_line<R: Read, F>(
    reader: R,
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(&[u8]),
{
    for_each_decoded_line_impl(reader, mode, fallback, text_mode, |line, _terminated| {
        on_line(line)
    })
}

/// Like [`for_each_decoded_line`], but also reports whether each line was
/// newline-terminated. The final line is unterminated when the input does not end
/// with `\n`, which lets callers reproduce `str::lines` segmentation exactly.
pub(crate) fn for_each_decoded_line_terminated<R: Read, F>(
    reader: R,
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    on_line: F,
) -> io::Result<()>
where
    F: FnMut(&[u8], bool),
{
    for_each_decoded_line_impl(reader, mode, fallback, text_mode, on_line)
}

fn for_each_decoded_line_impl<R: Read, F>(
    mut reader: R,
    mode: EncodingMode,
    fallback: Option<&'static Encoding>,
    text_mode: bool,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(&[u8], bool),
{
    let mut probe_buf = vec![0u8; FALLBACK_PROBE_BYTES + 1];
    let n = read_up_to(&mut reader, &mut probe_buf)?;
    if n == 0 {
        return Ok(());
    }
    let complete = n <= FALLBACK_PROBE_BYTES;
    let probe = &probe_buf[..n.min(FALLBACK_PROBE_BYTES)];
    let mixed_enc = mixed_line_encoding(probe, complete, mode, fallback, text_mode);
    let fallback = fallback.filter(|_| mixed_enc.is_none());
    let plan = plan_line_decoding(probe, complete, mode, fallback, text_mode);
    if plan.skip_binary {
        return Ok(());
    }

    let first_chunk = &probe_buf[plan.bom_skip..n];
    let mut line_buf = Vec::new();

    if let Some(enc) = plan.active_enc {
        let mut decoder = enc.new_decoder_without_bom_handling();
        let mut decoded = String::with_capacity(STREAM_CHUNK_BYTES);
        let mut checked_utf16_bin = text_mode || !is_utf16_encoding(enc);
        if complete {
            if !feed_decoded_chunk(
                &mut decoder,
                first_chunk,
                true,
                &mut decoded,
                &mut checked_utf16_bin,
                &mut line_buf,
                &mut on_line,
            ) {
                return Ok(());
            }
        } else {
            if !feed_decoded_chunk(
                &mut decoder,
                first_chunk,
                false,
                &mut decoded,
                &mut checked_utf16_bin,
                &mut line_buf,
                &mut on_line,
            ) {
                return Ok(());
            }
            let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
            loop {
                let m = read_up_to(&mut reader, &mut chunk)?;
                let is_last = m < STREAM_CHUNK_BYTES;
                if !feed_decoded_chunk(
                    &mut decoder,
                    &chunk[..m],
                    is_last,
                    &mut decoded,
                    &mut checked_utf16_bin,
                    &mut line_buf,
                    &mut on_line,
                ) {
                    return Ok(());
                }
                if is_last {
                    break;
                }
            }
        }
    } else {
        let mut on_line =
            |line: &[u8], terminated: bool| emit_line(line, terminated, mixed_enc, &mut on_line);
        emit_chunk_lines(first_chunk, &mut line_buf, &mut on_line);
        if !complete {
            let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
            loop {
                let m = read_up_to(&mut reader, &mut chunk)?;
                if m == 0 {
                    break;
                }
                emit_chunk_lines(&chunk[..m], &mut line_buf, &mut on_line);
                if m < STREAM_CHUNK_BYTES {
                    break;
                }
            }
        }
        if !line_buf.is_empty() {
            on_line(&line_buf, false);
        }
        return Ok(());
    }

    if !line_buf.is_empty() {
        on_line(&line_buf, false);
    }
    Ok(())
}

fn feed_decoded_chunk<F>(
    decoder: &mut encoding_rs::Decoder,
    chunk: &[u8],
    last: bool,
    decoded: &mut String,
    checked_utf16_bin: &mut bool,
    line_buf: &mut Vec<u8>,
    on_line: &mut F,
) -> bool
where
    F: FnMut(&[u8], bool),
{
    let mut src = chunk;
    loop {
        decoded.clear();
        let (res, read, _) = decoder.decode_to_string(src, decoded, last);
        if !*checked_utf16_bin && !decoded.is_empty() {
            *checked_utf16_bin = true;
            if memchr::memchr(0, decoded.as_bytes()).is_some() {
                return false;
            }
        }
        if !decoded.is_empty() {
            emit_chunk_lines(decoded.as_bytes(), line_buf, on_line);
        }
        src = &src[read..];
        match res {
            CoderResult::InputEmpty => return true,
            CoderResult::OutputFull => {
                if read == 0 {
                    if decoded.capacity() >= 64 * 1024 {
                        return false;
                    }
                    decoded.reserve(64);
                }
            }
        }
    }
}

fn transliterate_unmappable(ch: char) -> Option<&'static str> {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => Some("'"),
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => Some("\""),
        '\u{2010}' | '\u{2011}' | '\u{2013}' | '\u{2212}' => Some("-"),
        '\u{2014}' | '\u{2015}' => Some("--"),
        '\u{2026}' => Some("..."),
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => Some(" "),
        '\u{2022}' => Some("*"),
        '\u{20AC}' => Some("EUR"),
        '\u{2122}' => Some("(TM)"),
        '\u{00A9}' => Some("(C)"),
        '\u{00AE}' => Some("(R)"),
        '\u{00D7}' => Some("x"),
        '\u{00F7}' => Some("/"),
        '\u{2248}' => Some("~="),
        '\u{2260}' => Some("!="),
        '\u{2264}' => Some("<="),
        '\u{2265}' => Some(">="),
        '\u{2190}' => Some("<-"),
        '\u{2192}' => Some("->"),
        _ => None,
    }
}

fn write_encoded_ascii_fallback<W: Write>(
    ascii: &str,
    enc: &mut Encoder,
    out_buf: &mut Vec<u8>,
    writer: &mut W,
) -> Result<(), String> {
    let mut src = ascii;
    loop {
        let (res, read, written) =
            enc.encode_from_utf8_without_replacement(src, out_buf.as_mut_slice(), false);
        if written > 0 {
            writer
                .write_all(&out_buf[..written])
                .map_err(|e| format!("iconv: write error: {e}"))?;
        }
        src = &src[read..];
        match res {
            EncoderResult::InputEmpty => return Ok(()),
            EncoderResult::OutputFull => {
                if read == 0 && written == 0 {
                    out_buf.resize(out_buf.len() * 2, 0);
                }
            }
            EncoderResult::Unmappable(_) => return Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_utf8_chunk<W: Write>(
    text: &str,
    to: &'static Encoding,
    encoder: Option<&mut Encoder>,
    discard_unmappable: bool,
    transliterate: bool,
    last: bool,
    out_buf: &mut Vec<u8>,
    writer: &mut W,
) -> Result<(), String> {
    if to == UTF_8 {
        if !text.is_empty() {
            writer
                .write_all(text.as_bytes())
                .map_err(|e| format!("iconv: write error: {e}"))?;
        }
        return Ok(());
    }
    if to == UTF_16LE || to == UTF_16BE {
        if !text.is_empty() {
            out_buf.clear();
            let be = to == UTF_16BE;
            for unit in text.encode_utf16() {
                let pair = if be { unit.to_be_bytes() } else { unit.to_le_bytes() };
                out_buf.extend_from_slice(&pair);
            }
            writer
                .write_all(out_buf)
                .map_err(|e| format!("iconv: write error: {e}"))?;
        }
        return Ok(());
    }

    let Some(enc) = encoder else {
        return Ok(());
    };
    if out_buf.len() < 4096 {
        out_buf.resize(4096, 0);
    }
    let mut src = text;
    loop {
        let (res, read, written) =
            enc.encode_from_utf8_without_replacement(src, out_buf.as_mut_slice(), last);
        if written > 0 {
            writer
                .write_all(&out_buf[..written])
                .map_err(|e| format!("iconv: write error: {e}"))?;
        }
        src = &src[read..];
        match res {
            EncoderResult::InputEmpty => return Ok(()),
            EncoderResult::OutputFull => {
                if read == 0 && written == 0 {
                    out_buf.resize(out_buf.len() * 2, 0);
                }
            }
            EncoderResult::Unmappable(ch) => {
                if transliterate {
                    let mut fw_buf = [0u8; 1];
                    let replacement = if ('\u{FF01}'..='\u{FF5E}').contains(&ch) {
                        fw_buf[0] = (ch as u32 - 0xFF01 + 0x21) as u8;
                        std::str::from_utf8(&fw_buf).ok()
                    } else {
                        transliterate_unmappable(ch)
                    };
                    if let Some(repl) = replacement {
                        write_encoded_ascii_fallback(repl, enc, out_buf, writer)?;
                        continue;
                    }
                    if !discard_unmappable {
                        write_encoded_ascii_fallback("?", enc, out_buf, writer)?;
                        continue;
                    }
                }
                if !discard_unmappable {
                    return Err(format!(
                        "iconv: cannot convert character '{ch}' (U+{:04X}) to {} (use -c to skip)",
                        ch as u32,
                        to.name()
                    ));
                }
            }
        }
    }
}

/// Streams bytes from `reader` through `from -> to` transcoding directly into `writer` in 64 KiB chunks.
///
/// Strips UTF-16LE/UTF-16BE BOMs cleanly while keeping UTF-8 BOM handling consistent across all flags.
pub(crate) fn transcode_reader<R: Read, W: Write>(
    reader: R,
    writer: W,
    from: &'static Encoding,
    to: &'static Encoding,
    discard_unmappable: bool,
) -> Result<(), String> {
    transcode_reader_opts(reader, writer, from, to, discard_unmappable, false)
}

fn transcode_reader_opts<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    from: &'static Encoding,
    to: &'static Encoding,
    discard_unmappable: bool,
    transliterate: bool,
) -> Result<(), String> {
    let mut decoder = from.new_decoder_without_bom_handling();
    let mut encoder = (to != UTF_8 && to != UTF_16LE && to != UTF_16BE).then(|| to.new_encoder());
    let mut read_buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut decoded = String::with_capacity(STREAM_CHUNK_BYTES);
    let mut out_buf = Vec::with_capacity(8192);

    let needs_utf16_bom_check = is_utf16_encoding(from);
    let mut bom_buf = [0u8; 2];
    let mut bom_len = 0usize;
    let mut bom_resolved = !needs_utf16_bom_check;

    let mut decode_piece = |piece: &[u8], is_last: bool| -> Result<(), String> {
        let mut src = piece;
        loop {
            decoded.clear();
            let (res, read) =
                decoder.decode_to_string_without_replacement(src, &mut decoded, is_last);
            if !decoded.is_empty() {
                encode_utf8_chunk(
                    &decoded,
                    to,
                    encoder.as_mut(),
                    discard_unmappable,
                    transliterate,
                    false,
                    &mut out_buf,
                    &mut writer,
                )?;
            }
            src = &src[read..];
            match res {
                DecoderResult::InputEmpty => break,
                DecoderResult::OutputFull => {
                    if read == 0 {
                        if decoded.capacity() >= 64 * 1024 {
                            return Err(format!("iconv: decode buffer stalled for {}", from.name()));
                        }
                        decoded.reserve(64);
                    }
                }
                DecoderResult::Malformed(_, _) => {
                    if !discard_unmappable {
                        return Err(format!(
                            "iconv: invalid byte sequence for {} (use -c to skip)",
                            from.name()
                        ));
                    }
                }
            }
        }
        if is_last {
            encode_utf8_chunk(
                "",
                to,
                encoder.as_mut(),
                discard_unmappable,
                transliterate,
                true,
                &mut out_buf,
                &mut writer,
            )?;
        }
        Ok(())
    };

    loop {
        let n = loop {
            match reader.read(&mut read_buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("iconv: read error: {e}")),
            }
        };

        if n == 0 {
            if !bom_resolved && bom_len > 0 {
                let prefix = &bom_buf[..bom_len];
                decode_piece(prefix, true)?;
            } else {
                decode_piece(&[], true)?;
            }
            break;
        }

        let mut slice = &read_buf[..n];
        if !bom_resolved {
            let take = (2 - bom_len).min(slice.len());
            bom_buf[bom_len..bom_len + take].copy_from_slice(&slice[..take]);
            bom_len += take;
            slice = &slice[take..];
            if bom_len == 2 {
                bom_resolved = true;
                let matches_bom = (from == UTF_16LE && bom_buf == [0xFF, 0xFE])
                    || (from == UTF_16BE && bom_buf == [0xFE, 0xFF]);
                if !matches_bom {
                    decode_piece(&bom_buf, false)?;
                }
            } else {
                continue;
            }
        }

        if !slice.is_empty() {
            decode_piece(slice, false)?;
        }
    }

    Ok(())
}

/// Converts raw bytes in memory via the streaming transcoder (used by unit tests).
#[cfg(test)]
pub(crate) fn convert_bytes(
    bytes: &[u8],
    from: &'static Encoding,
    to: &'static Encoding,
    discard_unmappable: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(bytes.len());
    transcode_reader(io::Cursor::new(bytes), &mut out, from, to, discard_unmappable)?;
    Ok(out)
}

fn is_raw_dir_suffix(raw: &str) -> bool {
    raw.ends_with('/')
        || raw.ends_with('\\')
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || raw.ends_with("/..")
        || raw.ends_with("\\..")
}

#[derive(Clone)]
pub struct IconvCommand {
    pub(crate) ctx: ExecCtx,
}

impl ShellCommand for IconvCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let stdin = context.stdin;
            let mut stdout = ShellPipeWriterAdapter(context.stdout);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                run_iconv_sync(&args, &cwd, &ctx, stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

pub(crate) const ICONV_SPECS: &[FlagSpec] = &[
    FlagSpec::str("from_code", Some('f'), Some("from-code")),
    FlagSpec::str("to_code", Some('t'), Some("to-code")),
    FlagSpec::str("output", Some('o'), Some("output")),
    FlagSpec::flag("discard", Some('c'), None),
    FlagSpec::flag("list", Some('l'), Some("list")),
];

pub(crate) fn run_iconv_sync<W: Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: ShellPipeReader,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let parsed = match PosixArgParser::parse("iconv", ICONV_SPECS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(e) => {
            let _ = stderr.write_line(&e);
            return 2;
        }
    };
    let from_label = parsed.last_str("from_code").unwrap_or("utf-8").to_string();
    let to_label = parsed.last_str("to_code").unwrap_or("utf-8").to_string();
    let discard_unmappable = parsed.has("discard");
    let list_mode = parsed.has("list");
    let output_path: Option<String> = parsed.last_str("output").map(str::to_string);
    let stream = output_path.as_deref().and_then(std_stream);
    let files: Vec<String> = parsed.into_positionals();

    if list_mode {
        let supported = "utf-8\nutf-16le\nutf-16be\nshift_jis (cp932, ms932, sjis)\neuc-jp\ngbk (cp936, gb2312)\ngb18030\nbig5 (cp950)\neuc-kr (cp949)\nwindows-1252 (cp1252, latin1 via WHATWG)\n";
        let _ = stdout.write_all(supported.as_bytes());
        return 0;
    }

    let (_, from_flags) = split_encoding_suffixes(&from_label);
    let (_, to_flags) = split_encoding_suffixes(&to_label);
    let effective_discard = discard_unmappable || to_flags.ignore || from_flags.ignore;
    let transliterate = to_flags.translit;

    let from_enc = match resolve_concrete_encoding(&from_label) {
        Ok(enc) => enc,
        Err(e) => {
            let _ = stderr.write_line(&format!("iconv: {e}"));
            return 1;
        }
    };
    let to_enc = match resolve_concrete_encoding(&to_label) {
        Ok(enc) => enc,
        Err(e) => {
            let _ = stderr.write_line(&format!("iconv: {e}"));
            return 1;
        }
    };

    let to_stream = matches!(stream, Some(StdStream::Out | StdStream::Err));
    let out_resolved = if let Some(out_arg) = output_path.as_ref().filter(|_| !to_stream) {
        if out_arg.is_empty() {
            let _ = stderr.write_line("iconv: -o requires a non-empty file path");
            return 1;
        }
        match ctx.resolve_path(cwd, out_arg, PathAccess::Write) {
            Ok(p) => {
                if is_raw_dir_suffix(out_arg) {
                    let _ = stderr.write_line(&format!("iconv: {out_arg}: target is a directory"));
                    return 1;
                }
                Some(p)
            }
            Err(e) => {
                let _ = stderr.write_line(&format!("iconv: {e}"));
                return 1;
            }
        }
    } else {
        None
    };

    let run_inputs = |writer: &mut dyn Write| -> Result<(), String> {
        let mut transcode = |rdr: Box<dyn Read>| -> Result<(), String> {
            if transliterate {
                transcode_reader_opts(rdr, &mut *writer, from_enc, to_enc, effective_discard, true)
            } else {
                transcode_reader(rdr, &mut *writer, from_enc, to_enc, effective_discard)
            }
        };
        if files.is_empty() {
            return transcode(Box::new(PipeReaderAdapter(stdin.clone())));
        }
        for f in &files {
            if is_stdin(f) {
                transcode(Box::new(PipeReaderAdapter(stdin.clone())))?;
            } else {
                let resolved = ctx.resolve_path(cwd, f, PathAccess::Read)?;
                let file = File::open(&resolved).map_err(|e| format!("iconv: {f}: {e}"))?;
                transcode(Box::new(file))?;
            }
        }
        Ok(())
    };

    if let Some(out_path) = out_resolved {
        let out_arg = output_path.as_deref().unwrap_or("");
        let mut atomic_file =
            match SafeAtomicFile::create(&out_path, ctx.root.as_deref(), true) {
                Ok(f) => f,
                Err(e) => {
                    let _ = stderr.write_line(&format!("iconv: {out_arg}: {e}"));
                    return 1;
                }
            };
        let res = {
            let writer = match atomic_file.writer_mut() {
                Ok(w) => w,
                Err(e) => {
                    let _ = stderr.write_line(&format!("iconv: {out_arg}: {e}"));
                    return 1;
                }
            };
            run_inputs(writer)
        };
        if let Err(e) = res {
            // `atomic_file` drops without `commit()`, removing the temp file and leaving `out_path` intact.
            let _ = stderr.write_line(&e);
            return 1;
        }
        if let Err(e) = atomic_file.commit() {
            let _ = stderr.write_line(&format!("iconv: {out_arg}: {e}"));
            return 1;
        }
        0
    } else {
        let target = if stream == Some(StdStream::Err) { &mut *stderr } else { stdout };
        let mut buffered = BufWriter::with_capacity(STREAM_CHUNK_BYTES, target);
        let done = run_inputs(&mut buffered);
        let flushed = buffered.flush().map_err(|e| format!("iconv: write error: {e}"));
        drop(buffered);
        if let Err(e) = done.and(flushed) {
            let _ = stderr.write_line(&e);
            return 1;
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_encoding_handles_common_aliases_and_rejects_unknown() {
        assert_eq!(resolve_encoding_mode("auto").unwrap(), EncodingMode::Auto);
        assert_eq!(resolve_encoding_mode("none").unwrap(), EncodingMode::None);
        assert_eq!(
            resolve_encoding_mode("cp932").unwrap(),
            EncodingMode::Explicit(encoding_rs::SHIFT_JIS)
        );
        assert_eq!(
            resolve_encoding_mode("Shift_JIS").unwrap(),
            EncodingMode::Explicit(encoding_rs::SHIFT_JIS)
        );
        assert_eq!(
            resolve_encoding_mode("sjis").unwrap(),
            EncodingMode::Explicit(encoding_rs::SHIFT_JIS)
        );
        assert_eq!(
            resolve_encoding_mode("gbk").unwrap(),
            EncodingMode::Explicit(encoding_rs::GBK)
        );
        assert_eq!(
            resolve_encoding_mode("cp936").unwrap(),
            EncodingMode::Explicit(encoding_rs::GBK)
        );
        assert_eq!(
            resolve_encoding_mode("utf-16le").unwrap(),
            EncodingMode::Explicit(UTF_16LE)
        );
        assert!(resolve_encoding_mode("not-a-real-charset").is_err());
        assert!(resolve_concrete_encoding("auto").is_err());
        assert!(resolve_concrete_encoding("none").is_err());
    }

    #[test]
    fn resolve_encoding_rejects_replacement_label() {
        assert!(resolve_encoding_mode("replacement").is_err());
        assert!(resolve_encoding_mode("iso-2022-kr").is_err());
        assert!(resolve_concrete_encoding("replacement").is_err());
        assert_eq!(to_grep_encoding(UTF_8), None);
        assert!(to_grep_encoding(encoding_rs::SHIFT_JIS).is_some());
    }

    #[test]
    fn convert_bytes_roundtrips_cp932_and_utf16le() {
        let sample = "こんにちは世界\n確定申告テスト\n";
        let sjis =
            convert_bytes(sample.as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).unwrap();
        assert!(std::str::from_utf8(&sjis).is_err());
        let back = convert_bytes(&sjis, encoding_rs::SHIFT_JIS, UTF_8, false).unwrap();
        assert_eq!(String::from_utf8(back).unwrap(), sample);

        let u16le = convert_bytes(sample.as_bytes(), UTF_8, UTF_16LE, false).unwrap();
        let back_u16 = convert_bytes(&u16le, UTF_16LE, UTF_8, false).unwrap();
        assert_eq!(String::from_utf8(back_u16).unwrap(), sample);
    }

    #[test]
    fn convert_bytes_respects_discard_unmappable_and_invalid_input() {
        let with_emoji = "日本語🎉OK";
        assert!(convert_bytes(with_emoji.as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).is_err());
        let sjis =
            convert_bytes(with_emoji.as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, true).unwrap();
        let back = convert_bytes(&sjis, encoding_rs::SHIFT_JIS, UTF_8, false).unwrap();
        assert_eq!(String::from_utf8(back).unwrap(), "日本語OK");

        // Invalid UTF-8 input is rejected strictly and skipped with -c
        let bad_utf8 = b"hello\xFFworld";
        assert!(convert_bytes(bad_utf8, UTF_8, UTF_8, false).is_err());
        let cleaned = convert_bytes(bad_utf8, UTF_8, UTF_8, true).unwrap();
        assert_eq!(String::from_utf8(cleaned).unwrap(), "helloworld");
    }

    #[test]
    fn probe_needs_fallback_handles_utf8_binary_and_utf16_bom() {
        let utf8 = "通常のUTF-8テキスト".as_bytes();
        assert!(!probe_needs_fallback(utf8, true, encoding_rs::SHIFT_JIS, false));

        let sjis = convert_bytes("確定申告".as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).unwrap();
        assert!(probe_needs_fallback(&sjis, true, encoding_rs::SHIFT_JIS, false));

        // Binary with NUL is skipped in fallback mode
        let mut bin = vec![0x89, 0x50, 0x4E, 0x47, 0x00];
        bin.extend_from_slice(&sjis);
        assert!(!probe_needs_fallback(&bin, true, encoding_rs::SHIFT_JIS, false));

        // Non-NUL invalid Shift_JIS bytes (0xFD, 0xFE, 0xFF) are not decoded into garbage
        let garbage = [0xFD, 0xFE, 0xFF, 0x80];
        assert!(!probe_needs_fallback(&garbage, true, encoding_rs::SHIFT_JIS, false));

        // UTF-16LE with BOM is handled natively by SearcherBuilder::bom_sniffing(true)
        let mut bom_u16 = vec![0xFF, 0xFE];
        bom_u16.extend_from_slice(&convert_bytes("テスト".as_bytes(), UTF_8, UTF_16LE, false).unwrap());
        assert!(!probe_needs_fallback(&bom_u16, true, UTF_16LE, false));

        // Unified line decoder handles UTF-16LE BOM in both Auto and Explicit modes
        let mut lines = Vec::new();
        for_each_decoded_slice_line(&bom_u16, EncodingMode::Auto, None, false, |l| {
            lines.push(String::from_utf8_lossy(l).into_owned())
        });
        assert_eq!(lines, vec!["テスト"]);
    }

    #[test]
    fn probe_needs_fallback_handles_truncated_utf8_and_cp932_boundaries() {
        // 4-byte UTF-8 emoji '😀' = F0 9F 98 80, truncated after 3 bytes at 64 KiB boundary (`complete = false`).
        // Notice 0xF0 is also invalid in Shift_JIS (> 0xEF), testing both boundary and EOF handling.
        let mut trunc_utf8 = b"ascii ".to_vec();
        trunc_utf8.extend_from_slice(&[0xF0, 0x9F, 0x98]);
        assert!(!probe_needs_fallback(&trunc_utf8, false, encoding_rs::SHIFT_JIS, false));
        assert!(!probe_needs_fallback(&trunc_utf8, true, encoding_rs::SHIFT_JIS, false));

        // CP932 char '確' = 8A 6D, truncated after lead byte 0x8A when `!complete`
        let sjis = convert_bytes("確定申告".as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).unwrap();
        let truncated_sjis = &sjis[..sjis.len() - 1];
        assert!(probe_needs_fallback(
            truncated_sjis,
            false,
            encoding_rs::SHIFT_JIS,
            false
        ));
        // At EOF (`complete = true`), truncated SJIS is malformed so probe rejects it.
        assert!(!probe_needs_fallback(
            truncated_sjis,
            true,
            encoding_rs::SHIFT_JIS,
            false
        ));
    }

    #[test]
    fn iconv_utf8_bom_consistent_and_in_place_safe() {
        // UTF-8 BOM is preserved consistently whether -c is false or true
        let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
        bom_utf8.extend_from_slice(b"hello\n");
        let strict = convert_bytes(&bom_utf8, UTF_8, UTF_8, false).unwrap();
        let discard = convert_bytes(&bom_utf8, UTF_8, UTF_8, true).unwrap();
        assert_eq!(strict, bom_utf8);
        assert_eq!(discard, bom_utf8);

        // UTF-16LE BOM is stripped even across tiny 1-byte reads
        struct OneByteReader<'a>(&'a [u8]);
        impl Read for OneByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let mut u16_bom = vec![0xFF, 0xFE];
        u16_bom.extend_from_slice(&convert_bytes("テスト".as_bytes(), UTF_8, UTF_16LE, false).unwrap());
        let mut out = Vec::new();
        transcode_reader(OneByteReader(&u16_bom), &mut out, UTF_16LE, UTF_8, false).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "テスト");
    }

    #[test]
    fn probe_needs_fallback_handles_tiny_1_to_3_byte_non_utf8_without_hanging() {
        // [P0-11] 2-byte CP932 "漢" ([0x8A, 0xBF]) expands to 3-byte UTF-8; previously spun forever.
        let sjis_kanji = convert_bytes("漢".as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).unwrap();
        assert_eq!(sjis_kanji.len(), 2);
        assert!(probe_needs_fallback(&sjis_kanji, true, encoding_rs::SHIFT_JIS, false));
        assert!(probe_needs_fallback(&sjis_kanji, false, encoding_rs::SHIFT_JIS, false));

        // 1-byte truncated Shift_JIS lead byte and 3-byte Shift_JIS ("漢a")
        assert!(!probe_needs_fallback(&[0x8A], true, encoding_rs::SHIFT_JIS, false));
        assert!(probe_needs_fallback(&[0x8A], false, encoding_rs::SHIFT_JIS, false));
        let sjis_3 = [sjis_kanji[0], sjis_kanji[1], b'a'];
        assert!(probe_needs_fallback(&sjis_3, true, encoding_rs::SHIFT_JIS, false));

        // GBK / EUC-KR / EUC-JP 2-byte single-char probes
        let gbk_char = convert_bytes("汉".as_bytes(), UTF_8, encoding_rs::GBK, false).unwrap();
        assert_eq!(gbk_char.len(), 2);
        assert!(probe_needs_fallback(&gbk_char, true, encoding_rs::GBK, false));
    }

    #[test]
    fn probe_needs_fallback_handles_bomless_ascii_utf16le_and_utf16be() {
        // [P1] BOM-less ASCII UTF-16LE/BE contains NUL bytes (which are valid UTF-8!)
        // and must be recognized as UTF-16 while plain UTF-8 remains UTF-8.
        let ascii_u16le = convert_bytes(b"hello\nworld\n", UTF_8, UTF_16LE, false).unwrap();
        assert!(probe_needs_fallback(&ascii_u16le, true, UTF_16LE, false));

        let ascii_u16be = convert_bytes(b"hello\nworld\n", UTF_8, UTF_16BE, false).unwrap();
        assert!(probe_needs_fallback(&ascii_u16be, true, UTF_16BE, false));

        // Pure UTF-8 ASCII/CJK without NUL bytes must NOT be misidentified as BOM-less UTF-16
        assert!(!probe_needs_fallback(b"utf8_needle\n", true, UTF_16LE, false));
        assert!(!probe_needs_fallback("日本語テスト\n".as_bytes(), true, UTF_16LE, false));

        // Binary containing embedded UTF-16 NUL (0x0000) is still rejected when !text_mode
        let bin_u16 = [b'a', 0x00, 0x00, 0x00, b'b', 0x00];
        assert!(!probe_needs_fallback(&bin_u16, true, UTF_16LE, false));
        assert!(probe_needs_fallback(&bin_u16, true, UTF_16LE, true));

        // End-to-end line decoding on BOM-less ASCII UTF-16LE and UTF-16BE
        let mut lines_le = Vec::new();
        for_each_decoded_slice_line(&ascii_u16le, EncodingMode::Auto, Some(UTF_16LE), false, |l| {
            lines_le.push(String::from_utf8_lossy(l).into_owned())
        });
        assert_eq!(lines_le, vec!["hello", "world"]);

        let mut lines_be = Vec::new();
        for_each_decoded_line(
            io::Cursor::new(&ascii_u16be),
            EncodingMode::Auto,
            Some(UTF_16BE),
            false,
            |l| lines_be.push(String::from_utf8_lossy(l).into_owned()),
        )
        .unwrap();
        assert_eq!(lines_be, vec!["hello", "world"]);
    }

    #[test]
    fn fallback_encoding_respects_explicit_env_map_absence() {
        // [P1] When Some(env_map) is passed without FASTSH_FALLBACK_ENCODING (e.g. after
        // `unset` or `env -i`), host process FASTSH_FALLBACK_ENCODING must NOT be resurrected.
        let empty: HashMap<OsString, OsString> = HashMap::new();
        assert_eq!(fallback_encoding_from_env_with_host(Some(&empty), Some("cp932")), None);
        assert_eq!(
            fallback_encoding_from_env_with_host(None, Some("cp932")),
            Some(encoding_rs::SHIFT_JIS)
        );

        let mut with_unset_val: HashMap<OsString, OsString> = HashMap::new();
        with_unset_val.insert(OsString::from("FASTSH_FALLBACK_ENCODING"), OsString::from(""));
        assert_eq!(
            fallback_encoding_from_env_with_host(Some(&with_unset_val), Some("cp932")),
            None
        );

        let mut with_gbk: HashMap<OsString, OsString> = HashMap::new();
        with_gbk.insert(OsString::from("fastsh_fallback_encoding"), OsString::from("gbk"));
        assert_eq!(
            fallback_encoding_from_env_with_host(Some(&with_gbk), Some("cp932")),
            Some(encoding_rs::GBK)
        );
    }

    #[test]
    fn search_fallback_uses_system_codepage_only_when_unset() {
        let sjis = Some(encoding_rs::SHIFT_JIS);
        assert_eq!(fallback_encoding_with_system(FallbackPreference::Unset, sjis), sjis);
        assert_eq!(fallback_encoding_with_system(FallbackPreference::Unset, None), None);
        assert_eq!(
            fallback_encoding_with_system(FallbackPreference::Explicit(encoding_rs::GBK), sjis),
            Some(encoding_rs::GBK)
        );
        assert_eq!(fallback_encoding_with_system(FallbackPreference::Disabled, sjis), None);
    }

    #[test]
    fn decoded_lines_preserve_empty_lines_symmetrically_for_lf_and_crlf() {
        // [P1] Empty lines must be emitted identically for LF and CRLF across both slice and reader paths.
        let lf = b"alpha\n\nbeta\n";
        let crlf = b"alpha\r\n\r\nbeta\r\n";

        let collect_slice = |bytes: &[u8], mode: EncodingMode, fb: Option<&'static Encoding>| {
            let mut out = Vec::new();
            for_each_decoded_slice_line(bytes, mode, fb, false, |l| {
                let trimmed = l.strip_suffix(b"\r").unwrap_or(l);
                out.push(String::from_utf8_lossy(trimmed).into_owned());
            });
            out
        };
        let collect_reader = |bytes: &[u8], mode: EncodingMode, fb: Option<&'static Encoding>| {
            let mut out = Vec::new();
            for_each_decoded_line(io::Cursor::new(bytes), mode, fb, false, |l| {
                let trimmed = l.strip_suffix(b"\r").unwrap_or(l);
                out.push(String::from_utf8_lossy(trimmed).into_owned());
            })
            .unwrap();
            out
        };

        assert_eq!(collect_slice(lf, EncodingMode::Auto, None), vec!["alpha", "", "beta"]);
        assert_eq!(collect_slice(crlf, EncodingMode::Auto, None), vec!["alpha", "", "beta"]);
        assert_eq!(collect_reader(lf, EncodingMode::Auto, None), vec!["alpha", "", "beta"]);
        assert_eq!(collect_reader(crlf, EncodingMode::Auto, None), vec!["alpha", "", "beta"]);

        // Single empty line & completely empty input
        assert_eq!(collect_slice(b"\n", EncodingMode::Auto, None), vec![""]);
        assert_eq!(collect_slice(b"\r\n", EncodingMode::Auto, None), vec![""]);
        assert_eq!(collect_reader(b"\n", EncodingMode::Auto, None), vec![""]);
        assert_eq!(collect_reader(b"\r\n", EncodingMode::Auto, None), vec![""]);
        assert!(collect_slice(b"", EncodingMode::Auto, None).is_empty());
        assert!(collect_reader(b"", EncodingMode::Auto, None).is_empty());

        // Transcoded UTF-16LE LF vs CRLF symmetry
        let u16_lf = convert_bytes(lf, UTF_8, UTF_16LE, false).unwrap();
        let u16_crlf = convert_bytes(crlf, UTF_8, UTF_16LE, false).unwrap();
        assert_eq!(
            collect_slice(&u16_lf, EncodingMode::Explicit(UTF_16LE), None),
            vec!["alpha", "", "beta"]
        );
        assert_eq!(
            collect_slice(&u16_crlf, EncodingMode::Explicit(UTF_16LE), None),
            vec!["alpha", "", "beta"]
        );
        assert_eq!(
            collect_reader(&u16_lf, EncodingMode::Explicit(UTF_16LE), None),
            vec!["alpha", "", "beta"]
        );
        assert_eq!(
            collect_reader(&u16_crlf, EncodingMode::Explicit(UTF_16LE), None),
            vec!["alpha", "", "beta"]
        );
    }

    #[test]
    fn terminated_line_variants_match_str_lines_segmentation() {
        // The terminated flag must let callers reproduce str::lines() exactly:
        // strip one trailing CR only on newline-terminated segments, keep it on
        // a final unterminated segment.
        let cases: Vec<&[u8]> = vec![
            b"",
            b"\n",
            b"\n\n",
            b"a\nb\nc\n",
            b"a\nb\nc",
            b"a\r\nb\r\nc\r\n",
            b"a\r\nb\r\nc",
            b"a\rb\r",
            b"a\r\r\nb\n",
            b"alpha\n\nbeta\n",
        ];
        for bytes in cases {
            let expected: Vec<String> = String::from_utf8_lossy(bytes).lines().map(|s| s.to_string()).collect();
            let mut via_slice = Vec::new();
            for_each_decoded_slice_line_terminated(bytes, EncodingMode::Auto, None, true, |seg, term| {
                via_slice.push(line_segment_lossy(seg, term).into_owned());
            });
            assert_eq!(via_slice, expected, "slice path for {bytes:?}");
            let mut via_reader = Vec::new();
            for_each_decoded_line_terminated(
                io::Cursor::new(bytes),
                EncodingMode::Auto,
                None,
                true,
                |seg, term| {
                    via_reader.push(line_segment_lossy(seg, term).into_owned());
                },
            )
            .unwrap();
            assert_eq!(via_reader, expected, "reader path for {bytes:?}");
        }
    }

    #[test]
    fn degenerate_utf16_bom_stays_raw_and_real_utf16_decodes() {
        // The pre-streaming decode path gated UTF-16 BOM handling with
        // probe_needs_fallback on the body after the BOM. An empty body, a
        // plain UTF-8 body with no NUL byte, and a malformed body all fail
        // that probe and stay raw. The streaming plan must do the same, on
        // both the slice and reader paths and in both text modes. Real
        // UTF-16LE and UTF-16BE text must still decode.
        let le_alone: &[u8] = &[0xFF, 0xFE];
        let le_abc: &[u8] = &[0xFF, 0xFE, b'a', b'b', b'c'];
        let be_alone: &[u8] = &[0xFE, 0xFF];
        let be_abc: &[u8] = &[0xFE, 0xFF, b'a', b'b', b'c'];
        let mut real_le = vec![0xFF, 0xFE];
        real_le.extend_from_slice(&convert_bytes(b"a\nb\nc\n", UTF_8, UTF_16LE, false).unwrap());
        let mut real_be = vec![0xFE, 0xFF];
        real_be.extend_from_slice(&convert_bytes(b"a\nb\nc\n", UTF_8, UTF_16BE, false).unwrap());

        let collect_slice = |bytes: &[u8], text_mode: bool| {
            let mut out: Vec<Vec<u8>> = Vec::new();
            for_each_decoded_slice_line(bytes, EncodingMode::Auto, None, text_mode, |l| {
                out.push(l.to_vec())
            });
            out
        };
        let collect_reader = |bytes: &[u8], text_mode: bool| {
            let mut out: Vec<Vec<u8>> = Vec::new();
            for_each_decoded_line(io::Cursor::new(bytes), EncodingMode::Auto, None, text_mode, |l| {
                out.push(l.to_vec())
            })
            .unwrap();
            out
        };

        for text_mode in [true, false] {
            for bytes in [le_alone, le_abc, be_alone, be_abc] {
                assert_eq!(collect_slice(bytes, text_mode), vec![bytes.to_vec()], "slice text_mode={text_mode} bytes={bytes:?}");
                assert_eq!(collect_reader(bytes, text_mode), vec![bytes.to_vec()], "reader text_mode={text_mode} bytes={bytes:?}");
            }
            let want: Vec<Vec<u8>> = vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
            assert_eq!(collect_slice(&real_le, text_mode), want, "real LE slice text_mode={text_mode}");
            assert_eq!(collect_reader(&real_le, text_mode), want, "real LE reader text_mode={text_mode}");
            assert_eq!(collect_slice(&real_be, text_mode), want, "real BE slice text_mode={text_mode}");
            assert_eq!(collect_reader(&real_be, text_mode), want, "real BE reader text_mode={text_mode}");
        }

        // Malformed body: a lone high surrogate after the BOM. The probe
        // rejects it, so text mode keeps the raw bytes as one segment.
        let malformed: &[u8] = &[0xFF, 0xFE, 0x00, 0xD8];
        assert_eq!(collect_slice(malformed, true), vec![malformed.to_vec()]);
        assert_eq!(collect_reader(malformed, true), vec![malformed.to_vec()]);
    }

    #[test]
    fn large_file_head_probe_keeps_raw_segments_past_64kib() {
        // Pins the streaming head probe decision. The fallback decision is
        // made from the first 64 KiB only. A large file with a valid UTF-8
        // head and its first invalid bytes past 64 KiB stays raw, so the
        // late bytes are lossy replaced downstream instead of being decoded
        // with the fallback encoding. The pre-streaming path decided at the
        // first invalid offset and decoded the whole file. Matching that
        // would need whole file buffering, which defeats streaming.
        let mut bytes = vec![b'a'; 70_000];
        bytes.extend_from_slice(&[0xB5, 0xC4]);
        bytes.extend_from_slice(b"\ntail\n");

        let want_first = format!("{}{}", "a".repeat(70_000), "\u{FFFD}\u{FFFD}");
        let collect = |mode: EncodingMode, fb: Option<&'static Encoding>, reader: bool| {
            let mut out: Vec<String> = Vec::new();
            if reader {
                for_each_decoded_line_terminated(io::Cursor::new(&bytes), mode, fb, true, |seg, term| {
                    out.push(line_segment_lossy(seg, term).into_owned());
                })
                .unwrap();
            } else {
                for_each_decoded_slice_line_terminated(&bytes, mode, fb, true, |seg, term| {
                    out.push(line_segment_lossy(seg, term).into_owned());
                });
            }
            out
        };
        // GBK as the fallback is a deterministic stand-in for a system
        // console fallback, so the test does not depend on the host code page.
        for reader in [false, true] {
            let lines = collect(EncodingMode::Auto, Some(encoding_rs::GBK), reader);
            assert_eq!(lines.len(), 2, "reader={reader}");
            assert_eq!(lines[0], want_first, "reader={reader}");
            assert_eq!(lines[1], "tail", "reader={reader}");
            assert!(!lines[0].contains('\u{7684}'), "reader={reader}");
        }

        // The FASTSH_FALLBACK_ENCODING=gbk equivalent goes through the
        // explicit preference. The head is preserved and a late byte that
        // is invalid in GBK is lossy replaced.
        let (mode, fb) = streaming_encoding_plan(FallbackPreference::Explicit(encoding_rs::GBK));
        let mut raw = vec![b'a'; 70_000];
        raw.push(0xFF);
        raw.extend_from_slice(b"\ntail\n");
        let mut lines: Vec<String> = Vec::new();
        for_each_decoded_slice_line_terminated(&raw, mode, fb, true, |seg, term| {
            lines.push(line_segment_lossy(seg, term).into_owned());
        });
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], format!("{}\u{FFFD}", "a".repeat(70_000)));
        assert_eq!(lines[1], "tail");
    }

    #[test]
    fn resolve_encoding_supports_ignore_and_translit_suffixes() {
        assert_eq!(
            resolve_encoding_mode("cp932//IGNORE").unwrap(),
            EncodingMode::Explicit(encoding_rs::SHIFT_JIS)
        );
        assert_eq!(
            resolve_encoding_mode("UTF-8//translit").unwrap(),
            EncodingMode::Explicit(UTF_8)
        );
        assert_eq!(
            resolve_concrete_encoding("gbk//TRANSLIT//IGNORE").unwrap(),
            encoding_rs::GBK
        );
        assert!(resolve_encoding_mode("//IGNORE").is_err());
        assert!(resolve_encoding_mode("cp932//UNKNOWN").is_err());
        assert!(resolve_concrete_encoding("auto//IGNORE").is_err());
    }

    #[tokio::test]
    async fn iconv_safe_atomic_and_suffixes_and_rg_regressions() {
        let base = std::env::temp_dir().join(format!(
            "fastsh_track_a_enc_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        // 1. [P0-11] 2-byte CP932 "漢" file does not hang rg under fallback encoding
        let kanji_sjis = convert_bytes("漢".as_bytes(), UTF_8, encoding_rs::SHIFT_JIS, false).unwrap();
        std::fs::write(base.join("kanji.txt"), &kanji_sjis).unwrap();
        let r_kanji = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=cp932 rg '漢' kanji.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_kanji.exit_code, 0, "stderr: {}", r_kanji.stderr);
        assert!(r_kanji.stdout.contains('漢'), "stdout: {}", r_kanji.stdout);

        // 2. [P0-5/P0-8] `iconv -o .` and directory targets fail before transcoding & never escape --root
        let r_dot_root = crate::shell::run_command_with_root(
            "iconv -f cp932 -t utf-8 kanji.txt -o .",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_ne!(r_dot_root.exit_code, 0);
        assert!(
            !base.parent().unwrap().join(format!("{}.tmp", base.file_name().unwrap().to_string_lossy())).exists(),
            "must not escape --root"
        );

        let r_dir = crate::shell::run_command_with_root(
            "iconv -f cp932 -t utf-8 kanji.txt -o sub",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_ne!(r_dir.exit_code, 0);

        let r_newdir_slash = crate::shell::run_command_with_root(
            "iconv -f cp932 -t utf-8 kanji.txt -o nonexistent_dir/",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_ne!(r_newdir_slash.exit_code, 0);
        assert!(!base.join("nonexistent_dir").exists());

        // Failed transcoding preserves pre-existing -o destination and leaves zero .tmp. files
        let keep_path = base.join("keep.txt");
        std::fs::write(&keep_path, b"PRESERVE_ME\n").unwrap();
        std::fs::write(base.join("emoji.txt"), "日本語🎉OK\n").unwrap();
        let r_fail_preserve = crate::shell::run_command_with_root(
            "iconv -f utf-8 -t cp932 emoji.txt -o keep.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_ne!(r_fail_preserve.exit_code, 0);
        assert_eq!(std::fs::read(&keep_path).unwrap(), b"PRESERVE_ME\n");
        let has_tmp = std::fs::read_dir(&base)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!has_tmp, "no leftover .tmp. files allowed after failed iconv");

        // 3. [P1] `//IGNORE` and `//TRANSLIT` target suffixes
        let r_ignore = crate::shell::run_command_with_root(
            "iconv -f utf-8 -t cp932//IGNORE emoji.txt -o ignored.sjis",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_ignore.exit_code, 0, "stderr: {}", r_ignore.stderr);
        let back_ign = convert_bytes(
            &std::fs::read(base.join("ignored.sjis")).unwrap(),
            encoding_rs::SHIFT_JIS,
            UTF_8,
            false,
        )
        .unwrap();
        assert_eq!(String::from_utf8(back_ign).unwrap(), "日本語OK\n");

        std::fs::write(base.join("translit_in.txt"), "hi\u{2192}\u{2260}\u{FF21}🎉!\n").unwrap();
        let r_translit = crate::shell::run_command_with_root(
            "iconv -f utf-8 --to-code=windows-1252//TRANSLIT translit_in.txt -o translit.out",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_translit.exit_code, 0, "stderr: {}", r_translit.stderr);
        assert_eq!(
            std::fs::read(base.join("translit.out")).unwrap(),
            b"hi->!=A?!\n"
        );

        // 4. [P1] BOM-less ASCII UTF-16LE search
        let u16_nobom = convert_bytes(b"alpha\nbomless_u16_hit\n", UTF_8, UTF_16LE, false).unwrap();
        std::fs::write(base.join("nobom_u16le.txt"), &u16_nobom).unwrap();
        let r_nobom = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=utf-16le rg 'bomless_u16_hit' nobom_u16le.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_nobom.exit_code, 0, "stderr: {}", r_nobom.stderr);
        assert!(r_nobom.stdout.contains("bomless_u16_hit"), "stdout: {}", r_nobom.stdout);

        // 5. [P1] `unset FASTSH_FALLBACK_ENCODING` is respected by `rg`: the inline cp932 is
        //    dropped and only the host's system code page fallback applies.
        let r_unset = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=cp932; unset FASTSH_FALLBACK_ENCODING; rg '漢' kanji.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        let expected_unset = if system_console_encoding() == Some(encoding_rs::SHIFT_JIS) {
            0
        } else {
            1
        };
        assert_eq!(
            r_unset.exit_code, expected_unset,
            "unset must fall back to the system code page only"
        );

        // `FASTSH_FALLBACK_ENCODING=none` still disables the system code page fallback.
        let r_none = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=none rg '漢' kanji.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_none.exit_code, 1, "none must disable fallback encoding");

        // 6. [P1] `rg --counts -e '^$'` on LF vs CRLF stdin
        std::fs::write(base.join("lf.txt"), b"a\n\nb\n").unwrap();
        std::fs::write(base.join("crlf.txt"), b"a\r\n\r\nb\r\n").unwrap();
        let r_cnt_lf = crate::shell::run_command_with_root(
            "cat lf.txt | rg --counts -e '^$'",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        let r_cnt_crlf = crate::shell::run_command_with_root(
            "cat crlf.txt | rg --counts -e '^$'",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_cnt_lf.stdout, "^$\t1\n");
        assert_eq!(r_cnt_crlf.stdout, "^$\t1\n");

        // 7. PosixArgParser flag clusters and --from-code=/--to-code=/--output=/--list
        let r_cf = crate::shell::run_command_with_root(
            "iconv -cf utf-8 -t cp932 --output=cf_out.sjis emoji.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_cf.exit_code, 0, "stderr: {}", r_cf.stderr);
        let back_cf = convert_bytes(
            &std::fs::read(base.join("cf_out.sjis")).unwrap(),
            encoding_rs::SHIFT_JIS,
            UTF_8,
            false,
        )
        .unwrap();
        assert_eq!(String::from_utf8(back_cf).unwrap(), "日本語OK\n");

        let r_list = crate::shell::run_command("iconv --list", Some(&cwd_str), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_list.exit_code, 0);
        assert!(r_list.stdout.contains("shift_jis"));

        let r_bad = crate::shell::run_command_with_root(
            "iconv --unknown-flag",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_bad.exit_code, 2);
        assert!(r_bad.stderr.contains("unsupported flag '--unknown-flag'"));

        crate::workspace_cache::global().unwatch_root(&base);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_codepage_detection_and_smart_decoding_cover_cjk_western_and_large_ascii_prefix() {
        // CJK consoles, detached MCP stdio (console_cp == 0), and UTF-8 WT consoles on CJK Windows
        assert_eq!(detect_windows_codepage_encoding(936, 936, 936), Some(encoding_rs::GBK));
        assert_eq!(detect_windows_codepage_encoding(0, 936, 936), Some(encoding_rs::GBK));
        assert_eq!(detect_windows_codepage_encoding(65001, 936, 936), Some(encoding_rs::GBK));
        assert_eq!(detect_windows_codepage_encoding(932, 932, 932), Some(encoding_rs::SHIFT_JIS));
        assert_eq!(detect_windows_codepage_encoding(0, 949, 949), Some(encoding_rs::EUC_KR));
        assert_eq!(detect_windows_codepage_encoding(0, 950, 950), Some(encoding_rs::BIG5));
        assert_eq!(detect_windows_codepage_encoding(0, 866, 1251), Some(encoding_rs::IBM866));

        // Western CP437/65001 hosts do NOT blindly guess Windows-1252 unless console_cp == 1252
        assert_eq!(detect_windows_codepage_encoding(0, 437, 1252), None);
        assert_eq!(detect_windows_codepage_encoding(65001, 437, 1252), None);
        assert_eq!(detect_windows_codepage_encoding(437, 437, 1252), None);
        assert_eq!(
            detect_windows_codepage_encoding(1252, 437, 1252),
            Some(encoding_rs::WINDOWS_1252)
        );

        let gbk = convert_bytes("中文测试内容\r\n".as_bytes(), UTF_8, encoding_rs::GBK, false)
            .unwrap();
        // Simulated CP936 console recovers text with zero replacements.
        let auto_ok = decode_bytes_with_system_fallback(
            &gbk,
            FallbackPreference::Unset,
            Some(encoding_rs::GBK),
        );
        assert_eq!(auto_ok.text, "中文测试内容\r\n");
        assert_eq!(auto_ok.invalid_sequences, 0);

        // > 64 KiB ASCII prefix followed by GBK still probes the non-UTF-8 region cleanly.
        let mut big_gbk = vec![b'a'; FALLBACK_PROBE_BYTES + 256];
        big_gbk.extend_from_slice(&gbk);
        let big_ok = decode_bytes_with_system_fallback(
            &big_gbk,
            FallbackPreference::Unset,
            Some(encoding_rs::GBK),
        );
        assert!(big_ok.text.ends_with("中文测试内容\r\n"));
        assert_eq!(big_ok.invalid_sequences, 0);

        // Valid UTF-8 stays untouched even on CP936.
        let utf8_ok = decode_bytes_with_system_fallback(
            "UTF-8中文\n".as_bytes(),
            FallbackPreference::Unset,
            Some(encoding_rs::GBK),
        );
        assert_eq!(utf8_ok.text, "UTF-8中文\n");
        assert_eq!(utf8_ok.invalid_sequences, 0);

        // Explicit `Disabled` suppresses OS fallback AND suppresses lossy replacement counter.
        let disabled = decode_bytes_with_system_fallback(
            &gbk,
            FallbackPreference::Disabled,
            Some(encoding_rs::GBK),
        );
        assert!(disabled.text.contains('\u{FFFD}'));
        assert_eq!(disabled.invalid_sequences, 0);

        // When no fallback matches non-binary invalid UTF-8, replacements are counted accurately.
        let lossy = decode_bytes_with_system_fallback(&gbk, FallbackPreference::Unset, None);
        assert!(lossy.text.contains('\u{FFFD}'));
        assert!(lossy.invalid_sequences > 0);

        // Binary data with NUL bytes is never decoded as GBK and never triggers text warning.
        let mut bin = vec![0x89, b'P', b'N', b'G', 0x00];
        bin.extend_from_slice(&gbk);
        let bin_dec = decode_bytes_with_system_fallback(
            &bin,
            FallbackPreference::Explicit(encoding_rs::GBK),
            Some(encoding_rs::GBK),
        );
        assert_eq!(bin_dec.invalid_sequences, 0);
    }

    #[tokio::test]
    async fn gbk_fallback_works_across_builtins_child_stdout_and_preserves_raw_pipes() {
        let base = std::env::temp_dir().join(format!(
            "fastsh_issue37_gbk_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let gbk_bytes = convert_bytes(
            "中文测试内容\n第二行GBK\n".as_bytes(),
            UTF_8,
            encoding_rs::GBK,
            false,
        )
        .unwrap();
        let gbk_file = base.join("gbk.txt");
        std::fs::write(&gbk_file, &gbk_bytes).unwrap();

        // 1. Inline FASTSH_FALLBACK_ENCODING=gbk works for cat, cat -n, head, slice, awk, sed, and child stdout.
        for cmd in [
            "FASTSH_FALLBACK_ENCODING=gbk cat gbk.txt",
            "FASTSH_FALLBACK_ENCODING=gbk cat -n gbk.txt",
            "FASTSH_FALLBACK_ENCODING=gbk head -n 1 gbk.txt",
            "FASTSH_FALLBACK_ENCODING=gbk slice gbk.txt:1-2",
            "FASTSH_FALLBACK_ENCODING=gbk awk '{print $0}' gbk.txt",
            "FASTSH_FALLBACK_ENCODING=gbk sed 's/测试/通过/' gbk.txt",
            if cfg!(windows) { "FASTSH_FALLBACK_ENCODING=gbk cmd /c type gbk.txt" }
            else { "FASTSH_FALLBACK_ENCODING=gbk /bin/cat gbk.txt" },
        ] {
            let res = crate::shell::run_command_with_root(cmd, Some(&cwd_str), Some(5000), Some(&base))
                .await
                .unwrap();
            assert_eq!(res.exit_code, 0, "cmd={cmd} stderr={}", res.stderr);
            assert!(
                !res.stdout.contains('\u{FFFD}'),
                "cmd={cmd} lost characters: {}",
                res.stdout
            );
            assert!(
                res.stdout.contains("中文"),
                "cmd={cmd} missing decoded Chinese: {}",
                res.stdout
            );
            assert!(
                !res.stderr.contains("[encoding:"),
                "cmd={cmd} unexpected encoding warning: {}",
                res.stderr
            );
        }

        // 2. Redirects and pipes stay byte-transparent (zero double-decoding / corruption).
        let r_copy = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=gbk cat gbk.txt > copy.gbk",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_copy.exit_code, 0, "stderr: {}", r_copy.stderr);
        assert_eq!(std::fs::read(base.join("copy.gbk")).unwrap(), gbk_bytes);

        let r_pipe = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=gbk cat gbk.txt | iconv -f gbk -t utf-8",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_pipe.exit_code, 0, "stderr: {}", r_pipe.stderr);
        assert_eq!(r_pipe.stdout, "中文测试内容\n第二行GBK\n");

        // 3. Explicit FASTSH_FALLBACK_ENCODING=none suppresses warning cleanly; unset emits warning
        //    on non-CP936 hosts when invalid UTF-8 bytes are lossily replaced.
        let r_none = crate::shell::run_command_with_root(
            "FASTSH_FALLBACK_ENCODING=none cat gbk.txt",
            Some(&cwd_str),
            Some(5000),
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_none.exit_code, 0);
        assert!(r_none.stdout.contains('\u{FFFD}'));
        assert!(!r_none.stderr.contains("[encoding:"));

        if system_console_encoding() != Some(encoding_rs::GBK)
            && system_console_encoding() != Some(encoding_rs::GB18030)
        {
            let r_warn = crate::shell::run_command_with_root(
                "cat gbk.txt",
                Some(&cwd_str),
                Some(5000),
                Some(&base),
            )
            .await
            .unwrap();
            assert_eq!(r_warn.exit_code, 0);
            if r_warn.stdout.contains('\u{FFFD}') {
                assert!(
                    r_warn.stderr.contains("[encoding:") && r_warn.stderr.contains("FASTSH_FALLBACK_ENCODING="),
                    "expected actionable encoding warning on stderr, got: {}",
                    r_warn.stderr
                );
            }
        }

        crate::workspace_cache::global().unwatch_root(&base);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn utf16_bom_empty_and_non_nul_cjk_decode_cleanly() {
        // Empty UTF-16LE with BOM
        let (dec_empty, enc_empty) = decode_bytes_with_system_fallback_and_encoding(
            &[0xFF, 0xFE],
            FallbackPreference::Unset,
            None,
        );
        assert_eq!(dec_empty.text, "");
        assert_eq!(dec_empty.invalid_sequences, 0);
        assert_eq!(enc_empty, SourceEncoding::Utf16Le { bom: true });

        // UTF-16LE with BOM containing "漢字" (U+6F22 U+5B57 -> bytes 22 6F 57 5B, no NULs, valid ASCII!)
        let cjk_le = [0xFF, 0xFE, 0x22, 0x6F, 0x57, 0x5B];
        let (dec_cjk, enc_cjk) = decode_bytes_with_system_fallback_and_encoding(
            &cjk_le,
            FallbackPreference::Unset,
            None,
        );
        assert_eq!(dec_cjk.text, "漢字");
        assert_eq!(dec_cjk.invalid_sequences, 0);
        assert_eq!(enc_cjk, SourceEncoding::Utf16Le { bom: true });
    }

    fn encoded(text: &str, enc: &'static Encoding) -> Vec<u8> {
        let (bytes, _, unmappable) = enc.encode(text);
        assert!(!unmappable, "{text:?} is not {}", enc.name());
        bytes.into_owned()
    }

    fn decode_guessing(bytes: &[u8], enc: &'static Encoding) -> DecodedText {
        decode_bytes_with_system_fallback(bytes, FallbackPreference::Unset, Some(enc))
    }

    /// Decodes `bytes` in blocks that end at the first line end after `size` bytes.
    fn decode_in_blocks(
        bytes: &[u8],
        size: usize,
        pref: FallbackPreference,
        sys: Option<&'static Encoding>,
    ) -> (String, usize) {
        let mut decoder = BlockDecoder::with_system_fallback(pref, sys);
        let (mut text, mut invalid, mut rest) = (String::new(), 0, bytes);
        while !rest.is_empty() {
            let end = memchr::memchr(b'\n', &rest[size.min(rest.len())..])
                .map_or(rest.len(), |pos| size + pos + 1);
            let decoded = decoder.decode(&rest[..end]);
            text.push_str(&decoded.text);
            invalid += decoded.invalid_sequences;
            rest = &rest[end..];
        }
        (text, invalid)
    }

    #[test]
    fn no_supported_encoding_has_a_newline_inside_a_character() {
        for label in [
            "gbk", "gb18030", "shift_jis", "euc-kr", "big5", "euc-jp", "ibm866", "windows-874",
            "windows-1250", "windows-1251", "windows-1252", "windows-1253", "windows-1254",
            "windows-1255", "windows-1256", "windows-1257", "windows-1258", "koi8-r", "macintosh",
        ] {
            let enc = resolve_concrete_encoding(label).unwrap();
            let decode = |bytes: &[u8]| enc.decode_without_bom_handling(bytes).0.into_owned();
            // Everything that can come before a trail byte: one lead byte, or the
            // first bytes of the three-byte (EUC-JP) and four-byte (GB18030) forms.
            for lead in 0x80..=0xFFu8 {
                let mut starts = vec![vec![lead]];
                for second in (0x30..=0x39).chain(0x80..=0xFF) {
                    starts.push(vec![lead, second]);
                    starts.push(vec![lead, second, 0x81]);
                }
                for start in starts {
                    let first = [start.as_slice(), b"\n"].concat();
                    let whole = [first.as_slice(), b"\xB0\xA1a\n"].concat();
                    let by_line = decode(&first) + &decode(b"\xB0\xA1a\n");
                    assert!(decode(&first).ends_with('\n'), "{label} {start:X?}");
                    assert_eq!(decode(&whole), by_line, "{label} {start:X?}");
                }
            }
        }
    }

    #[test]
    fn mixed_text_is_decoded_line_by_line() {
        for (enc, utf8, legacy) in [
            (encoding_rs::GBK, "警告: 构建完成", "请求超时。目录"),
            (encoding_rs::GB18030, "警告: 构建完成", "系统找不到指定的文件。"),
            (encoding_rs::SHIFT_JIS, "ビルドが完了しました", "指定されたファイルが見つかりません。"),
            (encoding_rs::EUC_KR, "빌드가 완료되었습니다", "지정된 파일을 찾을 수 없습니다."),
            (encoding_rs::BIG5, "警告: 建置完成", "系統找不到指定的檔案。"),
            (encoding_rs::IBM866, "Сборка завершена", "Не удается найти указанный файл."),
            (encoding_rs::WINDOWS_1251, "Сборка завершена", "Не удается найти указанный файл."),
        ] {
            let other = encoded(legacy, enc);
            for (first, second) in [(utf8.as_bytes(), other.as_slice()), (&other, utf8.as_bytes())] {
                let utf8_first = first == utf8.as_bytes();
                let (a, b) = if utf8_first { (utf8, legacy) } else { (legacy, utf8) };
                for (line_end, last_end) in [("\n", "\n"), ("\r\n", "\r\n"), ("\n", ""), ("\r\n", "")] {
                    let bytes = [first, line_end.as_bytes(), b"ascii\n", second, last_end.as_bytes()].concat();
                    let want = format!("{a}{line_end}ascii\n{b}{last_end}");
                    for pref in [FallbackPreference::Unset, FallbackPreference::Explicit(enc)] {
                        let (decoded, src_enc) =
                            decode_bytes_with_system_fallback_and_encoding(&bytes, pref, Some(enc));
                        assert_eq!(decoded.text, want, "{} utf8 first: {utf8_first}", enc.name());
                        assert_eq!(decoded.invalid_sequences, 0);
                        assert!(!decoded.is_binary);
                        assert_eq!(src_enc, SourceEncoding::Mixed);
                        assert!(verify_lossless_source_roundtrip(&bytes, &decoded, src_enc).is_err());
                        assert_eq!(decode_in_blocks(&bytes, 0, pref, Some(enc)), (want.clone(), 0));
                    }
                }
            }
        }
    }

    #[test]
    fn legacy_text_with_accidentally_valid_utf8_lines_is_left_alone() {
        for (enc, accidents, plain) in [
            (encoding_rs::GBK, &["目录", "未知", "系统", "为什么", "目前为止", "知之为知之", "穹顶"][..], "文件不存在"),
            (encoding_rs::SHIFT_JIS, &["羞恥", "莉子", "邁進"][..], "ファイルがありません"),
            (encoding_rs::EUC_KR, &["홈", "특징", "체크", "치킨"][..], "파일이 없습니다"),
            (encoding_rs::BIG5, &["穩", "羅"][..], "找不到檔案"),
            (encoding_rs::IBM866, &["только", "совсем", "регулировщик", "ёлка"][..], "Файл не найден"),
            (encoding_rs::WINDOWS_1250, &["zvlášť", "MŮŽE", "księżą"][..], "żółć"),
            (encoding_rs::WINDOWS_1251, &["дії", "Хімії", "Ні", "МІНІ"][..], "Файл не найден"),
            (encoding_rs::WINDOWS_874, &["สนับสนุน", "โกดัง", "ลบ"][..], "ไม่พบไฟล์"),
        ] {
            for accident in accidents {
                assert!(std::str::from_utf8(&encoded(accident, enc)).is_ok(), "{accident}");
            }
            let want = format!("{plain}\n{}\n{plain}", accidents.join("\n"));
            let bytes = encoded(&want, enc);
            for pref in [FallbackPreference::Unset, FallbackPreference::Explicit(enc)] {
                let (decoded, src_enc) =
                    decode_bytes_with_system_fallback_and_encoding(&bytes, pref, Some(enc));
                assert_eq!(decoded.text, want);
                assert_eq!(decoded.invalid_sequences, 0);
                assert_eq!(src_enc, SourceEncoding::Codepage(enc));
                assert!(verify_lossless_source_roundtrip(&bytes, &decoded, src_enc).is_ok());
                assert_eq!(decode_in_blocks(&bytes, 0, pref, Some(enc)), (want.clone(), 0));
            }
        }
    }

    #[test]
    fn one_odd_line_late_in_a_long_text_is_decoded_on_its_own() {
        let gbk = encoding_rs::GBK;
        for (lines, last) in [("构建模块 完成\n", "系统找不到指定的文件。\n"), ("ascii only\n", "拒绝访问。\n")] {
            let text = lines.repeat(150_000 / lines.len());
            let want = format!("{text}{last}");
            let late_legacy = [text.as_bytes(), &encoded(last, gbk)].concat();
            assert_eq!(decode_guessing(&late_legacy, gbk).text, want);
            assert_eq!(decode_in_blocks(&late_legacy, 4096, FallbackPreference::Unset, Some(gbk)), (want, 0));
        }
        let text = "请求超时。目录\n".repeat(10_000);
        let want = format!("{text}警告: 构建完成\n");
        let late_utf8 = [&encoded(&text, gbk), "警告: 构建完成\n".as_bytes()].concat();
        assert!(late_utf8.len() > 100_000);
        assert_eq!(decode_guessing(&late_utf8, gbk).text, want);
        assert_eq!(decode_in_blocks(&late_utf8, 4096, FallbackPreference::Unset, Some(gbk)), (want, 0));
    }

    #[test]
    fn mixed_text_counts_lines_that_fit_no_encoding() {
        let gbk = encoding_rs::GBK;
        let bytes = [
            "警告: 构建完成\n".as_bytes(),
            b"bad \xFF\xFF\n",
            &encoded("文件不存在\n", gbk),
            &"正在构建".as_bytes()[..10],
        ]
        .concat();
        let guessed = decode_guessing(&bytes, gbk);
        assert_eq!(guessed.text, "警告: 构建完成\nbad \u{FFFD}\u{FFFD}\n文件不存在\n正在构\u{FFFD}");
        assert_eq!(guessed.invalid_sequences, 3);
        let blocks = decode_in_blocks(&bytes, 0, FallbackPreference::Unset, Some(gbk));
        assert_eq!(blocks, (guessed.text, 3));

        // Without a fallback, and with it disabled, nothing is guessed.
        let lossy = decode_bytes_with_system_fallback(&bytes, FallbackPreference::Unset, None);
        assert!(lossy.text.starts_with("警告: 构建完成\nbad \u{FFFD}\u{FFFD}\n\u{FFFD}"));
        assert!(lossy.invalid_sequences > 3);
        let disabled = decode_bytes_with_system_fallback(&bytes, FallbackPreference::Disabled, Some(gbk));
        assert_eq!((disabled.text, disabled.invalid_sequences), (lossy.text, 0));

        // A NUL byte still means binary data.
        let binary = decode_guessing(&[b"\0\n", bytes.as_slice()].concat(), gbk);
        assert!(binary.is_binary);
        assert_eq!(binary.invalid_sequences, 0);
        assert!(binary.text.contains("警告: 构建完成\n") && !binary.text.contains("文件不存在"));
    }

    #[test]
    fn block_decoder_remembers_what_earlier_blocks_were() {
        let gbk = encoding_rs::GBK;
        let new = || BlockDecoder::with_system_fallback(FallbackPreference::Unset, Some(gbk));

        // "失败" has no proof of its own, neither in UTF-8 nor against it.
        let mut decoder = new();
        assert_eq!(decoder.decode("构建失败\n".as_bytes()).text, "构建失败\n");
        assert_eq!(decoder.decode(&encoded("拒绝访问\n", gbk)).text, "拒绝访问\n");
        assert_eq!(decoder.decode("失败\n".as_bytes()).text, "失败\n");

        // A wholly valid block after GBK text is GBK as well.
        let mut decoder = new();
        assert_eq!(decoder.decode(&encoded("拒绝访问\n", gbk)).text, "拒绝访问\n");
        assert_eq!(decoder.decode(&encoded("系统\n", gbk)).text, "系统\n");
        assert_eq!(decoder.decode("构建完成\n".as_bytes()).text, "构建完成\n");

        // Where it cannot see the future: nothing has shown GBK yet.
        let mut decoder = new();
        assert_eq!(decoder.decode(&encoded("目录\n", gbk)).text, "Ŀ¼\n");
        assert_eq!(decoder.decode(&encoded("拒绝访问\n目录\n", gbk)).text, "拒绝访问\n目录\n");

        // "é" is valid GBK, but so much of it is UTF-8.
        let mut decoder = new();
        assert_eq!(decoder.decode("fermé\n".as_bytes()).text, "fermé\n");
        assert_eq!(decoder.decode(&encoded("拒绝访问\n目录\n", gbk)).text, "拒绝访问\n目录\n");
        let mut decoder = new();
        assert_eq!(decoder.decode("fermé\n".repeat(20_000).as_bytes()).text, "fermé\n".repeat(20_000));
        let late = ["fermé\n".as_bytes(), &encoded("拒绝访问\n", gbk)].concat();
        assert_eq!(decoder.decode(&late).text, "fermé\n拒绝访问\n");

        let explicit = |enc| BlockDecoder::new(FallbackPreference::Explicit(enc));
        assert!(explicit(UTF_16LE).needs_whole_input(b"a\n"));
        assert!(!explicit(gbk).needs_whole_input(&encoded("拒绝访问\n", gbk)));
        assert!(explicit(gbk).needs_whole_input(b"a\0\n"));
        assert!(explicit(gbk).needs_whole_input(&[0xFF, 0xFE, 0x22, 0x6F]));

        // The error of a forced encoding is reported once, as for the whole input.
        let bytes = [&encoded("拒绝访问\n", gbk)[..], b"\xFF\n", b"\xFF\n"].concat();
        let pref = FallbackPreference::Explicit(gbk);
        assert_eq!(decode_bytes_with_system_fallback(&bytes, pref, None).invalid_sequences, 1);
        assert_eq!(decode_in_blocks(&bytes, 0, pref, None).1, 1);
    }

    #[test]
    fn decoded_lines_of_mixed_input_use_the_fallback_only_where_needed() {
        let gbk = encoding_rs::GBK;
        let long = "构建模块 完成\n".repeat(8_000);
        for text in [
            "警告: 构建完成\r\n@拒绝访问。\n@文件不存在".to_string(),
            format!("@拒绝访问。\n{long}@文件不存在\n"),
        ] {
            let bytes: Vec<u8> = text
                .split_inclusive('\n')
                .flat_map(|line| match line.strip_prefix('@') {
                    Some(legacy) => encoded(legacy, gbk),
                    None => line.as_bytes().to_vec(),
                })
                .collect();
            let want: Vec<String> = text.replace('@', "").lines().map(str::to_string).collect();
            let mut from_slice = Vec::new();
            for_each_decoded_slice_line_terminated(&bytes, EncodingMode::Auto, Some(gbk), true, |seg, term| {
                from_slice.push(line_segment_lossy(seg, term).into_owned());
            });
            assert!(from_slice == want);
            let mut from_reader = Vec::new();
            let reader = io::Cursor::new(&bytes);
            for_each_decoded_line_terminated(reader, EncodingMode::Auto, Some(gbk), true, |seg, term| {
                from_reader.push(line_segment_lossy(seg, term).into_owned());
            })
            .unwrap();
            assert!(from_reader == want);
        }
    }

    #[tokio::test]
    async fn mixed_output_is_readable_and_mixed_files_are_not_edited_in_place() {
        let base = std::env::temp_dir().join(format!("fastsh_mixed_encoding_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let cwd = base.to_string_lossy().into_owned();
        let gbk_line = encoded("系统找不到指定的文件。\n", encoding_rs::GBK);
        let mixed = ["警告: 构建完成\n".as_bytes(), &gbk_line].concat();
        std::fs::write(base.join("mixed.txt"), &mixed).unwrap();
        std::fs::write(base.join("gbk.txt"), &gbk_line).unwrap();
        let run = |cmd: String| {
            let (cwd, base) = (cwd.clone(), base.clone());
            async move {
                crate::shell::run_command_with_root(&cmd, Some(&cwd), Some(10_000), Some(&base))
                    .await
                    .unwrap()
            }
        };

        let external = if cfg!(windows) { "cmd /c type mixed.txt" } else { "/bin/cat mixed.txt" };
        for cmd in [external, "cat mixed.txt", "sed -n p mixed.txt"] {
            let res = run(format!("export FASTSH_FALLBACK_ENCODING=gbk; {cmd}")).await;
            assert_eq!(res.stdout, "警告: 构建完成\n系统找不到指定的文件。\n", "{cmd}: {}", res.stderr);
            assert!(!res.stderr.contains("[encoding:"), "{cmd}: {}", res.stderr);
        }

        for cmd in ["sed -i 's/a/b/' mixed.txt", "sed -i.bak '1d' mixed.txt", "uniq mixed.txt mixed.txt"] {
            let res = run(format!("export FASTSH_FALLBACK_ENCODING=gbk; {cmd}")).await;
            assert_ne!(res.exit_code, 0, "{cmd}");
            assert!(res.stderr.contains("in-place"), "{cmd}: {}", res.stderr);
            assert_eq!(std::fs::read(base.join("mixed.txt")).unwrap(), mixed, "{cmd}");
        }
        let res = run("export FASTSH_FALLBACK_ENCODING=gbk; sed -i 's/文件/目录/' gbk.txt".to_string()).await;
        assert_eq!(res.exit_code, 0, "{}", res.stderr);
        assert_eq!(
            std::fs::read(base.join("gbk.txt")).unwrap(),
            encoded("系统找不到指定的目录。\n", encoding_rs::GBK)
        );

        crate::workspace_cache::global().unwatch_root(&base);
        let _ = std::fs::remove_dir_all(&base);
    }
}
