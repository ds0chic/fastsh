//! Heredocs (`<<EOF`, `<<-EOF`) and here-strings (`<<< word`).
//!
//! `deno_task_shell` knows neither. `lift_heredocs` runs before every other
//! pass. It moves each text into the `RewriteTable` and leaves an ordinary input
//! redirect, `<__fastsh_here_<idx>`, in its place. So no later pass can take the
//! text for shell syntax, a path, a tilde or a glob, and the command line around
//! it runs as written. The text is expanded when the redirect is applied.
//!
//! It also drops the comments, so that no later pass can take their text for code.
use std::borrow::Cow;

use deno_task_shell::parser::{self, WordPart};

use super::preprocess::{
    check_lifted, check_substitution, drops_backslash, find_arith_close, find_backtick_close,
    is_shell_op_byte, mr_next_len, mr_skip_sq, mr_skip_ws, native_word_prefix, parse_param_spec,
    unescape_backtick_body, RewriteEntry, RewriteTable, MAX_SHELL_NEST_DEPTH, PARSER_ESCAPES,
};

const HERE_MARKER: &str = "__fastsh_here_";

/// A part of a heredoc or here-string. Expansions were already lifted themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HerePart {
    Text(String),
    Var(String),
    /// The body of `${...}`.
    Param { body: String, quoted: bool },
    /// `$(...)` or `$((...))`.
    Command(String),
    Home,
}

/// The table index if `raw` is a redirect target that `lift_heredocs` wrote.
pub(super) fn here_marker(raw: &str) -> Option<usize> {
    raw.strip_prefix(HERE_MARKER)?.parse().ok()
}

pub(super) fn here_word(word: &parser::Word) -> Option<usize> {
    match word.parts().as_slice() {
        [WordPart::Text(raw)] => here_marker(raw),
        _ => None,
    }
}

pub(super) struct HereDelimiter {
    text: String,
    strip_tabs: bool,
    pub quoted: bool,
    pub end: usize,
}

/// Parses the operator at `src[at..]`, which starts with `<<`, and its delimiter.
pub(super) fn parse_here_delimiter(src: &str, at: usize) -> Result<HereDelimiter, String> {
    let bytes = src.as_bytes();
    let strip_tabs = bytes.get(at + 2) == Some(&b'-');
    let start = mr_skip_ws(src, at + 2 + usize::from(strip_tabs));
    let mut text = String::new();
    let mut quoted = false;
    let mut i = start;
    while i < bytes.len() && !is_shell_op_byte(bytes[i]) {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                quoted = true;
                i += 1;
                loop {
                    match bytes.get(i) {
                        None | Some(b'\n') => {
                            return Err("shell parse error: unclosed quote in heredoc delimiter".into())
                        }
                        Some(&b) if b == quote => break,
                        Some(b'\\') if quote == b'"' && matches!(bytes.get(i + 1), Some(b'"' | b'\\' | b'$' | b'`')) => i += 1,
                        _ => {}
                    }
                    let len = mr_next_len(src, i);
                    text.push_str(&src[i..i + len]);
                    i += len;
                }
                i += 1;
                continue;
            }
            b'\\' if i + 1 < bytes.len() => {
                quoted = true;
                i += 1;
            }
            b'`' | b'$' if bytes[i] == b'`' || matches!(bytes.get(i + 1), Some(b'(' | b'{' | b'\'' | b'"')) => {
                return Err("shell parse error: unsupported heredoc delimiter; use a plain word such as EOF".into());
            }
            _ => {}
        }
        let len = mr_next_len(src, i);
        text.push_str(&src[i..i + len]);
        i += len;
    }
    if i == start || (start < bytes.len() && bytes[start] == b'#') {
        return Err("shell parse error: heredoc `<<` needs a delimiter".into());
    }
    Ok(HereDelimiter { text, strip_tabs, quoted, end: i })
}

/// Reads the body that starts at `start`. Returns it with the index after the
/// delimiter line. As in bash, `EOF)` also ends a heredoc inside `$(...)`, and
/// without quotes `\<newline>` joins lines before the delimiter is looked for.
pub(super) fn read_here_body(
    src: &str,
    start: usize,
    delim: &HereDelimiter,
    in_substitution: bool,
) -> Result<(String, usize), String> {
    let mut body = String::new();
    let mut rest = &src[start..];
    while !rest.is_empty() {
        let mut line_start = 0;
        let mut line = Cow::Borrowed("");
        loop {
            if line.is_empty() {
                if delim.strip_tabs {
                    rest = rest.trim_start_matches('\t');
                }
                line_start = src.len() - rest.len();
            }
            let (raw, next) = rest.split_once('\n').unwrap_or((rest, ""));
            let had_newline = raw.len() < rest.len();
            rest = next;
            let backslashes = raw.len() - raw.trim_end_matches('\\').len();
            let joined = had_newline && !delim.quoted && backslashes % 2 == 1;
            let text = if joined { &raw[..raw.len() - 1] } else { raw };
            if line.is_empty() {
                line = Cow::Borrowed(text);
            } else {
                line.to_mut().push_str(text);
            }
            if !joined {
                if line.strip_suffix('\r').unwrap_or(&line) == delim.text {
                    return Ok((body, src.len() - rest.len()));
                }
                if in_substitution
                    && line.strip_prefix(&*delim.text).is_some_and(|tail| tail.trim_start().starts_with(')'))
                    && src[line_start..].starts_with(&*delim.text)
                {
                    return Ok((body, line_start + delim.text.len()));
                }
                body.push_str(&line);
                if had_newline {
                    body.push('\n');
                }
                break;
            }
        }
    }
    Err(format!(
        "shell parse error: heredoc is not terminated; no line after it is exactly `{}`",
        delim.text
    ))
}

/// The length of the joined line end `\<newline>` that `bytes` starts with, or 0.
fn joined_line(bytes: &[u8]) -> usize {
    if bytes.starts_with(b"\\\n") {
        2
    } else if bytes.starts_with(b"\\\r\n") {
        3
    } else {
        0
    }
}

fn has_joined_line(src: &str) -> bool {
    memchr::memchr_iter(b'\\', src.as_bytes()).any(|i| joined_line(&src.as_bytes()[i..]) != 0)
}

/// Whether `src` may hold a comment: a `#` at the start of a word.
fn may_have_comment(src: &str) -> bool {
    let bytes = src.as_bytes();
    memchr::memchr_iter(b'#', bytes).any(|i| i == 0 || bytes[i - 1] == b'`' || is_shell_op_byte(bytes[i - 1]))
}

/// The shell text of a backtick body that must become `$(...)` here. Its escapes come
/// off once before it is read as shell; the parser does that for `` \` `` alone. On
/// Windows they stay, as `\\` can start a UNC path there.
fn rewritten_backtick_body(raw: &str, in_dq: bool) -> Option<String> {
    if raw.contains("<<")
        || raw.contains(HERE_MARKER)
        || has_joined_line(raw)
        || (cfg!(unix) && raw.contains('\\'))
    {
        return Some(unescape_backtick_body(raw, in_dq));
    }
    may_have_comment(raw).then(|| raw.replace("\\`", "`"))
}

