use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_matcher::{Captures, Matcher};
use grep_regex::RegexMatcherBuilder;

use crate::args::{FlagSpec, ParseOptions, PosixArgParser};
use crate::atomic_fs::SafeAtomicFile;
use crate::diff::{self, DiffOp};
use crate::workspace_cache;

use super::fence::{
    check_path_within_root_access, is_stdin, raw_implies_dir_target, std_stream,
    validate_safe_write_path_components, ExecCtx, PathAccess, StdStream,
};
use super::fs_ops::{
    arg_strings, read_text_file, read_text_inputs, split_line_ending, text_lines, FileStamp, filter_io, PipeReadAdapter,
    TextBlocks,
};
use super::search::basic_regex_to_rust;
use super::{ShellPipeWriterAdapter, ShellWriteLine as _};

// ============================================================================
// Built-in: `sort`
// ============================================================================

pub(super) const SORT_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("reverse", Some('r'), Some("reverse")),
    FlagSpec::flag("numeric", Some('n'), Some("numeric-sort")),
    FlagSpec::flag("human", Some('h'), Some("human-numeric-sort")),
    FlagSpec::flag("version", Some('V'), Some("version-sort")),
    FlagSpec::flag("unique", Some('u'), Some("unique")),
    FlagSpec::flag("ignore_case", Some('f'), Some("ignore-case")),
    FlagSpec::flag("ignore_blanks", Some('b'), Some("ignore-leading-blanks")),
    FlagSpec::str("key", Some('k'), Some("key")),
    FlagSpec::str("field_sep", Some('t'), Some("field-separator")),
];

pub(super) struct SortCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for SortCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdin = PipeReadAdapter(context.stdin);
            let mut stdout = ShellPipeWriterAdapter(context.stdout);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                run_sort_sync(&args, &cwd, &ctx, &mut stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

fn leading_numeric_prefix(s: &str) -> f64 {
    let trimmed = s.trim_start();
    let mut end = 0;
    let mut seen_digit = false;
    let mut seen_dot = false;
    for (idx, ch) in trimmed.char_indices() {
        if idx == 0 && (ch == '-' || ch == '+') {
            end = idx + ch.len_utf8();
        } else if ch.is_ascii_digit() {
            seen_digit = true;
            end = idx + 1;
        } else if ch == '.' && !seen_dot {
            seen_dot = true;
            end = idx + 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return 0.0;
    }
    trimmed[..end].parse::<f64>().unwrap_or(0.0)
}

fn parse_human_sort_num(s: &str) -> f64 {
    let trimmed = s.trim_start();
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if (idx == 0 && (ch == '-' || ch == '+')) || ch.is_ascii_digit() || ch == '.' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return 0.0;
    }
    let base = trimmed[..end].parse::<f64>().unwrap_or(0.0);
    let mul = match trimmed[end..].chars().next().map(|c| c.to_ascii_uppercase()) {
        Some('K') => 1024.0,
        Some('M') => 1024.0 * 1024.0,
        Some('G') => 1024.0 * 1024.0 * 1024.0,
        Some('T') => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    base * mul
}

/// The order of GNU `sort -V` (`filevercmp` of gnulib): names that start with a dot come
/// first, and file suffixes such as `.tar.gz` only count if the rest is equal.
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let rank = |s: &str| match s {
        "" => 0,
        "." => 1,
        ".." => 2,
        _ if s.starts_with('.') => 3,
        _ => 4,
    };
    let (a_rank, b_rank) = (rank(a), rank(b));
    if a_rank != b_rank || a_rank < 3 {
        return a_rank.cmp(&b_rank);
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    compare_version_parts(&a[..version_stem_len(a)], &b[..version_stem_len(b)])
        .then_with(|| compare_version_parts(a, b))
}

/// Length of `s` without the longest suffix of the form `(\.[A-Za-z~][A-Za-z0-9~]*)*`,
/// which never is all of `s`.
fn version_stem_len(s: &[u8]) -> usize {
    let mut stem = s.len();
    let mut end = s.len();
    while let Some(dot) = s[..end].iter().rposition(|c| !c.is_ascii_alphanumeric() && *c != b'~') {
        let starts_suffix = s[dot + 1..end].first().is_some_and(|c| !c.is_ascii_digit());
        if dot == 0 || s[dot] != b'.' || !starts_suffix {
            break;
        }
        stem = dot;
        end = dot;
    }
    stem
}

/// Compares runs of digits by value and all else by character: `~`, then the end of the
/// text, then letters, then other characters.
fn compare_version_parts(mut a: &[u8], mut b: &[u8]) -> std::cmp::Ordering {
    let order = |s: &[u8]| match s.first() {
        Some(b'~') => -1,
        None => 0,
        Some(c) if c.is_ascii_digit() => 1,
        Some(c) if c.is_ascii_alphabetic() => i32::from(*c),
        Some(c) => i32::from(*c) + 256,
    };
    let starts_with_digit = |s: &[u8]| s.first().is_some_and(u8::is_ascii_digit);
    fn split_number(s: &[u8]) -> (&[u8], &[u8]) {
        let zeros = s.iter().take_while(|c| **c == b'0').count();
        let digits = s[zeros..].iter().take_while(|c| c.is_ascii_digit()).count();
        s[zeros..].split_at(digits)
    }
    while !a.is_empty() || !b.is_empty() {
        while !(a.is_empty() || starts_with_digit(a)) || !(b.is_empty() || starts_with_digit(b)) {
            let ord = order(a).cmp(&order(b));
            if ord.is_ne() {
                return ord;
            }
            (a, b) = (&a[1..], &b[1..]);
        }
        let ((a_number, a_rest), (b_number, b_rest)) = (split_number(a), split_number(b));
        let ord = a_number.len().cmp(&b_number.len()).then_with(|| a_number.cmp(b_number));
        if ord.is_ne() {
            return ord;
        }
        (a, b) = (a_rest, b_rest);
    }
    std::cmp::Ordering::Equal
}

#[derive(Clone, Copy)]
struct SortKeySpec {
    start_col: Option<usize>,
    start_char: Option<usize>,
    end_col: Option<usize>,
    end_char: Option<usize>,
    numeric: bool,
    reverse: bool,
    human: bool,
    version: bool,
    ignore_case: bool,
    ignore_blanks: bool,
}

#[derive(Clone, Copy)]
struct SortKeyVal {
    start: usize,
    end: usize,
    num: f64,
}

struct SortItem {
    line: String,
    ending: &'static str,
    keys: Vec<SortKeyVal>,
}

fn find_field_bounds(line: &str, field_sep: Option<char>, target_1based: usize) -> Option<(usize, usize)> {
    if target_1based == 0 {
        return None;
    }
    if let Some(sep) = field_sep {
        let mut idx = 1usize;
        let mut start = 0usize;
        for (byte_idx, ch) in line.char_indices() {
            if ch == sep {
                if idx == target_1based {
                    return Some((start, byte_idx));
                }
                idx += 1;
                start = byte_idx + ch.len_utf8();
            }
        }
        if idx == target_1based {
            Some((start, line.len()))
        } else {
            None
        }
    } else {
        let mut idx = 0usize;
        let mut in_word = false;
        let mut word_start = 0usize;
        for (byte_idx, ch) in line.char_indices() {
            if ch.is_whitespace() {
                if in_word {
                    if idx == target_1based {
                        return Some((word_start, byte_idx));
                    }
                    in_word = false;
                }
            } else if !in_word {
                in_word = true;
                idx += 1;
                word_start = byte_idx;
            }
        }
        if in_word && idx == target_1based {
            Some((word_start, line.len()))
        } else {
            None
        }
    }
}

fn sort_key_span(line: &str, spec: SortKeySpec, field_sep: Option<char>) -> (usize, usize) {
    let find_field_bounds = |line: &str, field_sep: Option<char>, col: usize| {
        if !spec.version || field_sep.is_some() {
            return find_field_bounds(line, field_sep, col);
        }
        // As in GNU, the blanks before a field belong to it, and may be all it has.
        let blank = [' ', '\t'];
        let (mut start, mut rest) = (0, line);
        for _ in 0..col {
            start = line.len() - rest.len();
            rest = rest.trim_start_matches(blank).trim_start_matches(|c| !blank.contains(&c));
        }
        (start < line.len()).then_some((start, line.len() - rest.len()))
    };
    let (mut start, mut end) = match spec.start_col {
        None => (0, line.len()),
        Some(sc) => {
            let Some((s0, _)) = find_field_bounds(line, field_sep, sc) else {
                return (0, 0);
            };
            let e0 = match spec.end_col {
                Some(ec) => {
                    if ec < sc {
                        return (0, 0);
                    }
                    match find_field_bounds(line, field_sep, ec) {
                        Some((_, e_end)) => e_end,
                        None => line.len(),
                    }
                }
                None => line.len(),
            };
            if s0 > e0 {
                return (0, 0);
            }
            (s0, e0)
        }
    };

    if spec.ignore_blanks && start < end {
        let trimmed = line[start..end].trim_start();
        start = end - trimmed.len();
    }
    if let Some(c_off) = spec.start_char {
        let skip = c_off.saturating_sub(1);
        if let Some((rel, _)) = line[start..end].char_indices().nth(skip) {
            start += rel;
        } else {
            return (0, 0);
        }
    }
    if let (Some(ec), Some(e_char)) = (spec.end_col, spec.end_char) {
        if e_char > 0 {
            if let Some((es, ee)) = find_field_bounds(line, field_sep, ec) {
                let mut field_slice_start = es;
                if spec.ignore_blanks && field_slice_start < ee {
                    let trimmed = line[field_slice_start..ee].trim_start();
                    field_slice_start = ee - trimmed.len();
                }
                let cut = line[field_slice_start..ee]
                    .char_indices()
                    .nth(e_char)
                    .map(|(rel, _)| field_slice_start + rel)
                    .unwrap_or(ee);
                end = end.min(cut);
            }
        }
    }
    if start > end {
        (0, 0)
    } else {
        (start, end)
    }
}

fn parse_key_endpoint<'a>(part: &'a str, full_spec: &str) -> Result<(usize, Option<usize>, &'a str), String> {
    let digits_end = part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(part.len());
    let col = part[..digits_end]
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("sort: invalid key specification '{full_spec}'"))?;
    let mut rem = &part[digits_end..];
    let char_pos = if let Some(after_dot) = rem.strip_prefix('.') {
        let c_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if c_end == 0 {
            return Err(format!("sort: invalid key specification '{full_spec}'"));
        }
        let cp = after_dot[..c_end]
            .parse::<usize>()
            .map_err(|_| format!("sort: invalid key specification '{full_spec}'"))?;
        rem = &after_dot[c_end..];
        Some(cp)
    } else {
        None
    };
    Ok((col, char_pos, rem))
}

