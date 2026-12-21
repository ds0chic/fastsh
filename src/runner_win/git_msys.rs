//! Git for Windows' native launchers forward argv to the MSYS runtime, whose
//! quoted-text rules differ from the CRT. Keep other native programs untouched.
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

const DLL: &str = "msys-2.0.dll";
// Conservative bound on the encoded, quoted token, not its displayed length.
const MAX_QUOTED_BYTES: usize = 8_000;

fn named(value: Option<&OsStr>, expected: &str) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case(expected))
}

// Scope this backport to real Git-for-Windows layout and the known consumers.
// Do not scan arbitrary program images or affect native binaries beside the DLL.
pub(super) fn applies(program: &Path) -> bool {
    let exe = program.file_name();
    let shell = named(exe, "bash.exe") || named(exe, "sh.exe");
    if !(shell || named(exe, "printf.exe")) {
        return false;
    }
    let Some(bin) = program.parent().filter(|p| named(p.file_name(), "bin")) else {
        return false;
    };
    let Some(parent) = bin.parent() else { return false };
    let (root, runtime) = if named(parent.file_name(), "usr") {
        let Some(root) = parent.parent() else { return false };
        (root, bin.to_owned())
    } else if shell {
        (parent, parent.join("usr").join("bin"))
    } else {
        return false;
    };
    root.join("cmd").join("git.exe").is_file()
        && runtime.join(DLL).is_file()
        && runtime.join("bash.exe").is_file()
}

fn append(out: &mut Vec<u16>, arg: &OsStr) -> Result<(), String> {
    let s = arg.to_str().ok_or("Git Bash argument is not valid Unicode")?;
    if s.contains('\0') {
        return Err("process argument contains embedded NUL".into());
    }
    let needs_quotes = s.is_empty() || s.starts_with('@') || s.bytes().any(|b| {
        b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'*' | b'?' | b'[' | b'{' | b'}' | b'~')
    });
    if !needs_quotes {
        out.extend(arg.encode_wide());
        return Ok(());
    }
    // Size both Unicode text and escaping conservatively. Never run a prefix
    // of the caller's script and never wrap or reinterpret the script.
    let escaped = s.bytes().filter(|&b| b == b'\\' || b == b'"').count();
    if s.len().saturating_add(escaped).saturating_add(2) > MAX_QUOTED_BYTES {
        return Err(format!("quoted argument exceeds the safe {MAX_QUOTED_BYTES}-byte Git for Windows limit; pass the content via a file or stdin"));
    }
    out.push(b'"' as u16);
    for u in arg.encode_wide() {
        if u == b'\\' as u16 || u == b'"' as u16 {
            out.push(b'\\' as u16);
        }
        out.push(u);
    }
    out.push(b'"' as u16);
    Ok(())
}

pub(super) fn build(program_prefix: &str, args: &[OsString]) -> Result<Vec<u16>, String> {
    let mut wide: Vec<_> = program_prefix.encode_utf16().collect();
    for arg in args {
        wide.push(b' ' as u16);
        append(&mut wide, arg)?;
    }
    wide.push(0);
    if wide.len() > super::MAX_WIN32_CMDLINE_UTF16 {
        return Err(format!("command line exceeds Win32 32,767 UTF-16 limit ({} units)", wide.len()));
    }
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_and_limit() {
        for (input, expected) in [
            ("", "\"\""), ("plain", "plain"), ("alpha beta", "\"alpha beta\""),
            (r"a\\b c", r#""a\\\\b c""#), ("蓝 猫", "\"蓝 猫\""),
            (r"a\\b", r"a\\b"),
        ] {
            let mut out = vec![];
            append(&mut out, OsStr::new(input)).unwrap();
            assert_eq!(String::from_utf16(&out).unwrap(), expected);
        }
        for (encoded_bytes, ok) in [(MAX_QUOTED_BYTES, true), (MAX_QUOTED_BYTES + 1, false)] {
            let s = format!(" {}", "a".repeat(encoded_bytes - 3));
            assert_eq!(append(&mut vec![], OsStr::new(&s)).is_ok(), ok);
        }
        assert!(append(&mut vec![], OsStr::new("a\0b")).is_err());
        assert!(build("printf", &[OsString::from("x".repeat(32_768))]).is_err());
    }
}
