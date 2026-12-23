use std::fs::{self, File};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

/// Runs a script in a process with this `TZ`.
fn run(tz: Option<&str>, script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fastsh"));
    cmd.env("FASTSH_NO_METRICS", "1").env_remove("TZ");
    if let Some(tz) = tz {
        cmd.env("TZ", tz);
    }
    let result = cmd.args(["run", "-q", script]).output().unwrap();
    assert!(result.status.success(), "{script}: {}", String::from_utf8_lossy(&result.stderr));
    String::from_utf8(result.stdout).unwrap().replace("\r\n", "\n")
}

#[test]
fn date_uses_the_zone_of_the_process_or_of_the_command() {
    assert_eq!(run(Some("CST-8"), "date +%z%Z"), "+0800CST\n");
    #[cfg(unix)]
    assert_eq!(run(Some("Asia/Shanghai"), "date +%z%Z"), "+0800CST\n");
    let bare = run(Some("CST-8"), "date");
    assert!(bare.len() == 26 && bare.ends_with("+08:00\n"), "{bare}");
    assert_eq!(run(Some("CST-8"), "date -u +%z%Z"), "+0000UTC\n");
    assert!(run(Some("CST-8"), "date -u").ends_with("Z\n"));
    assert_eq!(run(Some("CST-8"), "TZ=JST-9 date +%Z; env TZ=EST5 date +%Z; date +%Z"), "JST\nEST\nCST\n");
    assert_eq!(run(None, "export TZ=JST-9; date +%Z"), "JST\n");
}

#[test]
fn long_listing_shows_the_offset_of_each_file_time() {
    let dir = std::env::temp_dir().join(format!("fastsh-local-time-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for (name, secs) in [("summer", 1_782_864_000), ("winter", 1_767_225_600)] {
        let file = File::create(dir.join(name)).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }
    let path = dir.to_str().unwrap().replace('\\', "/");
    let zone = "EST5EDT,M3.2.0,M11.1.0";
    let inherited = run(Some(zone), &format!("ls -l '{path}'"));
    let own = run(None, &format!("TZ={zone} ls -l '{path}'"));
    fs::remove_dir_all(&dir).unwrap();
    for out in [inherited, own] {
        assert!(out.contains(" 2026-06-30 20:00 summer\n"), "{out}");
        assert!(out.contains(" 2025-12-31 19:00 winter\n"), "{out}");
    }
}