fn parse_sort_key_spec(spec: &str, globals: SortKeySpec) -> Result<SortKeySpec, String> {
    let mut parts = spec.split(',');
    let start_str = parts.next().unwrap_or("");
    let end_str = parts.next();
    if parts.next().is_some() {
        return Err(format!("sort: invalid key specification '{spec}'"));
    }

    let (start_col, start_char, start_mods) = parse_key_endpoint(start_str, spec)?;
    let (end_col, end_char, end_mods) = if let Some(es) = end_str {
        let (ec, echar, em) = parse_key_endpoint(es, spec)?;
        (Some(ec), echar, em)
    } else {
        (None, None, "")
    };

    let position = SortKeySpec {
        start_col: Some(start_col),
        start_char,
        end_col,
        end_char,
        ..globals
    };
    if start_mods.is_empty() && end_mods.is_empty() {
        return Ok(position);
    }
    let mut key = SortKeySpec {
        numeric: false,
        reverse: false,
        human: false,
        version: false,
        ignore_case: false,
        ignore_blanks: false,
        ..position
    };
    for ch in start_mods.chars().chain(end_mods.chars()) {
        match ch {
            'n' => key.numeric = true,
            'r' => key.reverse = true,
            'h' => key.human = true,
            'V' => key.version = true,
            'f' => key.ignore_case = true,
            'b' => key.ignore_blanks = true,
            other => {
                return Err(format!(
                    "sort: unsupported key modifier '-{other}' in '{spec}'"
                ));
            }
        }
    }
    Ok(key)
}

fn compare_key_val(
    a_line: &str,
    b_line: &str,
    ka: SortKeyVal,
    kb: SortKeyVal,
    spec: SortKeySpec,
) -> std::cmp::Ordering {
    let sa = &a_line[ka.start..ka.end];
    let sb = &b_line[kb.start..kb.end];
    let ord = if spec.human || spec.numeric {
        ka.num.total_cmp(&kb.num)
    } else if spec.version && spec.ignore_case {
        compare_versions(&sa.to_ascii_uppercase(), &sb.to_ascii_uppercase())
    } else if spec.version {
        compare_versions(sa, sb)
    } else if spec.ignore_case {
        super::fs_ops::cmp_ascii_ci(sa, sb)
    } else {
        sa.cmp(sb)
    };
    if spec.reverse {
        ord.reverse()
    } else {
        ord
    }
}

pub(super) fn run_sort_sync<R: Read + ?Sized, W: Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let parsed = match PosixArgParser::parse("sort", SORT_FLAGS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(msg) => {
            let _ = stderr.write_line(&msg);
            return 2;
        }
    };
    let global_spec = SortKeySpec {
        start_col: None,
        start_char: None,
        end_col: None,
        end_char: None,
        numeric: parsed.has("numeric"),
        reverse: parsed.has("reverse"),
        human: parsed.has("human"),
        version: parsed.has("version"),
        ignore_case: parsed.has("ignore_case"),
        ignore_blanks: parsed.has("ignore_blanks"),
    };
    let unique = parsed.has("unique");
    let field_sep = parsed
        .last_str("field_sep")
        .and_then(|v| v.chars().next());

    let mut key_specs: Vec<SortKeySpec> = Vec::new();
    for k in parsed.strs("key") {
        match parse_sort_key_spec(k, global_spec) {
            Ok(spec) => key_specs.push(spec),
            Err(msg) => {
                let _ = stderr.write_line(&msg);
                return 2;
            }
        }
    }
    let has_explicit_keys = !key_specs.is_empty();
    if !has_explicit_keys {
        key_specs.push(global_spec);
    }
    if key_specs.iter().any(|spec| spec.version && (spec.numeric || spec.human)) {
        let _ = stderr.write_line("sort: -V cannot be combined with -n or -h");
        return 2;
    }

    let files = parsed.into_positionals();
    let lines = match read_text_inputs(&files, cwd, ctx, stdin, "sort", stderr) {
        Ok(l) => l,
        Err(c) => return c,
    };

    let mut items: Vec<SortItem> = lines
        .into_iter()
        .map(|(line, ending)| {
            let keys = key_specs
                .iter()
                .map(|&spec| {
                    let (start, end) = sort_key_span(&line, spec, field_sep);
                    let key_slice = &line[start..end];
                    let num = if spec.human {
                        parse_human_sort_num(key_slice)
                    } else if spec.numeric {
                        leading_numeric_prefix(key_slice)
                    } else {
                        0.0
                    };
                    SortKeyVal { start, end, num }
                })
                .collect();
            SortItem { line, ending, keys }
        })
        .collect();

    items.sort_by(|a, b| {
        for ((&spec, &ka), &kb) in key_specs.iter().zip(&a.keys).zip(&b.keys) {
            let ord = compare_key_val(&a.line, &b.line, ka, kb, spec);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        if unique {
            // The first of equal lines in the input is the one to keep.
            return std::cmp::Ordering::Equal;
        }
        let tie = if global_spec.ignore_case && !has_explicit_keys {
            super::fs_ops::cmp_ascii_ci(&a.line, &b.line)
        } else {
            a.line.cmp(&b.line)
        };
        if global_spec.reverse {
            tie.reverse()
        } else {
            tie
        }
    });

    if unique {
        items.dedup_by(|a, b| {
            key_specs
                .iter()
                .zip(&a.keys)
                .zip(&b.keys)
                .all(|((&spec, &ka), &kb)| {
                    if spec.version {
                        compare_key_val(&a.line, &b.line, ka, kb, spec).is_eq()
                    } else if spec.human || spec.numeric {
                        ka.num == kb.num
                    } else if spec.ignore_case {
                        a.line[ka.start..ka.end].eq_ignore_ascii_case(&b.line[kb.start..kb.end])
                    } else {
                        a.line[ka.start..ka.end] == b.line[kb.start..kb.end]
                    }
                })
        });
    }

    if !items.is_empty() {
        let out: String = items.iter().flat_map(|item| [item.line.as_str(), item.ending]).collect();
        let _ = stdout.write_all(out.as_bytes());
    }
    0
}

// ============================================================================
// Built-in: `uniq`
// ============================================================================

pub(super) const UNIQ_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("count", Some('c'), Some("count")),
    FlagSpec::flag("repeated", Some('d'), Some("repeated")),
    FlagSpec::flag("unique", Some('u'), Some("unique")),
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
];

pub(super) struct UniqCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for UniqCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdin = PipeReadAdapter(context.stdin);
            let mut stdout = ShellPipeWriterAdapter(context.stdout);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                run_uniq_sync(&args, &cwd, &ctx, &mut stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

/// Recheck identity and cancellation just before each atomic replacement.
/// This is not a compare-and-swap against an unrelated concurrent writer.
fn commit_uniq(
    path: &Path,
    expected: Option<FileStamp>,
    bytes: &[u8],
    root: Option<&Path>,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<()> {
    if cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    let mut staged = SafeAtomicFile::create(path, root, true)?;
    staged.write_all(bytes)?;
    staged.commit_checked(|target| {
        if FileStamp::destination(target)? != expected {
            return Err(std::io::Error::other("output changed during processing"));
        }
        if cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }).map(|_| ())
}

pub(super) fn run_uniq_sync<R: Read + ?Sized, W: Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let parsed = match PosixArgParser::parse("uniq", UNIQ_FLAGS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(msg) => {
            let _ = stderr.write_line(&msg);
            return 2;
        }
    };
    let show_count = parsed.has("count");
    let only_dups = parsed.has("repeated");
    let only_unique = parsed.has("unique");
    let ignore_case = parsed.has("ignore_case");
    let files = parsed.into_positionals();
    if files.len() > 2 {
        let _ = stderr.write_line(&format!("uniq: extra operand '{}'", files[2]));
        return 2;
    }

    let input_files = &files[..files.len().min(1)];
    let stream = files.get(1).and_then(|s| std_stream(s));
    let to_stderr = stream == Some(StdStream::Err);
    let output = files
        .get(1)
        .filter(|s| s.as_str() != "-" && !to_stderr && stream != Some(StdStream::Out));
    let aborted = || ctx.stats.abort_flag.load(Ordering::Acquire);
    if aborted() {
        return 124;
    }
    let mut in_place = None;
    let mut destination = None;
    if let Some(raw) = output.filter(|raw| !super::fence::is_null_device(raw)) {
        if raw_implies_dir_target(raw) {
            let _ = stderr.write_line(&format!("uniq: {raw}: Is a directory"));
            return 2;
        }
        let path = match ctx.resolve_path(cwd, raw, PathAccess::Write) {
            Ok(path) => path,
            Err(msg) => {
                let _ = stderr.write_line(&msg);
                return 1;
            }
        };
        let stamp = match validate_safe_write_path_components(&path, false)
            .and_then(|_| FileStamp::destination(&path))
        {
            Ok(stamp) => stamp,
            Err(e) => {
                let _ = stderr.write_line(&format!("uniq: {raw}: {e}"));
                return 2;
            }
        };
        if let (Some(target), Some(src)) = (stamp, input_files.first().filter(|s| {
            !is_stdin(s) && !super::fence::is_null_device(s)
        })) {
            let source = match ctx.resolve_path(cwd, src, PathAccess::Read) {
                Ok(path) => path,
                Err(msg) => {
                    let _ = stderr.write_line(&msg);
                    return 1;
                }
            };
            // Hold the very input handle whose identity we checked. Never
            // re-read an in-place operand through the cache or by pathname.
            let snapshot = (|| -> std::io::Result<Option<Vec<u8>>> {
                let mut file = std::fs::File::open(source)?;
                let stamp = FileStamp::from_file(&file)?;
                if !stamp.same_file(&target) {
                    return Ok(None);
                }
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                if target != stamp || FileStamp::from_file(&file)? != stamp {
                    return Err(std::io::Error::other("input changed during processing"));
                }
                Ok(Some(bytes))
            })();
            match snapshot {
                Err(e) => {
                    let _ = stderr.write_line(&format!("uniq: {src}: {e}"));
                    return 2;
                }
                Ok(Some(bytes)) => {
                    let (decoded, encoding) = crate::encoding::decode_bytes_smart_with_encoding(
                        &bytes, ctx.fallback_preference(), true,
                    );
                    // Valid UTF-8 can still carry embedded binary data. Reject
                    // decoded NULs without confusing UTF-16 code units for NULs.
                    if decoded.text.contains('\0') {
                        let _ = stderr.write_line("uniq: refusing to edit binary input in place");
                        return 2;
                    }
                    if let Err(msg) = crate::encoding::verify_lossless_source_roundtrip(
                        &bytes, &decoded, encoding,
                    ) {
                        let _ = stderr.write_line(&format!("uniq: {src}: {msg}"));
                        return 2;
                    }
                    in_place = Some((decoded.text, encoding));
                }
                Ok(None) => {}
            }
        }
        destination = Some((path, stamp));
    }

    let mut out = String::new();
    let mut group: Option<(&str, &str, usize)> = None;
    let mut flush = |(line, ending, count): (&str, &str, usize)| {
        if (only_dups && count < 2) || (only_unique && count > 1) {
            return;
        }
        if show_count {
            out.push_str(&format!("{count:>7} "));
        }
        out.push_str(line);
        out.push_str(ending);
    };
    let normal;
    let lines: Box<dyn Iterator<Item = (&str, &str)> + '_> = if let Some((text, encoding)) = &in_place {
        let text = if *encoding == crate::encoding::SourceEncoding::Utf8 {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        Box::new(text.split_inclusive('\n').map(split_line_ending))
    } else {
        normal = match read_text_inputs(input_files, cwd, ctx, stdin, "uniq", stderr) {
            Ok(lines) => lines,
            Err(code) => return code,
        };
        Box::new(normal.iter().map(|(line, ending)| (line.as_str(), *ending)))
    };
    for (line, ending) in lines {
        if aborted() {
            return 124;
        }
        if let Some((first, eol, count)) = group {
            if (ignore_case && line.eq_ignore_ascii_case(first)) || line == first {
                // Preserve the retained line's terminator without inventing a
                // final newline for an unterminated last group.
                group = Some((first, if ending.is_empty() { "" } else { eol }, count + 1));
                continue;
            }
            flush((first, eol, count));
        }
        group = Some((line, ending, 1));
    }
    if let Some(group) = group {
        flush(group);
    }
    if let Some((path, stamp)) = destination {
        let bytes = match in_place {
            Some((text, encoding)) => {
                if encoding == crate::encoding::SourceEncoding::Utf8 && text.starts_with('\u{feff}') {
                    out.insert(0, '\u{feff}');
                }
                match crate::encoding::encode_text_for_source(&out, encoding) {
                    Ok(bytes) => bytes,
                    Err(msg) => {
                        let _ = stderr.write_line(&format!("uniq: {msg}"));
                        return 2;
                    }
                }
            }
            None => out.into_bytes(),
        };
        if let Err(e) = commit_uniq(&path, stamp, &bytes, ctx.root.as_deref(), aborted) {
            if e.kind() == std::io::ErrorKind::Interrupted && aborted() {
                return 124;
            }
            let _ = stderr.write_line(&format!("uniq: {}: {e}", path.display()));
            return if e.kind() == std::io::ErrorKind::PermissionDenied { 1 } else { 2 };
        }
    } else if output.is_none() && !out.is_empty() {
        let _ = if to_stderr { stderr.write_all(out.as_bytes()) } else { stdout.write_all(out.as_bytes()) };
    }
    0
}

// ============================================================================
// Built-in: `sed` (line/range print, deletion, regex s/// substitution)
// ============================================================================

pub(super) const SED_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("quiet", Some('n'), Some("quiet")).with_aliases(&["silent"]),
    FlagSpec::flag("extended", Some('E'), Some("regexp-extended")),
    FlagSpec::flag("extended", Some('r'), None),
    FlagSpec::opt_str("in_place", Some('i'), Some("in-place")),
    FlagSpec::str("expression", Some('e'), Some("expression")),
];

