//! Programs of the MSYS runtime (Git for Windows, MSYS2) split their command line
//! by rules that differ from the CRT, and expand unquoted wildcards themselves.
//! Keep other native programs untouched. No Windows calls, so the tests run on
//! every system.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const DLL: &str = "msys-2.0.dll";
// Conservative bound on the encoded, quoted token, not its displayed length.
const MAX_QUOTED_BYTES: usize = 8_000;
pub(super) const MAX_WIN32_CMDLINE_UTF16: usize = 32_767;

fn named(value: Option<&OsStr>, expected: &str) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case(expected))
}

/// Whether the MSYS runtime will parse the command line of `program`.
/// Native programs may lie beside the DLL, so its presence alone proves nothing;
/// images elsewhere are not opened at all.
pub(super) fn applies(program: &Path) -> bool {
    let Some(dir) = program.parent() else { return false };
    if dir.join(DLL).is_file() {
        return File::open(program).and_then(|mut image| imports(&mut image, DLL)).unwrap_or(false);
    }
    is_git_launcher(program, dir)
}

/// `Git\bin\{bash,sh}.exe` are native, but hand their raw command line to `Git\usr\bin`.
fn is_git_launcher(program: &Path, bin: &Path) -> bool {
    let exe = program.file_name();
    if !(named(exe, "bash.exe") || named(exe, "sh.exe")) || !named(bin.file_name(), "bin") {
        return false;
    }
    let Some(root) = bin.parent() else { return false };
    let runtime = root.join("usr").join("bin");
    root.join("cmd").join("git.exe").is_file()
        && runtime.join(DLL).is_file()
        && runtime.join("bash.exe").is_file()
}

/// Whether the PE image names `dll` in its import table.
fn imports(image: &mut (impl Read + Seek), dll: &str) -> io::Result<bool> {
    fn at<const N: usize>(image: &mut (impl Read + Seek), offset: u64) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        image.seek(SeekFrom::Start(offset))?;
        image.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);

    let dos: [u8; 64] = at(image, 0)?;
    if !dos.starts_with(b"MZ") {
        return Ok(false);
    }
    let pe = u64::from(u32_at(&dos, 60));
    // Signature, COFF header and the magic number of the optional header.
    let coff: [u8; 26] = at(image, pe)?;
    if !coff.starts_with(b"PE\0\0") {
        return Ok(false);
    }
    let optional = pe + 24;
    let directories = match u16_at(&coff, 24) {
        0x10b => 96,
        0x20b => 112,
        _ => return Ok(false),
    };
    // Entry 1 is the import table.
    let table = u32_at(&at::<4>(image, optional + directories + 8)?, 0);
    let mut sections = Vec::new();
    for i in 0..u64::from(u16_at(&coff, 6)) {
        let raw: [u8; 40] = at(image, optional + u64::from(u16_at(&coff, 20)) + i * 40)?;
        let [virtual_address, raw_size, raw_offset] = [12, 16, 20].map(|field| u32_at(&raw, field));
        sections.push((virtual_address, raw_size, raw_offset));
    }
    let file_offset = |rva: u32| {
        sections.iter().find_map(|&(address, size, offset)| {
            let within = rva.checked_sub(address).filter(|&d| d < size)?;
            Some(u64::from(offset) + u64::from(within))
        })
    };
    let Some(mut entry) = file_offset(table).filter(|_| table != 0) else { return Ok(false) };
    // The table ends with an empty entry. The bound is for damaged images.
    for _ in 0..4096 {
        let descriptor: [u8; 20] = at(image, entry)?;
        let Some(name) = file_offset(u32_at(&descriptor, 12)) else { return Ok(false) };
        image.seek(SeekFrom::Start(name))?;
        let mut found = Vec::new();
        image.by_ref().take(dll.len() as u64 + 1).read_to_end(&mut found)?;
        if found.strip_suffix(&[0]).is_some_and(|n| n.eq_ignore_ascii_case(dll.as_bytes())) {
            return Ok(true);
        }
        entry += 20;
    }
    Ok(false)
}

fn append(out: &mut Vec<u16>, arg: &OsStr) -> Result<(), String> {
    let s = arg.to_str().ok_or("argument for an MSYS program is not valid Unicode")?;
    if s.contains('\0') {
        return Err("process argument contains embedded NUL".into());
    }
    // Any of these makes the runtime read the argument as a glob pattern.
    let needs_quotes = s.is_empty() || s.starts_with('@') || s.bytes().any(|b| {
        b.is_ascii_whitespace()
            || matches!(b, b'"' | b'\'' | b'*' | b'?' | b'[' | b'{' | b'}' | b'(' | b')' | b'~')
    });
    if !needs_quotes {
        out.extend(s.encode_utf16());
        return Ok(());
    }
    // Size both Unicode text and escaping conservatively. Never run a prefix
    // of the caller's script and never wrap or reinterpret the script.
    let escaped = s.bytes().filter(|&b| b == b'\\' || b == b'"').count();
    if s.len().saturating_add(escaped).saturating_add(2) > MAX_QUOTED_BYTES {
        return Err(format!("quoted argument exceeds the safe {MAX_QUOTED_BYTES}-byte limit of Git for Windows and MSYS2; pass the content via a file or stdin"));
    }
    // After a quote, `C:` or two backslashes and a letter mark a DOS path to the runtime, which
    // then keeps every backslash of the escapes below. An empty pair in front prevents that.
    if s.starts_with('\\') || s.as_bytes().get(1) == Some(&b':') {
        out.extend("''".encode_utf16());
    }
    out.push(b'"' as u16);
    for u in s.encode_utf16() {
        if u == b'\\' as u16 || u == b'"' as u16 {
            out.push(b'\\' as u16);
        }
        out.push(u);
    }
    out.push(b'"' as u16);
    Ok(())
}

