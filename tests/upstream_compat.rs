use std::{fs, path::Path, process::{Command, Output}};

fn cli(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fastsh"))
        .current_dir(home).args(args)
        .env("HOME", home).env("USERPROFILE", home)
        .env("LOCALAPPDATA", home).env("APPDATA", home).env("XDG_CONFIG_HOME", home)
        .env("FASTSH_NO_METRICS", "1").env_remove("FASTSH_NO_BUILTIN")
        .output().unwrap()
}

#[test]
fn compat_command_outputs_and_read_only_install_preview() {
    let d = std::env::temp_dir().join(format!("fastsh-upstream-compat-{}", std::process::id()));
    fs::create_dir(&d).unwrap();
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/file"), b"first\nlast").unwrap();
    fs::write(d.join("records"), br#"[7,null]"#).unwrap();
    for (command, expected) in [
        ("head -n -1 sub/file", "first\n"),
        ("head -n -0 sub/file", "first\nlast"),
        ("head -n -99999999 sub/file", ""),
        ("find ./sub -type f", "./sub/file\n"),
        ("grep -x first sub/file", "first\n"),
        ("rg -NxF first sub/file", "first\n"),
        ("jq -c to_entries records", "[{\"key\":0,\"value\":7},{\"key\":1,\"value\":null}]\n"),
        ("jq -r @tsv records", "7\t\n"),
    ] {
        let r = cli(&d, &["run", "-q", command]);
        assert!(r.status.success(), "{command}: {}", String::from_utf8_lossy(&r.stderr));
        assert_eq!(String::from_utf8_lossy(&r.stdout).replace("\r\n", "\n"), expected, "{command}");
    }
    for command in ["find missing sub -type f", "fd file missing sub"] {
        let r = cli(&d, &["run", "-q", command]);
        assert_eq!(r.status.code(), Some(1), "{command}");
        assert!(String::from_utf8_lossy(&r.stdout).contains("file"), "{command}");
        assert!(String::from_utf8_lossy(&r.stderr).contains("missing"), "{command}");
    }
    let cursor = d.join(".cursor");
    fs::create_dir(&cursor).unwrap();
    let config = cursor.join("mcp.json");
    for data in ["{invalid", r#"{"mcpServers":[]}"#] {
        fs::write(&config, data).unwrap();
        let r = cli(&d, &["install","--dry-run","--only","cursor"]);
        assert!(!r.status.success());
        assert_eq!(fs::read_to_string(&config).unwrap(), data);
        assert_eq!(fs::read_dir(&cursor).unwrap().count(), 1);
    }
    fs::remove_dir_all(d).unwrap();
}