pub(super) struct SedCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for SedCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let (mut stdin, mut stdout) = filter_io(context.stdin, context.stdout, &ctx);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                let (stdout, stderr): (&mut dyn Write, &mut dyn Write) = (&mut stdout, &mut stderr);
                run_sed_sync(&args, &cwd, &ctx, &mut stdin, stdout, stderr)
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

#[derive(Clone)]
enum SedEndpoint {
    Line(usize),
    Last,
    Regex(grep_regex::RegexMatcher),
}

impl SedEndpoint {
    fn matches(&self, lnum: usize, last: bool, line: &str) -> bool {
        match self {
            Self::Line(n) => lnum == *n,
            Self::Last => last,
            Self::Regex(m) => m.is_match(line.as_bytes()).unwrap_or(false),
        }
    }

    fn matches_end(&self, lnum: usize, last: bool, line: &str) -> bool {
        match self {
            Self::Line(n) => lnum >= *n,
            Self::Last => last,
            Self::Regex(m) => m.is_match(line.as_bytes()).unwrap_or(false),
        }
    }
}

enum SedAddr {
    All,
    Single(SedEndpoint),
    LineRange(usize, Option<usize>),
    Span(SedEndpoint, SedEndpoint),
    /// GNU `0,/re/`: active from the start, so line 1 may already end it.
    FromStart(SedEndpoint),
}

impl SedAddr {
    /// Whether `$` occurs, which needs to know if another line follows.
    fn names_last(&self) -> bool {
        match self {
            Self::All | Self::LineRange(..) => false,
            Self::Single(ep) | Self::FromStart(ep) => matches!(ep, SedEndpoint::Last),
            Self::Span(start, end) => [start, end].iter().any(|ep| matches!(ep, SedEndpoint::Last)),
        }
    }

    fn matches(&self, lnum: usize, last: bool, line: &str, active: &mut bool) -> bool {
        match self {
            Self::All => true,
            Self::Single(ep) => ep.matches(lnum, last, line),
            // An end before the start still selects the start line.
            Self::LineRange(start, end) => {
                lnum == *start || (lnum > *start && end.is_none_or(|e| lnum <= e))
            }
            // `active` starts out false for every rule, so here it means "ended".
            Self::FromStart(end_ep) => {
                if *active {
                    return false;
                }
                *active = end_ep.matches_end(lnum, last, line);
                true
            }
            Self::Span(start_ep, end_ep) => {
                if !*active {
                    if start_ep.matches(lnum, last, line) {
                        // POSIX: numeric end <= current line ends immediately; regex end starts checking on next line.
                        let end_now = matches!(end_ep, SedEndpoint::Line(n) if lnum >= *n)
                            || (matches!(end_ep, SedEndpoint::Last) && last);
                        *active = !end_now;
                        true
                    } else {
                        false
                    }
                } else {
                    if end_ep.matches_end(lnum, last, line) {
                        *active = false;
                    }
                    true
                }
            }
        }
    }
}

enum SedAction {
    Print,
    Delete,
    Quit,
    Sub {
        matcher: grep_regex::RegexMatcher,
        repl: Vec<ReplPart>,
        global: bool,
        nth: Option<usize>,
        print_on_match: bool,
    },
}

struct SedRule {
    addr: SedAddr,
    action: SedAction,
}

/// Regex state shared by every `-e` script of one sed run.
#[derive(Default)]
struct SedRegexes {
    extended: bool,
    /// The regex an empty `//` refers to, in Rust syntax.
    last: Option<String>,
    names_cr: bool,
}

/// Shared POSIX bracket-expression (`[...]`, `[]...]`, `[^]...]`, `[:...:]`, `[....]`, `[=..=]`)
/// state machine used by `sed` address/substitution scanners and `awk` regex
/// tokenization so delimiters like `/` inside `[...]` never terminate regex literals prematurely.
#[derive(Clone, Copy, Default)]
pub(crate) struct RegexClassState {
    in_class: bool,
    at_start: bool,
    after_caret: bool,
    posix_inner: Option<char>,
    posix_closing: bool,
}

impl RegexClassState {
    #[inline]
    pub(crate) fn in_class(&self) -> bool {
        self.in_class
    }

    /// Records a backslash escape, whose two characters bypass `step`. Without
    /// it, the `]` of `[\/]` would still count as a leading literal. Escapes keep
    /// their meaning inside brackets here, except those of `backslash_is_member`, so
    /// `[\d_]` matches digits; POSIX would match a backslash and a `d`.
    pub(crate) fn step_escape(&mut self) {
        self.at_start = false;
        self.after_caret = false;
        self.posix_closing = false;
    }

    pub(crate) fn step(&mut self, ch: char, next: Option<char>) {
        if !self.in_class {
            if ch == '[' {
                self.in_class = true;
                self.at_start = true;
                self.after_caret = false;
                self.posix_inner = None;
                self.posix_closing = false;
            }
            return;
        }
        if let Some(marker) = self.posix_inner {
            if self.posix_closing && ch == ']' {
                self.posix_inner = None;
                self.posix_closing = false;
            } else {
                self.posix_closing = ch == marker;
            }
            self.at_start = false;
            self.after_caret = false;
            return;
        }
        if self.at_start {
            if ch == '^' {
                self.at_start = false;
                self.after_caret = true;
                return;
            }
            self.at_start = false;
            if ch == ']' {
                return;
            }
            if ch == '[' && matches!(next, Some(':' | '.' | '=')) {
                self.posix_inner = next;
                self.posix_closing = false;
            }
            return;
        }
        if self.after_caret {
            self.after_caret = false;
            if ch == ']' {
                return;
            }
            if ch == '[' && matches!(next, Some(':' | '.' | '=')) {
                self.posix_inner = next;
                self.posix_closing = false;
            }
            return;
        }
        if ch == '[' && matches!(next, Some(':' | '.' | '=')) {
            self.posix_inner = next;
            self.posix_closing = false;
        } else if ch == ']' {
            self.in_class = false;
        }
    }
}

fn parse_sed_regex_addr<'a>(
    s: &'a str,
    regexes: &mut SedRegexes,
) -> Result<(grep_regex::RegexMatcher, &'a str), String> {
    let rest_after_slash = s
        .strip_prefix('/')
        .ok_or_else(|| "sed: expected '/' for regex address".to_string())?;
    let (pat, rest) = parse_delimited_part(rest_after_slash, '/', true)
        .map_err(|_| "sed: unterminated regex address")?;
    let matcher = regexes.build(&pat, false)?;
    Ok((matcher, rest.trim_start()))
}

fn parse_sed_endpoint<'a>(
    s: &'a str,
    regexes: &mut SedRegexes,
) -> Result<Option<(SedEndpoint, &'a str)>, String> {
    let trimmed = s.trim_start();
    if trimmed.starts_with('/') {
        let (m, rest) = parse_sed_regex_addr(trimmed, regexes)?;
        return Ok(Some((SedEndpoint::Regex(m), rest)));
    }
    if let Some(rest) = trimmed.strip_prefix('$') {
        return Ok(Some((SedEndpoint::Last, rest.trim_start())));
    }
    let num_end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if num_end > 0 {
        let n: usize = trimmed[..num_end]
            .parse()
            .map_err(|_| "sed: invalid line number".to_string())?;
        return Ok(Some((SedEndpoint::Line(n), trimmed[num_end..].trim_start())));
    }
    Ok(None)
}

const SED_LINE_ZERO: &str = "sed: line address 0 is only valid as '0,/regex/'";

fn parse_sed_addr_prefix<'a>(
    s: &'a str,
    regexes: &mut SedRegexes,
) -> Result<(SedAddr, &'a str), String> {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return Err("empty sed command".to_string());
    }
    let Some((first_ep, rest)) = parse_sed_endpoint(trimmed, regexes)? else {
        return Ok((SedAddr::All, trimmed));
    };
    if let Some(after_comma) = rest.strip_prefix(',') {
        let Some((second_ep, rem)) = parse_sed_endpoint(after_comma, regexes)? else {
            return Err("sed: invalid range end".to_string());
        };
        let addr = match (first_ep, second_ep) {
            (SedEndpoint::Line(0), end @ SedEndpoint::Regex(_)) => SedAddr::FromStart(end),
            (SedEndpoint::Line(0), _) => return Err(SED_LINE_ZERO.to_string()),
            (SedEndpoint::Line(a), SedEndpoint::Line(b)) => SedAddr::LineRange(a, Some(b)),
            (SedEndpoint::Line(a), SedEndpoint::Last) => SedAddr::LineRange(a, None),
            (a, b) => SedAddr::Span(a, b),
        };
        return Ok((addr, rem));
    }
    if matches!(first_ep, SedEndpoint::Line(0)) {
        return Err(SED_LINE_ZERO.to_string());
    }
    Ok((SedAddr::Single(first_ep), rest))
}