pub(super) fn build(program: &Path, args: &[OsString]) -> Result<Vec<u16>, String> {
    // Always quoted: `'` is a quote to the runtime, also in `C:\Users\O'Brien\...\sed.exe`.
    let mut wide: Vec<_> = format!("\"{}\"", program.display()).encode_utf16().collect();
    for arg in args {
        wide.push(b' ' as u16);
        append(&mut wide, arg)?;
    }
    wide.push(0);
    if wide.len() > MAX_WIN32_CMDLINE_UTF16 {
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
        assert!(build(Path::new("printf"), &[OsString::from("x".repeat(32_768))]).is_err());
    }

    /// What the runtime makes of a command line: a model of `build_argv` and `globify` in
    /// winsup/cygwin/dcrt0.cc. Panics where the runtime would expand wildcards or read a file.
    fn runtime_args(line: &str) -> Vec<String> {
        let mut line: Vec<char> = line.chars().collect();
        let is_quote = |c: char| c == '"' || c == '\'';
        let is_space = |c: char| " \t\r\n".contains(c);
        let (mut args, mut i) = (vec![], 0);
        while i < line.len() {
            if is_space(line[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < line.len() && !is_space(line[i]) {
                let quote = line[i];
                i += 1;
                if !is_quote(quote) {
                    continue;
                }
                while i < line.len() {
                    if quote == '"' && line[i] == '\\' {
                        i += 1;
                    } else if quote == '"' && line[i] == '"' && line.get(i + 1) == Some(&'"') {
                        line[i] = '\\';
                        i += 1;
                    } else if line[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            let word = &line[start..i.min(line.len())];
            assert!(args.is_empty() || word[0] != '@', "reads a file: {word:?}");
            args.push(if args.is_empty() {
                word.iter().filter(|c| **c != '"').collect()
            } else {
                expand(word)
            });
        }
        args
    }

    fn expand(word: &[char]) -> String {
        if word[0] != '~' && !word.iter().any(|c| "?*[\"'(){}".contains(*c)) {
            return word.iter().collect();
        }
        let is_dos = |w: &[char]| match w {
            [drive, ':', ..] => drive.is_alphabetic(),
            ['\\', '\\', host, rest @ ..] => host.is_alphabetic() && rest.contains(&'\\'),
            _ => false,
        };
        let dos = is_dos(word) || ("\"'".contains(word[0]) && word.len() > 2 && is_dos(&word[1..]));
        // The glob pattern: characters and whether they are taken literally.
        let (mut pattern, mut i, mut escaped) = (vec![], 0, false);
        while i < word.len() {
            let quote = word[i];
            i += 1;
            if !"\"'".contains(quote) {
                if quote == '\\' && !dos && !escaped {
                    escaped = true;
                } else {
                    pattern.push((quote, quote == '\\' || escaped));
                    escaped = false;
                }
                continue;
            }
            while i < word.len() && word[i] != quote {
                if !dos && word[i] == '\\' && matches!(word.get(i + 1), Some(&c) if c == quote || c == '\\') {
                    i += 1;
                }
                pattern.push((word[i], true));
                i += 1;
            }
            i += 1;
        }
        let live = |&(c, literal): &(char, bool)| !literal && "*?[{".contains(c);
        assert!(!pattern.iter().any(live) && pattern.first() != Some(&('~', false)), "expands: {word:?}");
        pattern.into_iter().map(|(c, _)| c).collect()
    }

    fn encoded_for(program: &str, args: &[&str]) -> String {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let wide = build(Path::new(program), &args).unwrap();
        String::from_utf16(wide.strip_suffix(&[0]).unwrap()).unwrap()
    }

    fn encoded(args: &[&str]) -> String {
        encoded_for(r"C:\Program Files\Git\usr\bin\tool.exe", args)
    }

    #[test]
    fn arguments_survive_the_rules_of_the_runtime() {
        let special = [
            "", "*.o", "a?", "[a-z]", "{a,b}", "~", "~/x y", "@list", "@list x", "it's", r#"say "hi""#,
            r"s/\(a\)/\1/", r"\bfoo bar\b", r"\w+\s*", r"C:\My Docs\*.txt", r#"C:\a "b" c\"#, "C:/a b",
            r"\\server\share x", r"\\server\share", r"D:\plain\path", "x: y", "tab\there", "a\r\nb", "蓝 猫\\",
        ];
        let all = encoded(&special);
        assert_eq!(runtime_args(&all)[1..], special, "{all}");
        for program in [r"C:\Users\O'Brien\Git\usr\bin\sed.exe", r"C:\Users\O' Brien\sed.exe", r"C:\Git\usr\bin\sed.exe"] {
            let line = encoded_for(program, &["-e", "s/a/b c/"]);
            assert_eq!(runtime_args(&line), [program, "-e", "s/a/b c/"], "{line}");
        }

        let letters = ['a', ':', '\\', '"', '\'', ' ', '*', '(', '@', '~'];
        for n in 0..100_000usize {
            let arg: String = (0..5).map(|digit| letters[n / 10usize.pow(digit) % 10]).collect();
            let line = encoded(&[&arg, "next"]);
            assert_eq!(runtime_args(&line)[1..], [arg.as_str(), "next"], "{line}");
        }
    }

    /// A PE image with one section at address 0x1000 that holds an import table for `dlls`.
    fn image(dlls: &[&str], pe32_plus: bool) -> Vec<u8> {
        let (magic, directories) = if pe32_plus { (0x20bu16, 112) } else { (0x10b, 96) };
        let optional = 0x80 + 24;
        let optional_size = directories + 16 * 8;
        let mut bytes = vec![0; 0x400];
        let mut put = |at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        put(0, b"MZ");
        put(60, &0x80u32.to_le_bytes());
        put(0x80, b"PE\0\0");
        put(0x86, &1u16.to_le_bytes());
        put(0x80 + 20, &(optional_size as u16).to_le_bytes());
        put(optional, &magic.to_le_bytes());
        put(optional + directories + 8, &0x1000u32.to_le_bytes());
        let section = optional + optional_size;
        put(section + 12, &0x1000u32.to_le_bytes());
        put(section + 16, &0x400u32.to_le_bytes());
        put(section + 20, &0x400u32.to_le_bytes());
        let (mut table, mut names) = (vec![], vec![]);
        let names_at = 0x1000 + 20 * (dlls.len() + 1);
        for dll in dlls {
            table.extend([0; 12]);
            table.extend(((names_at + names.len()) as u32).to_le_bytes());
            table.extend([0; 4]);
            names.extend(dll.bytes().chain([0]));
        }
        table.extend([0; 20]);
        bytes.extend(table);
        bytes.extend(names);
        bytes.resize(0x800, 0);
        bytes
    }

    #[test]
    fn only_programs_that_import_the_runtime_are_recognized() {
        let imports_dll = |bytes: &[u8]| imports(&mut io::Cursor::new(bytes), DLL);
        for plus in [true, false] {
            assert!(imports_dll(&image(&["KERNEL32.dll", "MSYS-2.0.dll"], plus)).unwrap());
            for dlls in [&[][..], &["KERNEL32.dll"], &["msys-2.0.dll.x", "xmsys-2.0.dll"]] {
                assert!(!imports_dll(&image(dlls, plus)).unwrap(), "{dlls:?}");
            }
            let whole = image(&["KERNEL32.dll", "msys-2.0.dll"], plus);
            for len in 0..whole.len() {
                let _ = imports_dll(&whole[..len]); // must neither panic nor hang
            }
        }
        assert!(!imports_dll(&[b'x'; 4096]).unwrap());

        let base = std::env::temp_dir().join(format!("fastsh_msys_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let put = |rel: &str, bytes: &[u8]| {
            let path = base.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let msys = image(&["msys-2.0.dll"], true);
        let native = image(&["KERNEL32.dll"], true);
        // MSYS2 has no `cmd/git.exe`. A native program may lie beside the DLL.
        put("msys64/usr/bin/msys-2.0.dll", &native);
        assert!(applies(&put("msys64/usr/bin/tar.exe", &msys)));
        assert!(!applies(&put("msys64/usr/bin/native.exe", &native)));
        assert!(!applies(&put("msys64/usr/bin/script", b"#!/bin/sh\n")));
        assert!(!applies(&base.join("msys64/usr/bin/missing.exe")));
        assert!(!applies(&put("elsewhere/tar.exe", &msys)));
        // The launchers of Git for Windows count only in its complete layout.
        let launcher = put("Git/bin/bash.exe", &native);
        put("Git/usr/bin/msys-2.0.dll", &native);
        put("Git/usr/bin/bash.exe", &msys);
        assert!(!applies(&launcher));
        put("Git/cmd/git.exe", &native);
        assert!(applies(&launcher));
        assert!(applies(&put("Git/bin/sh.exe", &native)));
        assert!(!applies(&put("Git/bin/git.exe", &native)));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
