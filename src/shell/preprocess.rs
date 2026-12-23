use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use deno_task_shell::parser::{
    self, CommandInner, IoFile, Pipeline, PipelineInner, Sequence, SequentialList, WordPart,
};

use crate::args::{ArgType, FlagSpec, ParseOptions, PosixArgParser};

use super::exec::{format_shell_parse_error, is_builtin_name, is_control_flow_builtin, sequential_list_has_async};
use super::fence::{
    canonicalize_clean, check_path_within_root_access, normalize_lexical_components,
    is_null_device, normalize_windows_path, raw_win32_trailing_dot_or_space_segment,
    resolve_arg_path, std_stream, validate_safe_write_path_components, PathAccess,
};
use super::fs_ops::{parse_slice_line_count, SliceCount};
use super::heredoc::{
    here_marker, here_word, parse_here_delimiter, read_here_body, HereDelimiter, HerePart,
};
use super::search::{GREP_FLAGS, RG_FLAGS};
use super::text_ops::SED_FLAGS;

pub(super) type FetchPipeSpec = (Vec<String>, bool, Option<usize>);
pub(super) const DYN_EXEC_INTERNAL: &str = "__fastsh_dyn_exec";
pub(super) const ARITH_EXEC_INTERNAL: &str = "__fastsh_arith";
pub(super) const PARAM_EXEC_INTERNAL: &str = "__fastsh_param";
pub(super) const WORD_EXEC_INTERNAL: &str = "__fastsh_word_exec";
pub(super) const WORD_SETVAR_INTERNAL: &str = "__fastsh_setvar";
pub(super) const MULTI_REDIR_INTERNAL: &str = "__fastsh_multiredir";

const HEAD_PIPE_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("quiet", Some('q'), Some("quiet")).with_aliases(&["silent"]),
    FlagSpec::flag("verbose", Some('v'), Some("verbose")),
    FlagSpec::str("lines", Some('n'), Some("lines")),
    FlagSpec::str("bytes", Some('c'), Some("bytes")),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SedNextArg {
    None,
    Script,
    File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AwkNextArg {
    None,
    OtherArg,
    File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrepNextArg {
    None,
    Pattern,
    OtherArg,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CmdRole {
    ExpectCmd { env_wrapper: bool },
    Sed { need_script: bool, next_arg: SedNextArg, end_of_opts: bool, after_bare_i: bool },
    Awk { need_prog: bool, next_arg: AwkNextArg, end_of_opts: bool },
    Grep { rg: bool, need_pat: bool, next_arg: GrepNextArg, end_of_opts: bool },
    LiteralArgs,
    Other,
}

#[derive(Clone, Copy)]
struct LexState {
    role: CmdRole,
    expect_redirect_target: bool,
}

impl Default for LexState {
    fn default() -> Self {
        Self {
            role: CmdRole::ExpectCmd { env_wrapper: false },
            expect_redirect_target: false,
        }
    }
}

pub(super) fn is_shell_op_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'|' | b'&' | b';' | b'>' | b'<' | b'(' | b')')
}

fn is_unc_server_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')
}

fn match_unc_start(bytes: &[u8], pos: usize, in_dq: bool) -> bool {
    if pos + 4 >= bytes.len() || bytes[pos] != b'\\' || bytes[pos + 1] != b'\\' {
        return false;
    }
    let first = bytes[pos + 2];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let mut k = pos + 2;
    while k < bytes.len() && is_unc_server_char(bytes[k]) {
        k += 1;
    }
    if k == pos + 2 || k >= bytes.len() || bytes[k] != b'\\' {
        return false;
    }
    // Skip `\` (or `\\` inside double quotes) between server and share
    let after_sep = if in_dq && bytes.get(k + 1) == Some(&b'\\') {
        k + 2
    } else {
        k + 1
    };
    let Some(&share_ch) = bytes.get(after_sep) else {
        return false;
    };
    !matches!(
        share_ch,
        b'\\' | b'/' | b'"' | b'\'' | b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'>' | b'<' | b'(' | b')'
    )
}

pub(super) fn is_valid_var_assign_prefix(raw: &str) -> bool {
    let Some((name, _)) = raw.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unquote_simple_word(token: &str) -> Cow<'_, str> {
    if !token.bytes().any(|b| matches!(b, b'\'' | b'"' | b'\\')) {
        return Cow::Borrowed(token);
    }
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    let mut in_sq = false;
    let mut in_dq = false;
    while let Some(c) = chars.next() {
        if c == '\'' && !in_dq {
            in_sq = !in_sq;
        } else if c == '"' && !in_sq {
            in_dq = !in_dq;
        } else if c == '\\' && !in_sq {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PathRewrite {
    #[default]
    Normal,
    NativeOnly,
    Literal,
}

fn grep_value_flag(rg: bool, ch: char) -> bool {
    matches!(ch, 'g' | 't' | 'T' | 'A' | 'B' | 'C' | 'm' | 'M' | 'd') || (rg && ch == 'E')
}

/// Whether the word after this flag is its value.
fn takes_value(spec: &FlagSpec) -> bool {
    !matches!(spec.arg_type, ArgType::Flag | ArgType::OptStr)
}

// Find an attached pattern/program after a short flag, distinguishing it
// from a value consumed by an earlier option in the same short-flag group.
fn has_attached_program(word: &str, program_flag: char, takes_value: impl Fn(char) -> bool) -> bool {
    let Some(flags) = word.strip_prefix('-').filter(|w| !w.starts_with('-')) else {
        return false;
    };
    for (i, flag) in flags.char_indices() {
        if flag == program_flag {
            return i + flag.len_utf8() < flags.len();
        }
        if takes_value(flag) {
            break;
        }
    }
    false
}

fn path_rewrite(state: &LexState, word: &str) -> PathRewrite {
    if state.expect_redirect_target {
        return PathRewrite::Normal;
    }
    let is_opt = word.starts_with('-') && word != "-" && word != "--";
    let literal = match state.role {
        CmdRole::Sed { need_script, next_arg, end_of_opts, .. } => {
            match next_arg {
                SedNextArg::Script => true,
                SedNextArg::File => false,
                SedNextArg::None => {
                    (need_script && (end_of_opts || !is_opt))
                        || (!end_of_opts && (word.starts_with("--expression=")
                            || has_attached_program(word, 'e', |ch| matches!(ch, 'f' | 'i'))))
                }
            }
        }
        CmdRole::Awk { need_prog, next_arg, end_of_opts } => {
            next_arg == AwkNextArg::None && need_prog && (end_of_opts || !is_opt)
        }
        CmdRole::Grep { rg, need_pat, next_arg, end_of_opts } => {
            match next_arg {
                GrepNextArg::Pattern => true,
                GrepNextArg::OtherArg => false,
                GrepNextArg::None => {
                    (need_pat && (end_of_opts || !is_opt))
                        || (!end_of_opts && (word.starts_with("--regexp=")
                            || has_attached_program(word, 'e', |ch| ch == 'f' || grep_value_flag(rg, ch))))
                }
            }
        }
        // Preserve how these commands have always handled native paths.
        CmdRole::LiteralArgs => return PathRewrite::NativeOnly,
        _ => false,
    };
    if literal { PathRewrite::Literal } else { PathRewrite::Normal }
}

fn advance_lex_state(state: &mut LexState, raw_word: &str) {
    if state.expect_redirect_target {
        state.expect_redirect_target = false;
        return;
    }
    let word_cow = unquote_simple_word(raw_word);
    let word: &str = &word_cow;
    let was_unquoted_assign = !raw_word.starts_with('\'')
        && !raw_word.starts_with('"')
        && is_valid_var_assign_prefix(word);

    match &mut state.role {
        CmdRole::ExpectCmd { env_wrapper } => {
            if was_unquoted_assign {
                return;
            }
            if *env_wrapper && (word == "-i" || word == "--ignore-environment" || word == "-") {
                return;
            }
            let raw_base = word
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(word)
                .to_ascii_lowercase();
            let base = raw_base.strip_suffix(".exe").unwrap_or(&raw_base);
            if base == "env" {
                *env_wrapper = true;
                return;
            }
            state.role = match base {
                "sed" => CmdRole::Sed {
                    need_script: true,
                    next_arg: SedNextArg::None,
                    end_of_opts: false,
                    after_bare_i: false,
                },
                "awk" => CmdRole::Awk {
                    need_prog: true,
                    next_arg: AwkNextArg::None,
                    end_of_opts: false,
                },
                "rg" | "grep" => CmdRole::Grep {
                    rg: base == "rg",
                    need_pat: true,
                    next_arg: GrepNextArg::None,
                    end_of_opts: false,
                },
                "echo" | "printf" | "jq" | "cmd" | "powershell" | "pwsh" => CmdRole::LiteralArgs,
                _ => CmdRole::Other,
            };
        }
        CmdRole::Sed {
            need_script,
            next_arg,
            end_of_opts,
            after_bare_i,
        } => {
            if *next_arg == SedNextArg::Script {
                *next_arg = SedNextArg::None;
                *need_script = false;
                *after_bare_i = false;
                return;
            }
            if *next_arg == SedNextArg::File {
                *next_arg = SedNextArg::None;
                *need_script = false;
                *after_bare_i = false;
                return;
            }
            if !*end_of_opts && word == "--" {
                *end_of_opts = true;
                *after_bare_i = false;
                return;
            }
            if !*end_of_opts && word.starts_with("--") {
                *after_bare_i = false;
                if word == "--expression" {
                    *next_arg = SedNextArg::Script;
                    *need_script = false;
                } else if word.starts_with("--expression=") {
                    *need_script = false;
                } else if word == "--file" {
                    *next_arg = SedNextArg::File;
                    *need_script = false;
                } else if word.starts_with("--file=") {
                    *need_script = false;
                } else if word == "--in-place" {
                    *after_bare_i = true;
                }
                return;
            }
            if !*end_of_opts && word.starts_with('-') && word.len() > 1 {
                *after_bare_i = false;
                let rest = &word[1..];
                for (idx, ch) in rest.char_indices() {
                    if ch == 'e' {
                        if idx + 1 == rest.len() {
                            *next_arg = SedNextArg::Script;
                        }
                        *need_script = false;
                        break;
                    } else if ch == 'f' {
                        if idx + 1 == rest.len() {
                            *next_arg = SedNextArg::File;
                        }
                        *need_script = false;
                        break;
                    } else if ch == 'i' {
                        if idx + 1 == rest.len() {
                            *after_bare_i = true;
                        }
                        break;
                    }
                }
                return;
            }
            if *after_bare_i {
                *after_bare_i = false;
                if word.is_empty() || word.starts_with('.') {
                    return;
                }
            }
            *need_script = false;
        }
        CmdRole::Awk {
            need_prog,
            next_arg,
            end_of_opts,
        } => {
            if *next_arg != AwkNextArg::None {
                if *next_arg == AwkNextArg::File {
                    *need_prog = false;
                }
                *next_arg = AwkNextArg::None;
                return;
            }
            if !*end_of_opts && word == "--" {
                *end_of_opts = true;
                return;
            }
            if !*end_of_opts && word.starts_with("--") {
                if word == "--file" {
                    *next_arg = AwkNextArg::File;
                    *need_prog = false;
                } else if word.starts_with("--file=") {
                    *need_prog = false;
                } else if matches!(word, "--field-separator" | "--assign") {
                    *next_arg = AwkNextArg::OtherArg;
                }
                return;
            }
            if !*end_of_opts && word.starts_with('-') && word.len() > 1 {
                let rest = &word[1..];
                for (idx, ch) in rest.char_indices() {
                    if ch == 'f' {
                        if idx + 1 == rest.len() {
                            *next_arg = AwkNextArg::File;
                        }
                        *need_prog = false;
                        break;
                    } else if matches!(ch, 'F' | 'v') {
                        if idx + 1 == rest.len() {
                            *next_arg = AwkNextArg::OtherArg;
                        }
                        break;
                    }
                }
                return;
            }
            *need_prog = false;
        }
        CmdRole::Grep {
            rg,
            need_pat,
            next_arg,
            end_of_opts,
        } => {
            if *next_arg == GrepNextArg::Pattern {
                *next_arg = GrepNextArg::None;
                *need_pat = false;
                return;
            }
            if *next_arg == GrepNextArg::OtherArg {
                *next_arg = GrepNextArg::None;
                return;
            }
            if !*end_of_opts && word == "--" {
                *end_of_opts = true;
                return;
            }
            if !*end_of_opts && word.starts_with("--") {
                if word == "--regexp" {
                    *next_arg = GrepNextArg::Pattern;
                    *need_pat = false;
                } else if word.starts_with("--regexp=") || word == "--files" || word.starts_with("--file=") {
                    *need_pat = false;
                } else if word == "--file" {
                    *next_arg = GrepNextArg::OtherArg;
                    *need_pat = false;
                } else if (if *rg { RG_FLAGS } else { GREP_FLAGS })
                    .iter()
                    .any(|spec| spec.long == Some(&word[2..]) && takes_value(spec))
                {
                    *next_arg = GrepNextArg::OtherArg;
                }
                return;
            }
            if !*end_of_opts && word.starts_with('-') && word.len() > 1 {
                let rest = &word[1..];
                for (idx, ch) in rest.char_indices() {
                    if ch == 'e' {
                        if idx + 1 == rest.len() {
                            *next_arg = GrepNextArg::Pattern;
                        }
                        *need_pat = false;
                        break;
                    } else if ch == 'f' {
                        if idx + 1 == rest.len() {
                            *next_arg = GrepNextArg::OtherArg;
                        }
                        *need_pat = false;
                        break;
                    } else if grep_value_flag(*rg, ch) {
                        if idx + 1 == rest.len() {
                            *next_arg = GrepNextArg::OtherArg;
                        }
                        break;
                    }
                }
                return;
            }
            *need_pat = false;
        }
        CmdRole::LiteralArgs | CmdRole::Other => {}
    }
}

pub(super) fn native_word_prefix(bytes: &[u8]) -> bool {
    matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        || match_unc_start(bytes, 0, false)
}

fn may_be_path(word: &str) -> bool {
    let bytes = word.trim_start_matches('"').as_bytes();
    native_word_prefix(bytes)
        || matches!(bytes, [b'/', drive, b'/', ..] if drive.is_ascii_alphabetic())
        || bytes.starts_with(b"/dev/null")
}

fn scan_word_preview(cmd: &str, start: usize, lookahead: bool) -> Option<&str> {
    let bytes = cmd.as_bytes();
    let bare_native = lookahead && native_word_prefix(&bytes[start..]);
    let mut i = start;
    let mut in_sq = false;
    let mut in_dq = false;
    while i < bytes.len() {
        let b = bytes[i];
        if lookahead && !in_sq {
            if bytes[i..].starts_with(b"$((") {
                i = find_arith_close(cmd, i)?;
                continue;
            }
            if bytes[i..].starts_with(b"$(") {
                i = find_cmd_subst_close(cmd, i + 1)?;
                continue;
            }
            if bytes[i..].starts_with(b"${") {
                i = find_param_close(cmd, i, in_dq)?;
                continue;
            }
            if b == b'`' {
                return None;
            }
        }
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
        } else if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if b == b'"' {
                in_dq = false;
                i += 1;
            } else {
                i += 1;
            }
        } else if b == b'\'' {
            in_sq = true;
            i += 1;
        } else if b == b'"' {
            in_dq = true;
            i += 1;
        } else if b == b'\\' && !bare_native && i + 1 < bytes.len() {
            i += 2;
        } else if is_shell_op_byte(b) {
            break;
        } else {
            i += 1;
        }
    }
    if lookahead && (in_sq || in_dq) { None } else { Some(&cmd[start..i]) }
}

fn redirect_operator_end(bytes: &[u8], start: usize) -> Option<usize> {
    let b = bytes[start];
    if b == b'&' && bytes.get(start + 1) == Some(&b'>') {
        return Some(start + 2 + usize::from(bytes.get(start + 2) == Some(&b'>')));
    }
    if !matches!(b, b'<' | b'>') {
        return None;
    }
    let mut end = start + 1;
    if bytes.get(end).is_some_and(|&next| next == b || next == b'&') {
        end += 1;
        if b == b'<' && bytes.get(end) == Some(&b'<') {
            end += 1;
        }
    }
    Some(end)
}

// Search/script flags can follow an otherwise ambiguous first positional.
// Look only in this simple command, using the existing option definitions.
// None keeps the old native rewriting behavior on uncertain input.
fn has_explicit_program_mode(tail: &str, role: CmdRole) -> Option<bool> {
    let (flags, long_modes, short_modes): (&[FlagSpec], &[&str], &[char]) = match role {
        CmdRole::Grep {
            rg,
            need_pat: true,
            next_arg: GrepNextArg::None,
            end_of_opts: false,
        } => (
            if rg { RG_FLAGS } else { GREP_FLAGS },
            &["regexp", "file", "files"],
            &['e', 'f'],
        ),
        CmdRole::Sed {
            need_script: true,
            next_arg: SedNextArg::None,
            end_of_opts: false,
            ..
        } => (SED_FLAGS, &["expression", "file"], &['e', 'f']),
        _ => return Some(false),
    };
    const MAX_SCAN_BYTES: usize = 8192;
    let end = crate::output::floor_char_boundary(tail, MAX_SCAN_BYTES);
    let cmd = &tail[..end];
    let bytes = cmd.as_bytes();
    // The first operand can end with an unquoted Windows directory slash.
    let mut pos = scan_word_preview(cmd, 0, true)?.len();
    let mut option_value = false;
    let mut redirect_target = false;
    while let Some(&b) = bytes.get(pos) {
        if let Some(end) = redirect_operator_end(bytes, pos) {
            pos = end;
            redirect_target = true;
            continue;
        }
        match b {
            b' ' | b'\t' | b'\r' => { pos += 1; continue; }
            b'\n' | b'|' | b'&' | b';' | b'(' | b')' | b'#' => return Some(false),
            _ => {}
        }
        let raw = scan_word_preview(cmd, pos, true)?;
        pos += raw.len();
        if redirect_target {
            redirect_target = false;
            continue;
        }
        if option_value {
            option_value = false;
            continue;
        }
        let word = unquote_simple_word(raw);
        if word == "--" {
            return Some(false);
        }
        if let Some(body) = word.strip_prefix("--") {
            let (name, attached) = body.split_once('=').map_or((body, false), |(name, _)| (name, true));
            if long_modes.contains(&name) {
                return Some(true);
            }
            let spec = flags.iter().find(|s| s.long == Some(name) || s.long_aliases.contains(&name))?;
            option_value = !attached && takes_value(spec);
        } else if let Some(group) = word.strip_prefix('-') {
            for (i, flag) in group.char_indices() {
                if short_modes.contains(&flag) {
                    return Some(true);
                }
                let spec = flags.iter().find(|s| s.short == Some(flag))?;
                // An optional attached value (for example sed -ie)
                // consumes the remainder, but never the following word.
                if spec.arg_type != ArgType::Flag {
                    option_value = takes_value(spec) && i + flag.len_utf8() == group.len();
                    break;
                }
            }
        }
    }
    (end == tail.len()).then_some(false)
}

fn rewrite_windows_path_segment(cmd: &str, start: usize, in_dq: bool, out: &mut String) -> usize {
    let bytes = cmd.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let next = cmd[i..].chars().next().unwrap();
        if in_dq {
            if next == '\\' {
                if bytes.get(i + 1) == Some(&b'\\') {
                    out.push('/');
                    i += 2;
                    continue;
                }
                if bytes.get(i + 1) == Some(&b'"') {
                    break;
                }
                out.push('/');
                i += 1;
                continue;
            }
            if matches!(next, '"' | '\n' | '\r') {
                break;
            }
            out.push(next);
            i += next.len_utf8();
        } else {
            if matches!(
                next,
                ' ' | '\t' | '\n' | '\r' | '|' | '&' | ';' | '>' | '<' | ')' | '(' | '"' | '\''
            ) {
                break;
            }
            if next == '\\' {
                out.push('/');
            } else {
                out.push(next);
            }
            i += next.len_utf8();
        }
    }
    i
}

/// The parser takes a `\` before these itself, or `preprocess_command` rewrites it.
pub(super) const PARSER_ESCAPES: [char; 16] =
    ['$', '`', '"', '\'', '~', '(', ')', ';', '&', '|', '<', '>', ' ', '\t', '\r', '\n'];