fn parse_delimited_part(
    s: &str,
    delim: char,
    track_classes: bool,
) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut chars = s.char_indices().peekable();
    let mut class_state = RegexClassState::default();
    while let Some((idx, ch)) = chars.next() {
        let in_class = track_classes && class_state.in_class();
        if ch == '\\' && !(in_class && backslash_is_member(&s[idx + 1..])) {
            if let Some((_, next_ch)) = chars.next() {
                if next_ch != delim {
                    out.push('\\');
                } else if in_class {
                    // GNU sed keeps this backslash as a member: `[\/]` matches both.
                    out.push_str(r"\\");
                }
                out.push(next_ch);
                class_state.step_escape();
            } else {
                out.push('\\');
            }
        } else if ch == delim && !in_class {
            return Ok((out, &s[idx + ch.len_utf8()..]));
        } else {
            if track_classes {
                let next_ch = chars.peek().map(|&(_, c)| c);
                class_state.step(ch, next_ch);
            }
            out.push(ch);
        }
    }
    Err(format!("sed: unterminated '{delim}' delimiter"))
}

/// Whether the backslash before `rest`, in a `sed` or `grep` bracket expression, is a
/// plain character. For POSIX it always is, so `[/\]` ends here; before other characters
/// it is still read as an escape.
fn backslash_is_member(rest: &str) -> bool {
    rest.starts_with(']') || ["[:", "[.", "[="].iter().any(|open| rest.starts_with(open))
}

/// One member of a POSIX bracket expression.
enum BracketMember<'a> {
    Char(char),
    /// The character after a backslash.
    Escape(char),
    /// `[:alpha:]`
    Class(&'a str),
    /// Something that no POSIX tool accepts, such as `[:foo:]`.
    Invalid(&'a str),
}

impl<'a> BracketMember<'a> {
    fn parse(pat: &'a str, awk: bool) -> Option<(Self, &'a str)> {
        const CLASSES: [&str; 12] = [
            "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space", "upper", "xdigit",
        ];
        let mut chars = pat.chars();
        let first = chars.next()?;
        let rest = chars.as_str();
        if first == '\\' && (awk || !backslash_is_member(rest)) {
            let escaped = chars.next()?;
            return Some((Self::Escape(escaped), chars.as_str()));
        }
        let Some(marker) = rest.chars().next().filter(|c| first == '[' && matches!(c, ':' | '.' | '=')) else {
            return Some((Self::Char(first), rest));
        };
        let Some(len) = rest[1..].find(&format!("{marker}]")) else {
            return Some((Self::Invalid(pat), ""));
        };
        let name = &rest[1..1 + len];
        let (member, rest) = pat.split_at(len + 4);
        let mut chars = name.chars();
        let member = match (marker, chars.next(), chars.next()) {
            (':', ..) if CLASSES.contains(&name) => Self::Class(member),
            ('.' | '=', Some(only), None) => Self::Char(only),
            _ => Self::Invalid(member),
        };
        Some((member, rest))
    }

    fn push_to(&self, out: &mut String) {
        match self {
            Self::Char(c) => {
                if matches!(c, '\\' | '[' | ']' | '^' | '-' | '&' | '~') {
                    out.push('\\');
                }
                out.push(*c);
            }
            Self::Escape(c) => out.extend(['\\', *c]),
            Self::Class(class) => out.push_str(class),
            // No property has such a name, so the regex is rejected with this text.
            Self::Invalid(text) => out.extend([r"\p{", text, "}"]),
        }
    }
}

/// Translates the bracket expression whose `[` comes just before `pat` to Rust regex
/// syntax, and returns the pattern after it.
///
/// Rust reads `[`, `&&`, `--` and `~~` in there as nested classes and set operations;
/// POSIX has only literals and ranges, as in `[+--]`. An expression without an end stays
/// one, which Rust rejects.
pub(super) fn bracket_to_rust<'a>(pat: &'a str, awk: bool, out: &mut String) -> &'a str {
    out.push('[');
    let mut rest = pat;
    if let Some(negated) = rest.strip_prefix('^') {
        out.push('^');
        rest = negated;
    }
    let mut first = true;
    while first || !rest.starts_with(']') {
        first = false;
        let Some((member, after)) = BracketMember::parse(rest, awk) else {
            return "";
        };
        member.push_to(out);
        rest = after;
        if matches!(member, BracketMember::Class(_)) || rest.starts_with("-]") {
            continue;
        }
        let end = rest.strip_prefix('-').and_then(|end| BracketMember::parse(end, awk));
        if let Some((end, after)) = end {
            out.push('-');
            match end {
                BracketMember::Class(class) => BracketMember::Invalid(class).push_to(out),
                end => end.push_to(out),
            }
            rest = after;
        }
    }
    out.push(']');
    &rest[1..]
}

/// Translates a POSIX extended regex (`sed -E`, `grep -E`, `awk`) to Rust regex syntax.
///
/// In `awk`, a backslash escapes any character in brackets, and a `{` that does not open
/// a valid interval is literal.
pub(crate) fn ere_to_rust(pat: &str, awk: bool) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut chars = pat.chars();
    let mut has_atom = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                out.push(ch);
                out.extend(chars.next());
                has_atom = true;
                continue;
            }
            '[' => {
                chars = bracket_to_rust(chars.as_str(), awk, &mut out).chars();
                has_atom = true;
                continue;
            }
            '{' if awk && !(has_atom && opens_interval(chars.as_str())) => out.push('\\'),
            _ => {}
        }
        has_atom = !matches!(ch, '(' | '|' | '^');
        out.push(ch);
    }
    out
}

/// Whether a regex names the carriage return, as in `s/\r$//`. The CR of a CRLF
/// line ending is then part of the line instead of its terminator.
pub(crate) fn regex_names_cr(pat: &str) -> bool {
    let mut chars = pat.chars();
    while let Some(ch) = chars.next() {
        let escaped_cr = ch == '\\'
            && match chars.next() {
                Some('r') => true,
                Some('x') => matches!(chars.as_str().get(..2), Some("0d" | "0D")),
                _ => false,
            };
        if ch == '\r' || escaped_cr {
            return true;
        }
    }
    false
}

