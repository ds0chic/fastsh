use std::fs;
use std::process::Command;

// Isolate the environment snapshot in a fresh CLI process, not the test runner.
fn expand(home: Option<&str>, profile: &str, script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fastsh"));
    cmd.env("FASTSH_NO_METRICS", "1")
        .env_remove("FASTSH_NO_BUILTIN")
        .env_remove("HOME")
        .env("USERPROFILE", profile);
    if let Some(value) = home {
        cmd.env(if cfg!(windows) { "hOmE" } else { "HOME" }, value);
    }
    let result = cmd.args(["run", "-q", script]).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout)
        .unwrap()
        .replace("\r\n", "\n")
}

#[test]
fn profile_default_is_windows_only_shell_local_and_can_be_unset() {
    let script = concat!(
        r#"echo $HOME; echo "$HOME|${HOME}|${HOME-missing}"; "#,
        r#"printenv HOME || echo local; unset HOME; echo "${HOME-missing}""#,
    );
    let want = if cfg!(windows) {
        "Mock Profile\nMock Profile|Mock Profile|Mock Profile\nlocal\nmissing\n"
    } else {
        "\n||missing\nlocal\nmissing\n"
    };
    assert_eq!(expand(None, "Mock Profile", script), want);
}

#[test]
fn profile_default_respects_explicit_home_including_empty() {
    let script = r#"echo "${HOME-missing}|${HOME:-empty}""#;
    assert_eq!(expand(None, "", script), "missing|empty\n");
    assert_eq!(expand(Some(""), "profile", script), "|empty\n");
    assert_eq!(expand(Some("custom"), "profile", script), "custom|custom\n");
}

/// `~` is the home directory only when it is unquoted and starts the word.
#[test]
fn quoted_tilde_is_a_literal_name() {
    let base = std::env::temp_dir().join(format!("fastsh-tilde-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    // With a space, as in many Windows profile names.
    let home = base.join("home dir");
    let cwd = base.join("cwd");
    fs::create_dir_all(cwd.join("~")).unwrap();
    fs::create_dir_all(&home).unwrap();
    let fastsh = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_fastsh"))
            .args(args)
            .current_dir(&cwd)
            .env("FASTSH_NO_METRICS", "1")
            .env_remove("FASTSH_NO_BUILTIN")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        text.replace("\r\n", "\n").replace(&*home.to_string_lossy(), "HOME").replace('\\', "/")
    };
    for (script, want) in [
        // Quoted
        (r#"echo "~" "~/x" "~user" a"~" '~'"#, "~ ~/x ~user a~ ~\n"),
        (r#"A="~"; echo "$A"; export A="~/x"; echo "$A""#, "~\n~/x\n"),
        (r#"A="~" printenv A"#, "~\n"),
        (r#"cat <<< "~""#, "~\n"),
        (r#"echo $(echo "~") "$(echo "~/x")" `echo "~"`"#, "~ ~/x ~\n"),
        (r#"echo "${NONE:-"~"}" {"~",b}"#, "~ ~ b\n"),
        // Not at the start of the word
        (r#"echo "a"~ ""~ "~"~ 'a'~/x a{~,b}"#, "a~ ~ ~~ a~/x a~ ab\n"),
        (r#"A="a"~; echo "$A""#, "a~\n"),
        // Unquoted
        ("echo ~ ~/x {~,b} a=~ x~", "HOME HOME/x HOME b a=~ x~\n"),
        (r#"A=~/x; echo "$A"; P=~/bin:~/x; echo "$P""#, "HOME/x\nHOME/bin:~/x\n"),
        (r#"echo "$HOME" "$HOME/x""#, "HOME HOME/x\n"),
    ] {
        assert_eq!(fastsh(&["run", "-q", script]), want, "{script}");
    }
    let batch = fastsh(&["batch", r#"echo "[~]" "~/batch""#]);
    assert!(batch.contains("[~] ~/batch"), "{batch}");

    fs::write(home.join("keep"), "home").unwrap();
    let write = r#"echo 1 > "~/out"; echo 2 >> "~/out"; ls nofile 2> "~/err"; (echo 3) > "~/sub"
        echo 4 | tee "~/tee"; cat < "~/out"; cd "~" && cat sub"#;
    assert_eq!(fastsh(&["run", "-q", write]), "4\n1\n2\n3\n");
    assert_eq!(fs::read_dir(cwd.join("~")).unwrap().count(), 4);
    assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
    fastsh(&["run", "-q", r#"rm -rf "~""#]);
    assert!(!cwd.join("~").exists());
    assert!(home.join("keep").exists());

    // An unquoted `~` stays one word although the home directory has a space.
    fs::create_dir_all(cwd.join("dir")).unwrap();
    assert_eq!(fastsh(&["run", "-q", "touch ~/dir; rm -rf ~/dir; cd ~ && ls"]), "keep\n");
    assert!(cwd.join("dir").exists());
    let _ = fs::remove_dir_all(&base);
}