/// Whether an unquoted `\` in front of `rest` only quotes the next character, which
/// `deno_task_shell` does not know for these characters. `word` is what the word
/// holds before the `\`. On Unix this is bash's rule. On Windows `\` also separates
/// path components, so it stays except where no path can be meant:
/// - before `*`, `?`, `[`, `{`, `!` or `#` when no file name precedes it: at the start
///   of a word or option value, or after `/`. So `\*.rs`, `--include=\*.rs` and `\{\}`
///   are escapes, while `src\*.rs` is a glob in `src`.
/// - in the rest of a word after such an escape (`\*foo\*`, `app/\[id\]/page.tsx`)
/// - in `\\` before an expansion or a double quote (`dir\\$name`)
pub(super) fn drops_backslash(word: &str, rest: &str, windows: bool) -> bool {
    if rest.starts_with(PARSER_ESCAPES) {
        return false;
    }
    if !windows {
        return true;
    }
    const SPECIAL: [char; 6] = ['*', '?', '[', '{', '!', '#'];
    let value = word.rsplit_once('=').map_or(word, |(_, value)| value);
    value.strip_prefix('\\').is_some_and(|text| text.starts_with(SPECIAL))
        || (rest.starts_with(SPECIAL) || rest.starts_with([']', '}']))
            && value.match_indices("/\\").any(|(at, sep)| value[at + sep.len()..].starts_with(SPECIAL))
        || (rest.starts_with(SPECIAL) && (value.is_empty() || value.ends_with('/')))
        || rest.strip_prefix('\\').is_some_and(|text| text.starts_with(['$', '`', '"']))
}

/// Cheap trigger scan for [`preprocess_command`]: its rewrites only fire on
/// backslash escapes, `/dev/null`, a quoted leading `~`, a colon-slash prefix,
/// or an MSYS `/<letter>/...` path, so commands without those are already
/// preprocessed and can be borrowed instead of copied.
fn preprocess_command_needs_rewrite(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    if memchr::memchr(b'\\', bytes).is_some()
        || cmd.contains("/dev/null")
        || cmd.contains("\"~")
    {
        return true;
    }
    if bytes.windows(2).any(|w| w == b":/") {
        return true;
    }
    bytes
        .windows(3)
        .any(|w| w[0] == b'/' && w[1].is_ascii_alphabetic() && w[2] == b'/')
}

/// Normalizes `/f/...`, `/dev/null`, `F:\...`, and UNC `\\server\share` tokens inside a POSIX
/// command string in an escape-aware manner before passing it to `deno_task_shell::parser::parse`.
pub fn preprocess_command(cmd: &str) -> Cow<'_, str> {
    if !preprocess_command_needs_rewrite(cmd) {
        return Cow::Borrowed(cmd);
    }
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len() + 8);
    let mut i = 0usize;
    let mut state = LexState::default();
    let mut state_stack = Vec::new();
    let mut word_start: Option<usize> = None;
    let mut path_policy = PathRewrite::Normal;

    while i < bytes.len() {
        let b = bytes[i];

        // Outside word / token boundaries: whitespace, comments, shell operators
        if word_start.is_none() {
            if matches!(b, b' ' | b'\t' | b'\r') {
                out.push(b as char);
                i += 1;
                continue;
            }
            if b == b'\n' {
                out.push('\n');
                state = LexState::default();
                i += 1;
                continue;
            }
            if b == b'#' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    let ch = cmd[i..].chars().next().unwrap();
                    out.push(ch);
                    i += ch.len_utf8();
                }
                continue;
            }
            if let Some(end) = redirect_operator_end(bytes, i) {
                out.push_str(&cmd[i..end]);
                i = end;
                state.expect_redirect_target = true;
                continue;
            }
            if matches!(b, b';' | b'|' | b'&') {
                out.push(b as char);
                i += 1;
                if i < bytes.len() && matches!((b, bytes[i]), (b'|', b'|') | (b'|', b'&') | (b'&', b'&')) {
                    out.push(bytes[i] as char);
                    i += 1;
                }
                state = LexState::default();
                continue;
            }
            if b == b'(' {
                out.push('(');
                i += 1;
                state_stack.push((state, None, PathRewrite::Normal));
                state = LexState::default();
                continue;
            }
            if b == b')' {
                out.push(')');
                i += 1;
                (state, word_start, path_policy) = state_stack.pop().unwrap_or_default();
                continue;
            }

            let preview = scan_word_preview(cmd, i, false).unwrap_or_default();
            path_policy = path_rewrite(&state, preview);
            if cfg!(windows) && path_policy == PathRewrite::Literal && may_be_path(preview) {
                path_policy = match has_explicit_program_mode(&cmd[i..], state.role) {
                    Some(true) => PathRewrite::Normal,
                    Some(false) => PathRewrite::Literal,
                    None => PathRewrite::NativeOnly,
                };
            }
            word_start = Some(i);
        }

        // Inside a word token: check if a shell operator ends the word
        if is_shell_op_byte(b) {
            if let Some(ws) = word_start.take() {
                advance_lex_state(&mut state, &cmd[ws..i]);
            }
            path_policy = PathRewrite::Normal;
            continue;
        }

        // Handle arithmetic expansion `$(( ... ))` verbatim without path rewriting
        if bytes[i..].starts_with(b"$((") {
            if let Some(end) = find_arith_close(cmd, i) {
                out.push_str(&cmd[i..end]);
                i = end;
                continue;
            }
        }

        // Handle parameter expansion `${ ... }` verbatim without MSYS path rewriting inside
        if bytes[i..].starts_with(b"${") {
            if let Some(end) = find_param_close(cmd, i, false) {
                out.push_str(&cmd[i..end]);
                i = end;
                continue;
            }
        }

        // Handle command substitution `$( ... )` by tracking nested state
        if bytes[i..].starts_with(b"$(") {
            out.push_str("$(");
            i += 2;
            state_stack.push((state, word_start.take(), path_policy));
            state = LexState::default();
            path_policy = PathRewrite::Normal;
            continue;
        }

        // Single-quoted segment `'...'` (copy verbatim)
        if b == b'\'' {
            out.push('\'');
            i += 1;
            while i < bytes.len() {
                let ch = cmd[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\'' {
                    break;
                }
            }
            continue;
        }

        // Double-quoted segment `"..."`
        if b == b'"' {
            out.push('"');
            i += 1;
            if bytes.get(i) == Some(&b'~') {
                // `deno_task_shell` 0.33 expands a leading `~` also inside
                // double quotes. Its own escape keeps the tilde literal.
                out.push_str("\\~");
                i += 1;
            }
            while i < bytes.len() {
                let cur = bytes[i];
                if cur == b'"' {
                    out.push('"');
                    i += 1;
                    break;
                }
                if bytes[i..].starts_with(b"$((") {
                    if let Some(end) = find_arith_close(cmd, i) {
                        out.push_str(&cmd[i..end]);
                        i = end;
                        continue;
                    }
                }
                if bytes[i..].starts_with(b"${") {
                    if let Some(end) = find_param_close(cmd, i, true) {
                        out.push_str(&cmd[i..end]);
                        i = end;
                        continue;
                    }
                }
                if bytes[i..].starts_with(b"$(") {
                    if let Some(end) = find_cmd_subst_close(cmd, i + 1) {
                        out.push_str("$(");
                        out.push_str(&preprocess_command(&cmd[i + 2..end - 1]));
                        out.push(')');
                        i = end;
                        continue;
                    }
                }
                if cur == b'`' {
                    // Deno parses a backtick body as a fresh, unquoted list.
                    // Do not apply this outer word's quote or path role.
                    if let Some(end) = find_backtick_close(bytes, i) {
                        out.push('`');
                        out.push_str(&preprocess_command(&cmd[i + 1..end]));
                        out.push('`');
                        i = end + 1;
                        continue;
                    }
                }
                let at_dq_boundary = bytes[i - 1] == b'"'
                    || matches!(bytes[i - 1], b' ' | b'\t' | b'=' | b',' | b';');

                if cfg!(windows) && path_policy != PathRewrite::Literal && at_dq_boundary && match_unc_start(bytes, i, true) {
                    out.push_str("//");
                    i = rewrite_windows_path_segment(cmd, i + 2, true, &mut out);
                    continue;
                }

                if cfg!(windows) && path_policy != PathRewrite::Literal && at_dq_boundary
                    && bytes[i].is_ascii_alphabetic()
                    && i + 2 < bytes.len()
                    && bytes[i + 1] == b':'
                    && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
                {
                    let drive = (bytes[i] as char).to_ascii_uppercase();
                    out.push(drive);
                    out.push(':');
                    out.push('/');
                    i = rewrite_windows_path_segment(cmd, i + 3, true, &mut out);
                    continue;
                }

                if cfg!(windows) && matches!(bytes[i - 1], b'"' | b'=') && path_policy == PathRewrite::Normal {
                    if bytes[i..].starts_with(b"/dev/null") {
                        let after = bytes.get(i + 9).copied();
                        if matches!(after, None | Some(b'"' | b' ' | b'\t' | b'\n' | b'\r')) {
                            out.push_str("NUL");
                            i += 9;
                            continue;
                        }
                    }
                    if cur == b'/'
                        && i + 2 < bytes.len()
                        && bytes[i + 1].is_ascii_alphabetic()
                        && bytes[i + 2] == b'/'
                        && (!is_option_value_equals(bytes, i) || msys_drive_exists(bytes[i + 1]))
                    {
                        let drive = (bytes[i + 1] as char).to_ascii_uppercase();
                        out.push(drive);
                        out.push(':');
                        out.push('/');
                        i += 3;
                        continue;
                    }
                }

                if cur == b'\\' && i + 1 < bytes.len() {
                    let next_ch = cmd[i + 1..].chars().next().unwrap();
                    if next_ch == '\\'
                        && (cfg!(unix)
                            || path_policy != PathRewrite::Literal
                            || matches!(bytes.get(i + 2), Some(b'"' | b'$' | b'`')))
                    {
                        // Native paths were handled above. Protect a literal
                        // slash from Deno's quote scanner, including at EOW.
                        // Keep Windows regex/script escape pairs otherwise.
                        out.push_str(r#""'\'""#);
                    } else if matches!(next_ch, '\'' | '(' | ')' | '~') {
                        // `deno_task_shell` 0.33 mistakenly treats `\'`, `\(`, `\)`, `\~`
                        // as escapes inside double quotes instead of POSIX literal `\<ch>`.
                        out.push_str("\\\\");
                        out.push(next_ch);
                    } else {
                        out.push('\\');
                        out.push(next_ch);
                    }
                    i += 1 + next_ch.len_utf8();
                    continue;
                }

                let ch = cmd[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        // Unquoted token boundary check
        let at_boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'>' | b'<' | b'(' | b';' | b',' | b'|' | b'&'
            );

        if cfg!(windows) && path_policy != PathRewrite::Literal && at_boundary && match_unc_start(bytes, i, false) {
            out.push_str("//");
            i = rewrite_windows_path_segment(cmd, i + 2, false, &mut out);
            continue;
        }

        if cfg!(windows) && at_boundary && path_policy == PathRewrite::Normal && bytes[i..].starts_with(b"/dev/null") {
            let after = bytes.get(i + 9).copied();
            if after.is_none()
                || matches!(
                    after,
                    Some(b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b')' | b'>' | b'<')
                )
            {
                out.push_str("NUL");
                i += 9;
                continue;
            }
        }

        if cfg!(windows) && at_boundary
            && path_policy == PathRewrite::Normal
            && b == b'/'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_alphabetic()
            && bytes[i + 2] == b'/'
            && (!is_option_value_equals(bytes, i) || msys_drive_exists(bytes[i + 1]))
        {
            let drive = (bytes[i + 1] as char).to_ascii_uppercase();
            out.push(drive);
            out.push(':');
            out.push('/');
            i += 3;
            continue;
        }

        if cfg!(windows) && path_policy != PathRewrite::Literal && at_boundary
            && b.is_ascii_alphabetic()
            && i + 2 < bytes.len()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            let drive = (b as char).to_ascii_uppercase();
            out.push(drive);
            out.push(':');
            out.push('/');
            i = rewrite_windows_path_segment(cmd, i + 3, false, &mut out);
            continue;
        }

        // Escaped character outside quotes (`\;`, `\"`, `\'`, `\\`, `\ `, etc.)
        if b == b'\\' && i + 1 < bytes.len() {
            let next_ch = cmd[i + 1..].chars().next().unwrap();
            let word = &cmd[word_start.unwrap_or(i)..i];
            if drops_backslash(word, &cmd[i + 1..], cfg!(windows)) {
                out.push('\'');
                out.push(next_ch);
                out.push('\'');
            } else if next_ch == '\'' {
                // `deno_task_shell` 0.33 only handles `\'` inside double quotes, rejecting POSIX
                // unquoted `\'` (e.g. `'a'\''b'`). Rewriting unquoted `\'` to `"'"` produces the
                // exact literal apostrophe byte without expansion, globbing, or word splitting.
                out.push_str("\"'\"");
            } else if next_ch == '\t' {
                // `deno_task_shell` only allows `\ ` (ASCII space), not `\<tab>` outside quotes.
                out.push_str("\"\t\"");
            } else {
                out.push('\\');
                out.push(next_ch);
            }
            i += 1 + next_ch.len_utf8();
            continue;
        }

        let ch = cmd[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    if let Some(ws) = word_start {
        advance_lex_state(&mut state, &cmd[ws..]);
    }

    Cow::Owned(out)
}

// ============================================================================
// Shell Pre-Parse Complexity Guard & POSIX `$(( ... ))` Arithmetic Expansion
// ============================================================================

pub(super) const MAX_SHELL_NEST_DEPTH: usize = 24;
pub(super) const MAX_SHELL_BOOL_CHAIN: usize = 64;
pub(super) const MAX_SHELL_PIPE_CHAIN: usize = 64;
const MAX_ARITH_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellScanScope {
    Top,
    Subshell,
    CmdSubst,
    DoubleQuote,
    Arith,
    Param,
    /// Command-position `{ cmd; }` group — closed only by `}`, never popped on spaces.
    BraceGroup,
    /// Word-embedded `{a,b}` brace — popped at word boundary (whitespace / operator).
    BraceWord,
}

impl ShellScanScope {
    fn counts_as_nest(self) -> bool {
        matches!(
            self,
            ShellScanScope::Subshell
                | ShellScanScope::CmdSubst
                | ShellScanScope::Arith
                | ShellScanScope::Param
                | ShellScanScope::BraceGroup
                | ShellScanScope::BraceWord
        )
    }
}

struct ShellScanFrame {
    kind: ShellScanScope,
    bool_chain: usize,
    pipe_chain: usize,
    arith_parens: usize,
    in_word: bool,
    at_cmd_start: bool,
}

impl ShellScanFrame {
    fn new(kind: ShellScanScope) -> Self {
        Self {
            kind,
            bool_chain: 0,
            pipe_chain: 0,
            arith_parens: 0,
            in_word: false,
            at_cmd_start: matches!(
                kind,
                ShellScanScope::Top
                    | ShellScanScope::Subshell
                    | ShellScanScope::CmdSubst
                    | ShellScanScope::BraceGroup
            ),
        }
    }
}

pub(super) fn unescape_backtick_body(raw: &str, in_dq: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(n @ ('`' | '$' | '\\')) => out.push(n),
                Some('"') if in_dq => out.push('"'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ============================================================================
// Multi-Redirect Preprocessor (`>out 2>&1`, `>out 2>err`, `<in >out 2>&1`, …)
// ============================================================================
//
// `deno_task_shell` 0.33 stores a single `Option<Redirect>` per command and
// rejects commands with >= 2 redirects. For simple commands carrying 2..=8
// redirects, we parse each file target into a real `parser::Word`, store the
// left-to-right spec list in `RewriteTable` (`RewriteEntry::MultiRedir`), and
// emit `<prefix>__fastsh_multiredir <idx> <cmd...>` so redirect targets are
// never flattened into shell argv (zero command/arg injection, full shell state
// preservation for `cd`/`export`/`exit`/`${x:=v}`, shared `--root` AST walk).
// Subshell groups `(...) >a 2>b` are already subshells and wrap cleanly as
// nested single-redirect subshells `(((...)) 2>b) >a`. Commands with 0 or 1
// redirect stay as they are, except those that read a here text (see
// `heredoc.rs`) or have a word after the redirect or right in front of it. The
// parser ends a command after its redirect and would run a word that follows as
// the next command.
//
// It does that wherever a separator is missing, also in `echo a (b)`. So every
// real `;` is written as `LIST_END`, and `parse_lowered` refuses a list item that
// ends without one.

/// A `;` that the parser reports as the end of a line (`ends_line`).
const LIST_END: &str = ";\t\n";

/// Keywords that start or end a compound command in bash. The parser refuses the
/// second half itself, but not behind a redirect that was in front of them.
const UNSUPPORTED_KEYWORDS: [&str; 17] = [
    "{", "}", "[[", "function", "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done",
    "case", "esac", "select",
];

const MAX_MULTI_REDIRECTS: usize = 8;

#[derive(Clone, Debug)]
pub(super) enum MultiRedirOp {
    Input,
    Output { fd: u8, append: bool },
    Dup { from: u8, to: u8 },
}

#[derive(Clone, Debug)]
pub(super) struct MultiRedirSpec {
    pub op: MultiRedirOp,
    pub target: Option<parser::Word>,
}

struct RawMultiRedir {
    start: usize,
    end: usize,
    canonical: String,
    op: MultiRedirOp,
    raw_target: Option<String>,
    unsupported: Option<String>,
}

pub(super) fn mr_next_len(s: &str, i: usize) -> usize {
    s[i..]
        .chars()
        .next()
        .map_or(1, char::len_utf8)
        .min(s.len().saturating_sub(i))
        .max(1)
}

pub(super) fn mr_skip_sq(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            return i + 1;
        }
        i += 1;
    }
    s.len()
}

fn mr_skip_backtick(s: &str, start: usize) -> usize {
    find_backtick_close(s.as_bytes(), start).map_or(s.len(), |end| end + 1)
}

pub(super) fn find_backtick_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut esc = false;
    while i < bytes.len() {
        if bytes[i] == b'`' && !esc {
            return Some(i);
        }
        esc = !esc && bytes[i] == b'\\';
        i += 1;
    }
    None
}

fn mr_skip_dq(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return i + 1;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1 + mr_next_len(s, i + 1);
            continue;
        }
        if matches!(b, b'$' | b'`') {
            if let Some(end) = mr_atom_end(s, i, true) {
                i = end;
                continue;
            }
        }
        i += mr_next_len(s, i);
    }
    s.len()
}

fn mr_atom_end(s: &str, i: usize, in_dq: bool) -> Option<usize> {
    let bytes = s.as_bytes();
    match bytes[i] {
        b'\'' => Some(mr_skip_sq(s, i)),
        b'"' => Some(mr_skip_dq(s, i)),
        b'`' => Some(mr_skip_backtick(s, i)),
        b'$' => {
            if bytes[i..].starts_with(b"$((") {
                Some(find_arith_close(s, i).unwrap_or(s.len()))
            } else if bytes[i..].starts_with(b"${") {
                Some(find_param_close(s, i, in_dq).unwrap_or(s.len()))
            } else if bytes[i..].starts_with(b"$(") {
                Some(find_cmd_subst_close(s, i + 1).unwrap_or(s.len()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn mr_matching_paren(s: &str, open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = open + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        if let Some(end) = mr_atom_end(s, i, false) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i < bytes.len() {
                    i += mr_next_len(s, i);
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += mr_next_len(s, i),
        }
    }
    None
}

fn mr_word_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        if let Some(end) = mr_atom_end(s, i, false) {
            i = end;
            continue;
        }
        let b = bytes[i];
        if is_shell_op_byte(b) {
            break;
        }
        if b == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += mr_next_len(s, i);
            }
            continue;
        }
        i += mr_next_len(s, i);
    }
    i
}

pub(super) fn mr_skip_ws(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

fn mr_cmd_subst_wrap(inner: &str) -> String {
    if inner.trim_start().starts_with('(') {
        format!("$( {inner})")
    } else {
        format!("$({inner})")
    }
}

fn mr_try_transform_subst(
    s: &str,
    i: usize,
    in_dq: bool,
    out: &mut String,
    table: &RewriteTable,
) -> Result<Option<usize>, String> {
    let bytes = s.as_bytes();
    let b = bytes[i];
    if b == b'\\' {
        let mut e = i + 1;
        if e < bytes.len() {
            e += mr_next_len(s, e);
        }
        out.push_str(&s[i..e.min(s.len())]);
        return Ok(Some(e));
    }
    if bytes[i..].starts_with(b"$((") {
        let Some(e) = find_arith_close(s, i) else {
            out.push_str(&s[i..]);
            return Ok(Some(s.len()));
        };
        out.push_str("$((");
        out.push_str(&mr_transform_substs_only(&s[i + 3..e - 2], table)?);
        out.push_str("))");
        return Ok(Some(e));
    }
    if bytes[i..].starts_with(b"${") {
        if let Some(e) = find_param_close(s, i, in_dq) {
            out.push_str("${");
            out.push_str(&mr_transform_substs_only(&s[i + 2..e - 1], table)?);
            out.push('}');
            return Ok(Some(e));
        }
    }
    if bytes[i..].starts_with(b"$(") {
        if let Some(e) = find_cmd_subst_close(s, i + 1) {
            let inner = mr_transform_list(&s[i + 2..e - 1], table)?;
            out.push_str(&mr_cmd_subst_wrap(&inner));
            return Ok(Some(e));
        }
    }
    if b == b'`' {
        let e = mr_skip_backtick(s, i);
        if e > i + 1 && bytes[e - 1] == b'`' {
            out.push('`');
            out.push_str(&mr_transform_list(&s[i + 1..e - 1], table)?);
            out.push('`');
        } else {
            out.push_str(&s[i..e]);
        }
        return Ok(Some(e));
    }
    Ok(None)
}

fn mr_transform_dq(s: &str, start: usize, table: &RewriteTable) -> Result<(String, usize), String> {
    let bytes = s.as_bytes();
    let mut out = String::from("\"");
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            out.push('"');
            return Ok((out, i + 1));
        }
        if let Some(e) = mr_try_transform_subst(s, i, true, &mut out, table)? {
            i = e;
            continue;
        }
        let ch_len = mr_next_len(s, i);
        out.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    Ok((out, i))
}

fn mr_transform_substs_only(s: &str, table: &RewriteTable) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                let e = mr_skip_sq(s, i);
                out.push_str(&s[i..e]);
                i = e;
            }
            b'"' => {
                let (t, e) = mr_transform_dq(s, i, table)?;
                out.push_str(&t);
                i = e;
            }
            _ => {
                if let Some(e) = mr_try_transform_subst(s, i, false, &mut out, table)? {
                    i = e;
                } else {
                    let ch_len = mr_next_len(s, i);
                    out.push_str(&s[i..i + ch_len]);
                    i += ch_len;
                }
            }
        }
    }
    Ok(out)
}