/// Moves every heredoc and here-string of `cmd` into `table`. Also drops comments and
/// joins lines that end in `\`, so that every later pass sees one line of code.
pub(super) fn lift_heredocs<'a>(cmd: &'a str, table: &RewriteTable) -> Result<Cow<'a, str>, String> {
    if !cmd.contains("<<")
        && !cmd.contains(HERE_MARKER)
        && !has_joined_line(cmd)
        && !may_have_comment(cmd)
        && !(cfg!(unix) && cmd.contains('`') && cmd.contains('\\'))
    {
        return Ok(Cow::Borrowed(cmd));
    }
    let mut out = String::with_capacity(cmd.len() + 32);
    lift_list(cmd, 0, false, 0, false, table, &mut out)?;
    check_lifted(&out, 0)?;
    Ok(Cow::Owned(out))
}

/// `cmd` without its here texts and comments, to look at but not to run. A command that
/// would not parse comes back as it is.
pub(crate) fn without_here_texts(cmd: &str) -> Cow<'_, str> {
    lift_heredocs(cmd, &RewriteTable::default()).unwrap_or(Cow::Borrowed(cmd))
}

fn check_depth(depth: usize) -> Result<(), String> {
    if depth > MAX_SHELL_NEST_DEPTH {
        return Err(format!(
            "shell parse error: command nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
        ));
    }
    Ok(())
}

fn copy(src: &str, from: usize, to: usize, out: &mut String) -> usize {
    out.push_str(&src[from..to]);
    to
}

/// Copies the command list at `src[i..]` to `out` without its here texts and comments,
/// up to the end or, in a substitution, up to its `)`. Returns the index of that end.
/// `in_text` says that the list is part of a here text.
fn lift_list(
    src: &str,
    start: usize,
    in_substitution: bool,
    depth: usize,
    in_text: bool,
    table: &RewriteTable,
    out: &mut String,
) -> Result<usize, String> {
    check_depth(depth)?;
    let bytes = src.as_bytes();
    let mut i = start;
    let mut parens = 0usize;
    let mut pending: Vec<(HereDelimiter, usize)> = Vec::new();
    let mut word_start = None;
    while i < bytes.len() {
        let word = word_start;
        word_start = (!is_shell_op_byte(bytes[i])).then(|| word.unwrap_or(i));
        match bytes[i] {
            b'\'' => i = copy(src, i, mr_skip_sq(src, i), out),
            b'"' => i = lift_double_quoted(src, i, depth, in_text, table, out)?,
            b'$' | b'`' => i = lift_expansion(src, i, false, depth, in_text, table, out)?.0,
            b'\\' if joined_line(&bytes[i..]) != 0 => {
                word_start = word;
                i += joined_line(&bytes[i..]);
            }
            b'\\' if i + 1 < bytes.len() => i = copy(src, i, i + 1 + mr_next_len(src, i + 1), out),
            b'#' if word.is_none() => i = src[i..].find('\n').map_or(src.len(), |n| i + n),
            b'(' => {
                parens += 1;
                i = copy(src, i, i + 1, out);
            }
            b')' if parens > 0 => {
                parens -= 1;
                i = copy(src, i, i + 1, out);
            }
            b')' if in_substitution => break,
            b'<' if src[i..].starts_with("<<") => {
                check_here_fd(word.map_or("", |w| &src[w..i]), out)?;
                let idx = table.push(RewriteEntry::Here(Vec::new()));
                if src[i..].starts_with("<<<") {
                    let (parts, end) = lift_here_string(src, i + 3, depth, table, cfg!(windows))?;
                    table.set_here(idx, parts);
                    i = end;
                } else {
                    let delim = parse_here_delimiter(src, i)?;
                    i = delim.end;
                    pending.push((delim, idx));
                }
                out.push_str(&format!("<{HERE_MARKER}{idx} "));
            }
            b'<' | b'>' => {
                let target = i + 1 + usize::from(src[i..].starts_with(">|"));
                if src[mr_skip_ws(src, target)..].starts_with(HERE_MARKER) {
                    return Err(format!("shell parse error: the file name `{HERE_MARKER}...` is reserved for fastsh"));
                }
                i = copy(src, i, i + 1, out);
            }
            b'\n' => {
                i = copy(src, i, i + 1, out);
                for (delim, idx) in pending.drain(..) {
                    let (body, end) = read_here_body(src, i, &delim, in_substitution)?;
                    let parts = if delim.quoted {
                        vec![HerePart::Text(body)]
                    } else {
                        split_body(&body, depth, table)?
                    };
                    table.set_here(idx, parts);
                    i = end;
                }
            }
            _ => i = copy(src, i, i + mr_next_len(src, i), out),
        }
    }
    if let Some((delim, _)) = pending.first() {
        return Err(format!(
            "shell parse error: heredoc `{}` has no body on the lines after its command",
            delim.text
        ));
    }
    Ok(i)
}

/// Only fd 0 can take a here text. Drops an explicit `0` that `out` ends with.
fn check_here_fd(word: &str, out: &mut String) -> Result<(), String> {
    if word == "0" {
        out.pop();
    } else if (!word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()))
        || (word.starts_with('{') && word.ends_with('}') && word.len() > 2)
    {
        return Err(format!("shell parse error: unsupported redirection `{word}<<`; a heredoc or here-string can only be standard input"));
    }
    Ok(())
}

fn lift_double_quoted(
    src: &str,
    start: usize,
    depth: usize,
    in_text: bool,
    table: &RewriteTable,
    out: &mut String,
) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let mut i = copy(src, start, start + 1, out);
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Ok(copy(src, i, i + 1, out)),
            b'$' | b'`' => i = lift_expansion(src, i, true, depth, in_text, table, out)?.0,
            b'\\' if i + 1 < bytes.len() => i = copy(src, i, i + 1 + mr_next_len(src, i + 1), out),
            _ => i = copy(src, i, i + mr_next_len(src, i), out),
        }
    }
    Ok(i)
}