/// Whether the text after a `{` is an interval body such as `2}`, `2,}` or `2,5}`.
fn opens_interval(rest: &str) -> bool {
    let Some((body, _)) = rest.split_once('}') else {
        return false;
    };
    let (min, max) = body.split_once(',').unwrap_or((body, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    !min.is_empty() && digits(min) && digits(max)
}

impl SedRegexes {
    fn build(&mut self, pat: &str, ignore_case: bool) -> Result<grep_regex::RegexMatcher, String> {
        let rust_pat = if pat.is_empty() {
            self.last
                .clone()
                .ok_or_else(|| "sed: no previous regular expression".to_string())?
        } else if self.extended {
            ere_to_rust(pat, false)
        } else {
            basic_regex_to_rust(pat)
        };
        // Only an earlier `s///` can put a newline in the line; `.` matches it.
        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(ignore_case)
            .dot_matches_new_line(true)
            .build(&rust_pat)
            .map_err(|e| format!("sed: invalid regex '{pat}': {e}"))?;
        self.names_cr |= regex_names_cr(&rust_pat);
        self.last = Some(rust_pat);
        Ok(matcher)
    }
}

fn parse_sed_script(
    script: &str,
    regexes: &mut SedRegexes,
) -> Result<Vec<SedRule>, String> {
    let mut rules = Vec::new();
    let mut rem = script.trim();
    while !rem.is_empty() {
        rem = rem.trim_start_matches([';', ' ', '\t', '\r', '\n']);
        if rem.is_empty() {
            break;
        }
        let (addr, cmd_rest) = parse_sed_addr_prefix(rem, regexes)?;
        let Some(first) = cmd_rest.chars().next() else {
            return Err("sed: missing command after address".to_string());
        };
        match first {
            'p' => {
                rules.push(SedRule {
                    addr,
                    action: SedAction::Print,
                });
                rem = &cmd_rest[1..];
            }
            'd' => {
                rules.push(SedRule {
                    addr,
                    action: SedAction::Delete,
                });
                rem = &cmd_rest[1..];
            }
            'q' => {
                rules.push(SedRule {
                    addr,
                    action: SedAction::Quit,
                });
                rem = &cmd_rest[1..];
            }
            's' => {
                let after_s = &cmd_rest[1..];
                let delim = after_s
                    .chars()
                    .next()
                    .ok_or("sed: missing delimiter after 's'")?;
                let after_d1 = &after_s[delim.len_utf8()..];
                let (pat, after_pat) = parse_delimited_part(after_d1, delim, delim != '[')?;
                let (repl, after_repl) = parse_delimited_part(after_pat, delim, false)?;
                let flag_end = after_repl
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(after_repl.len());
                let flags = &after_repl[..flag_end];
                let mut global = false;
                let mut case_insensitive = false;
                let mut print_on_match = false;
                let mut nth_digits = String::new();
                let mut digits_closed = false;
                for f in flags.chars() {
                    if f.is_ascii_digit() {
                        if digits_closed {
                            return Err(format!("sed: multiple occurrence counts in s-flags '{flags}'"));
                        }
                        nth_digits.push(f);
                    } else {
                        if !nth_digits.is_empty() {
                            digits_closed = true;
                        }
                        match f {
                            'g' => global = true,
                            'i' | 'I' => case_insensitive = true,
                            'p' => print_on_match = true,
                            other => return Err(format!("sed: unsupported s-flag '{other}'")),
                        }
                    }
                }
                let nth = if nth_digits.is_empty() {
                    None
                } else {
                    let n: usize = nth_digits
                        .parse()
                        .map_err(|_| format!("sed: invalid occurrence count '{nth_digits}'"))?;
                    if n == 0 {
                        return Err("sed: occurrence count must be >= 1".to_string());
                    }
                    Some(n)
                };
                let matcher = regexes.build(&pat, case_insensitive)?;
                let repl = parse_sed_replacement(&repl, matcher.capture_count())?;
                rules.push(SedRule {
                    addr,
                    action: SedAction::Sub {
                        matcher,
                        repl,
                        global,
                        nth,
                        print_on_match,
                    },
                });
                rem = &after_repl[flag_end..];
            }
            other => return Err(format!("sed: unsupported command '{other}'")),
        }
    }
    Ok(rules)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseOp {
    Upper,
    Lower,
    End,
    UpperNext,
    LowerNext,
}

/// One piece of a parsed `s///` replacement.
enum ReplPart {
    Text(String),
    Group(usize),
    Case(CaseOp),
}

/// Parses the replacement once, so that a bad reference or escape is an error
/// before any input is read. An escape without a special meaning is the plain
/// character, as in GNU sed. `group_count` includes group 0.
fn parse_sed_replacement(repl: &str, group_count: usize) -> Result<Vec<ReplPart>, String> {
    fn flush(text: &mut Vec<u8>, parts: &mut Vec<ReplPart>) -> Result<(), String> {
        if !text.is_empty() {
            // `\xHH` writes a raw byte; several may spell one UTF-8 character.
            let text = String::from_utf8(std::mem::take(text)).map_err(|_| {
                "sed: numeric escapes in the replacement are not valid UTF-8".to_string()
            })?;
            parts.push(ReplPart::Text(text));
        }
        Ok(())
    }
    let mut parts = Vec::new();
    let mut text = Vec::new();
    let mut chars = repl.chars().peekable();
    while let Some(ch) = chars.next() {
        let part = if ch == '&' {
            ReplPart::Group(0)
        } else if ch != '\\' {
            text.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        } else {
            let Some(esc) = chars.next() else {
                return Err("sed: replacement ends with an unfinished '\\'".to_string());
            };
            match esc {
                '0'..='9' => {
                    let idx = usize::from(esc as u8 - b'0');
                    if idx >= group_count {
                        return Err(format!("sed: invalid reference \\{idx} in the replacement"));
                    }
                    ReplPart::Group(idx)
                }
                'U' => ReplPart::Case(CaseOp::Upper),
                'L' => ReplPart::Case(CaseOp::Lower),
                'E' => ReplPart::Case(CaseOp::End),
                'u' => ReplPart::Case(CaseOp::UpperNext),
                'l' => ReplPart::Case(CaseOp::LowerNext),
                _ => {
                    let number = match esc {
                        'x' => take_number(&mut chars, 16, 2),
                        'o' => take_number(&mut chars, 8, 3),
                        'd' => take_number(&mut chars, 10, 3),
                        _ => None,
                    };
                    match (number, esc) {
                        (Some(byte), _) => text.push(byte),
                        (None, 'n') => text.push(b'\n'),
                        (None, 't') => text.push(b'\t'),
                        (None, 'r') => text.push(b'\r'),
                        (None, 'f') => text.push(0x0c),
                        (None, 'v') => text.push(0x0b),
                        (None, 'a') => text.push(0x07),
                        (None, 'c') => match chars.next() {
                            Some(c) if c.is_ascii() && c != '\\' => {
                                text.push(c.to_ascii_uppercase() as u8 ^ 0x40)
                            }
                            _ => return Err("sed: '\\c' needs an ASCII character".to_string()),
                        },
                        (None, other) => {
                            text.extend_from_slice(other.encode_utf8(&mut [0; 4]).as_bytes())
                        }
                    }
                    continue;
                }
            }
        };
        flush(&mut text, &mut parts)?;
        parts.push(part);
    }
    flush(&mut text, &mut parts)?;
    Ok(parts)
}

/// Reads up to `max` digits. Like GNU sed, keeps the low byte of the value.
fn take_number(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    radix: u32,
    max: usize,
) -> Option<u8> {
    let mut value = None;
    for _ in 0..max {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        chars.next();
        value = Some(value.unwrap_or(0) * radix + digit);
    }
    value.map(|v| v as u8)
}

fn expand_sed_replacement(parts: &[ReplPart], bytes: &[u8], caps: &impl Captures, out: &mut Vec<u8>) {
    let mut mode = CaseOp::End;
    // `\u` and `\l` wait for the next character, past an empty group. As in
    // GNU sed, a following `\U`, `\L` or `\E` cancels them.
    let mut next = None;
    for part in parts {
        let text = match part {
            ReplPart::Case(op @ (CaseOp::UpperNext | CaseOp::LowerNext)) => {
                next = Some(*op);
                continue;
            }
            ReplPart::Case(op) => {
                mode = *op;
                next = None;
                continue;
            }
            ReplPart::Text(text) => text.as_bytes(),
            ReplPart::Group(idx) => match caps.get(*idx) {
                Some(m) => &bytes[m.start()..m.end()],
                None => continue,
            },
        };
        if mode == CaseOp::End && next.is_none() {
            out.extend_from_slice(text);
            continue;
        }
        for ch in String::from_utf8_lossy(text).chars() {
            let ch = match next.take().unwrap_or(mode) {
                CaseOp::Upper | CaseOp::UpperNext => single_char(ch.to_uppercase(), ch),
                CaseOp::Lower | CaseOp::LowerNext => single_char(ch.to_lowercase(), ch),
                CaseOp::End => ch,
            };
            out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
}

/// sed maps characters one to one, so `ß` stays as it is instead of becoming `SS`.
fn single_char(mut mapped: impl ExactSizeIterator<Item = char>, original: char) -> char {
    if mapped.len() == 1 {
        mapped.next().unwrap_or(original)
    } else {
        original
    }
}

fn apply_sed_sub(
    line: &str,
    matcher: &grep_regex::RegexMatcher,
    caps: &mut grep_regex::RegexCaptures,
    repl: &[ReplPart],
    global: bool,
    nth: Option<usize>,
) -> (String, bool) {
    let mut out = Vec::with_capacity(line.len());
    let mut last_end = 0usize;
    let mut matched = false;
    let mut occurrence = 0usize;
    let bytes = line.as_bytes();

    let _ = matcher.captures_iter(bytes, caps, |c| {
        let Some(full) = c.get(0) else {
            return false;
        };
        if full.start() < last_end || full.end() > bytes.len() {
            return false;
        }
        // The engine also finds empty matches between the bytes of a character.
        if !line.is_char_boundary(full.start()) {
            return true;
        }
        occurrence += 1;
        let should_replace = match nth {
            Some(n) if global => occurrence >= n,
            Some(n) => occurrence == n,
            None => true,
        };
        if should_replace {
            matched = true;
            out.extend_from_slice(&bytes[last_end..full.start()]);
            expand_sed_replacement(repl, bytes, c, &mut out);
            last_end = full.end();
            global
        } else {
            true
        }
    });

    if !matched {
        return (line.to_string(), false);
    }
    out.extend_from_slice(&bytes[last_end..]);
    (String::from_utf8_lossy(&out).into_owned(), true)
}

enum SedEditError {
    Cancelled,
    Target(std::io::Error),
    Backup(std::io::Error),
}

fn commit_sed_edit(
    target: &Path,
    edited: &[u8],
    backup: Option<(&Path, &[u8])>,
    root: Option<&Path>,
    cancelled: impl Fn() -> bool,
) -> Result<(), SedEditError> {
    let stage = |path: &Path, bytes: &[u8]| -> std::io::Result<SafeAtomicFile> {
        let mut file = SafeAtomicFile::create(path, root, true)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(file)
    };
    if cancelled() {
        return Err(SedEditError::Cancelled);
    }
    #[cfg(windows)]
    {
        // Windows otherwise discovers a read-only target only at rename.
        let meta = std::fs::symlink_metadata(target).map_err(SedEditError::Target)?;
        if !meta.is_file() || meta.permissions().readonly() || super::fence::is_reparse_or_symlink(&meta) {
            return Err(SedEditError::Target(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied, "target is read-only or not a regular file",
            )));
        }
    }
    let replacement = stage(target, edited).map_err(SedEditError::Target)?;
    let staged_backup = if let Some((path, original)) = backup {
        if cancelled() {
            return Err(SedEditError::Cancelled);
        }
        Some(stage(path, original).map_err(SedEditError::Backup)?)
    } else {
        None
    };
    if cancelled() {
        return Err(SedEditError::Cancelled);
    }

    // Commit point: both files are flushed. Each rename is atomic, not the
    // pair. Once the backup is published, finish the edit even if cancelled.
    let saved = staged_backup.map(SafeAtomicFile::commit).transpose().map_err(SedEditError::Backup)?;
    replacement.commit().map(|_| ()).map_err(|e| {
        SedEditError::Target(match saved {
            Some(path) => std::io::Error::new(e.kind(), format!("{e}; original saved in '{}'", path.display())),
            None => e,
        })
    })
}

/// One pass of a sed script over its input.
struct SedRun<'a> {
    rules: &'a [SedRule],
    suppress_default: bool,
    lnum: usize,
    range_active: Vec<bool>,
    rule_caps: Vec<Option<grep_regex::RegexCaptures>>,
    out: String,
    /// `q` ended the script.
    quit: bool,
}

impl<'a> SedRun<'a> {
    fn new(rules: &'a [SedRule], suppress_default: bool) -> Self {
        Self {
            rules,
            suppress_default,
            lnum: 0,
            range_active: vec![false; rules.len()],
            rule_caps: rules
                .iter()
                .map(|r| match &r.action {
                    SedAction::Sub { matcher, .. } => matcher.new_captures().ok(),
                    _ => None,
                })
                .collect(),
            out: String::new(),
            quit: false,
        }
    }

    /// Runs the script on one line. An unterminated line gets `eol` only from `p`.
    fn line(&mut self, mut line: String, last: bool, eol: &str, terminated: bool) {
        self.lnum += 1;
        for (rule_idx, rule) in self.rules.iter().enumerate() {
            if !rule.addr.matches(self.lnum, last, &line, &mut self.range_active[rule_idx]) {
                continue;
            }
            match &rule.action {
                SedAction::Print => {
                    self.out.push_str(&line);
                    self.out.push_str(eol);
                }
                SedAction::Delete => return,
                SedAction::Quit => {
                    self.quit = true;
                    break;
                }
                SedAction::Sub {
                    matcher,
                    repl,
                    global,
                    nth,
                    print_on_match,
                } => {
                    if let Some(caps) = self.rule_caps[rule_idx].as_mut() {
                        let (new_line, changed) =
                            apply_sed_sub(&line, matcher, caps, repl, *global, *nth);
                        line = new_line;
                        if changed && *print_on_match {
                            self.out.push_str(&line);
                            self.out.push_str(eol);
                        }
                    }
                }
            }
        }
        if !self.suppress_default {
            self.out.push_str(&line);
            if terminated {
                self.out.push_str(eol);
            }
        }
    }
}

pub(super) fn run_sed_sync<R: Read + ?Sized, W: Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let parsed = match PosixArgParser::parse("sed", SED_FLAGS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(msg) => {
            let _ = stderr.write_line(&msg);
            return 2;
        }
    };
    let suppress_default = parsed.has("quiet");
    let extended = parsed.has("extended");
    let in_place = parsed.last_str("in_place").map(str::to_string);
    let mut scripts: Vec<String> = parsed.strs("expression").into_iter().map(str::to_string).collect();
    let mut pos_vec = parsed.into_positionals();
    // BSD `sed -i '' 's/a/b/' file` passes an empty string token as backup suffix after bare `-i`.
    if in_place.as_deref() == Some("") && pos_vec.first().is_some_and(|s| s.is_empty()) {
        let min_needed = if scripts.is_empty() { 3 } else { 2 };
        if pos_vec.len() >= min_needed {
            pos_vec.remove(0);
        }
    }
    let mut pos = pos_vec.into_iter();
    if scripts.is_empty() {
        if let Some(first_script) = pos.next() {
            scripts.push(first_script);
        }
    }
    let files: Vec<String> = pos.collect();

    if scripts.is_empty() {
        let _ = stderr.write_line("sed: missing script");
        return 2;
    }

    let mut rules = Vec::new();
    let mut regexes = SedRegexes {
        extended,
        ..Default::default()
    };
    for sc in &scripts {
        match parse_sed_script(sc, &mut regexes) {
            Ok(mut r) => rules.append(&mut r),
            Err(e) => {
                let _ = stderr.write_line(&e);
                return 2;
            }
        }
    }

    let keep_cr = regexes.names_cr;
    if let Some(backup_ext) = in_place {
        if files.is_empty() {
            let _ = stderr.write_line("sed: -i requires at least one file");
            return 2;
        }
        let aborted = || ctx.stats.abort_flag.load(Ordering::Acquire);
        let mut code = 0;
        for f in &files {
            if aborted() {
                return 124;
            }
            if raw_implies_dir_target(f) {
                let _ = stderr.write_line(&format!("sed: {f}: Is a directory"));
                code = 2;
                continue;
            }
            if super::fence::is_null_device(f) {
                let _ = stderr.write_line(&format!("sed: couldn't edit {f}: not a regular file"));
                code = 2;
                continue;
            }
            let clean = match ctx.resolve_path(cwd, f, PathAccess::Write) {
                Ok(c) => c,
                Err(msg) => {
                    let _ = stderr.write_line(&msg);
                    code = 1;
                    continue;
                }
            };
            if let Err(e) = validate_safe_write_path_components(&clean, false) {
                let _ = stderr.write_line(&format!("sed: {f}: {e}"));
                code = 2;
                continue;
            }
            match std::fs::read(&clean) {
                Ok(raw_bytes) => {
                    let (decoded, src_enc) = crate::encoding::decode_bytes_smart_with_encoding(
                        &raw_bytes,
                        ctx.fallback_preference(),
                        true,
                    );
                    if let Err(msg) = crate::encoding::verify_lossless_source_roundtrip(
                        &raw_bytes,
                        &decoded,
                        src_enc,
                    ) {
                        let _ = stderr.write_line(&format!("sed: {f}: {msg}"));
                        code = 2;
                        continue;
                    }
                    let raw = decoded.text;
                    let print_eol = if !keep_cr && raw.contains("\r\n") { "\r\n" } else { "\n" };
                    let mut run = SedRun::new(&rules, suppress_default);
                    let mut lines = raw.split_inclusive('\n').peekable();
                    while let Some(raw_line) = lines.next().filter(|_| !run.quit) {
                        // Strip terminators before matching and carry each line's
                        // own ending through substitutions and deletes.
                        let (eol, terminated) = if !keep_cr && raw_line.ends_with("\r\n") {
                            ("\r\n", true)
                        } else if raw_line.ends_with('\n') {
                            ("\n", true)
                        } else {
                            // Explicit p still prints a separator; default output does not.
                            (print_eol, false)
                        };
                        let text = if terminated { &raw_line[..raw_line.len() - eol.len()] } else { raw_line };
                        run.line(text.to_string(), lines.peek().is_none(), eol, terminated);
                    }
                    let SedRun { out: updated, quit, .. } = run;
                    let encoded = match crate::encoding::encode_text_for_source(&updated, src_enc) {
                        Ok(b) => b,
                        Err(msg) => {
                            let _ = stderr.write_line(&format!("sed: {f}: {msg}"));
                            code = 2;
                            continue;
                        }
                    };
                    let backup_path = if !backup_ext.is_empty() {
                        let mut bak_os = clean.as_os_str().to_os_string();
                        bak_os.push(&backup_ext);
                        let bak_cand = PathBuf::from(bak_os);
                        let bak_path = match ctx.root {
                            Some(ref r) => {
                                match check_path_within_root_access(r, &bak_cand, PathAccess::Write) {
                                    Ok(b) => b,
                                    Err(msg) => {
                                        let _ = stderr.write_line(&msg);
                                        code = 1;
                                        continue;
                                    }
                                }
                            }
                            None => bak_cand,
                        };
                        Some(bak_path)
                    } else {
                        None
                    };
                    let backup = backup_path.as_deref().map(|path| (path, raw_bytes.as_slice()));
                    match commit_sed_edit(&clean, &encoded, backup, ctx.root.as_deref(), aborted) {
                        // `q` ends the whole run, so later files stay as they are.
                        Ok(()) if quit => return code,
                        Ok(()) => {}
                        Err(SedEditError::Cancelled) => return 124,
                        Err(SedEditError::Backup(e)) => {
                            let _ = stderr.write_line(&format!("sed: {f}{backup_ext}: {e}"));
                            code = 2;
                        }
                        Err(SedEditError::Target(e)) => {
                            let _ = stderr.write_line(&format!("sed: {f}: {e}"));
                            code = if e.kind() == std::io::ErrorKind::PermissionDenied {
                                1
                            } else {
                                2
                            };
                        }
                    }
                }
                Err(e) => {
                    let _ = stderr.write_line(&format!("sed: {f}: {e}"));
                    code = 2;
                }
            }
        }
        return code;
    }

    // Named files are read first, so that a missing one is reported before any output.
    let files = if files.is_empty() { vec!["-".to_string()] } else { files };
    let mut inputs = Vec::new();
    for f in &files {
        inputs.push(if is_stdin(f) {
            None
        } else {
            match read_text_file(f, cwd, ctx, "sed", stderr) {
                Ok(text) => Some(text),
                Err(code) => return code,
            }
        });
    }
    let mut stdin = TextBlocks::new("sed", stdin, ctx);
    let mut run = SedRun::new(&rules, suppress_default);
    // With `$` in the script, a line waits here until it is known whether one follows.
    let lookahead = rules.iter().any(|rule| rule.addr.names_last());
    let mut held: Option<String> = None;
    for mut input in inputs {
        let piped = input.is_none();
        loop {
            let block = if piped { stdin.next(&mut run.out, stdout, stderr) } else { Ok(input.take()) };
            let text = match block {
                Ok(Some(text)) => text,
                Ok(None) => break,
                Err(code) => return code,
            };
            for line in text_lines(&text, keep_cr) {
                let line = if lookahead { held.replace(line.to_string()) } else { Some(line.to_string()) };
                if let Some(line) = line {
                    run.line(line, false, "\n", true);
                }
                if run.quit {
                    let _ = stdout.write_all(run.out.as_bytes());
                    return 0;
                }
            }
        }
    }
    if let Some(line) = held {
        run.line(line, true, "\n", true);
    }
    let _ = stdout.write_all(run.out.as_bytes());
    0
}

// ============================================================================
// Built-in: `diff` (Myers linear-space unified diff)
// ============================================================================

pub(super) const DIFF_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("unified", Some('u'), Some("unified")),
    FlagSpec::flag("new_file", Some('N'), Some("new-file")),
    FlagSpec::flag("brief", Some('q'), Some("brief")),
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
    FlagSpec::flag("ignore_space_change", Some('b'), Some("ignore-space-change")),
    FlagSpec::flag("ignore_all_space", Some('w'), Some("ignore-all-space")),
    FlagSpec::flag("strip_trailing_cr", None, Some("strip-trailing-cr")),
    FlagSpec::usize_range("context", Some('U'), None, 0, usize::MAX),
];

pub(super) struct DiffCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for DiffCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdin = PipeReadAdapter(context.stdin);
            let mut stdout = ShellPipeWriterAdapter(context.stdout);
            let mut stderr = ShellPipeWriterAdapter(context.stderr);
            let code = tokio::task::spawn_blocking(move || {
                run_diff_sync(&args, &cwd, &ctx, &mut stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

struct DiffFileLines {
    lines: Vec<String>,
    ends_with_newline: bool,
}

fn split_diff_lines(bytes: &[u8], ctx: &ExecCtx, strip_cr: bool) -> DiffFileLines {
    if bytes.is_empty() {
        return DiffFileLines {
            lines: Vec::new(),
            ends_with_newline: true,
        };
    }
    let decoded = crate::encoding::decode_bytes_smart(bytes, ctx.fallback_preference(), true);
    ctx.record_lossy_replacements(decoded.invalid_sequences);
    let text = decoded.text;
    let ends_with_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| {
            if strip_cr {
                l.strip_suffix('\r').unwrap_or(l).to_string()
            } else {
                l.to_string()
            }
        })
        .collect();
    if ends_with_newline {
        lines.pop();
    }
    DiffFileLines {
        lines,
        ends_with_newline,
    }
}

fn adjust_ops_for_trailing_newline(
    ops: Vec<DiffOp>,
    a_len: usize,
    b_len: usize,
    a_nl: bool,
    b_nl: bool,
) -> Vec<DiffOp> {
    if a_nl == b_nl || a_len == 0 || b_len == 0 {
        return ops;
    }
    let mut out = Vec::with_capacity(ops.len() + 1);
    for op in ops {
        match op {
            DiffOp::Equal(ai, bi)
                if ((ai + 1 == a_len && !a_nl) || (bi + 1 == b_len && !b_nl))
                    && !(ai + 1 == a_len && !a_nl && bi + 1 == b_len && !b_nl) =>
            {
                out.push(DiffOp::Delete(ai));
                out.push(DiffOp::Insert(bi));
            }
            other => out.push(other),
        }
    }
    out
}

fn format_unified_hunks(
    a: &[String],
    b: &[String],
    a_nl: bool,
    b_nl: bool,
    ops: &[DiffOp],
    ctx: usize,
) -> String {
    let ctx = ctx.min(100_000);
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_, _))).then_some(idx))
        .collect();
    if change_indices.is_empty() {
        return String::new();
    }

    let mut groups: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(ctx);
        let end = idx.saturating_add(ctx).saturating_add(1).min(ops.len());
        if let Some(last) = groups.last_mut() {
            if start <= last.1 {
                last.1 = end;
                continue;
            }
        }
        groups.push((start, end));
    }

    let mut out = String::new();
    let mut cursor = 0usize;
    let mut a_pos = 0usize;
    let mut b_pos = 0usize;

    for (g_start, g_end) in groups {
        for op in &ops[cursor..g_start] {
            match *op {
                DiffOp::Equal(_, _) => {
                    a_pos += 1;
                    b_pos += 1;
                }
                DiffOp::Delete(_) => a_pos += 1,
                DiffOp::Insert(_) => b_pos += 1,
            }
        }
        let a_before = a_pos;
        let b_before = b_pos;

        let slice = &ops[g_start..g_end];
        let mut a_start = None;
        let mut b_start = None;
        let mut a_count = 0usize;
        let mut b_count = 0usize;
        for op in slice {
            match *op {
                DiffOp::Equal(ai, bi) => {
                    if a_start.is_none() {
                        a_start = Some(ai + 1);
                    }
                    if b_start.is_none() {
                        b_start = Some(bi + 1);
                    }
                    a_count += 1;
                    b_count += 1;
                }
                DiffOp::Delete(ai) => {
                    if a_start.is_none() {
                        a_start = Some(ai + 1);
                    }
                    a_count += 1;
                }
                DiffOp::Insert(bi) => {
                    if b_start.is_none() {
                        b_start = Some(bi + 1);
                    }
                    b_count += 1;
                }
            }
        }
        a_pos += a_count;
        b_pos += b_count;
        cursor = g_end;

        let sa = if a_count == 0 {
            a_before
        } else {
            a_start.unwrap_or(a_before + 1)
        };
        let sb = if b_count == 0 {
            b_before
        } else {
            b_start.unwrap_or(b_before + 1)
        };
        out.push_str(&format!("@@ -{sa},{a_count} +{sb},{b_count} @@\n"));
        for op in slice {
            match *op {
                DiffOp::Equal(ai, bi) => {
                    out.push_str(&format!(" {}\n", a[ai]));
                    if (ai + 1 == a.len() && !a_nl) || (bi + 1 == b.len() && !b_nl) {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
                DiffOp::Delete(ai) => {
                    out.push_str(&format!("-{}\n", a[ai]));
                    if ai + 1 == a.len() && !a_nl {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
                DiffOp::Insert(bi) => {
                    out.push_str(&format!("+{}\n", b[bi]));
                    if bi + 1 == b.len() && !b_nl {
                        out.push_str("\\ No newline at end of file\n");
                    }
                }
            }
        }
    }
    out
}

pub(super) fn run_diff_sync<R: Read + ?Sized, W: Write + ?Sized>(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &mut R,
    stdout: &mut W,
    stderr: &mut W,
) -> i32 {
    let parsed = match PosixArgParser::parse("diff", DIFF_FLAGS, args, ParseOptions::default()) {
        Ok(p) => p,
        Err(msg) => {
            let _ = stderr.write_line(&msg);
            return 2;
        }
    };
    let context_lines = parsed.last_usize("context").unwrap_or(3);
    let new_file = parsed.has("new_file");
    let brief = parsed.has("brief");
    let ignore_case = parsed.has("ignore_case");
    let ws_mode = if parsed.has("ignore_all_space") {
        diff::WhitespaceMode::IgnoreAllSpace
    } else if parsed.has("ignore_space_change") {
        diff::WhitespaceMode::IgnoreSpaceChange
    } else {
        diff::WhitespaceMode::Exact
    };
    let strip_cr = parsed.has("strip_trailing_cr") || ws_mode != diff::WhitespaceMode::Exact;
    let files = parsed.into_positionals();

    if files.len() != 2 {
        let _ = stderr.write_line("diff: expected 2 file arguments (usage: diff [-u] <file1> <file2>)");
        return 2;
    }

    if is_stdin(&files[0]) && is_stdin(&files[1]) {
        return 0;
    }

    let mut read_diff_input = |p: &str, stderr: &mut W| -> Result<DiffFileLines, i32> {
        if is_stdin(p) {
            let mut buf = Vec::new();
            if let Err(e) = crate::capture::read_piped_input(stdin, &mut buf) {
                let _ = stderr.write_line(&format!("diff: {p}: {e}"));
                return Err(2);
            }
            return Ok(split_diff_lines(&buf, ctx, strip_cr));
        }
        if super::fence::is_null_device(p) {
            return Ok(split_diff_lines(&[], ctx, strip_cr));
        }
        let full = match ctx.resolve_path(cwd, p, PathAccess::Read) {
            Ok(resolved) => resolved,
            Err(msg) => {
                let _ = stderr.write_line(&msg);
                return Err(1);
            }
        };
        match workspace_cache::global().read_file_verified(&full) {
            Ok(b) => Ok(split_diff_lines(&b, ctx, strip_cr)),
            Err(e) if new_file && e.kind() == std::io::ErrorKind::NotFound => Ok(DiffFileLines {
                lines: Vec::new(),
                ends_with_newline: true,
            }),
            Err(e) => {
                let _ = stderr.write_line(&format!("diff: {p}: {e}"));
                Err(2)
            }
        }
    };

    let a_file = match read_diff_input(&files[0], stderr) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let b_file = match read_diff_input(&files[1], stderr) {
        Ok(l) => l,
        Err(c) => return c,
    };

    let raw_ops =
        diff::compute_diff_ops_with_mode(&a_file.lines, &b_file.lines, ignore_case, ws_mode);
    let ops = if ws_mode != diff::WhitespaceMode::Exact {
        raw_ops
    } else {
        adjust_ops_for_trailing_newline(
            raw_ops,
            a_file.lines.len(),
            b_file.lines.len(),
            a_file.ends_with_newline,
            b_file.ends_with_newline,
        )
    };
    let differs = ops.iter().any(|op| !matches!(op, DiffOp::Equal(_, _)));
    if !differs {
        return 0;
    }

    if brief {
        let _ = stdout.write_line(&format!("Files {} and {} differ", files[0], files[1]));
        return 1;
    }

    let mut out = format!("--- {}\n+++ {}\n", files[0], files[1]);
    out.push_str(&format_unified_hunks(
        &a_file.lines,
        &b_file.lines,
        a_file.ends_with_newline,
        b_file.ends_with_newline,
        &ops,
        context_lines,
    ));
    let _ = stdout.write_all(out.as_bytes());
    1
}

#[cfg(test)]
mod tests {
    use crate::shell::run_command;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn uniq_checks_identity_and_cancellation_before_commit() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fastsh_uniq_commit_{nonce}"));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("source.txt");
        fs::write(&path, b"old\n").unwrap();
        let stamp = super::FileStamp::destination(&path).unwrap();
        let cancelled = super::commit_uniq(&path, stamp, b"new", None, || {
            fs::read_dir(&dir).unwrap().count() == 2
        });
        assert_eq!(cancelled.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(fs::read(&path).unwrap(), b"old\n");
        assert!(super::commit_uniq(&path, None, b"new", None, || false).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn uniq_rewrites_only_lossless_snapshots_with_original_line_endings() {
        use crate::encoding::{encode_text_for_source, SourceEncoding};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fastsh_uniq_edit_{nonce}"));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("notes.txt");
        for encoding in [
            SourceEncoding::Utf8,
            SourceEncoding::Utf16Le { bom: true },
            SourceEncoding::Utf16Be { bom: true },
        ] {
            let bom = if encoding == SourceEncoding::Utf8 { "\u{feff}" } else { "" };
            let before = encode_text_for_source(&format!("{bom}甲\r\n甲\n乙\n丙\r\n丙"), encoding).unwrap();
            let after = encode_text_for_source(&format!("{bom}甲\r\n乙\n丙"), encoding).unwrap();
            fs::write(&file, before).unwrap();
            let result = run_command("uniq notes.txt ./notes.txt", dir.to_str(), None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            assert_eq!(fs::read(&file).unwrap(), after);
        }
        let alias = dir.join("linked.txt");
        let binary = b"\0\0\0a\n\0\0\0a\n";
        fs::write(&file, binary).unwrap();
        if fs::hard_link(&file, &alias).is_ok() {
            let result = run_command("uniq notes.txt linked.txt", dir.to_str(), None).await.unwrap();
            assert_ne!(result.exit_code, 0);
            assert_eq!(fs::read(&alias).unwrap(), binary);
        }
        assert_eq!(fs::read(&file).unwrap(), binary);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelled_sed_in_place_leaves_source_and_backup_untouched() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("fastsh_sed_cancel_{}_{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("input.txt");
        fs::write(&file, b"old\r\n").unwrap();
        let ctx = super::ExecCtx {
            stats: Default::default(),
            root: None,
            abort_event: None,
            allowed_read_files: Default::default(),
            wrappers: 0,
        };
        ctx.stats.abort_flag.store(true, std::sync::atomic::Ordering::Release);
        let code = super::run_sed_sync(
            &["-i.bak".into(), "s/old/new/".into(), "input.txt".into()],
            &dir,
            &ctx,
            &mut std::io::empty(),
            &mut std::io::sink(),
            &mut std::io::sink(),
        );
        assert_eq!(code, 124);
        assert_eq!(fs::read(&file).unwrap(), b"old\r\n");
        assert!(!dir.join("input.txt.bak").exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sed_staging_failure_and_late_cancellation_preserve_existing_backup() {
        use super::{commit_sed_edit, SedEditError};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("fastsh_sed_staging_{}_{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("input.txt");
        let backup = dir.join("input.txt.bak");
        let original = b"old\r\n";
        fs::write(&target, original).unwrap();
        fs::write(&backup, b"existing").unwrap();
        let unchanged = || {
            assert_eq!(fs::read(&target).unwrap(), original);
            assert_eq!(fs::read(&backup).unwrap(), b"existing");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        };
        let args = Some((backup.as_path(), original.as_slice()));
        let permissions = fs::metadata(&target).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&target, readonly).unwrap();
        let failed = commit_sed_edit(&target, b"new", args, None, || false);
        fs::set_permissions(&target, permissions).unwrap();
        assert!(matches!(failed, Err(SedEditError::Target(_))));
        unchanged();

        // Signal cancellation once both temporary siblings exist, not before staging.
        let cancelled = commit_sed_edit(&target, b"new", args, None, || {
            fs::read_dir(&dir).unwrap().count() == 4
        });
        assert!(matches!(cancelled, Err(SedEditError::Cancelled)));
        unchanged();
        let blocked = commit_sed_edit(&target, b"new", Some((&dir, original)), None, || false);
        assert!(matches!(blocked, Err(SedEditError::Backup(_))));
        unchanged();
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sed_in_place_preserves_each_line_ending_and_backup_bytes() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("fastsh_sed_eol_{}_{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let cwd = dir.to_string_lossy();
        let file = dir.join("mixed.txt");

        let before = b"\xef\xbb\xbfalpha\nold\r\n\nlast\r";
        fs::write(&file, before).unwrap();
        let noop = run_command("sed -i 's/absent/new/' mixed.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(noop.exit_code, 0, "{}", noop.stderr);
        assert_eq!(fs::read(&file).unwrap(), before);

        let edit = run_command("sed -i.bak 's/^old$/new/' mixed.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(edit.exit_code, 0, "{}", edit.stderr);
        assert_eq!(fs::read(&file).unwrap(), b"\xef\xbb\xbfalpha\nnew\r\n\nlast\r");
        assert_eq!(fs::read(dir.join("mixed.txt.bak")).unwrap(), before);

        for (script, input, expected) in [
            ("2d", "a\nb\r\nc\n\n", "a\nc\n\n"),
            ("2p", "a\nb\r\nc", "a\nb\r\nb\r\nc"),
            ("3p", "a\nb\r\nc", "a\nb\r\nc\r\nc"),
            ("s/b/B/p", "a\r\nb\nc", "a\r\nB\nB\nc"),
            ("s/old/new/", "a\rold\rc", "a\rnew\rc"),
            ("s/missing/new/", "", ""),
        ] {
            fs::write(&file, input).unwrap();
            let cmd = format!("sed -i '{script}' mixed.txt");
            let out = run_command(&cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{cmd}: {}", out.stderr);
            assert_eq!(fs::read(&file).unwrap(), expected.as_bytes(), "{cmd}");
        }

        let utf16 = |s: &str| {
            std::iter::once(0xfeff)
                .chain(s.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        fs::write(&file, utf16("first\nold\r\nlast")).unwrap();
        let edit = run_command("sed -i 's/old/new/' mixed.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(edit.exit_code, 0, "{}", edit.stderr);
        assert_eq!(fs::read(&file).unwrap(), utf16("first\nnew\r\nlast"));
        let plain = run_command("sed 's/new/text/' mixed.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(plain.exit_code, 0, "{}", plain.stderr);
        assert_eq!(plain.stdout, "first\ntext\nlast\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    type Stdin = std::io::Cursor<Vec<u8>>;
    type Tool = fn(&[String], &std::path::Path, &super::ExecCtx, &mut Stdin, &mut Vec<u8>, &mut Vec<u8>) -> i32;

    /// Runs a built-in on `input` and returns `(exit code, stdout, stderr)`.
    fn run(tool: Tool, args: &[&str], input: &str) -> (i32, String, String) {
        let ctx = super::ExecCtx {
            stats: Default::default(),
            root: None,
            abort_event: None,
            allowed_read_files: Default::default(),
            wrappers: 0,
        };
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = tool(&args, &std::env::temp_dir(), &ctx, &mut Stdin::new(input.into()), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn sed(args: &[&str], input: &str) -> (i32, String, String) {
        run(super::run_sed_sync, args, input)
    }

    #[test]
    fn sort_and_uniq_keep_line_endings_out_of_the_comparison() {
        let (sort, uniq): (Tool, Tool) = (super::run_sort_sync, super::run_uniq_sync);
        for (tool, args, input, expected) in [
            (sort, &[][..], "z\r\ny\r\nx", "x\r\ny\r\nz\r\n"),
            (sort, &[], "b\r\na\nc", "a\nb\r\nc\n"),
            (sort, &["-u"], "a\r\nb\na\n", "a\r\nb\n"),
            (sort, &["-n"], "10\r\n9\r\n", "9\r\n10\r\n"),
            (uniq, &[], "a\r\na\r\nb\nb", "a\r\nb\n"),
            (uniq, &["-c"], "a\r\na", "      2 a\r\n"),
        ] {
            assert_eq!(run(tool, args, input), (0, expected.into(), String::new()), "{args:?} {input:?}");
        }
    }

    // Every expected output is that of GNU sort 9.4.
    #[test]
    fn sort_by_version_matches_gnu_sort() {
        let tags = "v1.10\nv1.9\nv1.9-rc1\nv1.09\nv1.9~a\nv1.9.1\n";
        let files = "a-1.10.tar.gz\n.b\na-1.9.tar.gz\na-1.9\n..\n\n.\n";
        for (args, input, expected) in [
            (&["-V"][..], tags, "v1.9~a\nv1.09\nv1.9\nv1.9-rc1\nv1.9.1\nv1.10\n"),
            (&["-rV"], tags, "v1.10\nv1.9.1\nv1.9-rc1\nv1.9\nv1.09\nv1.9~a\n"),
            (&["-V", "-u"], tags, "v1.9~a\nv1.9\nv1.9-rc1\nv1.9.1\nv1.10\n"),
            (&["--version-sort"], files, "\n.\n..\n.b\na-1.9\na-1.9.tar.gz\na-1.10.tar.gz\n"),
            (&["-k2V"], "a 1.10\nb 1.9\nc  2\n", "b 1.9\na 1.10\nc  2\n"),
            (&["-k2,2Vr", "-k1,1"], "b 1.9\na 1.9\nc 1.10\n", "c 1.10\na 1.9\nb 1.9\n"),
            (&["-t:", "-k2V"], "a:x10\nb:x9\n", "b:x9\na:x10\n"),
            (&["-u", "-k2r,3V"], "9. \n B:1.9:q\n", "9. \n B:1.9:q\n"),
            (&["-k2V"], "a\nb \nc  1\n \n", " \na\nb \nc  1\n"),
            (&["-V"], "v99999999999999999999999\nv100000000000000000000000\n",
             "v99999999999999999999999\nv100000000000000000000000\n"),
        ] {
            let result = run(super::run_sort_sync, args, input);
            assert_eq!(result, (0, expected.into(), String::new()), "{args:?}");
        }
        for args in [["-V", "-n"], ["-k", "1hV"]] {
            assert_eq!(run(super::run_sort_sync, &args, "a\n").0, 2, "{args:?}");
        }
    }

    // Every expectation below is the output of GNU sed 4.9.
    #[test]
    fn sed_basic_regex_treats_misplaced_anchors_and_operators_as_literals() {
        for (script, input, expected) in [
            ("s/$VERSION/1.2/", "ver=$VERSION\n", "ver=1.2\n"),
            ("s/${PORT}/8080/", "port: ${PORT}\n", "port: 8080\n"),
            ("s/a^b$c/X/", "a^b$c\n", "X\n"),
            ("s/*a/X/", "*a\n", "X\n"),
            ("s/^*a/X/", "^*a\n", "^*a\n"),
            (r"s/\(a$\)b/Y/", "a$b\n", "a$b\n"),
            ("s/[][]/X/g", "a[b]c\n", "aXbXc\n"),
            (r"s/[\/]/X/", "a/b\n", "aXb\n"),
            (r"s|a\|b|X|", "a|b ab\n", "X ab\n"),
            (r"s/a\{2\}/X/", "a{2}aa\n", "a{2}X\n"),
            (r"s/,/\n/;s/a.*/Z/", "a,b\n", "Z\n"),
        ] {
            assert_eq!(sed(&[script], input), (0, expected.into(), String::new()), "{script}");
        }
        for (script, input, expected) in [
            ("s/[a&&b]/X/g", "a&&b\n", "XXXX\n"),
            ("s/[[]/X/", "a[b\n", "aXb\n"),
            ("s/[[:digit:]]+/<&>/g", "a1b22\n", "a<1>b<22>\n"),
        ] {
            assert_eq!(sed(&["-E", script], input).1, expected, "{script}");
        }
    }

    #[test]
    fn sed_brackets_hold_plain_backslashes_and_no_set_operators() {
        for (script, input, expected) in [
            // The class used to swallow the next command.
            (r"s/[\]/-/g;s/[d]/D/", "a\\d\n", "a-D\n"),
            (r"s/[^/\]*$//;s/[C]/D/", "C:\\a/b\n", "D:\\a/\n"),
            (r"/[\]/d;/[q]/d", "a\\b\nabc\nq\n", "abc\n"),
            (r"s/[/\]/X/g", "a/b\\c\n", "aXbXc\n"),
            (r"s/[\/]/X/g", "a/b\\c\n", "aXbXc\n"),
            (r"s|[\|]|X|g", "a|b\\c\n", "aXbXc\n"),
            (r"s/[\[\]]/X/", "[a\\]\n", "[aX\n"),
            (r"s/[\[:digit:]]/X/g", "a\\1:\n", "aXX:\n"),
            ("s/[&&~~]/X/g", "a&b~c\n", "aXbXc\n"),
            ("s/[--/]/_/g", "2026-12/22.x\n", "2026_12_22_x\n"),
            ("s/[[.-.][=a=]]/X/g", "a-b\n", "XXb\n"),
        ] {
            for args in [&[script][..], &["-E", script]] {
                assert_eq!(sed(args, input), (0, expected.into(), String::new()), "{args:?}");
            }
        }
        for script in ["s/[[:foo:]]/X/", "s/[a--b]/X/", "s/[+-[:digit:]]/X/", "s/[[.ab.]]/X/", "s/[[:]/X/"] {
            for args in [&[script][..], &["-E", script]] {
                let (code, out, err) = sed(args, "a\n");
                assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
            }
        }
    }

    #[test]
    fn sed_replacement_escapes_match_gnu_sed() {
        for (script, input, expected) in [
            (r"s/foo/\U&/", "foo bar\n", "FOO bar\n"),
            (r"s/\w\+/\u&/g", "foo bar\n", "Foo Bar\n"),
            (r"s/foo/\Uab\Ecd&/", "foo\n", "ABcdfoo\n"),
            (r"s/\(x*\)\(foo\)/\u\1\2/", "foo\n", "Foo\n"),
            (r"s/.*/\L\u&/", "FOO\n", "Foo\n"),
            (r"s/.*/\U&/", "straße\n", "STRAßE\n"),
            (r"s/,/\r\n/", "a,b\n", "a\r\nb\n"),
            (r"s/ /\x41/", "a b\n", "aAb\n"),
            (r"s/a/\x26\d065\o102/", "a\n", "&AB\n"),
            (r"s/a/\xe4\xbd\xa0/", "a\n", "你\n"),
            (r"s/a/\-\.\q\\\&/", "a\n", "-.q\\&\n"),
        ] {
            assert_eq!(sed(&[script], input), (0, expected.into(), String::new()), "{script}");
        }
        // These used to drop text or write mojibake with exit code 0.
        for script in [r"s/a/\1/", r"s/\(a\)/\2/", r"s/a/\xe4/", r"s/a/\c/"] {
            let (code, out, err) = sed(&[script], "a\n");
            assert_eq!((code, out.as_str()), (2, ""), "{script}");
            assert!(err.starts_with("sed: "), "{script}: {err}");
        }
    }

    #[test]
    fn sed_line_zero_and_reversed_ranges_match_gnu_sed() {
        for (args, expected) in [
            (&["0,/a/d"][..], "b\na\nd\n"),
            (&["1,/a/d"], "d\n"),
            (&["-n", "3,2p"], "a\n"),
        ] {
            assert_eq!(sed(args, "a\nb\na\nd\n").1, expected, "{args:?}");
        }
        for script in ["0p", "0,2p"] {
            assert_eq!(sed(&[script], "a\n").0, 2, "{script}");
        }
    }

    #[test]
    fn sed_in_place_sees_a_named_cr_and_stops_at_quit() {
        let dir = std::env::temp_dir().join(format!("fastsh_sed_cr_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("crlf.txt");
        let ctx = super::ExecCtx {
            stats: Default::default(),
            root: None,
            abort_event: None,
            allowed_read_files: Default::default(),
            wrappers: 0,
        };
        for (script, input, expected) in [
            (r"s/\r$//", "a\r\nb\r\n", "a\nb\n"),
            (r"s/$/\r/", "a\nb\n", "a\r\nb\r\n"),
            (r"s/\r//", "a\r\nb", "a\nb"),
            (r"s/\x0d$//", "a\r\nb\r\n", "a\nb\n"),
            // An escaped backslash before `r` does not name CR.
            (r"s/\\repo.*/Z/", "a\\repo x\r\n", "aZ\r\n"),
        ] {
            fs::write(&file, input).unwrap();
            let code = super::run_sed_sync(
                &["-i".into(), script.into(), "crlf.txt".into()],
                &dir,
                &ctx,
                &mut std::io::empty(),
                &mut std::io::sink(),
                &mut std::io::sink(),
            );
            assert_eq!(code, 0, "{script}");
            assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{script}");
        }
        // `q` ends the run before the second file.
        fs::write(&file, "1\n2\n").unwrap();
        fs::write(dir.join("second.txt"), "3\n4\n").unwrap();
        let code = super::run_sed_sync(
            &["-i".into(), "1q".into(), "crlf.txt".into(), "second.txt".into()],
            &dir,
            &ctx,
            &mut std::io::empty(),
            &mut std::io::sink(),
            &mut std::io::sink(),
        );
        assert_eq!(code, 0);
        assert_eq!(fs::read_to_string(dir.join("second.txt")).unwrap(), "3\n4\n");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sed(&["-n", r"/\r/p"], "a\r\nb\n").1, "a\r\n");
    }
}