fn mr_unsupported(start: usize, end: usize, seg: &str) -> RawMultiRedir {
    RawMultiRedir {
        start,
        end,
        canonical: String::new(),
        op: MultiRedirOp::Input,
        raw_target: None,
        unsupported: Some(format!(
            "shell parse error: unsupported redirection `{}`; supported forms are >file, >>file, <file, 2>file, 2>>file, >file 2>&1, 1>&2, &>file and &>>file",
            &seg[start..end]
        )),
    }
}

fn mr_parse_redirect(
    seg: &str,
    op_idx: usize,
    fd: Option<u32>,
    span_start: usize,
) -> Option<(RawMultiRedir, usize)> {
    let bytes = seg.as_bytes();
    let is_output = bytes[op_idx] == b'>';
    let mut j = op_idx + 1;
    let mut append = false;
    if is_output {
        if bytes.get(j) == Some(&b'>') {
            append = true;
            j += 1;
        } else if bytes.get(j) == Some(&b'|') {
            j += 1;
        }
    } else {
        if bytes.get(j) == Some(&b'<') {
            return None;
        }
        if bytes.get(j) == Some(&b'>') {
            let tstart = mr_skip_ws(seg, j + 1);
            let tend = mr_word_end(seg, tstart);
            let end = if tend == tstart { j + 1 } else { tend };
            return Some((mr_unsupported(span_start, end, seg), end));
        }
    }

    if bytes.get(j) == Some(&b'&') {
        let after = j + 1;
        match bytes.get(after) {
            Some(d) if d.is_ascii_digit() => {
                let mut e = after;
                while e < bytes.len() && bytes[e].is_ascii_digit() {
                    e += 1;
                }
                let word_end = mr_word_end(seg, e);
                if word_end > e {
                    return Some((mr_unsupported(span_start, word_end, seg), word_end));
                }
                let to: Option<u32> = seg[after..e].parse().ok();
                if !is_output {
                    return Some((mr_unsupported(span_start, e, seg), e));
                }
                let from = fd.unwrap_or(1);
                return Some((
                    match to {
                        Some(to) if matches!(from, 1 | 2) && matches!(to, 1 | 2) => RawMultiRedir {
                            start: span_start,
                            end: e,
                            canonical: format!("{from}>&{to}"),
                            op: MultiRedirOp::Dup {
                                from: from as u8,
                                to: to as u8,
                            },
                            raw_target: None,
                            unsupported: None,
                        },
                        _ => mr_unsupported(span_start, e, seg),
                    },
                    e,
                ));
            }
            Some(b'-') => return Some((mr_unsupported(span_start, after + 1, seg), after + 1)),
            _ => {
                let tend = mr_word_end(seg, after);
                if tend == after {
                    return None;
                }
                return Some((mr_unsupported(span_start, tend, seg), tend));
            }
        }
    }

    let tstart = mr_skip_ws(seg, j);
    let tend = mr_word_end(seg, tstart);
    if tend == tstart {
        return None;
    }
    let target = &seg[tstart..tend];
    let redir = if is_output {
        match fd {
            None | Some(1) => RawMultiRedir {
                start: span_start,
                end: tend,
                canonical: if append {
                    format!(">>{target}")
                } else {
                    format!(">{target}")
                },
                op: MultiRedirOp::Output { fd: 1, append },
                raw_target: Some(target.to_string()),
                unsupported: None,
            },
            Some(2) => RawMultiRedir {
                start: span_start,
                end: tend,
                canonical: if append {
                    format!("2>>{target}")
                } else {
                    format!("2>{target}")
                },
                op: MultiRedirOp::Output { fd: 2, append },
                raw_target: Some(target.to_string()),
                unsupported: None,
            },
            Some(_) => mr_unsupported(span_start, tend, seg),
        }
    } else {
        match fd {
            None | Some(0) => RawMultiRedir {
                start: span_start,
                end: tend,
                canonical: format!("<{target}"),
                op: MultiRedirOp::Input,
                raw_target: Some(target.to_string()),
                unsupported: None,
            },
            Some(_) => mr_unsupported(span_start, tend, seg),
        }
    };
    Some((redir, tend))
}

fn mr_scan_segment(seg: &str) -> Option<Vec<RawMultiRedir>> {
    let bytes = seg.as_bytes();
    let mut redirs = Vec::new();
    let mut i = 0usize;
    let mut token_start: Option<usize> = None;
    let mut token_digits = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'(' {
            if token_start.is_none() {
                token_start = Some(i);
            }
            token_digits = false;
            i = mr_matching_paren(seg, i).map_or(bytes.len(), |c| c + 1);
            continue;
        }
        if let Some(end) = mr_atom_end(seg, i, false) {
            if token_start.is_none() {
                token_start = Some(i);
            }
            token_digits = false;
            i = end;
            continue;
        }
        if b == b'\\' {
            if token_start.is_none() {
                token_start = Some(i);
            }
            token_digits = false;
            i += 1;
            if i < bytes.len() {
                i += mr_next_len(seg, i);
            }
            continue;
        }
        if b == b' ' || b == b'\t' {
            token_start = None;
            token_digits = false;
            i += 1;
            continue;
        }
        if b == b'&' && bytes.get(i + 1) == Some(&b'>') {
            let mut j = i + 2;
            let append = bytes.get(j) == Some(&b'>');
            if append {
                j += 1;
            }
            let tstart = mr_skip_ws(seg, j);
            let tend = mr_word_end(seg, tstart);
            if tend == tstart {
                return None;
            }
            let target = &seg[tstart..tend];
            redirs.push(RawMultiRedir {
                start: i,
                end: tend,
                canonical: if append {
                    format!("&>>{target}")
                } else {
                    format!("&>{target}")
                },
                op: MultiRedirOp::Output { fd: 12, append },
                raw_target: Some(target.to_string()),
                unsupported: None,
            });
            token_start = None;
            token_digits = false;
            i = tend;
            continue;
        }
        if b == b'>' || b == b'<' {
            let fd = if token_start.is_some() && token_digits {
                token_start.and_then(|ts| seg[ts..i].parse::<u32>().ok())
            } else {
                None
            };
            let span_start = if fd.is_some() {
                token_start.unwrap_or(i)
            } else {
                i
            };
            let (redir, end) = mr_parse_redirect(seg, i, fd, span_start)?;
            redirs.push(redir);
            token_start = None;
            token_digits = false;
            i = end;
            continue;
        }
        if token_start.is_none() {
            token_start = Some(i);
            token_digits = b.is_ascii_digit();
        } else if !b.is_ascii_digit() {
            token_digits = false;
        }
        i += mr_next_len(seg, i);
    }
    Some(redirs)
}

enum MrHeadKind {
    None,
    Subshell,
    Command,
}

/// Skips `!` and assignments. As in bash, `!` is a command name after a redirect.
fn mr_prefix_walk(body: &str, first_redirect: usize) -> (usize, MrHeadKind) {
    let mut i = 0usize;
    let mut prefix_end = 0usize;
    loop {
        i = mr_skip_ws(body, i);
        if i >= body.len() {
            return (prefix_end, MrHeadKind::None);
        }
        if body.as_bytes()[i] == b'(' {
            return (prefix_end, MrHeadKind::Subshell);
        }
        let e = mr_word_end(body, i);
        if e == i {
            return (prefix_end, MrHeadKind::Command);
        }
        let tok = &body[i..e];
        if (tok == "!" && i < first_redirect)
            || (!tok.starts_with('\'')
                && !tok.starts_with('"')
                && is_valid_var_assign_prefix(tok))
        {
            i = e;
            prefix_end = e;
            continue;
        }
        return (prefix_end, MrHeadKind::Command);
    }
}

fn parse_redirect_target_word(raw_target: &str) -> Result<parser::Word, String> {
    let p = preprocess_param_expansions(raw_target)?;
    let a = preprocess_arithmetic(&p)?;
    let mut parsed = parse_lowered(&format!("__r >{a}"))?;
    uppercase_var_names(&mut parsed);
    let target = match parsed.items.pop().map(|item| item.sequence) {
        Some(Sequence::Pipeline(Pipeline { inner: PipelineInner::Command(cmd), .. })) => {
            cmd.redirect.map(|r| r.io_file)
        }
        _ => None,
    };
    match target {
        Some(IoFile::Word(w)) => Ok(w),
        _ => Err("shell parse error: invalid redirect target".to_string()),
    }
}

/// Every rewrite of command text that the parser needs, after `lift_heredocs`.
pub(super) fn lower_command(cmd: &str, table: &RewriteTable) -> Result<String, String> {
    let cmd = preprocess_multiple_redirects(&preprocess_command(cmd), table)?;
    let cmd = preprocess_param_expansions(&cmd)?;
    Ok(preprocess_arithmetic(&cmd)?.into_owned())
}

/// Refuses a `$(...)` or `$((...))` that cannot be evaluated.
pub(super) fn check_substitution(text: &str) -> Result<(), String> {
    let lowered = lower_command(text, &RewriteTable::default())?;
    parse_lowered(&format!("__w \"{lowered}\"")).map(drop)
}

/// Parses `text`, which went through every rewrite of the command line.
pub(super) fn parse_lowered(text: &str) -> Result<SequentialList, String> {
    let list = parser::parse(text).map_err(|e| {
        // The message names a line, and `LIST_END` adds some.
        let e = parser::parse(&text.replace(LIST_END, ";")).err().unwrap_or(e);
        format_shell_parse_error(e)
    })?;
    check_list(&list)?;
    Ok(list)
}

/// Refuses what the parser takes for commands and bash does not: a command that
/// follows another without a separator (see `LIST_END`), and shell keywords that
/// the parser does not know. `cd x && { a; b; }` would run `b` in any case.
fn check_list(list: &SequentialList) -> Result<(), String> {
    let last = list.items.len().saturating_sub(1);
    for (i, item) in list.items.iter().enumerate() {
        if i < last && !item.is_async && !item.ends_line {
            return Err("shell parse error: unexpected `(` inside a command, or text after `( ... )`; quote or escape `(` and `)` that are text, and put `;`, `&&` or `|` between commands (shell functions are not supported)".into());
        }
        check_sequence(&item.sequence)?;
    }
    Ok(())
}

fn check_sequence(seq: &Sequence) -> Result<(), String> {
    match seq {
        Sequence::ShellVar(ev) => check_parts(ev.value.parts()),
        Sequence::Pipeline(p) => check_pipeline(&p.inner),
        Sequence::BooleanList(b) => {
            check_sequence(&b.current)?;
            check_sequence(&b.next)
        }
    }
}

fn check_pipeline(inner: &PipelineInner) -> Result<(), String> {
    match inner {
        PipelineInner::Command(c) => check_command(c),
        PipelineInner::PipeSequence(ps) => {
            check_command(&ps.current)?;
            check_pipeline(&ps.next)
        }
    }
}

fn check_command(cmd: &parser::Command) -> Result<(), String> {
    if let Some(parser::Redirect { io_file: IoFile::Word(w), .. }) = &cmd.redirect {
        check_parts(w.parts())?;
    }
    let simple = match &cmd.inner {
        CommandInner::Simple(simple) => simple,
        CommandInner::Subshell(sub) => return check_list(sub),
    };
    let lowered = simple.args.first().and_then(plain_word) == Some(MULTI_REDIR_INTERNAL);
    if let Some(name) = simple.args.get(if lowered { 2 } else { 0 }).and_then(plain_word) {
        if UNSUPPORTED_KEYWORDS.contains(&name) {
            return Err(format!("shell parse error: `{name}` is not supported as a command; use `( ... )` for a group, `[ ... ]` or `test` for a condition, and `run_batch` (`cmds`) for several commands"));
        }
    }
    for ev in &simple.env_vars {
        check_parts(ev.value.parts())?;
    }
    simple.args.iter().try_for_each(|w| check_parts(w.parts()))
}

fn check_parts(parts: &[WordPart]) -> Result<(), String> {
    parts.iter().try_for_each(|part| match part {
        WordPart::Command(list) => check_list(list),
        WordPart::Quoted(inner) => check_parts(inner),
        WordPart::Brace(words) => words.iter().try_for_each(|w| check_parts(w.parts())),
        _ => Ok(()),
    })
}

fn plain_word(word: &parser::Word) -> Option<&str> {
    match word.parts().as_slice() {
        [WordPart::Text(text)] => Some(text),
        _ => None,
    }
}

fn mr_process_segment(seg: &str, table: &RewriteTable) -> Result<String, String> {
    let Some(redirs) = mr_scan_segment(seg) else {
        return Ok(seg.to_string());
    };
    let has_here = redirs
        .iter()
        .any(|r| r.raw_target.as_deref().is_some_and(|raw| here_marker(raw).is_some()));
    let parser_takes_it = match redirs.as_slice() {
        [] => true,
        [only] => {
            !has_here
                && !seg[only.start..].starts_with("0<")
                // `echo a>f`; `echo $((2))>f` must not become `echo 2>f`.
                && !seg[..only.start].ends_with(|c: char| !c.is_whitespace())
                && seg[only.end..].trim().is_empty()
        }
        redirs => redirs.len() > MAX_MULTI_REDIRECTS,
    };
    if parser_takes_it {
        return Ok(seg.to_string());
    }
    if let Some(err) = redirs.iter().find_map(|r| r.unsupported.clone()) {
        return Err(err);
    }
    let lead_ws = &seg[..seg.len() - seg.trim_start().len()];
    let mut code_len = seg.trim_end().len();
    if code_len < seg.len()
        && seg[..code_len].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
    {
        // `\ ` is part of the last word.
        code_len += mr_next_len(seg, code_len);
    }
    let (code_part, trail_ws) = seg.split_at(code_len);

    let mut body = String::with_capacity(code_part.len());
    let mut last = 0usize;
    for r in &redirs {
        body.push_str(&code_part[last..r.start]);
        body.push(' ');
        last = r.end;
    }
    body.push_str(&code_part[last..]);
    let (prefix_end, head_kind) = mr_prefix_walk(&body, redirs[0].start);
    if has_here
        && (matches!(head_kind, MrHeadKind::None)
            || matches!(body[prefix_end..].split_whitespace().next(), Some("{" | "}")))
    {
        return Err(
            "shell parse error: a heredoc or here-string needs one command or a `( ... )` group to read it".into(),
        );
    }
    match head_kind {
        MrHeadKind::None => Ok(seg.to_string()),
        MrHeadKind::Subshell => {
            let open = mr_skip_ws(&body, prefix_end);
            // The parser reports words after the group and redirects before it.
            if open >= redirs[0].start
                || mr_matching_paren(&body, open).is_none_or(|close| !body[close + 1..].trim().is_empty())
            {
                return Ok(seg.to_string());
            }
            // A `!` in front belongs to the whole pipeline.
            let mut wrapped = body[open..].trim_end().to_string();
            for r in redirs.iter().rev() {
                // The blank keeps `((` out: text in `${x:-$(...)}` comes through here twice.
                wrapped = format!("( {wrapped}) {}", r.canonical);
            }
            let mut out = String::with_capacity(seg.len() + 32);
            out.push_str(lead_ws);
            out.push_str(body[..open].trim_start());
            out.push_str(&wrapped);
            out.push_str(trail_ws);
            Ok(out)
        }
        MrHeadKind::Command => {
            let mut specs = Vec::with_capacity(redirs.len());
            for r in &redirs {
                let target = match &r.raw_target {
                    Some(raw) => Some(parse_redirect_target_word(raw)?),
                    None => None,
                };
                specs.push(MultiRedirSpec {
                    op: r.op.clone(),
                    target,
                });
            }
            let idx = table.push(RewriteEntry::MultiRedir(specs));
            let prefix = body[..prefix_end].trim_start();
            let rest = body[prefix_end..].trim_start();
            let mut out = String::with_capacity(seg.len() + 32);
            out.push_str(lead_ws);
            if !prefix.is_empty() {
                out.push_str(prefix);
                out.push(' ');
            }
            out.push_str(MULTI_REDIR_INTERNAL);
            out.push(' ');
            out.push_str(&idx.to_string());
            out.push(' ');
            out.push_str(rest);
            out.push_str(trail_ws);
            Ok(out)
        }
    }
}

fn mr_flush_segment(out: &mut String, seg: &mut String, table: &RewriteTable) -> Result<(), String> {
    if !seg.is_empty() {
        out.push_str(&mr_process_segment(seg, table)?);
        seg.clear();
    }
    Ok(())
}

pub(super) fn preprocess_multiple_redirects(
    cmd: &str,
    table: &RewriteTable,
) -> Result<String, String> {
    mr_transform_list(cmd, table)
}

fn mr_transform_list(input: &str, table: &RewriteTable) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 16);
    let mut seg = String::new();
    let mut i = 0usize;
    // The byte before `i`, or `None` after something quoted or an expansion.
    let mut prev = Some(b'\n');
    while i < bytes.len() {
        let b = bytes[i];
        let before = prev.replace(b);
        if b == b'\'' {
            prev = None;
            let e = mr_skip_sq(input, i);
            seg.push_str(&input[i..e]);
            i = e;
            continue;
        }
        if b == b'"' {
            prev = None;
            let (t, e) = mr_transform_dq(input, i, table)?;
            seg.push_str(&t);
            i = e;
            continue;
        }
        if let Some(e) = mr_try_transform_subst(input, i, false, &mut seg, table)? {
            prev = None;
            i = e;
            continue;
        }
        if b == b'(' {
            if let Some(close) = mr_matching_paren(input, i) {
                if bytes[i + 1] == b'(' && mr_matching_paren(input, i + 1) == Some(close - 1) {
                    return Err("shell parse error: `(( ... ))` is not supported; use `[ ... ]`, `x=$((...))` or `( ( ... ) )`".into());
                }
                seg.push('(');
                seg.push_str(&mr_transform_list(&input[i + 1..close], table)?);
                seg.push(')');
                i = close + 1;
                prev = Some(b')');
            } else {
                seg.push('(');
                i += 1;
            }
            continue;
        }
        if b == b';' || b == b'\n' {
            mr_flush_segment(&mut out, &mut seg, table)?;
            out.push_str(if b == b';' { LIST_END } else { "\n" });
            i += 1;
            continue;
        }
        if b == b'&' {
            if matches!(before, Some(b'>' | b'<')) || bytes.get(i + 1) == Some(&b'>') {
                seg.push('&');
                i += 1;
            } else if bytes.get(i + 1) == Some(&b'&') {
                mr_flush_segment(&mut out, &mut seg, table)?;
                out.push_str("&&");
                i += 2;
            } else {
                mr_flush_segment(&mut out, &mut seg, table)?;
                out.push('&');
                i += 1;
            }
            continue;
        }
        if b == b'|' && before != Some(b'>') {
            mr_flush_segment(&mut out, &mut seg, table)?;
            if bytes.get(i + 1) == Some(&b'|') {
                out.push_str("||");
                i += 2;
            } else if bytes.get(i + 1) == Some(&b'&') {
                out.push_str("|&");
                i += 2;
            } else {
                out.push('|');
                i += 1;
            }
            continue;
        }
        let ch_len = mr_next_len(input, i);
        seg.push_str(&input[i..i + ch_len]);
        i += ch_len;
    }
    mr_flush_segment(&mut out, &mut seg, table)?;
    Ok(out)
}