/// Copies one expansion, or a plain `$`. Returns its end and whether it is closed.
/// The parser reports an unclosed one. The parser also reports what it does not
/// support, but not `in_text`: there nothing parses the expansion until it runs,
/// when earlier commands have run and the target file is empty. So check it here.
fn lift_expansion(
    src: &str,
    start: usize,
    in_dq: bool,
    depth: usize,
    in_text: bool,
    table: &RewriteTable,
    out: &mut String,
) -> Result<(usize, bool), String> {
    let bytes = src.as_bytes();
    let rest = &src[start..];
    if rest.starts_with('`') {
        let Some(close) = find_backtick_close(bytes, start) else {
            return Ok((copy(src, start, src.len(), out), false));
        };
        let raw = &src[start + 1..close];
        if let Some(body) = rewritten_backtick_body(raw, in_dq) {
            // The text could not be put back between backticks as it is.
            let from = out.len();
            out.push_str("$( ");
            lift_list(&body, 0, false, depth + 1, in_text, table, out)?;
            out.push_str("\n)");
            if in_text {
                check_substitution(&out[from..])?;
            }
            return Ok((close + 1, true));
        }
        if in_text {
            check_substitution(&format!("$( {raw}\n)"))?;
        }
        return Ok((copy(src, start, close + 1, out), true));
    }
    if rest.starts_with("$((") {
        if let Some(end) = find_arith_close(src, start) {
            check_depth(depth)?;
            let from = out.len();
            let inner = &src[..end - 2];
            let mut i = copy(src, start, start + 3, out);
            while i < inner.len() {
                i = match bytes[i] {
                    b'$' | b'`' => lift_expansion(inner, i, in_dq, depth + 1, in_text, table, out)?.0,
                    _ => copy(src, i, i + mr_next_len(src, i), out),
                };
            }
            copy(src, i, end, out);
            if out[from..].contains(HERE_MARKER) {
                return Err("shell parse error: unsupported heredoc (<<) inside an arithmetic expansion".into());
            }
            if in_text {
                check_substitution(&out[from..])?;
            }
            return Ok((end, true));
        }
    }
    if rest.starts_with("$(") {
        let from = out.len();
        copy(src, start, start + 2, out);
        let end = lift_list(src, start + 2, true, depth + 1, in_text, table, out)?;
        let closed = end < src.len();
        let end = copy(src, end, end + usize::from(closed), out);
        if in_text && closed {
            check_substitution(&out[from..])?;
        }
        return Ok((end, closed));
    }
    if !rest.starts_with("${") {
        return Ok((copy(src, start, start + 1, out), true));
    }
    check_depth(depth)?;
    let mut i = copy(src, start, start + 2, out);
    while i < bytes.len() {
        match bytes[i] {
            b'}' => return Ok((copy(src, i, i + 1, out), true)),
            b'\'' if !in_dq => i = copy(src, i, mr_skip_sq(src, i), out),
            b'"' => i = lift_double_quoted(src, i, depth + 1, in_text, table, out)?,
            b'$' | b'`' => i = lift_expansion(src, i, in_dq, depth + 1, in_text, table, out)?.0,
            b'\\' if i + 1 < bytes.len() => i = copy(src, i, i + 1 + mr_next_len(src, i + 1), out),
            _ => i = copy(src, i, i + mr_next_len(src, i), out),
        }
    }
    Ok((i, false))
}

fn push_text(parts: &mut Vec<HerePart>, text: &str) {
    if let Some(HerePart::Text(last)) = parts.last_mut() {
        last.push_str(text);
    } else {
        parts.push(HerePart::Text(text.to_string()));
    }
}

/// Splits an unquoted heredoc body. `\` only escapes `$`, `` ` `` and `\` there
/// (`read_here_body` already joined lines), and quotes are ordinary characters.
fn split_body(body: &str, depth: usize, table: &RewriteTable) -> Result<Vec<HerePart>, String> {
    let bytes = body.as_bytes();
    let mut parts = Vec::new();
    let mut i = 0usize;
    let mut text_start = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if matches!(bytes.get(i + 1), Some(b'$' | b'`' | b'\\')) => {
                push_text(&mut parts, &body[text_start..i]);
                text_start = i + 1;
                i += 2;
            }
            b'$' | b'`' => {
                push_text(&mut parts, &body[text_start..i]);
                i = split_expansion(body, i, true, false, depth, table, &mut parts)?;
                text_start = i;
            }
            _ => i += 1,
        }
    }
    push_text(&mut parts, &body[text_start..]);
    Ok(parts)
}

/// Reads the word of a here-string and adds its newline. Unlike other words it
/// is never split, globbed or brace-expanded.
fn lift_here_string(
    src: &str,
    at: usize,
    depth: usize,
    table: &RewriteTable,
    windows: bool,
) -> Result<(Vec<HerePart>, usize), String> {
    let bytes = src.as_bytes();
    let start = mr_skip_ws(src, at);
    let mut parts = Vec::new();
    let mut i = start;
    // As in `preprocess_command`: outside quotes `C:\dir` becomes `C:/dir`.
    let native = windows && native_word_prefix(&bytes[start..]);
    if native && bytes[start] == b'\\' {
        push_text(&mut parts, "//");
        i += 2;
    }
    let mut in_dq = false;
    let mut tilde_at = start;
    while i < bytes.len() && (in_dq || !is_shell_op_byte(bytes[i])) {
        match bytes[i] {
            b'"' => {
                in_dq = !in_dq;
                i += 1;
            }
            b'\'' if !in_dq => {
                let end = mr_skip_sq(src, i);
                if end == i + 1 || bytes[end - 1] != b'\'' {
                    return Err("shell parse error: unclosed quote in here-string".into());
                }
                push_text(&mut parts, &src[i + 1..end - 1]);
                i = end;
            }
            b'\\' if i + 1 < bytes.len() => {
                let len = mr_next_len(src, i + 1);
                let escaped = &src[i + 1..i + 1 + len];
                if !in_dq && native && !matches!(escaped, "\\" | "\n") {
                    push_text(&mut parts, "/");
                    i += 1;
                    continue;
                }
                // `src\main.rs`, where `preprocess_command` keeps it too.
                if windows
                    && !in_dq
                    && !escaped.starts_with(PARSER_ESCAPES)
                    && escaped != "\\"
                    && !drops_backslash(&src[start..i], &src[i + 1..], true)
                {
                    push_text(&mut parts, "\\");
                }
                if in_dq && !matches!(escaped, "$" | "`" | "\"" | "\\" | "\n") {
                    push_text(&mut parts, "\\");
                }
                if escaped != "\n" {
                    push_text(&mut parts, escaped);
                }
                i += 1 + len;
            }
            b'$' | b'`' => {
                i = split_expansion(src, i, in_dq, true, depth, table, &mut parts)?;
            }
            b'~' if !in_dq && i == tilde_at => {
                match bytes.get(i + 1) {
                    None | Some(b'/' | b':') => parts.push(HerePart::Home),
                    Some(&b) if is_shell_op_byte(b) => parts.push(HerePart::Home),
                    Some(b'\'' | b'"' | b'\\' | b'$' | b'`') => push_text(&mut parts, "~"),
                    Some(_) => return Err("shell parse error: unsupported tilde expansion in here-string; quote the `~`".into()),
                }
                i += 1;
            }
            b => {
                let len = mr_next_len(src, i);
                push_text(&mut parts, &src[i..i + len]);
                i += len;
                if b == b':' && !in_dq {
                    tilde_at = i;
                }
            }
        }
    }
    if in_dq {
        return Err("shell parse error: unclosed quote in here-string".into());
    }
    if i == start || bytes[start] == b'#' {
        return Err("shell parse error: here-string `<<<` needs a word".into());
    }
    push_text(&mut parts, "\n");
    Ok((parts, i))
}

