// Nested dispatch forwards bytes, not terminal display text.
#[test]
fn nested_commands_preserve_binary_output() {
    use std::{fs, process::Command};
    let d = std::env::temp_dir().join(format!("fastsh-nested-bytes-{}", std::process::id()));
    fs::create_dir(&d).unwrap();
    let bytes = b"\0\xff\x16\x80A\r\n";
    fs::write(d.join("bytes"), bytes).unwrap();
    for (cmd, copies) in [
        ("env V=x cat bytes", 1), ("time cat bytes", 1), ("env V=x time cat bytes", 1),
        ("printf 'bytes\\n' | xargs cat", 1), ("printf 'bytes\\nbytes\\n' | xargs -n1 -P2 cat", 2),
        ("find . -name bytes -exec cat '{}' +", 1), ("find . -name bytes -exec cat '{}' \\;", 1),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_fastsh")).current_dir(&d)
            .env("FASTSH_NO_METRICS", "1").args(["run", "-q", &format!("{cmd} > out")]).output().unwrap();
        assert!(result.status.success(), "{cmd}: {}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(fs::read(d.join("out")).unwrap(), bytes.repeat(copies), "{cmd}");
    }
    fs::remove_dir_all(d).unwrap();
}