/// Linear, quote-aware pre-parse guard that rejects deeply nested subshells /
/// substitutions / braces or long `&&`/`||`/`|` chains before `preprocess_*`,
/// `deno_task_shell::parser::parse`, or `execute_sequence` can overflow a worker stack.
pub(super) fn validate_shell_complexity(cmd: &str) -> Result<(), String> {
    scan_shell_syntax(cmd, 0, 0, 0, false)
}

/// Reuse the quote-, comment- and arithmetic-aware scanner on what `lift_heredocs`
/// returns, `nest` levels deep, before any other rewrite can interpret a residual
/// heredoc body as shell.
pub(super) fn check_lifted(cmd: &str, nest: usize) -> Result<(), String> {
    scan_shell_syntax(cmd, nest, 0, 0, true)
}

fn scan_shell_syntax(
    cmd: &str,
    base_nest: usize,
    base_bool: usize,
    base_pipe: usize,
    reject_heredocs: bool,
) -> Result<(), String> {
    let check_limits = |nest: usize, bools: usize, pipes: usize| -> Result<(), String> {
        if nest > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: command nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        if bools + nest.saturating_mul(2) > MAX_SHELL_BOOL_CHAIN {
            return Err(format!(
                "shell parse error: boolean operator chain (&& / ||) exceeds maximum depth ({MAX_SHELL_BOOL_CHAIN})"
            ));
        }
        if pipes + nest.saturating_mul(2) > MAX_SHELL_PIPE_CHAIN {
            return Err(format!(
                "shell parse error: pipeline length (|) exceeds maximum depth ({MAX_SHELL_PIPE_CHAIN})"
            ));
        }
        Ok(())
    };

    check_limits(base_nest, base_bool, base_pipe)?;

    let bytes = cmd.as_bytes();
    let mut stack = vec![ShellScanFrame::new(ShellScanScope::Top)];
    let mut pending_heredocs: std::collections::VecDeque<HereDelimiter> =
        std::collections::VecDeque::new();
    let mut nest_depth = base_nest;
    let mut total_bool = base_bool;
    let mut total_pipe = base_pipe;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        let scope = stack.last().expect("shell scan stack non-empty").kind;

        // Backslash escape: skip escaped character in all non-single-quoted scopes.
        if b == b'\\' && i + 1 < bytes.len() {
            let next_len = cmd[i + 1..].chars().next().map_or(1, char::len_utf8);
            if scope != ShellScanScope::DoubleQuote {
                if let Some(f) = stack.last_mut() {
                    if !matches!(bytes[i + 1], b'\n' | b'\r') {
                        f.in_word = true;
                    }
                }
            }
            i += 1 + next_len;
            continue;
        }

        // Single-quoted literal (not active inside double quotes).
        if b == b'\'' && scope != ShellScanScope::DoubleQuote {
            if let Some(f) = stack.last_mut() {
                f.in_word = true;
            }
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }

        // Double quotes open or close a DoubleQuote scope.
        if b == b'"' {
            if scope == ShellScanScope::DoubleQuote {
                stack.pop();
            } else {
                if let Some(f) = stack.last_mut() {
                    f.in_word = true;
                }
                stack.push(ShellScanFrame::new(ShellScanScope::DoubleQuote));
            }
            i += 1;
            continue;
        }

        // Substitutions active in every non-single-quoted scope (including inside double quotes).
        if bytes[i..].starts_with(b"$((") {
            if let Some(f) = stack.last_mut() {
                f.in_word = true;
            }
            nest_depth += 1;
            check_limits(nest_depth, total_bool, total_pipe)?;
            stack.push(ShellScanFrame::new(ShellScanScope::Arith));
            i += 3;
            continue;
        }
        if bytes[i..].starts_with(b"$(") {
            if let Some(f) = stack.last_mut() {
                f.in_word = true;
            }
            nest_depth += 1;
            check_limits(nest_depth, total_bool, total_pipe)?;
            stack.push(ShellScanFrame::new(ShellScanScope::CmdSubst));
            i += 2;
            continue;
        }
        if bytes[i..].starts_with(b"${") {
            if let Some(f) = stack.last_mut() {
                f.in_word = true;
            }
            nest_depth += 1;
            check_limits(nest_depth, total_bool, total_pipe)?;
            stack.push(ShellScanFrame::new(ShellScanScope::Param));
            i += 2;
            continue;
        }
        if b == b'`' {
            if let Some(f) = stack.last_mut() {
                f.in_word = true;
            }
            let start = i + 1;
            if let Some(end) = find_backtick_close(bytes, i) {
                let inner = unescape_backtick_body(&cmd[start..end], scope == ShellScanScope::DoubleQuote);
                scan_shell_syntax(&inner, nest_depth + 1, total_bool, total_pipe, reject_heredocs)?;
                i = end + 1;
            } else {
                // Unclosed backtick — still validate inner depth so `deno_task_shell` isn't fed deep text.
                check_limits(nest_depth + 1, total_bool, total_pipe)?;
                i = bytes.len();
            }
            continue;
        }

        match scope {
            ShellScanScope::DoubleQuote => {
                i += 1;
            }
            ShellScanScope::Arith => {
                match b {
                    b'(' => {
                        if let Some(f) = stack.last_mut() {
                            f.arith_parens += 1;
                        }
                        i += 1;
                    }
                    b')' => {
                        let close_arith = stack
                            .last_mut()
                            .map(|f| {
                                if f.arith_parens > 0 {
                                    f.arith_parens -= 1;
                                    false
                                } else {
                                    bytes.get(i + 1) == Some(&b')')
                                }
                            })
                            .unwrap_or(false);
                        if close_arith {
                            if let Some(popped) = stack.pop() {
                                if popped.kind.counts_as_nest() {
                                    nest_depth = nest_depth.saturating_sub(1);
                                }
                            }
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    _ => i += 1,
                }
            }
            ShellScanScope::Param => {
                if b == b'}' {
                    if let Some(popped) = stack.pop() {
                        if popped.kind.counts_as_nest() {
                            nest_depth = nest_depth.saturating_sub(1);
                        }
                    }
                }
                i += 1;
            }
            ShellScanScope::Top
            | ShellScanScope::Subshell
            | ShellScanScope::CmdSubst
            | ShellScanScope::BraceGroup
            | ShellScanScope::BraceWord => {
                match b {
                    b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                        return Err("shell parse error: ANSI-C quoting ($'...') is unsupported; use printf for escapes".into());
                    }
                    b' ' | b'\t' | b'\r' => {
                        // Word-embedded `{` cannot span whitespace; command-group `{ ...; }` stays open.
                        while stack.last().is_some_and(|f| f.kind == ShellScanScope::BraceWord) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        }
                        if let Some(f) = stack.last_mut() {
                            if f.in_word {
                                f.at_cmd_start = false;
                            }
                            f.in_word = false;
                        }
                        i += 1;
                    }
                    b'#' if !stack.last().is_some_and(|f| f.in_word) => {
                        while i < bytes.len() && bytes[i] != b'\n' {
                            i += 1;
                        }
                    }
                    b';' | b'\n' => {
                        while stack.last().is_some_and(|f| f.kind == ShellScanScope::BraceWord) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        }
                        if let Some(f) = stack.last_mut() {
                            total_bool = total_bool.saturating_sub(f.bool_chain);
                            total_pipe = total_pipe.saturating_sub(f.pipe_chain);
                            f.bool_chain = 0;
                            f.pipe_chain = 0;
                            f.in_word = false;
                            f.at_cmd_start = true;
                        }
                        i += 1;
                        if b == b'\n' && !pending_heredocs.is_empty() {
                            let in_substitution = stack.iter().any(|f| f.kind == ShellScanScope::CmdSubst);
                            while let Some(delim) = pending_heredocs.pop_front() {
                                // Text, not syntax. `lift_heredocs` checks the
                                // commands inside an unquoted body.
                                i = read_here_body(cmd, i, &delim, in_substitution)?.1;
                            }
                        }
                    }
                    b'&' => {
                        while stack.last().is_some_and(|f| f.kind == ShellScanScope::BraceWord) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        }
                        if bytes.get(i + 1) == Some(&b'&') {
                            if let Some(f) = stack.last_mut() {
                                f.bool_chain += 1;
                                total_bool += 1;
                                total_pipe = total_pipe.saturating_sub(f.pipe_chain);
                                f.pipe_chain = 0;
                                f.in_word = false;
                                f.at_cmd_start = true;
                            }
                            check_limits(nest_depth, total_bool, total_pipe)?;
                            i += 2;
                        } else if bytes.get(i + 1) == Some(&b'>') {
                            if let Some(f) = stack.last_mut() {
                                f.in_word = false;
                            }
                            i += 2;
                        } else {
                            // Async `&` item separator resets chains in the current SequentialList.
                            if let Some(f) = stack.last_mut() {
                                total_bool = total_bool.saturating_sub(f.bool_chain);
                                total_pipe = total_pipe.saturating_sub(f.pipe_chain);
                                f.bool_chain = 0;
                                f.pipe_chain = 0;
                                f.in_word = false;
                                f.at_cmd_start = true;
                            }
                            i += 1;
                        }
                    }
                    b'|' => {
                        while stack.last().is_some_and(|f| f.kind == ShellScanScope::BraceWord) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        }
                        if bytes.get(i + 1) == Some(&b'|') {
                            if let Some(f) = stack.last_mut() {
                                f.bool_chain += 1;
                                total_bool += 1;
                                total_pipe = total_pipe.saturating_sub(f.pipe_chain);
                                f.pipe_chain = 0;
                                f.in_word = false;
                                f.at_cmd_start = true;
                            }
                            check_limits(nest_depth, total_bool, total_pipe)?;
                            i += 2;
                        } else {
                            if let Some(f) = stack.last_mut() {
                                f.pipe_chain += 1;
                                total_pipe += 1;
                                f.in_word = false;
                                f.at_cmd_start = true;
                            }
                            check_limits(nest_depth, total_bool, total_pipe)?;
                            i += if bytes.get(i + 1) == Some(&b'&') { 2 } else { 1 };
                        }
                    }
                    b'>' | b'<' => {
                        while stack.last().is_some_and(|f| f.kind == ShellScanScope::BraceWord) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        }
                        if let Some(f) = stack.last_mut() {
                            f.in_word = false;
                        }
                        let two = bytes.get(i..i + 2);
                        if two == Some(b"<<") && bytes.get(i + 2) != Some(&b'<') {
                            if reject_heredocs {
                                return Err(
                                    "shell parse error: unsupported heredoc (<<) inside an arithmetic expansion".into(),
                                );
                            }
                            let delim = parse_here_delimiter(cmd, i)?;
                            i = delim.end;
                            pending_heredocs.push_back(delim);
                        } else if matches!(
                            two,
                            Some(b">>" | b">|" | b">&" | b"<<" | b"<&")
                        ) {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    b'(' => {
                        nest_depth += 1;
                        check_limits(nest_depth, total_bool, total_pipe)?;
                        stack.push(ShellScanFrame::new(ShellScanScope::Subshell));
                        i += 1;
                    }
                    b')' => {
                        if let Some(pos) = stack.iter().rposition(|f| {
                            matches!(f.kind, ShellScanScope::Subshell | ShellScanScope::CmdSubst)
                        }) {
                            while stack.len() > pos {
                                if let Some(popped) = stack.pop() {
                                    if popped.kind.counts_as_nest() {
                                        nest_depth = nest_depth.saturating_sub(1);
                                    }
                                    total_bool = total_bool.saturating_sub(popped.bool_chain);
                                    total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                                }
                            }
                        }
                        i += 1;
                    }
                    b'{' => {
                        let is_cmd_group = stack
                            .last()
                            .is_some_and(|f| !f.in_word && f.at_cmd_start)
                            && matches!(
                                bytes.get(i + 1),
                                Some(b' ' | b'\t' | b'\r' | b'\n' | b';')
                            );
                        if !is_cmd_group {
                            if let Some(f) = stack.last_mut() {
                                f.in_word = true;
                            }
                        }
                        nest_depth += 1;
                        check_limits(nest_depth, total_bool, total_pipe)?;
                        stack.push(ShellScanFrame::new(if is_cmd_group {
                            ShellScanScope::BraceGroup
                        } else {
                            ShellScanScope::BraceWord
                        }));
                        i += 1;
                    }
                    b'}' => {
                        if stack.last().is_some_and(|f| {
                            matches!(f.kind, ShellScanScope::BraceGroup | ShellScanScope::BraceWord)
                        }) {
                            if let Some(popped) = stack.pop() {
                                nest_depth = nest_depth.saturating_sub(1);
                                total_bool = total_bool.saturating_sub(popped.bool_chain);
                                total_pipe = total_pipe.saturating_sub(popped.pipe_chain);
                            }
                        } else if let Some(f) = stack.last_mut() {
                            f.in_word = true;
                        }
                        i += 1;
                    }
                    _ => {
                        if let Some(f) = stack.last_mut() {
                            f.in_word = true;
                        }
                        i += 1;
                    }
                }
            }
        }
    }

    Ok(())
}

fn is_option_value_equals(bytes: &[u8], i: usize) -> bool {
    // Accept both `--opt=/v/...`, `--opt="/v/..."`, `--opt='/v/...'`, and `"--opt=/v/..."`.
    let mut eq_end = i;
    if eq_end > 0 && matches!(bytes[eq_end - 1], b'"' | b'\'') {
        eq_end -= 1;
    }
    if eq_end == 0 || bytes[eq_end - 1] != b'=' {
        return false;
    }
    let mut j = eq_end - 1;
    while j > 0 && !is_shell_op_byte(bytes[j - 1]) {
        j -= 1;
    }
    if matches!(bytes.get(j), Some(b'"' | b'\'')) {
        j += 1;
    }
    bytes.get(j) == Some(&b'-')
}

fn msys_drive_exists(letter: u8) -> bool {
    let idx = letter.to_ascii_uppercase().wrapping_sub(b'A');
    if idx >= 26 {
        return false;
    }
    #[cfg(windows)]
    {
        // SAFETY: GetLogicalDrives takes no parameters and returns a bitmask of available drives.
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        mask == 0 || (mask & (1u32 << idx)) != 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

pub(super) fn find_cmd_subst_close(cmd: &str, start_paren: usize) -> Option<usize> {
    find_cmd_subst_close_depth(cmd, start_paren, 0)
}

fn find_cmd_subst_close_depth(cmd: &str, start_paren: usize, rec_depth: usize) -> Option<usize> {
    if rec_depth > MAX_SHELL_NEST_DEPTH {
        return None;
    }
    // `start_paren` points at `(` of `$(`
    let bytes = cmd.as_bytes();
    let mut i = start_paren + 1;
    let mut depth = 1usize;
    let mut in_sq = false;
    let mut in_dq = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
        } else if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if b == b'"' {
                in_dq = false;
                i += 1;
            } else if bytes[i..].starts_with(b"$((") {
                i = find_arith_close_depth(cmd, i, rec_depth + 1)?;
            } else if bytes[i..].starts_with(b"$(") {
                i = find_cmd_subst_close_depth(cmd, i + 1, rec_depth + 1)?;
            } else {
                i += 1;
            }
        } else if b == b'\'' {
            in_sq = true;
            i += 1;
        } else if b == b'"' {
            in_dq = true;
            i += 1;
        } else if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else if bytes[i..].starts_with(b"$((") {
            i = find_arith_close_depth(cmd, i, rec_depth + 1)?;
        } else if bytes[i..].starts_with(b"$(") {
            i = find_cmd_subst_close_depth(cmd, i + 1, rec_depth + 1)?;
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

pub(super) fn find_arith_close(cmd: &str, start: usize) -> Option<usize> {
    find_arith_close_depth(cmd, start, 0)
}

fn find_arith_close_depth(cmd: &str, start: usize, rec_depth: usize) -> Option<usize> {
    if rec_depth > MAX_SHELL_NEST_DEPTH {
        return None;
    }
    // `start` points at `$` of `$((`
    let bytes = cmd.as_bytes();
    if !bytes.get(start..)?.starts_with(b"$((") {
        return None;
    }
    let mut i = start + 3;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"$((") {
            i = find_arith_close_depth(cmd, i, rec_depth + 1)?;
            continue;
        }
        if bytes[i..].starts_with(b"$(") {
            i = find_cmd_subst_close_depth(cmd, i + 1, rec_depth + 1)?;
            continue;
        }
        match bytes[i] {
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                if paren_depth > 0 {
                    paren_depth -= 1;
                    i += 1;
                } else if bytes.get(i + 1) == Some(&b')') {
                    return Some(i + 2);
                } else {
                    return None;
                }
            }
            b'\'' => {
                // Skip quoted literal so any quote inside doesn't confuse parens (parser will reject quotes later)
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArithTok {
    Num(u64),
    Ident(String),
    SubstPlaceholder,
    LParen,
    RParen,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Power,
    Bang,
    Tilde,
    Shl,
    Shr,
    Lt,
    Le,
    Gt,
    Ge,
    EqEq,
    NotEq,
    BitAnd,
    BitXor,
    BitOr,
    LogAnd,
    LogOr,
    Question,
    Colon,
}

fn parse_unsigned_int_literal(s: &str) -> Result<u64, String> {
    let map_err = |e: std::num::ParseIntError| {
        if *e.kind() == std::num::IntErrorKind::PosOverflow {
            format!("integer overflow `{s}`")
        } else {
            format!("invalid integer literal `{s}`")
        }
    };
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if hex.is_empty() {
            return Err(format!("invalid integer literal `{s}`"));
        }
        u64::from_str_radix(hex, 16).map_err(map_err)
    } else if s.len() > 1 && s.starts_with('0') && s.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        u64::from_str_radix(&s[1..], 8).map_err(map_err)
    } else {
        s.parse::<u64>().map_err(map_err)
    }
}

fn parse_int_literal(s: &str) -> Result<i64, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r.trim_start())
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r.trim_start())
    } else {
        (false, trimmed)
    };
    let mag = parse_unsigned_int_literal(rest)?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Ok(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Ok(-(mag as i64))
        } else {
            Err(format!("integer overflow `{s}`"))
        }
    } else {
        i64::try_from(mag).map_err(|_| format!("integer overflow `{s}`"))
    }
}

fn tokenize_arith(expr: &str, allow_subst_placeholders: bool) -> Result<Vec<ArithTok>, String> {
    let bytes = expr.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if allow_subst_placeholders && b == b'$' {
            if bytes[i..].starts_with(b"$(") {
                let end = find_cmd_subst_close(expr, i + 1)
                    .ok_or_else(|| "unclosed command substitution inside $(( ))".to_string())?;
                toks.push(ArithTok::SubstPlaceholder);
                i = end;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'{') {
                let mut k = i + 2;
                while k < bytes.len() && bytes[k] != b'}' {
                    k += 1;
                }
                if k >= bytes.len() {
                    return Err("unclosed `${...}` inside $(( ))".to_string());
                }
                toks.push(ArithTok::SubstPlaceholder);
                i = k + 1;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'?') {
                toks.push(ArithTok::SubstPlaceholder);
                i += 2;
                continue;
            }
            if bytes.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
                let mut k = i + 2;
                while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                    k += 1;
                }
                toks.push(ArithTok::SubstPlaceholder);
                i = k;
                continue;
            }
            return Err("unexpected `$` in arithmetic expression".to_string());
        }
        if allow_subst_placeholders && b == b'`' {
            let mut k = i + 1;
            while k < bytes.len() && bytes[k] != b'`' {
                if bytes[k] == b'\\' && k + 1 < bytes.len() {
                    k += 2;
                } else {
                    k += 1;
                }
            }
            if k >= bytes.len() {
                return Err("unclosed backtick inside $(( ))".to_string());
            }
            toks.push(ArithTok::SubstPlaceholder);
            i = k + 1;
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let mag = parse_unsigned_int_literal(&expr[start..i])?;
            toks.push(ArithTok::Num(mag));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            toks.push(ArithTok::Ident(expr[start..i].to_string()));
            continue;
        }
        let two = bytes.get(i..i + 2);
        match two {
            Some(b"**") => { toks.push(ArithTok::Power); i += 2; continue; }
            Some(b"<<") => { toks.push(ArithTok::Shl); i += 2; continue; }
            Some(b">>") => { toks.push(ArithTok::Shr); i += 2; continue; }
            Some(b"<=") => { toks.push(ArithTok::Le); i += 2; continue; }
            Some(b">=") => { toks.push(ArithTok::Ge); i += 2; continue; }
            Some(b"==") => { toks.push(ArithTok::EqEq); i += 2; continue; }
            Some(b"!=") => { toks.push(ArithTok::NotEq); i += 2; continue; }
            Some(b"&&") => { toks.push(ArithTok::LogAnd); i += 2; continue; }
            Some(b"||") => { toks.push(ArithTok::LogOr); i += 2; continue; }
            _ => {}
        }
        let tok = match b {
            b'(' => ArithTok::LParen,
            b')' => ArithTok::RParen,
            b'+' => ArithTok::Plus,
            b'-' => ArithTok::Minus,
            b'*' => ArithTok::Star,
            b'/' => ArithTok::Slash,
            b'%' => ArithTok::Percent,
            b'!' => ArithTok::Bang,
            b'~' => ArithTok::Tilde,
            b'<' => ArithTok::Lt,
            b'>' => ArithTok::Gt,
            b'&' => ArithTok::BitAnd,
            b'^' => ArithTok::BitXor,
            b'|' => ArithTok::BitOr,
            b'?' => ArithTok::Question,
            b':' => ArithTok::Colon,
            _ => {
                let ch = expr[i..].chars().next().unwrap();
                return Err(format!("unexpected character `{ch}` in arithmetic expression"));
            }
        };
        toks.push(tok);
        i += 1;
    }
    Ok(toks)
}