/// Adds the expansion at `src[at..]` to `parts`. `quoted` text follows the rules
/// inside double quotes. `in_word` tells a here-string from a heredoc body.
fn split_expansion(
    src: &str,
    at: usize,
    quoted: bool,
    in_word: bool,
    depth: usize,
    table: &RewriteTable,
    parts: &mut Vec<HerePart>,
) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let rest = &src[at..];
    let unclosed = |what: &str| Err(format!("shell parse error: unclosed {what} in a heredoc or here-string; escape it or quote the delimiter for literal text"));
    if rest.starts_with('`') {
        let Some(close) = find_backtick_close(bytes, at) else {
            return unclosed("backtick");
        };
        let mut command = String::from("$( ");
        let inner = unescape_backtick_body(&src[at + 1..close], in_word && quoted);
        lift_list(&inner, 0, false, depth + 1, true, table, &mut command)?;
        command.push_str("\n)");
        check_lifted(&command, depth + 1)?;
        check_substitution(&command)?;
        parts.push(HerePart::Command(command));
        return Ok(close + 1);
    }
    if rest.starts_with("$(") || rest.starts_with("${") {
        let mut lifted = String::new();
        let (end, closed) = lift_expansion(src, at, quoted, depth, true, table, &mut lifted)?;
        if !closed {
            return unclosed(&rest[..2]);
        }
        check_lifted(&lifted, depth + 1)?;
        if rest.starts_with("${") {
            let body = &lifted[2..lifted.len() - 1];
            parse_param_spec(body)?;
            parts.push(HerePart::Param { body: body.to_string(), quoted });
        } else {
            parts.push(HerePart::Command(lifted));
        }
        return Ok(end);
    }
    let next = bytes.get(at + 1).copied();
    match next {
        Some(b) if b.is_ascii_alphabetic() || b == b'_' => {
            let len = src[at + 1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let name = &src[at + 1..at + 1 + len];
            if name == "_" {
                return unsupported_parameter(name);
            }
            parts.push(HerePart::Var(name.to_string()));
            Ok(at + 1 + len)
        }
        Some(b'?') => {
            parts.push(HerePart::Var("?".into()));
            Ok(at + 2)
        }
        // A command here never has positional parameters.
        Some(b'1'..=b'9' | b'@' | b'*') => Ok(at + 2),
        Some(b'#') => {
            push_text(parts, "0");
            Ok(at + 2)
        }
        Some(b @ (b'0' | b'$' | b'!' | b'-' | b'[')) => unsupported_parameter(&char::from(b).to_string()),
        Some(b @ (b'\'' | b'"')) if in_word && !quoted => unsupported_parameter(&char::from(b).to_string()),
        _ => {
            push_text(parts, "$");
            Ok(at + 1)
        }
    }
}