struct ArithParser<'a> {
    toks: &'a [ArithTok],
    pos: usize,
    depth: usize,
    syntax_only: bool,
    lookup_var: &'a dyn Fn(&str) -> Option<String>,
}

impl<'a> ArithParser<'a> {
    fn peek(&self) -> Option<&ArithTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<&ArithTok> {
        let t = self.toks.get(self.pos);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_ARITH_DEPTH {
            Err("arithmetic expression nesting limit exceeded".to_string())
        } else {
            Ok(())
        }
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_expr(&mut self) -> Result<i64, String> {
        self.parse_ternary()
    }

    fn parse_ternary(&mut self) -> Result<i64, String> {
        self.enter()?;
        let res = (|| {
            let cond = self.parse_log_or()?;
            if matches!(self.peek(), Some(ArithTok::Question)) {
                self.next();
                let saved_syntax = self.syntax_only;
                if cond == 0 {
                    self.syntax_only = true;
                }
                let t_val = self.parse_expr();
                self.syntax_only = saved_syntax;
                let t_val = t_val?;
                if !matches!(self.next(), Some(ArithTok::Colon)) {
                    return Err("expected `:` in ternary arithmetic expression".to_string());
                }
                if cond != 0 {
                    self.syntax_only = true;
                }
                let f_val = self.parse_ternary();
                self.syntax_only = saved_syntax;
                let f_val = f_val?;
                Ok(if cond != 0 { t_val } else { f_val })
            } else {
                Ok(cond)
            }
        })();
        self.leave();
        res
    }

    fn parse_log_or(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_log_and()?;
        while matches!(self.peek(), Some(ArithTok::LogOr)) {
            self.next();
            let saved_syntax = self.syntax_only;
            if lhs != 0 {
                self.syntax_only = true;
            }
            let rhs = self.parse_log_and();
            self.syntax_only = saved_syntax;
            let rhs = rhs?;
            lhs = i64::from(lhs != 0 || rhs != 0);
        }
        Ok(lhs)
    }

    fn parse_log_and(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_bit_or()?;
        while matches!(self.peek(), Some(ArithTok::LogAnd)) {
            self.next();
            let saved_syntax = self.syntax_only;
            if lhs == 0 {
                self.syntax_only = true;
            }
            let rhs = self.parse_bit_or();
            self.syntax_only = saved_syntax;
            let rhs = rhs?;
            lhs = i64::from(lhs != 0 && rhs != 0);
        }
        Ok(lhs)
    }

    fn parse_bit_or(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_bit_xor()?;
        while matches!(self.peek(), Some(ArithTok::BitOr)) {
            self.next();
            let rhs = self.parse_bit_xor()?;
            lhs |= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_xor(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_bit_and()?;
        while matches!(self.peek(), Some(ArithTok::BitXor)) {
            self.next();
            let rhs = self.parse_bit_and()?;
            lhs ^= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_and(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_eq()?;
        while matches!(self.peek(), Some(ArithTok::BitAnd)) {
            self.next();
            let rhs = self.parse_eq()?;
            lhs &= rhs;
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_rel()?;
        while let Some(op @ (ArithTok::EqEq | ArithTok::NotEq)) = self.peek().cloned() {
            self.next();
            let rhs = self.parse_rel()?;
            lhs = i64::from(match op {
                ArithTok::EqEq => lhs == rhs,
                ArithTok::NotEq => lhs != rhs,
                _ => unreachable!(),
            });
        }
        Ok(lhs)
    }

    fn parse_rel(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_shift()?;
        while let Some(op @ (ArithTok::Lt | ArithTok::Le | ArithTok::Gt | ArithTok::Ge)) =
            self.peek().cloned()
        {
            self.next();
            let rhs = self.parse_shift()?;
            lhs = i64::from(match op {
                ArithTok::Lt => lhs < rhs,
                ArithTok::Le => lhs <= rhs,
                ArithTok::Gt => lhs > rhs,
                ArithTok::Ge => lhs >= rhs,
                _ => unreachable!(),
            });
        }
        Ok(lhs)
    }

    fn parse_shift(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_add()?;
        while let Some(op @ (ArithTok::Shl | ArithTok::Shr)) = self.peek().cloned() {
            self.next();
            let rhs = self.parse_add()?;
            let shift = (rhs as u32) & 63;
            lhs = match op {
                ArithTok::Shl => lhs.wrapping_shl(shift),
                ArithTok::Shr => lhs.wrapping_shr(shift),
                _ => unreachable!(),
            };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_mul()?;
        while let Some(op @ (ArithTok::Plus | ArithTok::Minus)) = self.peek().cloned() {
            self.next();
            let rhs = self.parse_mul()?;
            lhs = match op {
                ArithTok::Plus => lhs.wrapping_add(rhs),
                ArithTok::Minus => lhs.wrapping_sub(rhs),
                _ => unreachable!(),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<i64, String> {
        let mut lhs = self.parse_pow()?;
        while let Some(op @ (ArithTok::Star | ArithTok::Slash | ArithTok::Percent)) =
            self.peek().cloned()
        {
            self.next();
            let rhs = self.parse_pow()?;
            if self.syntax_only {
                lhs = 1;
            } else {
                lhs = match op {
                    ArithTok::Star => lhs.wrapping_mul(rhs),
                    ArithTok::Slash => {
                        if rhs == 0 {
                            return Err("arithmetic division by zero".to_string());
                        }
                        lhs.checked_div(rhs)
                            .ok_or_else(|| "integer overflow in division".to_string())?
                    }
                    ArithTok::Percent => {
                        if rhs == 0 {
                            return Err("arithmetic division by zero".to_string());
                        }
                        lhs.checked_rem(rhs)
                            .ok_or_else(|| "integer overflow in remainder".to_string())?
                    }
                    _ => unreachable!(),
                };
            }
        }
        Ok(lhs)
    }

    fn parse_pow(&mut self) -> Result<i64, String> {
        self.enter()?;
        let res = (|| {
            let base = self.parse_unary()?;
            if matches!(self.peek(), Some(ArithTok::Power)) {
                self.next();
                let exp = self.parse_pow()?;
                if self.syntax_only {
                    Ok(1)
                } else if exp < 0 {
                    Err("negative exponent in integer arithmetic".to_string())
                } else {
                    Ok(base.wrapping_pow(exp as u32))
                }
            } else {
                Ok(base)
            }
        })();
        self.leave();
        res
    }

    fn parse_unary(&mut self) -> Result<i64, String> {
        self.enter()?;
        let res = match self.peek().cloned() {
            Some(ArithTok::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(ArithTok::Minus) => {
                self.next();
                if matches!(self.peek(), Some(ArithTok::Num(mag)) if *mag == (i64::MAX as u64) + 1) {
                    self.next();
                    Ok(i64::MIN)
                } else if matches!(
                    self.toks.get(self.pos..self.pos + 3),
                    Some([ArithTok::LParen, ArithTok::Num(mag), ArithTok::RParen])
                        if *mag == (i64::MAX as u64) + 1
                ) {
                    self.pos += 3;
                    Ok(i64::MIN)
                } else {
                    self.parse_unary()?
                        .checked_neg()
                        .ok_or_else(|| "integer overflow in unary negation".to_string())
                }
            }
            Some(ArithTok::Bang) => {
                self.next();
                Ok(i64::from(self.parse_unary()? == 0))
            }
            Some(ArithTok::Tilde) => {
                self.next();
                Ok(!self.parse_unary()?)
            }
            _ => self.parse_primary(),
        };
        self.leave();
        res
    }

    fn parse_primary(&mut self) -> Result<i64, String> {
        match self.next().cloned() {
            Some(ArithTok::Num(mag)) => {
                i64::try_from(mag).map_err(|_| format!("integer overflow `{mag}`"))
            }
            Some(ArithTok::SubstPlaceholder) => {
                if self.syntax_only {
                    Ok(1)
                } else {
                    Err("unexpected unexpanded substitution".to_string())
                }
            }
            Some(ArithTok::Ident(name)) => {
                if self.syntax_only {
                    Ok(1)
                } else {
                    match (self.lookup_var)(&name) {
                        Some(raw) => parse_int_literal(&raw),
                        None => Ok(0),
                    }
                }
            }
            Some(ArithTok::LParen) => {
                let val = self.parse_expr()?;
                if !matches!(self.next(), Some(ArithTok::RParen)) {
                    return Err("expected `)` in arithmetic expression".to_string());
                }
                Ok(val)
            }
            Some(other) => Err(format!("unexpected token `{other:?}` in arithmetic expression")),
            None => Err("unexpected end of arithmetic expression".to_string()),
        }
    }
}

pub(super) fn eval_arith_expr(
    expr: &str,
    lookup_var: &dyn Fn(&str) -> Option<String>,
) -> Result<i64, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("empty arithmetic expression".to_string());
    }
    let toks = tokenize_arith(trimmed, false)?;
    let mut parser = ArithParser {
        toks: &toks,
        pos: 0,
        depth: 0,
        syntax_only: false,
        lookup_var,
    };
    let val = parser.parse_expr()?;
    if parser.pos != toks.len() {
        return Err("unexpected trailing tokens in arithmetic expression".to_string());
    }
    Ok(val)
}

fn validate_arith_syntax(expr: &str) -> Result<bool, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("empty arithmetic expression".to_string());
    }
    let toks = tokenize_arith(trimmed, true)?;
    let has_dynamic = toks
        .iter()
        .any(|t| matches!(t, ArithTok::Ident(_) | ArithTok::SubstPlaceholder));
    if !has_dynamic {
        let mut parser = ArithParser {
            toks: &toks,
            pos: 0,
            depth: 0,
            syntax_only: false,
            lookup_var: &|_| None,
        };
        let _ = parser.parse_expr()?;
        if parser.pos != toks.len() {
            return Err("unexpected trailing tokens in arithmetic expression".to_string());
        }
        return Ok(false);
    }
    let mut parser = ArithParser {
        toks: &toks,
        pos: 0,
        depth: 0,
        syntax_only: true,
        lookup_var: &|_| None,
    };
    let _ = parser.parse_expr()?;
    if parser.pos != toks.len() {
        return Err("unexpected trailing tokens in arithmetic expression".to_string());
    }
    Ok(true)
}

/// Validates and expands/rewrites POSIX `$(( ... ))` arithmetic expressions before `deno_task_shell::parser::parse`.
pub(super) fn preprocess_arithmetic(cmd: &str) -> Result<Cow<'_, str>, String> {
    if !cmd.contains("$((") {
        return Ok(Cow::Borrowed(cmd));
    }
    preprocess_arithmetic_depth(cmd, 0).map(Cow::Owned)
}

fn preprocess_arithmetic_depth(cmd: &str, depth: usize) -> Result<String, String> {
    if depth > MAX_SHELL_NEST_DEPTH {
        return Err(format!(
            "shell parse error: arithmetic expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
        ));
    }
    if !cmd.contains("$((") {
        return Ok(cmd.to_string());
    }
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len() + 16);
    let mut i = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            let ch = cmd[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            if ch == '\'' {
                in_sq = false;
            }
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = true;
            out.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let next_ch = cmd[i + 1..].chars().next().unwrap();
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if in_dq && bytes[i..].starts_with(b"$(") && !bytes[i..].starts_with(b"$((") {
            if let Some(end) = find_cmd_subst_close_depth(cmd, i + 1, depth) {
                out.push_str("$(");
                out.push_str(&preprocess_arithmetic_depth(&cmd[i + 2..end - 1], depth + 1)?);
                out.push(')');
                i = end;
                continue;
            }
        }
        if bytes[i..].starts_with(b"$((") {
            if depth >= MAX_SHELL_NEST_DEPTH {
                return Err(format!(
                    "shell parse error: arithmetic expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
                ));
            }
            let end = find_arith_close_depth(cmd, i, depth).ok_or_else(|| {
                "shell parse error: unclosed arithmetic expansion `$(()`".to_string()
            })?;
            let raw_inner = &cmd[i + 3..end - 2];
            let inner = preprocess_arithmetic_depth(raw_inner, depth + 1)?;
            let is_dynamic = validate_arith_syntax(&inner)
                .map_err(|e| format!("shell parse error: {e} in `$(({raw_inner}))`"))?;
            if !is_dynamic {
                let val = eval_arith_expr(&inner, &|_| None)
                    .map_err(|e| format!("shell parse error: {e} in `$(({raw_inner}))`"))?;
                out.push_str(&val.to_string());
            } else if !inner.contains('$') && !inner.contains('`') {
                out.push_str(&format!("$({ARITH_EXEC_INTERNAL} '{inner}')"));
            } else {
                out.push_str(&format!("$({ARITH_EXEC_INTERNAL} \"{inner}\")"));
            }
            i = end;
            continue;
        }

        let ch = cmd[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParamOp<'a> {
    Value,
    Len,
    Default { colon: bool, word: &'a str },
    Assign { colon: bool, word: &'a str },
    Alternate { colon: bool, word: &'a str },
    Error { colon: bool, word: &'a str },
    StripPrefix { longest: bool, pat: &'a str },
    StripSuffix { longest: bool, pat: &'a str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParamSpec<'a> {
    pub var: &'a str,
    pub op: ParamOp<'a>,
}

fn is_valid_param_var_name(name: &str) -> bool {
    if name == "?" {
        return true;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(super) fn parse_param_spec(body: &str) -> Result<ParamSpec<'_>, String> {
    if body.is_empty() {
        return Err("shell parse error: empty parameter expansion `${}`".to_string());
    }
    if let Some(rest) = body.strip_prefix('#') {
        if is_valid_param_var_name(rest) {
            return Ok(ParamSpec {
                var: rest,
                op: ParamOp::Len,
            });
        }
        return Err(format!(
            "shell parse error: unsupported parameter expansion `${{{body}}}`"
        ));
    }
    let var_len = if body.starts_with('?') {
        1
    } else {
        let bytes = body.as_bytes();
        if !bytes[0].is_ascii_alphabetic() && bytes[0] != b'_' {
            if bytes[0].is_ascii_digit() {
                return Err(format!(
                    "shell parse error: unsupported parameter expansion `${{{body}}}` (positional parameters and shell functions are not supported; use named variables, `run_batch`, or fall back to the native shell)"
                ));
            }
            return Err(format!(
                "shell parse error: unsupported parameter expansion `${{{body}}}`"
            ));
        }
        let mut k = 1usize;
        while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
            k += 1;
        }
        k
    };
    let var = &body[..var_len];
    let tail = &body[var_len..];
    if tail.is_empty() {
        return Ok(ParamSpec {
            var,
            op: ParamOp::Value,
        });
    }
    let op = if let Some(rest) = tail.strip_prefix(':') {
        if let Some(word) = rest.strip_prefix('-') {
            ParamOp::Default { colon: true, word }
        } else if let Some(word) = rest.strip_prefix('=') {
            ParamOp::Assign { colon: true, word }
        } else if let Some(word) = rest.strip_prefix('+') {
            ParamOp::Alternate { colon: true, word }
        } else if let Some(word) = rest.strip_prefix('?') {
            ParamOp::Error { colon: true, word }
        } else {
            return Err(format!(
                "shell parse error: unsupported parameter expansion `${{{body}}}`"
            ));
        }
    } else if let Some(word) = tail.strip_prefix('-') {
        ParamOp::Default { colon: false, word }
    } else if let Some(word) = tail.strip_prefix('=') {
        ParamOp::Assign { colon: false, word }
    } else if let Some(word) = tail.strip_prefix('+') {
        ParamOp::Alternate { colon: false, word }
    } else if let Some(word) = tail.strip_prefix('?') {
        ParamOp::Error { colon: false, word }
    } else if let Some(pat) = tail.strip_prefix("##") {
        ParamOp::StripPrefix { longest: true, pat }
    } else if let Some(pat) = tail.strip_prefix('#') {
        ParamOp::StripPrefix {
            longest: false,
            pat,
        }
    } else if let Some(pat) = tail.strip_prefix("%%") {
        ParamOp::StripSuffix { longest: true, pat }
    } else if let Some(pat) = tail.strip_prefix('%') {
        ParamOp::StripSuffix {
            longest: false,
            pat,
        }
    } else {
        return Err(format!(
            "shell parse error: unsupported parameter expansion `${{{body}}}`"
        ));
    };
    Ok(ParamSpec { var, op })
}

pub(super) fn find_param_close(cmd: &str, dollar_pos: usize, outer_dq: bool) -> Option<usize> {
    find_param_close_depth(cmd, dollar_pos, outer_dq, 0)
}

fn find_param_close_depth(
    cmd: &str,
    dollar_pos: usize,
    outer_dq: bool,
    depth: usize,
) -> Option<usize> {
    if depth > MAX_SHELL_NEST_DEPTH {
        return None;
    }
    let bytes = cmd.as_bytes();
    let mut i = dollar_pos + 2;
    let mut in_sq = false;
    let mut in_dq = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            let ch = cmd[i..].chars().next()?;
            i += ch.len_utf8();
            if ch == '\'' {
                in_sq = false;
            }
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let next_ch = cmd[i + 1..].chars().next()?;
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if b == b'\'' && !outer_dq && !in_dq {
            in_sq = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            i += 1;
            continue;
        }
        if b == b'`' {
            let mut j = i + 1;
            let mut was_escape = false;
            let mut closed = None;
            while j < bytes.len() {
                let c = bytes[j];
                if c == b'`' && !was_escape {
                    closed = Some(j);
                    break;
                }
                was_escape = !was_escape && c == b'\\';
                j += 1;
            }
            i = closed? + 1;
            continue;
        }
        if bytes[i..].starts_with(b"$((") {
            i = find_arith_close(cmd, i)?;
            continue;
        }
        if bytes[i..].starts_with(b"$(") {
            i = find_cmd_subst_close(cmd, i + 1)?;
            continue;
        }
        if bytes[i..].starts_with(b"${") {
            i = find_param_close_depth(cmd, i, outer_dq || in_dq, depth + 1)?;
            continue;
        }
        if b == b'}' && !in_dq {
            return Some(i + 1);
        }
        let ch = cmd[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

pub(super) fn encode_hex(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

pub(super) fn decode_hex(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("invalid parameter encoding".to_string());
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut raw = Vec::with_capacity(bytes.len() / 2);
    for &[b0, b1] in bytes.as_chunks::<2>().0 {
        let hi = hex_val(b0).ok_or_else(|| "invalid parameter hex".to_string())?;
        let lo = hex_val(b1).ok_or_else(|| "invalid parameter hex".to_string())?;
        raw.push((hi << 4) | lo);
    }
    String::from_utf8(raw).map_err(|_| "non-utf8 parameter spec".to_string())
}

pub(super) fn decode_param_payload(raw: &str) -> Result<(bool, String), String> {
    if let Some(hex) = raw.strip_prefix('q') {
        Ok((true, decode_hex(hex)?))
    } else {
        Ok((false, decode_hex(raw)?))
    }
}

/// Validates and rewrites POSIX `${...}` parameter expansions before `$(( ))` and `parser::parse`.
pub(super) fn preprocess_param_expansions(cmd: &str) -> Result<Cow<'_, str>, String> {
    if !cmd.contains("${") {
        return Ok(Cow::Borrowed(cmd));
    }
    preprocess_param_expansions_depth(cmd, 0).map(Cow::Owned)
}

fn preprocess_param_expansions_depth(cmd: &str, depth: usize) -> Result<String, String> {
    if depth > MAX_SHELL_NEST_DEPTH {
        return Err(format!(
            "shell parse error: parameter expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
        ));
    }
    if !cmd.contains("${") {
        return Ok(cmd.to_string());
    }
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len() + 32);
    let mut i = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            let ch = cmd[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            if ch == '\'' {
                in_sq = false;
            }
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = true;
            out.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let next_ch = cmd[i + 1..].chars().next().unwrap();
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if in_dq && bytes[i..].starts_with(b"$(") && !bytes[i..].starts_with(b"$((") {
            if let Some(end) = find_cmd_subst_close_depth(cmd, i + 1, depth) {
                out.push_str("$(");
                out.push_str(&preprocess_param_expansions_depth(&cmd[i + 2..end - 1], depth + 1)?);
                out.push(')');
                i = end;
                continue;
            }
        }
        if bytes[i..].starts_with(b"${") {
            let close = find_param_close(cmd, i, in_dq)
                .ok_or_else(|| "shell parse error: unclosed parameter expansion `${`".to_string())?;
            let body = &cmd[i + 2..close - 1];
            let _spec = parse_param_spec(body)?;
            let prefix = if in_dq { "q" } else { "" };
            out.push_str(&format!("$({PARAM_EXEC_INTERNAL} {prefix}{})", encode_hex(body)));
            i = close;
            continue;
        }
        let ch = cmd[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

#[derive(Clone)]
enum GlobTok {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<(char, char)>,
    },
}

fn compile_param_glob(pat: &str) -> Vec<GlobTok> {
    let chars: Vec<char> = pat.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                toks.push(GlobTok::Literal(chars[i + 1]));
                i += 2;
            }
            '*' => {
                if !matches!(toks.last(), Some(GlobTok::Star)) {
                    toks.push(GlobTok::Star);
                }
                i += 1;
            }
            '?' => {
                toks.push(GlobTok::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let negated = j < chars.len() && matches!(chars[j], '!' | '^');
                if negated {
                    j += 1;
                }
                let mut items = Vec::new();
                let mut closed = false;
                if j < chars.len() && chars[j] == ']' {
                    items.push((']', ']'));
                    j += 1;
                }
                while j < chars.len() {
                    if chars[j] == ']' {
                        closed = true;
                        j += 1;
                        break;
                    }
                    let start_c = if chars[j] == '\\' && j + 1 < chars.len() {
                        j += 1;
                        let c = chars[j];
                        j += 1;
                        c
                    } else {
                        let c = chars[j];
                        j += 1;
                        c
                    };
                    if j + 1 < chars.len() && chars[j] == '-' && chars[j + 1] != ']' {
                        j += 1;
                        let end_c = if chars[j] == '\\' && j + 1 < chars.len() {
                            j += 1;
                            let c = chars[j];
                            j += 1;
                            c
                        } else {
                            let c = chars[j];
                            j += 1;
                            c
                        };
                        let (lo, hi) = if start_c <= end_c {
                            (start_c, end_c)
                        } else {
                            (end_c, start_c)
                        };
                        items.push((lo, hi));
                    } else {
                        items.push((start_c, start_c));
                    }
                }
                if closed {
                    toks.push(GlobTok::Class { negated, items });
                    i = j;
                } else {
                    toks.push(GlobTok::Literal('['));
                    i += 1;
                }
            }
            c => {
                toks.push(GlobTok::Literal(c));
                i += 1;
            }
        }
    }
    toks
}

fn param_glob_matches(toks: &[GlobTok], text: &str) -> bool {
    let sc: Vec<char> = text.chars().collect();
    let m = sc.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for tok in toks {
        let mut next = vec![false; m + 1];
        match tok {
            GlobTok::Star => {
                let mut seen = false;
                for j in 0..=m {
                    seen |= dp[j];
                    next[j] = seen;
                }
            }
            GlobTok::Any => {
                next[1..(m + 1)].copy_from_slice(&dp[..m]);
            }
            GlobTok::Literal(c) => {
                for j in 0..m {
                    if dp[j] && sc[j] == *c {
                        next[j + 1] = true;
                    }
                }
            }
            GlobTok::Class { negated, items } => {
                for j in 0..m {
                    if dp[j] {
                        let ch = sc[j];
                        let in_set = items.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                        if in_set != *negated {
                            next[j + 1] = true;
                        }
                    }
                }
            }
        }
        dp = next;
    }
    dp[m]
}

pub(super) fn param_glob_strip(
    val: &str,
    pat: &str,
    from_prefix: bool,
    longest: bool,
) -> String {
    let toks = compile_param_glob(pat);
    let mut bounds: Vec<usize> = val.char_indices().map(|(i, _)| i).collect();
    bounds.push(val.len());
    if from_prefix {
        if longest {
            for &idx in bounds.iter().rev() {
                if param_glob_matches(&toks, &val[..idx]) {
                    return val[idx..].to_string();
                }
            }
        } else {
            for &idx in &bounds {
                if param_glob_matches(&toks, &val[..idx]) {
                    return val[idx..].to_string();
                }
            }
        }
    } else if longest {
        for &idx in &bounds {
            if param_glob_matches(&toks, &val[idx..]) {
                return val[..idx].to_string();
            }
        }
    } else {
        for &idx in bounds.iter().rev() {
            if param_glob_matches(&toks, &val[idx..]) {
                return val[..idx].to_string();
            }
        }
    }
    val.to_string()
}

pub(super) fn parse_head_limit_from_pipeline(inner: &PipelineInner) -> Option<usize> {
    if let PipelineInner::Command(c) = inner {
        if let CommandInner::Simple(s) = &c.inner {
            let first = s
                .args
                .first()
                .and_then(literal_word_text)
                .map(|v| v.to_ascii_lowercase());
            if first.as_deref() == Some("head") {
                let rest: Vec<String> = s.args.iter().skip(1).filter_map(literal_word_text).collect();
                let parsed = PosixArgParser::parse(
                    "head",
                    HEAD_PIPE_FLAGS,
                    &rest,
                    ParseOptions {
                        allow_dash_number: true,
                        ..Default::default()
                    },
                )
                .ok()?;
                if parsed.last_of(&["lines", "bytes"]) == Some("bytes") {
                    return None;
                }
                if let Some(v) = parsed.last_str("lines") {
                    return match parse_slice_line_count(true, v) {
                        Ok(SliceCount::Lines(n)) => Some(n),
                        _ => None,
                    };
                }
                if let Some(num) = parsed.dash_number() {
                    return num.parse::<usize>().ok();
                }
                return Some(10);
            }
        }
    }
    None
}

#[derive(Default)]
pub(super) struct AstWalkInfo {
    pub has_builtin: bool,
    pub used_builtins: HashSet<String>,
    pub has_dynamic_command: bool,
    pub externals: Vec<String>,
    pub builtin_aliases: HashSet<String>,
    pub fetch_pipes: Vec<FetchPipeSpec>,
    pub has_unpiped_fetch: bool,
    pub is_single_fetch: bool,
    pub sim_cwd: Option<PathBuf>,
    pub extra_env_upper: HashSet<String>,
    pub output_redirects: Vec<PathBuf>,
    pub has_dynamic_output_redirect: bool,
}

fn record_output_redirect_word(w: &parser::Word, info: &mut AstWalkInfo) {
    if let Some(raw) = literal_argv_word(w) {
        if raw.is_empty() || is_null_device(&raw) || std_stream(&raw).is_some() {
            return;
        }
        let p = normalize_windows_path(&raw);
        let has_prefix = matches!(p.components().next(), Some(std::path::Component::Prefix(_)));
        if has_prefix && !p.has_root() {
            info.has_dynamic_output_redirect = true;
        } else if p.is_absolute() || has_prefix {
            info.output_redirects.push(p);
        } else if let Some(ref cur) = info.sim_cwd {
            info.output_redirects.push(resolve_arg_path(cur, &raw));
        } else {
            info.has_dynamic_output_redirect = true;
        }
    } else {
        info.has_dynamic_output_redirect = true;
    }
}

fn record_output_redirect(redirect: &Option<parser::Redirect>, info: &mut AstWalkInfo) {
    let Some(redir) = redirect.as_ref() else {
        return;
    };
    if !matches!(redir.op, parser::RedirectOp::Output(_)) {
        return;
    }
    if let IoFile::Word(w) = &redir.io_file {
        record_output_redirect_word(w, info);
    }
}

/// Validate user-provided Win32 components at both parse and open time.
/// Unix names are kept verbatim. The caller handles null streams separately.
pub(super) fn check_output_redirect_target_safe(raw: &str) -> Result<(), String> {
    if !cfg!(windows) || raw.is_empty() || is_null_device(raw) {
        return Ok(());
    }
    if let Some(bad) = raw_win32_trailing_dot_or_space_segment(raw) {
        return Err(format!("redirect: invalid Win32 path component '{bad}'"));
    }
    validate_safe_write_path_components(&normalize_windows_path(raw), false)
        .map_err(|e| format!("redirect: {raw}: {e}"))
}

fn check_output_redirect_word_safe(w: &parser::Word) -> Result<(), String> {
    if let Some(raw) = literal_word_text(w) {
        check_output_redirect_target_safe(&raw)?;
    }
    Ok(())
}

fn check_redirect_within_root(
    redirect: &Option<parser::Redirect>,
    sim_cwd: Option<&Path>,
    root: Option<&Path>,
) -> Result<(), String> {
    let Some(redir) = redirect.as_ref() else {
        return Ok(());
    };
    if let (parser::RedirectOp::Output(_), IoFile::Word(w)) = (&redir.op, &redir.io_file) {
        check_output_redirect_word_safe(w)?;
    }
    let Some(r) = root else {
        return Ok(());
    };
    match &redir.io_file {
        IoFile::Fd(_) => Ok(()),
        IoFile::Word(w) => check_redirect_word_within_root(w, sim_cwd, Some(r)),
    }
}

fn check_redirect_word_within_root(
    w: &parser::Word,
    sim_cwd: Option<&Path>,
    root: Option<&Path>,
) -> Result<(), String> {
    let Some(r) = root else {
        return Ok(());
    };
    if here_word(w).is_some() {
        return Ok(());
    }
    let Some(raw) = literal_word_text(w) else {
        return Err(
            "[blocked by --root: dynamic shell redirection is not allowed under --root]"
                .to_string(),
        );
    };
    if literal_argv_word(w).is_none() {
        return Err(
            "[blocked by --root: glob shell redirection is not allowed under --root]"
                .to_string(),
        );
    }
    if raw.is_empty() {
        return Err(
            "[blocked by --root: empty shell redirection is not allowed under --root]"
                .to_string(),
        );
    }
    if is_null_device(&raw) || std_stream(&raw).is_some() {
        return Ok(());
    }
    let p = normalize_windows_path(&raw);
    let is_abs = p.is_absolute()
        || matches!(p.components().next(), Some(std::path::Component::Prefix(_)));
    let cand = if is_abs {
        p
    } else if let Some(cur) = sim_cwd {
        cur.join(p)
    } else {
        return Err(
            "[blocked by --root: relative redirection after dynamic/conditional cd is not allowed under --root]"
                .to_string(),
        );
    };
    check_path_within_root_access(r, &cand, PathAccess::Write)?;

    let p_raw = Path::new(&raw);
    let cand_raw = if p_raw.is_absolute() {
        p_raw.to_path_buf()
    } else if let Some(cur) = sim_cwd {
        cur.join(p_raw)
    } else {
        return Err(
            "[blocked by --root: relative redirection after dynamic/conditional cd is not allowed under --root]"
                .to_string(),
        );
    };
    if cand_raw != cand {
        check_path_within_root_access(r, &cand_raw, PathAccess::Write)?;
    }
    Ok(())
}

fn expand_word_parts_for_root_glob(parts: &[WordPart]) -> Result<Vec<Vec<WordPart>>, String> {
    const MAX_BRACE_EXPAND: usize = 256;
    let mut results: Vec<Vec<WordPart>> = vec![Vec::new()];
    for part in parts {
        match part {
            WordPart::Brace(alternatives) => {
                let mut expanded: Vec<Vec<WordPart>> = Vec::new();
                for word in alternatives {
                    expanded.extend(expand_word_parts_for_root_glob(word.parts())?);
                    if expanded.len() > MAX_BRACE_EXPAND {
                        return Err(
                            "[blocked by --root: complex brace glob expansion is not allowed under --root]"
                                .to_string(),
                        );
                    }
                }
                if expanded.is_empty() {
                    continue;
                }
                let mut next = Vec::with_capacity(results.len().saturating_mul(expanded.len()));
                for prefix in &results {
                    for alt in &expanded {
                        if next.len() >= MAX_BRACE_EXPAND {
                            return Err(
                                "[blocked by --root: complex brace glob expansion is not allowed under --root]"
                                    .to_string(),
                            );
                        }
                        let mut combined = Vec::with_capacity(prefix.len() + alt.len());
                        combined.extend(prefix.iter().cloned());
                        combined.extend(alt.iter().cloned());
                        next.push(combined);
                    }
                }
                results = next;
            }
            other => {
                for r in &mut results {
                    r.push(other.clone());
                }
            }
        }
    }
    Ok(results)
}

fn check_flat_glob_within_root(
    parts: &[WordPart],
    sim_cwd: Option<&Path>,
    root: &Path,
) -> Result<(), String> {
    if parts.len() == 1 && matches!(&parts[0], WordPart::Text(t) if t == "[" || t == "]") {
        return Ok(());
    }

    let has_unquoted_glob = parts.iter().any(|p| match p {
        WordPart::Text(t) => t.bytes().any(|b| matches!(b, b'*' | b'?' | b'[')),
        _ => false,
    });
    if !has_unquoted_glob {
        return Ok(());
    }

    let mut pattern_text = String::new();
    for p in parts {
        match p {
            WordPart::Text(t) => pattern_text.push_str(t),
            WordPart::Quoted(inner) => {
                for ip in inner {
                    if let WordPart::Text(t) = ip {
                        for c in t.chars() {
                            if matches!(c, '?' | '*' | '[' | ']') {
                                pattern_text.push('[');
                                pattern_text.push(c);
                                pattern_text.push(']');
                            } else {
                                pattern_text.push(c);
                            }
                        }
                    } else {
                        return Err(
                            "[blocked by --root: dynamic glob expansion is not allowed under --root]"
                                .to_string(),
                        );
                    }
                }
            }
            WordPart::Tilde => {
                return Err(
                    "[blocked by --root: tilde glob expansion is not allowed under --root]"
                        .to_string(),
                );
            }
            WordPart::Variable(_) | WordPart::Command(_) => {
                return Err(
                    "[blocked by --root: dynamic glob expansion is not allowed under --root]"
                        .to_string(),
                );
            }
            WordPart::Brace(_) => {}
        }
    }

    let first_glob = pattern_text
        .find(['*', '?', '['])
        .unwrap_or(pattern_text.len());
    if pattern_text.split(std::path::is_separator).any(|seg| seg == "..") {
        return Err(
            "[blocked by --root: parent traversal inside glob is not allowed under --root]"
                .to_string(),
        );
    }

    let static_prefix = &pattern_text[..first_glob];
    let lower_prefix = static_prefix.to_ascii_lowercase();
    if lower_prefix.starts_with("http://") || lower_prefix.starts_with("https://") {
        if sim_cwd.is_none() {
            return Err(
                "[blocked by --root: URL/glob after dynamic/conditional cd is not allowed under --root]"
                    .to_string(),
            );
        }
        return Ok(());
    }
    let dir_prefix = match static_prefix.rfind(std::path::is_separator) {
        Some(idx) => &static_prefix[..=idx],
        None => ".",
    };
    let norm_prefix = normalize_windows_path(dir_prefix);
    let is_abs = norm_prefix.is_absolute()
        || matches!(
            norm_prefix.components().next(),
            Some(std::path::Component::Prefix(_))
        );
    let cand = if is_abs {
        norm_prefix
    } else if let Some(cur) = sim_cwd {
        cur.join(norm_prefix)
    } else {
        return Err(
            "[blocked by --root: relative glob after dynamic/conditional cd is not allowed under --root]"
                .to_string(),
        );
    };
    check_path_within_root_access(root, &cand, PathAccess::Read)?;
    Ok(())
}

fn check_word_globs_within_root(
    word: &parser::Word,
    sim_cwd: Option<&Path>,
    root: &Path,
) -> Result<(), String> {
    let expanded = expand_word_parts_for_root_glob(word.parts())?;
    for parts in expanded {
        check_flat_glob_within_root(&parts, sim_cwd, root)?;
    }
    Ok(())
}

pub(super) fn collect_ast_commands(
    list: &SequentialList,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    if info.sim_cwd.is_none() {
        info.sim_cwd = Some(cwd.to_path_buf());
    }
    if list.items.len() == 1 {
        if let Sequence::Pipeline(p) = &list.items[0].sequence {
            if let PipelineInner::Command(c) = &p.inner {
                if c.redirect.is_none() {
                    if let CommandInner::Simple(s) = &c.inner {
                        let first_lower = s
                            .args
                            .first()
                            .and_then(literal_word_text)
                            .map(|v| v.to_ascii_lowercase());
                        if first_lower.as_deref() == Some("fetch") {
                            info.is_single_fetch = true;
                        }
                    }
                }
            }
        }
    }
    collect_ast_commands_inner(list, cwd, root, table, info, false)
}

fn collect_ast_commands_inner(
    list: &SequentialList,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
    may_continue_on_fail: bool,
) -> Result<(), String> {
    for (idx, item) in list.items.iter().enumerate() {
        let item_may_continue = may_continue_on_fail || (idx + 1 < list.items.len());
        collect_sequence_inner(&item.sequence, cwd, root, table, info, item_may_continue)?;
    }
    Ok(())
}

fn collect_sequence_inner(
    seq: &Sequence,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
    may_continue_on_fail: bool,
) -> Result<(), String> {
    match seq {
        Sequence::ShellVar(ev) => {
            if root.is_some() && ev.name.eq_ignore_ascii_case("PWD") {
                return Err(
                    "[blocked by --root: direct PWD assignment is not allowed under --root]"
                        .to_string(),
                );
            }
            if cfg!(windows) && ev.name.bytes().any(|b| b.is_ascii_lowercase()) {
                let upper = ev.name.to_ascii_uppercase();
                if upper == "PWD"
                    || std::env::var_os(&ev.name).is_some()
                    || info.extra_env_upper.contains(&upper)
                {
                    return Err(format!(
                        "`{}=` collides with an environment variable (names are case-insensitive on Windows): use another name, or `export` to override it",
                        ev.name
                    ));
                }
            }
            info.has_builtin = true;
            if let Some(r) = root {
                check_word_globs_within_root(&ev.value, info.sim_cwd.as_deref(), r)?;
            }
            collect_word_subcommands(&ev.value, cwd, root, table, info)?;
        }
        Sequence::Pipeline(p) => collect_pipeline_inner(&p.inner, cwd, root, table, info)?,
        Sequence::BooleanList(b) => {
            let before = info.sim_cwd.clone();
            match b.op {
                parser::BooleanListOperator::And => {
                    collect_sequence_inner(&b.current, cwd, root, table, info, false)?;
                    collect_sequence_inner(&b.next, cwd, root, table, info, may_continue_on_fail)?;
                    if may_continue_on_fail && info.sim_cwd != before {
                        info.sim_cwd = None;
                    }
                }
                parser::BooleanListOperator::Or => {
                    collect_sequence_inner(&b.current, cwd, root, table, info, true)?;
                    if info.sim_cwd != before {
                        info.sim_cwd = None;
                    }
                    collect_sequence_inner(&b.next, cwd, root, table, info, may_continue_on_fail)?;
                    if info.sim_cwd != before {
                        info.sim_cwd = None;
                    }
                }
            }
        }
    }
    Ok(())
}

fn collect_pipeline_inner(
    inner: &PipelineInner,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    match inner {
        PipelineInner::Command(c) => {
            check_redirect_within_root(&c.redirect, info.sim_cwd.as_deref(), root)?;
            record_output_redirect(&c.redirect, info);
            if let CommandInner::Simple(s) = &c.inner {
                let first_lower = s
                    .args
                    .first()
                    .and_then(literal_word_text)
                    .map(|v| v.to_ascii_lowercase());
                if first_lower.as_deref() == Some("fetch") {
                    info.has_unpiped_fetch = true;
                }
            }
            collect_command(&c.inner, cwd, root, table, info)?;
        }
        PipelineInner::PipeSequence(ps) => {
            let saved_cwd = info.sim_cwd.clone();
            check_redirect_within_root(&ps.current.redirect, saved_cwd.as_deref(), root)?;
            record_output_redirect(&ps.current.redirect, info);
            if let CommandInner::Simple(s) = &ps.current.inner {
                let first_lower = s
                    .args
                    .first()
                    .and_then(literal_word_text)
                    .map(|v| v.to_ascii_lowercase());
                if first_lower.as_deref() == Some("fetch") {
                    let arg_key: Vec<String> = s
                        .args
                        .iter()
                        .skip(1)
                        .filter_map(literal_word_text)
                        .collect();
                    let head_limit = parse_head_limit_from_pipeline(&ps.next);
                    info.fetch_pipes.push((arg_key, true, head_limit));
                }
            }
            collect_command(&ps.current.inner, cwd, root, table, info)?;
            info.sim_cwd = saved_cwd.clone();
            collect_pipeline_inner(&ps.next, cwd, root, table, info)?;
            info.sim_cwd = saved_cwd;
        }
    }
    Ok(())
}

fn simulate_cd_arg(info: &mut AstWalkInfo, root: Option<&Path>, args: &[parser::Word]) {
    if args.len() == 1 {
        info.sim_cwd = root.map(|r| r.to_path_buf());
    } else if args.len() == 2 {
        if let Some(raw) = literal_argv_word(&args[1]) {
            let p = normalize_windows_path(&raw);
            let is_drive_relative = matches!(
                p.components().next(),
                Some(std::path::Component::Prefix(_))
            ) && !p.has_root();
            if raw == "-" || is_drive_relative {
                info.sim_cwd = None;
            } else if let Some(ref cur) = info.sim_cwd {
                let cand = resolve_arg_path(cur, &raw);
                if let Some(r) = root {
                    if let Ok(ok_dir) = check_path_within_root_access(r, &cand, PathAccess::Read) {
                        if ok_dir.is_dir() {
                            info.sim_cwd = canonicalize_clean(&ok_dir).ok();
                        } else {
                            info.sim_cwd = None;
                        }
                    } else {
                        info.sim_cwd = None;
                    }
                } else {
                    let next = if cand.is_dir() {
                        canonicalize_clean(&cand).unwrap_or_else(|_| {
                            std::path::absolute(&cand)
                                .map(|abs| normalize_lexical_components(&abs))
                                .unwrap_or_else(|_| normalize_lexical_components(&cand))
                        })
                    } else {
                        std::path::absolute(&cand)
                            .map(|abs| normalize_lexical_components(&abs))
                            .unwrap_or_else(|_| normalize_lexical_components(&cand))
                    };
                    info.sim_cwd = Some(next);
                }
            }
        } else {
            info.sim_cwd = None;
        }
    } else {
        info.sim_cwd = None;
    }
}

fn check_export_pwd_under_root(
    info: &mut AstWalkInfo,
    args: &[parser::Word],
) -> Result<(), String> {
    for arg_w in args.iter().skip(1) {
        if let Some(raw) = literal_word_text(arg_w) {
            let var_name = raw.split('=').next().unwrap_or("");
            if var_name.eq_ignore_ascii_case("PWD") {
                return Err("[blocked by --root: cannot export PWD under --root]".to_string());
            }
        } else {
            info.sim_cwd = None;
        }
    }
    Ok(())
}

fn multiredir_target_openable(raw: &str, is_input: bool, sim_cwd: Option<&Path>) -> bool {
    if is_null_device(raw) || std_stream(raw).is_some() || (is_input && here_marker(raw).is_some()) {
        return true;
    }
    let p = normalize_windows_path(raw);
    let is_abs = p.is_absolute()
        || matches!(p.components().next(), Some(std::path::Component::Prefix(_)));
    let cand = if is_abs {
        p
    } else if let Some(cur) = sim_cwd {
        cur.join(p)
    } else {
        return false;
    };
    if is_input {
        cand.is_file()
    } else {
        !cand.is_dir() && cand.parent().is_some_and(Path::is_dir)
    }
}

fn collect_multiredir_inner(
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
    args: &[parser::Word],
) -> Result<(), String> {
    let entry = args
        .get(1)
        .and_then(literal_word_text)
        .and_then(|s| s.parse::<usize>().ok())
        .and_then(|idx| table.get(idx));
    let Some(RewriteEntry::MultiRedir(specs)) = entry else {
        info.has_dynamic_command = true;
        info.sim_cwd = None;
        return Ok(());
    };
    for spec in &specs {
        if let Some(ref w) = spec.target {
            if matches!(spec.op, MultiRedirOp::Output { .. }) {
                check_output_redirect_word_safe(w)?;
            }
            check_redirect_word_within_root(w, info.sim_cwd.as_deref(), root)?;
            collect_word_subcommands(w, cwd, root, table, info)?;
            if matches!(spec.op, MultiRedirOp::Output { .. }) {
                record_output_redirect_word(w, info);
            }
        }
    }
    let inner = args.get(2..).unwrap_or(&[]);
    let Some(first) = inner.first() else {
        return Ok(());
    };
    let Some(inner_name) = literal_word_text(first) else {
        info.has_dynamic_command = true;
        info.sim_cwd = None;
        return Ok(());
    };
    if inner_name == MULTI_REDIR_INTERNAL || inner_name == PARAM_EXEC_INTERNAL {
        info.has_dynamic_command = true;
        info.sim_cwd = None;
        return Ok(());
    }
    if is_builtin_name(&inner_name) {
        let lower = inner_name.to_ascii_lowercase();
        info.used_builtins.insert(lower.clone());
        if inner_name != lower {
            info.builtin_aliases.insert(inner_name);
        }
        if root.is_some() && lower == "export" {
            check_export_pwd_under_root(info, inner)?;
        } else if lower == "cd" {
            let dispatch_plausible = specs.iter().all(|s| match (&s.op, &s.target) {
                (MultiRedirOp::Input, Some(w)) => literal_word_text(w)
                    .is_some_and(|raw| multiredir_target_openable(&raw, true, info.sim_cwd.as_deref())),
                (MultiRedirOp::Output { .. }, Some(w)) => literal_word_text(w)
                    .is_some_and(|raw| multiredir_target_openable(&raw, false, info.sim_cwd.as_deref())),
                _ => true,
            });
            if dispatch_plausible {
                simulate_cd_arg(info, root, inner);
            } else {
                // Fail closed: an earlier command in the chain may create the target so cd
                // runs at runtime, so clearing sim_cwd keeps follow-on relative redirects safe.
                info.sim_cwd = None;
            }
        }
    } else if inner_name != ARITH_EXEC_INTERNAL && !info.externals.contains(&inner_name) {
        info.externals.push(inner_name);
    }
    Ok(())
}

fn collect_command(
    inner: &CommandInner,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    match inner {
        CommandInner::Simple(simple) => {
            for ev in &simple.env_vars {
                if root.is_some() && ev.name.eq_ignore_ascii_case("PWD") {
                    return Err(
                        "[blocked by --root: direct PWD assignment is not allowed under --root]"
                            .to_string(),
                    );
                }
                if let Some(r) = root {
                    check_word_globs_within_root(&ev.value, info.sim_cwd.as_deref(), r)?;
                }
                collect_word_subcommands(&ev.value, cwd, root, table, info)?;
            }
            for w in &simple.args {
                if let Some(r) = root {
                    check_word_globs_within_root(w, info.sim_cwd.as_deref(), r)?;
                }
                collect_word_subcommands(w, cwd, root, table, info)?;
            }
            if let Some(first) = simple.args.first() {
                if let Some(name) = literal_word_text(first) {
                    if name == MULTI_REDIR_INTERNAL {
                        info.has_builtin = true;
                        collect_multiredir_inner(cwd, root, table, info, &simple.args)?;
                    } else if is_builtin_name(&name) {
                        let lower = name.to_ascii_lowercase();
                        info.used_builtins.insert(lower.clone());
                        if is_control_flow_builtin(&lower, root.is_some()) {
                            info.has_builtin = true;
                        }
                        if name != lower {
                            info.builtin_aliases.insert(name.clone());
                        }
                        if root.is_some() && lower == "export" {
                            check_export_pwd_under_root(info, &simple.args)?;
                        } else if lower == "cd" {
                            simulate_cd_arg(info, root, &simple.args);
                        }
                    } else if name == PARAM_EXEC_INTERNAL {
                        info.has_dynamic_command = true;
                    } else if name != ARITH_EXEC_INTERNAL
                        && !info.externals.contains(&name)
                    {
                        info.externals.push(name);
                    }
                } else {
                    info.has_dynamic_command = true;
                    info.sim_cwd = None;
                }
            }
        }
        CommandInner::Subshell(sub) => {
            let saved_cwd = info.sim_cwd.clone();
            collect_ast_commands_inner(sub, cwd, root, table, info, false)?;
            info.sim_cwd = saved_cwd;
        }
    }
    Ok(())
}

fn collect_word_parts_subcommands(
    parts: &[WordPart],
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    for part in parts {
        match part {
            WordPart::Command(sub) => {
                let saved_cwd = info.sim_cwd.clone();
                let res = collect_ast_commands_inner(sub, cwd, root, table, info, false);
                info.sim_cwd = saved_cwd;
                res?;
            }
            WordPart::Quoted(inner) => {
                collect_word_parts_subcommands(inner, cwd, root, table, info)?;
            }
            WordPart::Brace(words) => {
                for w in words {
                    collect_word_subcommands(w, cwd, root, table, info)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_word_subcommands(
    word: &parser::Word,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    collect_word_parts_subcommands(word.parts(), cwd, root, table, info)
}

/// `deno_task_shell` uppercases variable names on read (`get_var`) and `export`,
/// whereas `Sequence::ShellVar` stores them verbatim. Uppercasing assignment names
/// keeps `$name` expansion consistent on Windows.
pub(super) fn uppercase_var_names(list: &mut SequentialList) {
    if !cfg!(windows) { return; }
    for item in &mut list.items {
        uppercase_sequence(&mut item.sequence);
    }
}

fn uppercase_sequence(seq: &mut Sequence) {
    match seq {
        Sequence::ShellVar(ev) => ev.name.make_ascii_uppercase(),
        Sequence::Pipeline(p) => uppercase_pipeline(&mut p.inner),
        Sequence::BooleanList(b) => {
            uppercase_sequence(&mut b.current);
            uppercase_sequence(&mut b.next);
        }
    }
}

fn uppercase_pipeline(inner: &mut PipelineInner) {
    match inner {
        PipelineInner::Command(c) => {
            if let CommandInner::Subshell(sub) = &mut c.inner {
                uppercase_var_names(sub);
            }
        }
        PipelineInner::PipeSequence(ps) => {
            if let CommandInner::Subshell(sub) = &mut ps.current.inner {
                uppercase_var_names(sub);
            }
            uppercase_pipeline(&mut ps.next);
        }
    }
}

fn list_has_lowercase_shell_var(list: &SequentialList) -> bool {
    list.items.iter().any(|item| seq_has_lowercase_shell_var(&item.sequence))
}

fn seq_has_lowercase_shell_var(seq: &Sequence) -> bool {
    match seq {
        Sequence::ShellVar(ev) => ev.name.bytes().any(|b| b.is_ascii_lowercase()),
        Sequence::Pipeline(p) => pipeline_has_lowercase_shell_var(&p.inner),
        Sequence::BooleanList(b) => {
            seq_has_lowercase_shell_var(&b.current) || seq_has_lowercase_shell_var(&b.next)
        }
    }
}

fn pipeline_has_lowercase_shell_var(inner: &PipelineInner) -> bool {
    match inner {
        PipelineInner::Command(c) => match &c.inner {
            CommandInner::Subshell(sub) => list_has_lowercase_shell_var(sub),
            CommandInner::Simple(_) => false,
        },
        PipelineInner::PipeSequence(ps) => {
            let cur = match &ps.current.inner {
                CommandInner::Subshell(sub) => list_has_lowercase_shell_var(sub),
                CommandInner::Simple(_) => false,
            };
            cur || pipeline_has_lowercase_shell_var(&ps.next)
        }
    }
}

/// Where a `RewriteEntry::Subshell` writes. See `contain_pipeline`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SubshellOutput {
    Own,
    /// Hands its output over to the `Contained` part inside.
    Container,
    Contained,
}

#[derive(Clone)]
pub(super) enum RewriteEntry {
    SetVar(parser::EnvVar),
    ExecCmd {
        command: parser::SimpleCommand,
        redirect: Option<parser::Redirect>,
    },
    Subshell {
        list: SequentialList,
        redirect: Option<parser::Redirect>,
        has_async: bool,
        output: SubshellOutput,
    },
    MultiRedir(Vec<MultiRedirSpec>),
    Here(Vec<HerePart>),
}

#[derive(Clone, Default)]
pub(super) struct RewriteTable {
    pub(super) walk_budget: Option<(super::ExecCtx, Option<std::time::Instant>)>,
    entries: std::sync::Arc<parking_lot::Mutex<Vec<RewriteEntry>>>,
}

impl RewriteTable {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    pub(super) fn get(&self, idx: usize) -> Option<RewriteEntry> {
        self.entries.lock().get(idx).cloned()
    }

    pub(super) fn push(&self, entry: RewriteEntry) -> usize {
        let mut guard = self.entries.lock();
        let idx = guard.len();
        guard.push(entry);
        idx
    }

    pub(super) fn set_here(&self, idx: usize, parts: Vec<HerePart>) {
        self.entries.lock()[idx] = RewriteEntry::Here(parts);
    }

    /// Here texts are expanded while the command runs, so the walk over the
    /// parsed command cannot see which commands they start.
    pub(super) fn here_runs_commands(&self) -> bool {
        self.entries.lock().iter().any(|entry| match entry {
            RewriteEntry::Here(parts) => parts
                .iter()
                .any(|p| matches!(p, HerePart::Command(_) | HerePart::Param { .. })),
            _ => false,
        })
    }
}

pub(super) fn is_param_subst_list(list: &SequentialList) -> Option<&str> {
    let [item] = list.items.as_slice() else {
        return None;
    };
    if item.is_async {
        return None;
    }
    let Sequence::Pipeline(p) = &item.sequence else {
        return None;
    };
    if p.negated {
        return None;
    }
    let PipelineInner::Command(c) = &p.inner else {
        return None;
    };
    if c.redirect.is_some() {
        return None;
    }
    let CommandInner::Simple(s) = &c.inner else {
        return None;
    };
    if !s.env_vars.is_empty() || s.args.len() != 2 {
        return None;
    }
    if literal_word_text(&s.args[0]).as_deref() != Some(PARAM_EXEC_INTERNAL) {
        return None;
    }
    let [WordPart::Text(hex)] = s.args[1].parts().as_slice() else {
        return None;
    };
    Some(hex.as_str())
}

pub(super) fn is_arith_subst_list(list: &SequentialList) -> bool {
    let [item] = list.items.as_slice() else {
        return false;
    };
    if item.is_async {
        return false;
    }
    let Sequence::Pipeline(p) = &item.sequence else {
        return false;
    };
    if p.negated {
        return false;
    }
    let PipelineInner::Command(c) = &p.inner else {
        return false;
    };
    if c.redirect.is_some() {
        return false;
    }
    let CommandInner::Simple(s) = &c.inner else {
        return false;
    };
    s.env_vars.is_empty()
        && s.args
            .first()
            .and_then(literal_word_text)
            .as_deref()
            == Some(ARITH_EXEC_INTERNAL)
}

fn parts_contain_expansion(parts: &[WordPart]) -> bool {
    parts.iter().any(|p| match p {
        WordPart::Variable(_) | WordPart::Command(_) | WordPart::Tilde => true,
        WordPart::Quoted(inner) => parts_contain_expansion(inner),
        WordPart::Brace(words) => words.iter().any(|w| parts_contain_expansion(w.parts())),
        _ => false,
    })
}

fn parts_have_nested_bash_rewrite(parts: &[WordPart]) -> bool {
    parts.iter().any(|p| match p {
        WordPart::Command(sub) => list_needs_bash_rewrite(sub, false) || list_has_lowercase_shell_var(sub),
        WordPart::Quoted(inner) => parts_have_nested_bash_rewrite(inner),
        WordPart::Brace(words) => words
            .iter()
            .any(|w| parts_have_nested_bash_rewrite(w.parts())),
        _ => false,
    })
}

fn text_has_dot_glob(s: &str) -> bool {
    s.split(std::path::is_separator).any(|seg| {
        seg.starts_with('.') && seg.chars().any(|c| matches!(c, '?' | '*' | '['))
    })
}

fn word_needs_bash_eval(w: &parser::Word) -> bool {
    w.parts().iter().any(|p| match p {
        // Deno's matcher does not know `[^a]`.
        WordPart::Text(s) => text_has_dot_glob(s) || s.contains("[^"),
        // Deno splits a home directory with spaces and expands `"a"~`.
        WordPart::Tilde => true,
        WordPart::Quoted(inner) => parts_contain_expansion(inner),
        WordPart::Command(sub) => {
            is_param_subst_list(sub).is_some()
                || list_needs_bash_rewrite(sub, false)
                || list_has_lowercase_shell_var(sub)
        }
        WordPart::Brace(words) => words.iter().any(word_needs_bash_eval),
        _ => false,
    }) || parts_have_nested_bash_rewrite(w.parts())
}

fn word_needs_assign_eval(w: &parser::Word) -> bool {
    // Assignments are a single literal value after substitution. In particular
    // an unquoted pattern must not enumerate files, even without a variable.
    parts_contain_expansion(w.parts()) || w.parts().iter().any(|part| match part {
        WordPart::Text(text) => text.contains(['*', '?', '[']),
        WordPart::Brace(words) => words.iter().any(word_needs_assign_eval),
        _ => false,
    })
}

fn redirect_needs_bash_eval(redir: &parser::Redirect) -> bool {
    if let IoFile::Word(w) = &redir.io_file {
        if word_needs_bash_eval(w) || word_needs_assign_eval(w) {
            return true;
        }
        if literal_word_text(w).is_some_and(|raw| is_null_device(&raw) || std_stream(&raw).is_some())
            || here_word(w).is_some()
        {
            return true;
        }
        if matches!(redir.op, parser::RedirectOp::Output(_)) {
            // Open every output ourselves, including explicit null sinks.
            return true;
        }
    }
    false
}

/// Whether `rewrite_words_list` changes a command substitution. If not, deno runs it
/// as it is on Windows. `piped` is the same as there.
fn list_needs_bash_rewrite(list: &SequentialList, piped: bool) -> bool {
    list.items.iter().any(|item| seq_needs_bash_rewrite(&item.sequence, piped))
}

fn seq_needs_bash_rewrite(seq: &Sequence, piped: bool) -> bool {
    match seq {
        Sequence::ShellVar(ev) => word_needs_assign_eval(&ev.value),
        // See `contain_pipeline`.
        Sequence::Pipeline(Pipeline { inner: PipelineInner::PipeSequence(_), .. }) if piped => true,
        Sequence::Pipeline(p) => pipeline_needs_bash_rewrite(&p.inner, piped),
        Sequence::BooleanList(b) => {
            seq_needs_bash_rewrite(&b.current, piped) || seq_needs_bash_rewrite(&b.next, piped)
        }
    }
}

fn pipeline_needs_bash_rewrite(inner: &PipelineInner, piped: bool) -> bool {
    match inner {
        PipelineInner::Command(c) => cmd_needs_bash_rewrite(c, piped),
        PipelineInner::PipeSequence(ps) => {
            cmd_needs_bash_rewrite(&ps.current, true) || pipeline_needs_bash_rewrite(&ps.next, piped)
        }
    }
}

/// Redirects do not see the variables in front of their command.
fn redirects_after_variables(simple: &parser::SimpleCommand) -> bool {
    !simple.env_vars.is_empty()
        && simple.args.first().and_then(literal_word_text).as_deref() == Some(MULTI_REDIR_INTERNAL)
}

fn cmd_needs_bash_rewrite(cmd: &parser::Command, piped: bool) -> bool {
    if cmd.redirect.as_ref().is_some_and(redirect_needs_bash_eval) {
        return true;
    }
    match &cmd.inner {
        CommandInner::Simple(s) => {
            s.args.iter().any(word_needs_bash_eval)
                || s.env_vars.iter().any(|ev| word_needs_assign_eval(&ev.value))
                || redirects_after_variables(s)
        }
        CommandInner::Subshell(sub) => list_needs_bash_rewrite(sub, piped || cmd.redirect.is_some()),
    }
}

/// `deno_task_shell` never checks a glob against the root and always ignores
/// case. Expand literal patterns and unquoted values that may expand to
/// patterns ourselves under `--root` and, for bash's exact case, on Unix.
fn word_needs_own_expansion(w: &parser::Word, under_root: bool) -> bool {
    word_needs_bash_eval(w)
        || ((under_root || cfg!(unix)) && w.parts().iter().any(|part| match part {
            WordPart::Variable(_) | WordPart::Command(_) => true,
            WordPart::Text(s) => s != "[" && s.contains(['*', '?', '[']),
            WordPart::Brace(words) => words.iter().any(|word| word_needs_own_expansion(word, under_root)),
            _ => false,
        }))
}

pub(super) fn rewrite_shell_words_into(
    list: &mut SequentialList,
    table: &RewriteTable,
    under_root: bool,
) {
    rewrite_words_list(list, table, under_root, false);
}

/// `piped`: the output goes to another command, which may stop reading, or to a
/// file, which may be on a full disk.
fn rewrite_words_list(list: &mut SequentialList, table: &RewriteTable, under_root: bool, piped: bool) {
    for item in &mut list.items {
        rewrite_words_sequence(&mut item.sequence, table, under_root, piped);
    }
}

fn rewrite_words_sequence(seq: &mut Sequence, table: &RewriteTable, under_root: bool, piped: bool) {
    match seq {
        Sequence::ShellVar(ev) => {
            if word_needs_assign_eval(&ev.value) {
                let idx = table.push(RewriteEntry::SetVar(ev.clone()));
                *seq = parser::SimpleCommand {
                    env_vars: Vec::new(),
                    args: vec![
                        parser::Word::new_word(WORD_SETVAR_INTERNAL),
                        parser::Word::new_word(&idx.to_string()),
                    ],
                }
                .into();
            }
        }
        Sequence::Pipeline(p) => {
            rewrite_words_pipeline(&mut p.inner, table, under_root, piped);
            if piped {
                contain_pipeline(&mut p.inner, table);
            }
        }
        Sequence::BooleanList(b) => {
            rewrite_words_sequence(&mut b.current, table, under_root, piped);
            rewrite_words_sequence(&mut b.next, table, under_root, piped);
        }
    }
}

fn rewrite_words_pipeline(inner: &mut PipelineInner, table: &RewriteTable, under_root: bool, piped: bool) {
    match inner {
        PipelineInner::Command(c) => rewrite_words_command(c, table, under_root, piped),
        PipelineInner::PipeSequence(ps) => {
            rewrite_words_command(&mut ps.current, table, under_root, true);
            rewrite_words_pipeline(&mut ps.next, table, under_root, piped);
        }
    }
}

/// `deno_task_shell` copies the output of a pipeline to where it belongs and panics
/// if that fails, as in `(a | b) | head -1`. The whole command was lost. So the last
/// command of such a pipeline writes there itself, and nothing is left to copy.
fn contain_pipeline(inner: &mut PipelineInner, table: &RewriteTable) {
    fn last_command(inner: &mut PipelineInner) -> &mut parser::Command {
        match inner {
            PipelineInner::Command(c) => c,
            PipelineInner::PipeSequence(ps) => last_command(&mut ps.next),
        }
    }
    let run_apart = |inner: PipelineInner, output| {
        let sequence = Sequence::Pipeline(Pipeline { negated: false, inner });
        let mut list = SequentialList {
            items: vec![parser::SequentialListItem { is_async: false, ends_line: true, sequence }],
        };
        let has_async = sequential_list_has_async(&list);
        rewrite_dynamic_commands(&mut list);
        table_command(table, RewriteEntry::Subshell { list, redirect: None, has_async, output })
    };
    if matches!(inner, PipelineInner::Command(_)) {
        return;
    }
    let placeholder = || parser::Command {
        inner: CommandInner::Simple(parser::SimpleCommand { env_vars: Vec::new(), args: Vec::new() }),
        redirect: None,
    };
    let last = last_command(inner);
    let command = std::mem::replace(last, placeholder());
    last.inner = run_apart(PipelineInner::Command(command), SubshellOutput::Contained);
    let pipeline = std::mem::replace(inner, PipelineInner::Command(placeholder()));
    last_command(inner).inner = run_apart(pipeline, SubshellOutput::Container);
}

fn table_command(table: &RewriteTable, entry: RewriteEntry) -> CommandInner {
    let idx = table.push(entry);
    CommandInner::Simple(parser::SimpleCommand {
        env_vars: Vec::new(),
        args: vec![
            parser::Word::new_word(WORD_EXEC_INTERNAL),
            parser::Word::new_word(&idx.to_string()),
        ],
    })
}

fn rewrite_words_command(cmd: &mut parser::Command, table: &RewriteTable, under_root: bool, piped: bool) {
    match &mut cmd.inner {
        CommandInner::Simple(simple) => {
            let redir_needs = cmd.redirect.as_ref().is_some_and(|r| {
                redirect_needs_bash_eval(r) || (under_root && matches!(r.io_file, IoFile::Word(_)))
            });
            let cmd_needs = simple
                .args
                .iter()
                .any(|w| word_needs_own_expansion(w, under_root))
                || simple.env_vars.iter().any(|ev| word_needs_assign_eval(&ev.value))
                || redir_needs
                || redirects_after_variables(simple);
            if cmd_needs {
                let saved_redir = if redir_needs {
                    cmd.redirect.take()
                } else {
                    None
                };
                let idx = table.push(RewriteEntry::ExecCmd {
                    command: simple.clone(),
                    redirect: saved_redir,
                });
                simple.env_vars.clear();
                simple.args = vec![
                    parser::Word::new_word(WORD_EXEC_INTERNAL),
                    parser::Word::new_word(&idx.to_string()),
                ];
            }
        }
        CommandInner::Subshell(sub) => {
            let has_async = sequential_list_has_async(sub);
            rewrite_words_list(sub, table, under_root, piped || cmd.redirect.is_some());
            // Files that deno opens are checked against the root only before
            // the whole command starts, and their globs ignore case. It also
            // opens `/dev/stdout`, which a variable can name too, as a file.
            let redirect = cmd.redirect.take_if(|r| match &r.io_file {
                IoFile::Word(w) => {
                    under_root
                        || literal_word_text(w).is_none_or(|raw| std_stream(&raw).is_some())
                        || here_word(w).is_some()
                        || (cfg!(unix) && word_needs_own_expansion(w, false))
                }
                IoFile::Fd(_) => false,
            });
            if let Some(redirect) = redirect {
                rewrite_dynamic_commands(sub);
                let list = std::mem::replace(&mut **sub, SequentialList { items: Vec::new() });
                cmd.inner = table_command(
                    table,
                    RewriteEntry::Subshell {
                        list,
                        redirect: Some(redirect),
                        has_async,
                        output: SubshellOutput::Own,
                    },
                );
            }
        }
    }
}

pub(super) fn rewrite_dynamic_commands(list: &mut SequentialList) {
    for item in &mut list.items {
        rewrite_dyn_sequence(&mut item.sequence);
    }
}

fn rewrite_dyn_sequence(seq: &mut Sequence) {
    match seq {
        Sequence::ShellVar(_) => {}
        Sequence::Pipeline(p) => rewrite_dyn_pipeline(&mut p.inner),
        Sequence::BooleanList(b) => {
            rewrite_dyn_sequence(&mut b.current);
            rewrite_dyn_sequence(&mut b.next);
        }
    }
}

fn rewrite_dyn_pipeline(inner: &mut PipelineInner) {
    match inner {
        PipelineInner::Command(c) => rewrite_dyn_command(&mut c.inner),
        PipelineInner::PipeSequence(ps) => {
            rewrite_dyn_command(&mut ps.current.inner);
            rewrite_dyn_pipeline(&mut ps.next);
        }
    }
}

fn rewrite_dyn_command(inner: &mut CommandInner) {
    match inner {
        CommandInner::Simple(simple) => {
            if let Some(first) = simple.args.first() {
                if literal_word_text(first).is_none() {
                    simple.args.insert(0, parser::Word::new_word(DYN_EXEC_INTERNAL));
                }
            }
        }
        CommandInner::Subshell(sub) => rewrite_dynamic_commands(sub),
    }
}

pub(super) fn literal_word_text(word: &parser::Word) -> Option<String> {
    let mut s = String::new();
    for part in word.parts() {
        match part {
            WordPart::Text(t) => s.push_str(t),
            WordPart::Quoted(inner) => {
                for p in inner {
                    if let WordPart::Text(t) = p {
                        s.push_str(t);
                    } else {
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    Some(s)
}

pub(super) fn literal_argv_word(word: &parser::Word) -> Option<String> {
    let mut out = String::new();
    for part in word.parts() {
        match part {
            WordPart::Text(t) if !t.bytes().any(|b| matches!(b, b'*' | b'?' | b'[')) => {
                out.push_str(t)
            }
            WordPart::Quoted(inner) => {
                for p in inner {
                    if let WordPart::Text(t) = p {
                        out.push_str(t);
                    } else {
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

pub(super) fn literal_simple_command(list: &SequentialList) -> Option<(String, Vec<String>)> {
    let [item] = list.items.as_slice() else {
        return None;
    };
    if item.is_async {
        return None;
    }
    let Sequence::Pipeline(p) = &item.sequence else {
        return None;
    };
    if p.negated {
        return None;
    }
    let PipelineInner::Command(c) = &p.inner else {
        return None;
    };
    if c.redirect.is_some() {
        return None;
    }
    let CommandInner::Simple(s) = &c.inner else {
        return None;
    };
    if !s.env_vars.is_empty() || s.args.is_empty() {
        return None;
    }
    let mut args = Vec::with_capacity(s.args.len());
    for w in &s.args {
        args.push(literal_argv_word(w)?);
    }
    Some((args.remove(0), args))
}

#[cfg(test)]
mod tests {
    use crate::shell::heredoc::tests::check_table;
    use crate::shell::{run_batch, run_command, run_command_with_root, BatchJob};

    use super::*;

    #[test]
    fn a_windows_path_keeps_its_unquoted_backslashes_before_globs() {
        // Each text is split where the `\` in question stands.
        for (word, rest) in [
            ("", "*.rs"), ("", "?"), ("", "[ab]"), ("--include=", "*.rs"), ("dir=x/", "*"), ("./", "*.rs"),
            ("", "!target"), ("", "#x"), ("", r"{\}"), (r"\{", "}"),
            (r"\*foo", "*"), (r"\*", ".rs"), (r"--glob=\*", ".rs"), ("dir", r"\$name"), ("dir", r"\`pwd`"), ("dir", r#"\"a b""#),
            (r"app/\[slug", "]/page.tsx"), (r"a/\*", "*/b"), (r"app/\(g\)/\[id", "]/p"),
        ] {
            assert!(drops_backslash(word, rest, true) && drops_backslash(word, rest, false), "{word} {rest}");
        }
        for (word, rest) in [
            ("src", "*.rs"), (r"src\sub", "*.rs"), ("*", "*.rs"), ("src", "[id]"), ("--include=src", "*.rs"), ("C:", "*"),
            ("..", "*"), (r#""$dir""#, "*.rs"), ("src", "main.rs"), ("src", "{a,b}.rs"), ("", "Users"), ("", r"\server\share"), ("a", r"\b"),
            (r"src\[id", "]"), (r"a/src\*", ".rs"), (r"app/\[id\]", "page.tsx"),
        ] {
            assert!(!drops_backslash(word, rest, true) && drops_backslash(word, rest, false), "{word} {rest}");
        }
    }

    /// The rewriting itself only happens on Windows.
    #[test]
    fn values_of_search_flags_are_not_taken_for_the_pattern() {
        for (words, pattern) in [
            (&["grep", "-rn", "--include", "*.rs", "s:x", "."][..], 4),
            (&["grep", "--exclude", "*.rs", "--exclude-dir", "target", "s:x", "."], 5),
            (&["grep", "--include=*.rs", "s:x", "."], 2),
            (&["grep", "--color", "s:x", "."], 2),
            (&["grep", "--after-context", "1", "s:x", "."], 3),
            (&["rg", "--glob", "*.rs", "--max-columns", "9", "s:x", "."], 5),
        ] {
            let mut state = LexState::default();
            for (i, word) in words.iter().enumerate() {
                assert_eq!(path_rewrite(&state, word) == PathRewrite::Literal, i == pattern, "{words:?}: {word}");
                advance_lex_state(&mut state, word);
            }
        }
    }

    #[tokio::test]
    async fn words_after_a_redirect_are_arguments_as_in_bash() {
        check_table("words_after_redirect", &[
            ("echo >> f touch pwned; cat f; ls", "touch pwned\nf\n", 0),
            ("echo hi >f there; cat f", "hi there\n", 0),
            (">f echo hi; cat f", "hi\n", 0),
            (">f echo hi there 2>e; cat f", "hi there\n", 0),
            ("echo b >f; cat < f -", "b\n", 0),
            ("echo a >f b 2>e c; cat f", "a b c\n", 0),
            ("echo a>f b; cat f", "a b\n", 0),
            ("echo a>f; cat<f", "a\n", 0),
            ("echo a >|f b; cat f", "a b\n", 0),
            ("echo a 2>&1 b", "a b\n", 0),
            ("echo $((2))>f; cat f", "2\n", 0),
            ("echo z >f; cat 0<f", "z\n", 0),
            ("printf '%s|' 2>&1 bc 'x y' \"$((1+1))\"", "bc|x y|2|", 0),
            ("V=1 >f echo $V x; cat f", "x\n", 0),
            ("V=0; echo $(V=1 echo x >f$V 2>&1); ls", "\nf0\n", 0),
            ("! >f echo x; echo $?; cat f", "1\nx\n", 0),
            ("! (echo a)>f | cat && echo then || echo else", "else\n", 0),
            ("! (false)>f | false; echo $?", "0\n", 0),
            ("! (echo a) >f 2>&1 | cat; echo $?; cat f", "1\na\n", 0),
            ("echo ${U:-$( (echo a) >f 2>&1 && echo yes)}", "yes\n", 0),
            ("x=${U:-$( (echo a)>f; cat f)}; echo $x", "a\n", 0),
            (">f ! echo x 2>e; echo $?", "127\n", 0),
            ("(echo a >f b; echo c); cat f", "c\na b\n", 0),
            ("(echo a | cat >f -) && cat f", "a\n", 0),
            ("echo x | cat >f - | cat; cat f", "x\n", 0),
            ("echo \"$(echo a >f b)$(cat f)\"", "a b\n", 0),
            ("echo `echo a >f b; cat f`", "a b\n", 0),
            ("echo $(( $(echo 1 >f; cat <f -) + 1 ))", "2\n", 0),
            ("echo ${N:-$(echo a >f b; cat f)}", "a b\n", 0),
            ("cat <<EOF >f -\nx\nEOF\ncat f", "x\n", 0),
            ("cat <<EOF -\n$(echo a >f b; cat f)\nEOF", "a b\n", 0),
            ("echo a >f; echo b >>f c; cat f", "a\nb c\n", 0),
            ("echo a >f b # c ; d\necho e", "e\n", 0),
            ("echo a\\ #b; echo >f x y; cat f", "a #b\nx y\n", 0),
            ("echo $(echo a)#b; echo >f x y; cat f", "a#b\nx y\n", 0),
            ("echo \\>; echo >f x \\ ; cat f", ">\nx  \n", 0),
            ("echo x >f \\ && cat f", "x  \n", 0),
            ("echo a \\; b \\( c \\) \\&\\& d; echo e", "a ; b ( c ) && d\ne\n", 0),
            ("echo '(a) >f b' \"(c) >f d\"", "(a) >f b (c) >f d\n", 0),
            ("echo }; echo { ; echo a [[ if", "}\n{\na [[ if\n", 0),
        ])
        .await;
    }

    /// The scanners for `)` and quotes know no comments.
    #[tokio::test]
    async fn a_comment_is_not_code_anywhere() {
        check_table("comments", &[
            ("echo x >f.txt\n(\n  # Steps: 1) build; rm f.txt\n  echo b\n)\nls", "b\nf.txt\n", 0),
            ("out=$(\n  # 1) list; touch pwned\n  echo a\n); echo \"$out\"; ls", "a\n", 0),
            ("cat <<EOF\n$( # 1) list; touch pwned\necho a) # text\nEOF\nls", "a # text\n", 0),
            ("(echo a && ls # :) ; touch pwned\n)\nls", "a\n", 0),
            ("(\n  # don't stop\n  echo ok\n)\nprintf '%s\\n' 'a) first; b) second'", "ok\na) first; b) second\n", 0),
            ("x=\"$( # it's a list\necho a)\"; echo $x 'x) y; z'", "a x) y; z\n", 0),
            ("(\necho a\n# 2) do it\necho b\n)>o\ncat o", "a\nb\n", 0),
            ("(echo a && # c)\necho b)>o; cat o", "a\nb\n", 0),
            ("x=`(echo a # 1) b; touch pwned\necho b)`; echo \"$x\"; ls", "a\nb\n", 0),
            ("echo \"`echo \\`echo b # x\\` c # d`\" e", "b c e\n", 0),
            ("echo ${x:-$(echo a # 1) b; touch pwned\n)}; ls", "a\n", 0),
            ("echo $(( $( (echo 1 # a); touch pwned; (c\n) ) + 1 )); ls", "2\n", 0),
            ("echo $(( $(echo 1 # it's <<X\n) + 1 )); echo 'a; b'", "2\na; b\n", 0),
            ("echo a;#b)\necho c|# <<X d\ncat;echo e&&#f\necho g;(#h\necho i);", "a\nc\ne\ng\ni\n", 0),
            ("echo a \\\n# c \\\necho b # $(touch pwned) `touch pwned` <<EOF\nls", "a\nb\n", 0),
            ("echo a#b '#' \"#\" \\# \\ #c x${x#a}# $(echo a)#b $((1+2))#", "a#b # # #  #c x# a#b 3#\n", 0),
            ("echo a # c\r\necho b", "a\nb\n", 0),
        ])
        .await;
    }

    /// What `rewrite_shell_words_into` leaves alone on Windows goes to deno unchanged.
    #[test]
    fn substitutions_that_deno_cannot_run_are_ours() {
        for (cmd, ours) in [
            ("$( (a | b) | c)", true),
            ("$( (a | b) >&2)", true),
            ("$( ( (x && a | b; c); d) | e)", true),
            ("x{y,$( (a | b) | c)}", true),
            ("$(V=1 a >f 2>&1)", true),
            ("$( (a; b) | c | d)", false),
        ] {
            let lowered = lower_command(&format!("echo {cmd}"), &RewriteTable::default()).unwrap();
            let list = parse_lowered(&lowered).unwrap();
            let Sequence::Pipeline(Pipeline { inner: PipelineInner::Command(command), .. }) = &list.items[0].sequence else {
                panic!("{cmd}");
            };
            assert_eq!(cmd_needs_bash_rewrite(command, false), ours, "{cmd}");
        }
    }

    /// The parser would run a part of these as a command of its own.
    #[tokio::test]
    async fn text_is_not_taken_for_a_command() {
        let dir = std::env::temp_dir().join(format!("fastsh_not_a_command_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for bad in [
            "echo a (echo >pwned)",
            "echo a(echo >pwned)",
            r"echo a\$(echo >pwned)",
            r#"echo "$(echo a\$(echo >pwned))""#,
            "echo ${N:-x} `echo a (echo >pwned)`",
            "echo a >f(echo >pwned)",
            "echo a >f b (echo >pwned)",
            "echo a 2>&1echo >pwned",
            "V=1 (echo >pwned)",
            "V=(echo >pwned)",
            ">f (echo >pwned)",
            "(echo a) echo >pwned",
            "(echo a) >f echo >pwned",
            "(echo a) >f 2>g echo >pwned",
            "f() { echo >pwned; }",
            "cd nowhere && { echo a; echo >pwned; }",
            "[[ a || echo >pwned ]]",
            "((a > pwned))",
            "case a in a) echo >pwned;; esac",
            "cat <<EOF (echo >pwned)\nx\nEOF",
            "(cat) <<EOF echo >pwned\nx\nEOF",
        ] {
            for cmd in [bad.to_string(), format!("echo >pwned; {bad}"), format!("({bad}\n)")] {
                let err = run_command(&cmd, dir.to_str(), None).await.unwrap_err().to_string();
                assert!(err.contains("shell parse error"), "{cmd:?}: {err}");
                assert!(!dir.join("pwned").exists(), "{cmd:?}");
            }
        }

        // The line and the text of an error are those of the command.
        let err = run_command("echo a; echo b\necho c; if x; then y; fi", None, None).await.unwrap_err();
        assert!(err.to_string().contains("(line 2)\n  if x; then y; fi\n"), "{err}");

        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for cmd in ["echo a > ../pwned b", "> ../pwned echo a", "cat < ../secret -n", "(echo a > ../pwned b)"] {
            let out = run_command_with_root(cmd, root.to_str(), None, Some(&root)).await.unwrap();
            assert!(out.exit_code != 0 && out.stderr.contains("[blocked by --root"), "{cmd}: {out:?}");
            assert!(!dir.join("pwned").exists(), "{cmd}");
        }
        let out = run_command_with_root("echo a >f b; cat <f -", root.to_str(), None, Some(&root)).await.unwrap();
        assert_eq!((&*out.stdout, out.exit_code), ("a b\n", 0), "{}", out.stderr);

        let job = BatchJob {
            id: None,
            cmd: "echo a >f touch pwned && cat f".into(),
            after: vec![],
            cwd: dir.to_str().map(str::to_string),
            timeout_ms: None,
            after_any: vec![],
        };
        let out = run_batch(vec![job], None).await;
        assert_eq!(out.results[0].as_ref().unwrap().stdout, "a touch pwned\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