fn unsupported_parameter<T>(name: &str) -> Result<T, String> {
    Err(format!(
        "shell parse error: `${name}` is not supported in a heredoc or here-string; write `\\${name}` or quote the delimiter for literal text"
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::shell::{
        run_batch, run_command, run_command_with_root,
        run_command_with_root_cancel, BatchJob, CancelHandle,
    };
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fastsh_here_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn sub(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Command, stdout and exit code, as printed by bash 5.2.
    const BASH: &[(&str, &str, i32)] = &[
        ("cat <<EOF\nplain\nEOF", "plain\n", 0),
        ("cat <<'EOF'\n$HOME `x` $(y) ${z.q} \\$ \\\\ \"d\" 's'\nEOF", "$HOME `x` $(y) ${z.q} \\$ \\\\ \"d\" 's'\n", 0),
        ("cat <<\"EOF\"\n$HOME \\\\\nEOF", "$HOME \\\\\n", 0),
        ("cat <<\\EOF\n$HOME \\\\\nEOF", "$HOME \\\\\n", 0),
        ("cat <<E'O'F\n$HOME\nEOF", "$HOME\n", 0),
        ("cat <<'E F'\n$HOME\nE F", "$HOME\n", 0),
        ("cat <<''\nabc\n\necho after", "abc\nafter\n", 0),
        ("cat <<\"E\\\"F\"\nabc\nE\"F\necho ok", "abc\nok\n", 0),
        ("cat <<$x\nabc\n$x\necho ok", "abc\nok\n", 0),
        ("V=1; cat <<EOF\n$V ${V} [$NOPE] ${V}x $V.txt $Vx\nEOF", "1 1 [] 1x 1.txt \n", 0),
        ("cat <<EOF\n${x:-\"a  b\"} ${x:-'q'} ${x:-a\\}b} \\\"q\\\" \"q\" 'q' \\a \\\\ \\$x \\` \\\nEOF\nEOF", "a  b 'q' a}b \\\"q\\\" \"q\" 'q' \\a \\ $x ` EOF\n", 0),
        ("cat <<EOF\n$(echo \"a\\\"b\" 'c') `echo \"x\\\\\\\\y\" \\\"z\\\"` $((2*3)) ~ * $x{a,b} a:~\nEOF", "a\"b c x\\y \"z\" 6 ~ * {a,b} a:~\n", 0),
        ("cat <<EOF\na\\\nEOF\nb\nEOF", "aEOF\nb\n", 0),
        ("cat <<EOF\na\nEO\\\nF\necho after", "a\nafter\n", 0),
        ("cat <<EOF\na\\\\\nEOF", "a\\\n", 0),
        ("cat <<EOF\n$\n$ x $% a$ $. $/ $)\nEOF", "$\n$ x $% a$ $. $/ $)\n", 0),
        ("cat <<EOF\n$1|$#|$@|$*|$12\nEOF", "|0|||2\n", 0),
        ("false; cat <<EOF\n$?\nEOF", "1\n", 0),
        ("echo $? ${?:-x}; cat <<< $?", "0 0\n0\n", 0),
        ("cat <<EOF\n$(false)\nEOF\necho $?", "\n0\n", 0),
        ("cat <<EOF\n$(printf 'a\\n\\n')|$(echo b; echo c)\nEOF", "a|b\nc\n", 0),
        ("V='a  *  b'; cat <<EOF\n$V $(echo 'x  y')\nEOF", "a  *  b x  y\n", 0),
        ("cat <<EOF\n/dev/null /c/Users C:\\\\Users C:\\Users ~/x *.txt {a,b} | & ; > f < g # no\nEOF", "/dev/null /c/Users C:\\Users C:\\Users ~/x *.txt {a,b} | & ; > f < g # no\n", 0),
        ("cat <<-EOF\n\t\ta\n\t  b\n\tc\\\n\t\td\n\tEOF", "a\n  b\nc\t\td\n", 0),
        ("cat <<-'E F'\n\ta\n \tb\n\tE F", "a\n \tb\n", 0),
        ("cat <<-EOF\n\t\\\n\tfoo\n\tEOF", "foo\n", 0),
        ("cat <<-EOF\n\\\n\t\\\n\t\tfoo\\\n\tb\n\tEOF", "foo\tb\n", 0),
        ("cat <<-EOF\n\\\n\tEOF\necho z", "z\n", 0),
        ("cat <<- EOF\n\tx\n\tEOF\necho y", "x\ny\n", 0),
        ("cat << EOF\nx\nEOF\necho y", "x\ny\n", 0),
        ("cat <<EOF\nEOF\necho empty", "empty\n", 0),
        ("cat <<EOF\n\nEOF\necho blank", "\nblank\n", 0),
        ("cat <<EOF\n EOF\nEOF \nEOFX\nEOF", " EOF\nEOF \nEOFX\n", 0),
        ("cat <<EOF >f\nin file\nEOF\ncat f; rm f", "in file\n", 0),
        ("cat >f <<EOF\nin file\nEOF\ncat f; rm f", "in file\n", 0),
        (">f cat <<EOF\nin file\nEOF\ncat f; rm f", "in file\n", 0),
        ("<<EOF cat -\nx\nEOF", "x\n", 0),
        ("cat <<EOF -\nx\nEOF", "x\n", 0),
        ("cat - <<EOF /dev/null\nx\nEOF", "x\n", 0),
        ("echo old >f; cat <<EOF >>f\nnew\nEOF\ncat f; rm f", "old\nnew\n", 0),
        ("cat <<EOF >f 2>&1\nnew\nEOF\ncat f; rm f", "new\n", 0),
        ("cat >f 2>&1 <<EOF\n$(echo err >&2)x\nEOF\ncat f; rm f", "err\nx\n", 0),
        ("cat >g <<'EOF'\nb\na\nEOF\nsort <g <<<\"$(cat)\"; rm g", "a\nb\n", 0),
        ("cat nofile - 2>/dev/null <<EOF\nx\nEOF", "x\n", 1),
        ("cat <<EOF && echo ok\nx\nEOF", "x\nok\n", 0),
        ("cat <<EOF || echo no\nx\nEOF", "x\n", 0),
        ("cat nofile 2>/dev/null <<EOF || echo no\nx\nEOF", "no\n", 0),
        ("cat <<EOF; echo z\nx\nEOF", "x\nz\n", 0),
        ("cat <<EOF;echo z\nx\nEOF", "x\nz\n", 0),
        ("cat <<EOF&&echo z\nx\nEOF", "x\nz\n", 0),
        ("cat <<EOF | tr a-z A-Z\nabc\nEOF", "ABC\n", 0),
        ("cat <<EOF|tr a-z A-Z|sort -r\nabc\nabd\nEOF", "ABD\nABC\n", 0),
        ("echo ignored | cat <<EOF\nx\nEOF", "x\n", 0),
        ("cat <<EOF | cat - <<EOG\n1\nEOF\n2\nEOG", "2\n", 0),
        ("cat <<EOF <<EOG\n1\nEOF\n2\nEOG", "2\n", 0),
        ("cat <<A; cat <<B\n1\nA\n2\nB", "1\n2\n", 0),
        ("cat <<A && cat <<B || cat <<C\n1\nA\n2\nB\n3\nC\necho end", "1\n2\nend\n", 0),
        ("cat <<EOF < /dev/null\n1\nEOF", "", 0),
        ("cat < /dev/null <<EOF\n1\nEOF", "1\n", 0),
        ("cat <<EOF <<< str\n1\nEOF", "str\n", 0),
        ("cat <<< str <<EOF\n1\nEOF", "1\n", 0),
        ("cat <<A\nx\nA\ncat <<A\ny\nA\necho done", "x\ny\ndone\n", 0),
        ("cat nofile 2>/dev/null <<'EOF' || exit 3\nx\nEOF\necho no", "", 3),
        ("cat <<'EOF'; exit 3\nx\nEOF\necho no", "x\n", 3),
        ("cat <<'EOF' && V=set\nx\nEOF\necho \"[$V]\"", "x\n[set]\n", 0),
        ("V=1 cat <<EOF\n[$V]\nEOF", "[]\n", 0),
        ("cat <<EOF\n${x:=5}\nEOF\necho \"[$x]\"", "5\n[]\n", 0),
        ("cat <<EOF\n${x:=5} $x\nEOF", "5 5\n", 0),
        ("(cat; echo z) <<EOF\nx\nEOF", "x\nz\n", 0),
        ("(cat <<EOF)\nx\nEOF", "x\n", 0),
        ("(cat <<EOF\nx\nEOF\n)", "x\n", 0),
        ("(cat <<EOF; exit 4)\nx\nEOF\necho $?", "x\n4\n", 0),
        ("(cat; echo z) <<EOF >f\nx\nEOF\ncat f; rm f", "x\nz\n", 0),
        ("(cat; echo z) <<EOF | tr x-z X-Z\nx\nEOF", "X\nZ\n", 0),
        ("x=$(cat <<'EOF'\nit's ) \"x\" $y\n  two\nEOF\n)\necho \"[$x]\"", "[it's ) \"x\" $y\n  two]\n", 0),
        ("echo \"$(cat <<'EOF'\nit's ) \"x\" $y (\n  two\nEOF\n)\"", "it's ) \"x\" $y (\n  two\n", 0),
        ("echo \"$(cat <<EOF\n\"q\" \\\"r\\\" 's' $((1+1)) $(echo n)\nEOF\n)\" tail", "\"q\" \\\"r\\\" 's' 2 n tail\n", 0),
        ("x=$(cat <<'EOF'\nbody\nEOF)\necho \"[$x]\"", "[body]\n", 0),
        ("echo $(cat <<EOF\na   b\nEOF\n) c", "a b c\n", 0),
        ("echo \"a $(echo \"b $(cat <<'EOF'\nc \")\nEOF\n) d\") e\"", "a b c \") d e\n", 0),
        ("echo `cat <<EOF\n\\`echo hi\\` x\nEOF\n`", "hi x\n", 0),
        ("echo \"`cat <<'EOF'\nhi $x\nEOF\n`\"", "hi $x\n", 0),
        ("cat <<EOF\n${x:-$(cat <<'I'\n}\nI\n)}\nEOF", "}\n", 0),
        ("cat <<EOF\n$(cat <<'I'\n) $x\nI\n)\nEOF", ") $x\n", 0),
        ("cat <<EOF\n$(cat <<I\n$((3+4))\nI\n)\nEOF", "7\n", 0),
        ("cat 0<<EOF\nzero\nEOF", "zero\n", 0),
        ("cat<<EOF\nx\nEOF", "x\n", 0),
        ("cat <<EOF # c <<X\nx\nEOF\necho ok", "x\nok\n", 0),
        ("echo '<<X' \"<<X\" \\<\\<X # <<X\necho $((1<<3))", "<<X <<X <<X\n8\n", 0),
        ("cat <<EOF \\\n && echo ok\nbody\nEOF", "body\nok\n", 0),
        ("cat <<EOF $(echo\n)\nbody\nEOF", "body\n", 0),
        ("! cat <<EOF\nx\nEOF\necho $?", "x\n1\n", 0),
        ("head -n 1 <<EOF\n1\n2\nEOF", "1\n", 0),
        ("grep b <<EOF && echo found\na\nb\nEOF", "b\nfound\n", 0),
        ("grep zz <<EOF || echo none\na\nEOF", "none\n", 0),
        ("wc -c <<EOF\né漢🙂\nEOF", "10\n", 0),
        ("sed 's/a/b/' <<EOF\naaa\nEOF", "baa\n", 0),
        ("awk '{print $2}' <<'EOF'\na b\nc d\nEOF", "b\nd\n", 0),
        ("A=cat; $A <<EOF\ndyn\nEOF", "dyn\n", 0),
        ("A=v; printf '%s\\n' $A <<EOF\ndyn\nEOF", "v\n", 0),
        ("xargs echo <<EOF\n1 2\n3\nEOF", "1 2 3\n", 0),
        ("env Q=1 cat <<EOF\nx\nEOF", "x\n", 0),
        ("tee f <<EOF >/dev/null\nx\nEOF\ncat f; rm f", "x\n", 0),
        ("cat <<EOF\r\nx y\r\nEOF\r\necho y", "x y\r\ny\n", 0),
        ("cat <<'EOF'\r\nx y\r\nEOF\r\n", "x y\r\n", 0),
        ("cat <<EOF\na\tb\n\nc\n\n\nEOF", "a\tb\n\nc\n\n\n", 0),
        ("cat <<'EOF'\n__fastsh_here_0 <__fastsh_here_0\nEOF", "__fastsh_here_0 <__fastsh_here_0\n", 0),
        ("cat <<EOF\n$(echo a | tr a b; echo ')' )\nEOF", "b\n)\n", 0),
        ("cat <<EOF\n$(echo a # it's )\n)\nEOF", "a\n", 0),
        ("cat <<EOF\n$( (echo a) )\nEOF", "a\n", 0),
        ("cat <<EOF\n$((1<<4)) $(( (1+2)*3 )) $((V+1))\nEOF", "16 9 1\n", 0),
        ("P=a.tar.gz; cat <<EOF\n${#P} ${P%.gz} ${P%%.*} ${P#*.} ${P##*.} ${P:+y} ${N:+y}\nEOF", "8 a.tar a tar.gz gz y \n", 0),
        ("cat <<EOF\n${N:?no}\nEOF\necho after", "after\n", 0),
        ("cat <<EOF\n$(echo err >&2)x\nEOF", "x\n", 0),
        ("cat <<<x", "x\n", 0),
        ("cat <<< x", "x\n", 0),
        ("cat <<< 'a  b'", "a  b\n", 0),
        ("cat <<< \"a  b\"", "a  b\n", 0),
        ("cat <<< a\\ b", "a b\n", 0),
        ("cat <<< a\\\\b", "a\\b\n", 0),
        ("V='a  b'; cat <<< $V", "a  b\n", 0),
        ("V='*'; cat <<< $V", "*\n", 0),
        ("cat <<< *", "*\n", 0),
        ("cat <<< {a,b}", "{a,b}\n", 0),
        ("cat <<< $NOPE", "\n", 0),
        ("cat <<< ''", "\n", 0),
        ("cat <<< \"\"", "\n", 0),
        ("cat <<< '~'", "~\n", 0),
        ("cat <<< \"~\"", "~\n", 0),
        ("cat <<< x~", "x~\n", 0),
        ("cat <<< a=~", "a=~\n", 0),
        ("cat <<< \\~", "~\n", 0),
        ("cat <<< '$x'", "$x\n", 0),
        ("cat <<< \\$x", "$x\n", 0),
        ("cat <<< \"\\$x \\\" \\\\ \\a \\` '\"", "$x \" \\ \\a ` '\n", 0),
        ("cat <<< 'a'\"b\"c$((1+1))$(echo d)`echo e`${N:-f}", "abc2def\n", 0),
        ("cat <<< $(echo a   b)", "a b\n", 0),
        ("cat <<< \"$(printf 'a\\nb\\n\\n')\"", "a\nb\n", 0),
        ("cat <<< \"a\nb\"", "a\nb\n", 0),
        ("cat <<< 'a\nb'", "a\nb\n", 0),
        ("cat <<< a\\\nb", "ab\n", 0),
        ("cat <<< a && echo ok", "a\nok\n", 0),
        ("cat <<< a;echo ok", "a\nok\n", 0),
        ("cat <<< a | tr a b", "b\n", 0),
        ("echo x | cat <<< y", "y\n", 0),
        ("cat <<< a <<< b", "b\n", 0),
        ("cat <<< a > f; cat f; rm f", "a\n", 0),
        ("cat > f <<< a; cat f; rm f", "a\n", 0),
        ("<<< a cat", "a\n", 0),
        ("cat <<< a -", "a\n", 0),
        ("(cat <<< hi)", "hi\n", 0),
        ("x=$(cat <<< hi); echo \"[$x]\"", "[hi]\n", 0),
        ("(cat; echo z) <<< hi", "hi\nz\n", 0),
        ("cat 0<<< z", "z\n", 0),
        ("grep -o a0<<< a0", "a0\n", 0),
        ("cat <<< -n", "-n\n", 0),
        ("cat <<< /c/foo", "/c/foo\n", 0),
        ("cat <<< /dev/null", "/dev/null\n", 0),
        ("cat <<< C:\\\\x", "C:\\x\n", 0),
        ("V=1 cat <<< [$V]", "[]\n", 0),
        ("V=0; V=1 cat <<< [$V]", "[0]\n", 0),
        ("cat <<< a;V=2;echo $V", "a\n2\n", 0),
        ("cat <<< \"${N:-\"q r\"}\"", "q r\n", 0),
        ("cat <<< ${N:-'q r'}", "q r\n", 0),
        ("cat <<< ${N:-\"q  r\"}", "q  r\n", 0),
        ("cat <<< \"$(cat <<'EOF'\nin ner\nEOF\n)\"", "in ner\n", 0),
        ("cat <<EOF\n$(cat <<< \"x  y\")\nEOF", "x  y\n", 0),
        ("cat <<< a#b", "a#b\n", 0),
        ("cat <<< \"a\" # c", "a\n", 0),
        ("cat <<< $1x$2", "x\n", 0),
        ("cat <<< é", "é\n", 0),
        ("wc -l <<< \"a\nb\"", "2\n", 0),
        ("jq -r .a <<< '{\"a\":\"ok\"}'", "ok\n", 0),
        ("cat <<< a$", "a$\n", 0),
        ("cat <<< \"a$\"", "a$\n", 0),
        ("cat <<< a[1]?", "a[1]?\n", 0),
        ("cat <<< a\tb", "", 1),
        ("cat <<< a,b=c%d@e", "a,b=c%d@e\n", 0),
        ("cat $(echo -)<<EOF\nx\nEOF", "x\n", 0),
        ("echo $(echo 1)0<<<x", "10\n", 0),
        ("echo a\\ 0<<<x", "a 0\n", 0),
        ("echo up >f; mkdir sub; cd sub <<EOF\nx\nEOF\ncat ../f", "up\n", 0),
        ("mkdir sub; echo in >sub/g; cat >f <<'EOF' && cd sub\nx\nEOF\ncat g ../f", "in\nx\n", 0),
        ("cat <<EOF \\\n# c <<X\nx\nEOF", "x\n", 0),
        ("cat \\\n0<<EOF\nx\nEOF", "x\n", 0),
        ("cat <<EOF \\\n  >f \\\n  2>&1\nx\nEOF\ncat f; rm f", "x\n", 0),
    ];

    /// The same with programs that Windows does not have.
    #[cfg(unix)]
    const BASH_UNIX: &[(&str, &str, i32)] = &[
        ("cat <<EOF && export V=e\nx\nEOF\nsh -c 'echo $V'", "x\ne\n", 0),
        ("V=0; V=1 sh -c 'echo $V; cat' <<EOF\n[$V]\nEOF", "1\n[0]\n", 0),
        ("V=0; W=5; V=$W sh -c 'echo $V; cat' <<EOF >f\n[$V]\nEOF\ncat f; rm f", "5\n[0]\n", 0),
        ("bash <<'EOF'\nfor i in 1 2; do echo $i; done\nEOF", "1\n2\n", 0),
        ("bash -s x y <<'EOF'\necho \"$2 $1\"\nEOF", "y x\n", 0),
        ("sh -c 'printf \"%s\" \"$1\"' _ \"$(cat <<'EOF'\nfix: it's (a) \"test\"\n\n- $HOME `x` \\n ~ *\n\nCo-Authored-By: X <x@y>\nEOF\n)\"", "fix: it's (a) \"test\"\n\n- $HOME `x` \\n ~ *\n\nCo-Authored-By: X <x@y>", 0),
    ];

    /// Keeps the tables honest where a current bash is at hand.
    #[cfg(target_os = "linux")]
    fn bash(cmd: &str, cwd: &std::path::Path) -> Option<(String, i32)> {
        let run = |script: &str| {
            std::process::Command::new("bash")
                .args(["-c", script])
                .current_dir(cwd)
                .stdin(std::process::Stdio::null())
                .output()
                .ok()
        };
        run("((BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 2))").filter(|o| o.status.success())?;
        let out = run(cmd)?;
        Some((String::from_utf8(out.stdout).unwrap(), out.status.code().unwrap()))
    }

    pub(in crate::shell) async fn check_table(name: &str, table: &[(&str, &str, i32)]) {
        let base = TempDir::new(name);
        for (i, &(cmd, stdout, code)) in table.iter().enumerate() {
            let cwd = base.sub(&format!("{i}"));
            let out = run_command(cmd, cwd.to_str(), Some(20_000))
                .await
                .unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
            assert_eq!((&*out.stdout, out.exit_code), (stdout, code), "{cmd:?}: {}", out.stderr);
            #[cfg(target_os = "linux")]
            if let Some(real) = bash(cmd, &base.sub(&format!("bash{i}"))) {
                assert_eq!(real, (stdout.to_string(), code), "bash {cmd:?}");
            }
        }
    }

    #[tokio::test]
    async fn here_texts_match_bash() {
        check_table("bash", BASH).await;
        #[cfg(unix)]
        check_table("bash_unix", BASH_UNIX).await;
    }

    #[tokio::test]
    async fn unsupported_here_texts_fail_loudly() {
        let base = TempDir::new("errors");
        for (cmd, want) in [
            ("echo no; cat <<EOF", "has no body"),
            ("echo no; cat <<EOF\nx", "not terminated"),
            ("echo no; cat <<EOF\nx\nEOF ", "not terminated"),
            ("echo no; cat <<'EOF'\nx", "not terminated"),
            ("echo no; x=$(cat <<EOF\nx\n)", "not terminated"),
            ("echo no; x=$(cat <<EOF)", "has no body"),
            ("echo no; cat <<", "needs a delimiter"),
            ("echo no; cat << # x\ny", "needs a delimiter"),
            ("echo no; cat <<$'EOF'\nx\nEOF", "unsupported heredoc delimiter"),
            ("echo no; cat <<$(x)\nx\nEOF", "unsupported heredoc delimiter"),
            ("echo no; cat <<'EOF\nx\nEOF", "unclosed quote"),
            ("echo no; cat <<<", "needs a word"),
            ("echo no; cat <<< # x", "needs a word"),
            ("echo no; cat <<< | cat", "needs a word"),
            ("echo no; cat <<< 'a", "unclosed quote"),
            ("echo no; cat <<< \"a", "unclosed quote"),
            ("echo no; cat <<< ~root", "tilde"),
            ("echo no; cat <<< $'x'", "ANSI-C"),
            ("echo no; cat <<< $\"x\"", "not supported"),
            ("echo no; cat 3<<EOF\nx\nEOF", "`3<<`"),
            ("echo no; cat 2<<< x", "`2<<`"),
            ("echo no; exec {fd}<<EOF\nx\nEOF", "`{fd}<<`"),
            ("echo no; cat <<EOF\n$$\nEOF", "`$$`"),
            ("echo no; cat <<EOF\n$!\nEOF", "`$!`"),
            ("echo no; cat <<EOF\n$0\nEOF", "`$0`"),
            ("echo no; cat <<EOF\n$-\nEOF", "`$-`"),
            ("echo no; cat <<EOF\n$_\nEOF", "`$_`"),
            ("echo no; cat <<EOF\n$[1+2]\nEOF", "`$[`"),
            ("echo no; cat <<EOF\n${1}\nEOF", "`${1}`"),
            ("echo no; cat <<EOF\n${x@Q}\nEOF", "`${x@Q}`"),
            ("echo no; cat <<EOF\n${report.title}\nEOF", "`${report.title}`"),
            ("echo no; cat <<EOF\n$(echo\nEOF", "unclosed $("),
            ("echo no; cat <<EOF\n${x\nEOF", "unclosed ${"),
            ("echo no; cat <<EOF\n`echo\nEOF", "unclosed backtick"),
            ("echo no; cat <<< $(echo (a)", "unclosed $("),
            ("echo no; echo $(( $(cat <<EOF\n1\nEOF\n) + 1 ))", "inside an arithmetic"),
            ("echo no; <<EOF\nx\nEOF", "needs one command"),
            ("echo no; V=1 <<< x", "needs one command"),
            ("echo no; { cat; } <<EOF\nx\nEOF", "needs one command"),
            ("echo no; while read l; do echo $l; done <<EOF\nx\nEOF", "reserved word"),
            ("echo no; cat < __fastsh_here_0", "reserved for fastsh"),
            ("echo no; cat <<<x > __fastsh_here_0", "reserved for fastsh"),
            ("echo no; echo hi >>__fastsh_here_0", "reserved for fastsh"),
        ] {
            let err = run_command(cmd, base.0.to_str(), None).await.unwrap_err().to_string();
            assert!(err.contains("shell parse error") && err.contains(want), "{cmd:?}: {err}");
        }

        // A here text that fails to parse must not cost the file that it goes to.
        std::fs::write(base.0.join("keep"), "old").unwrap();
        for text in [
            "$(<keep)",
            "$(if true; then echo x; fi)",
            "`if true; then echo x; fi`",
            "$((x=1))",
            "$((1/0))",
            "$(( $(for x in 1; do echo x; done) + 1 ))",
            "${x:-$(for x in 1; do echo x; done)}",
            "${x:-\"`for x in 1; do echo x; done`\"}",
            "$(echo ${x:-$(for x in 1; do echo x; done)})",
            "$(echo a >$(echo ${x:-$(for x in 1; do echo x; done)}))",
            "$(cat <<I\n$(for x in 1; do echo x; done)\nI\n)",
            "$(echo a (echo b))",
        ] {
            for cmd in [format!("cat > keep <<EOF\n{text}\nEOF"), format!("rm keep; cat <<< \"{text}\"")] {
                let err = run_command(&cmd, base.0.to_str(), None).await.unwrap_err().to_string();
                assert!(err.contains("shell parse error"), "{cmd:?}: {err}");
                assert_eq!(std::fs::read_to_string(base.0.join("keep")).unwrap(), "old", "{cmd:?}");
            }
        }

        let nested = |levels: usize| {
            (0..levels).fold("echo deep".to_string(), |inner, i| {
                format!("cat <<E{i}\n$({inner}\n)\nE{i}")
            })
        };
        let out = run_command(&nested(20), None, None).await.unwrap();
        assert_eq!(out.stdout, "deep\n", "{}", out.stderr);
        let err = run_command(&nested(30), None, None).await.unwrap_err().to_string();
        assert!(err.contains("maximum depth"), "{err}");
    }

    #[test]
    fn only_code_is_left_in_the_command() {
        let table = RewriteTable::default();
        let cmd = "cat <<'A' <<< ~/$x:~ && echo \"$(cat <<-B)\"\nC:\\a /c/b ~ $(rm)\nA\n";
        let err = lift_heredocs(cmd, &table).unwrap_err();
        assert!(err.contains("`B` has no body"), "{err}");

        let table = RewriteTable::default();
        let cmd = "cat <<'A' <<< ~/$x:~ && echo\nC:\\a /c/b ~ $(rm)\nA\n";
        assert_eq!(
            lift_heredocs(cmd, &table).unwrap(),
            "cat <__fastsh_here_0  <__fastsh_here_1  && echo\n"
        );
        let parts = |idx| match table.get(idx) {
            Some(RewriteEntry::Here(parts)) => parts,
            _ => panic!("{idx}"),
        };
        assert_eq!(parts(0), [HerePart::Text("C:\\a /c/b ~ $(rm)\n".into())]);
        assert_eq!(
            parts(1),
            [
                HerePart::Home,
                HerePart::Text("/".into()),
                HerePart::Var("x".into()),
                HerePart::Text(":".into()),
                HerePart::Home,
                HerePart::Text("\n".into()),
            ]
        );
        assert!(matches!(lift_heredocs("echo a < b", &table).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn unquoted_windows_paths_keep_their_separators() {
        for (word, windows, unix) in [
            (r"C:\Users\me", "C:/Users/me", "C:Usersme"),
            (r"C:\Users\$N\f.txt", "C:/Users/<N>/f.txt", "C:Users$Nf.txt"),
            (r#"C:\my" dir"\x"#, "C:/my dir/x", "C:my dirx"),
            (r"\\srv\share\f", "//srv/share/f", r"\srvsharef"),
            (r"src\main.rs", r"src\main.rs", "srcmain.rs"),
            (r"C:\\x", r"C:\x", r"C:\x"),
            (r"\*.rs", "*.rs", "*.rs"),
            (r"\$N\ \;", "$N ;", "$N ;"),
            (r#""C:\x\$N""#, r"C:\x$N", r"C:\x$N"),
        ] {
            for (want, on_windows) in [(windows, true), (unix, false)] {
                let (parts, end) =
                    lift_here_string(word, 0, 0, &RewriteTable::default(), on_windows).unwrap();
                let text: String = parts
                    .iter()
                    .map(|part| match part {
                        HerePart::Text(text) => text.clone(),
                        HerePart::Var(name) => format!("<{name}>"),
                        other => panic!("{other:?}"),
                    })
                    .collect();
                assert_eq!((&*text, end), (&*format!("{want}\n"), word.len()), "{word} {on_windows}");
            }
        }
    }

    /// One MiB is more than any pipe holds.
    #[tokio::test]
    async fn large_here_texts_do_not_block() {
        let line = "0123456789abcde\n";
        let body = line.repeat(1 << 16);
        let external = if cfg!(windows) { "cmd /c exit 0" } else { "/bin/sh -c true" };
        for (cmd, want) in [
            ("cat <<EOF | wc -c", "1048576\n"),
            ("head -n 1 <<EOF", line),
            ("true <<EOF && echo ok", "ok\n"),
            (&*format!("{external} <<EOF && echo ok"), "ok\n"),
            ("cat <<EOF <<< x", "x\n"),
        ] {
            let start = Instant::now();
            let out = run_command(&format!("{cmd}\n{body}EOF"), None, Some(20_000)).await.unwrap();
            assert_eq!((out.stdout.trim_start(), out.exit_code), (want, 0), "{cmd}: {}", out.stderr);
            assert!(start.elapsed() < Duration::from_secs(15), "{cmd}: {:?}", start.elapsed());
        }
    }

    #[tokio::test]
    async fn timeout_and_cancel_stop_a_command_that_does_not_read() {
        let body = "x".repeat(1 << 20);
        let sleep = if cfg!(windows) { "ping -n 30 127.0.0.1" } else { "/bin/sleep 30" };
        for cmd in [
            format!("{sleep} <<EOF\n{body}\nEOF"),
            format!("cat <<EOF\n$({sleep})\nEOF"),
        ] {
            let start = Instant::now();
            let out = run_command(&cmd, None, Some(300)).await.unwrap();
            assert!(out.timed_out && out.exit_code == 124, "{:?}", out.exit_code);
            let cancel = CancelHandle::new();
            let trigger = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                trigger.cancel();
            });
            let out = run_command_with_root_cancel(&cmd, None, None, None, Some(cancel)).await.unwrap();
            assert!(!out.timed_out && out.exit_code == 124, "{:?}", out.exit_code);
            assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
        }
    }

    #[tokio::test]
    async fn root_holds_inside_here_texts() {
        let base = TempDir::new("root");
        let root = base.sub("root");
        std::fs::write(base.0.join("secret"), "SECRET\n").unwrap();
        std::fs::write(root.join("in"), "inside\n").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let cwd = root.to_str();
        for cmd in [
            "cat <<EOF\n$(cat ../secret)\nEOF",
            "cat <<EOF\n$(cat < ../secret)\nEOF",
            "cat <<EOF\n`cat ../secret`\nEOF",
            "cat <<EOF\n${x:-$(cat ../secret)}\nEOF",
            "cat <<EOF\n$(echo ../s*)\nEOF",
            "cat <<EOF\n$(echo x > ../new)\nEOF",
            "cat <<EOF\n$(cat <<I\n$(cat ../secret)\nI\n)\nEOF",
            "cat <<< $(cat ../secret)",
            "cat <<EOF > ../new\nx\nEOF",
            "(cat) <<EOF > ../new\nx\nEOF",
            "cat < ../secret <<EOF\nx\nEOF",
        ] {
            let out = run_command_with_root(cmd, cwd, Some(5_000), Some(&root)).await.unwrap();
            assert!(out.stderr.contains("[blocked by --root"), "{cmd:?}: {out:?}");
            assert!(!out.stdout.contains("SECRET") && !out.stdout.contains("secret"), "{cmd:?}: {out:?}");
            assert!(!base.0.join("new").exists(), "{cmd:?}");
        }
        for (cmd, want) in [
            ("cat <<EOF\n$(cat in) $(cat < in)\nEOF", "inside inside\n"),
            ("cat <<'EOF'\n$(cat ../secret) /etc/*\nEOF", "$(cat ../secret) /etc/*\n"),
            ("(cat; cat in) <<< ../secret", "../secret\ninside\n"),
            ("cd sub <<< x && cat > f <<EOF\n$(cat ../in)\nEOF\ncat f", "inside\n"),
        ] {
            let out = run_command_with_root(cmd, cwd, Some(5_000), Some(&root)).await.unwrap();
            assert_eq!((&*out.stdout, out.exit_code), (want, 0), "{cmd:?}: {}", out.stderr);
        }
    }

    #[tokio::test]
    async fn batch_references_expand_in_unquoted_bodies_only() {
        let job = |id: &str, after: &[&str], cmd: &str| BatchJob {
            id: Some(id.into()),
            cmd: cmd.into(),
            after: after.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            timeout_ms: None,
            after_any: vec![],
        };
        let jobs = vec![
            job("a", &[], "printf 'one\\ntwo\\n'"),
            job("b", &["a"], "cat <<EOF\n[$OUT_a] $(cat \"$FILE_a\" | wc -l | tr -d ' ')\nEOF"),
            job("c", &["a"], "cat <<'EOF'\n[$OUT_a] $FILE_a\nEOF"),
        ];
        let out = run_batch(jobs, None).await;
        let stdout = |i: usize| &*out.results[i].as_ref().unwrap().stdout;
        assert_eq!(stdout(1), "[one\ntwo] 2\n");
        assert_eq!(stdout(2), "[$OUT_a] $FILE_a\n");
    }
}
