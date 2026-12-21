#[test]
fn ansi_c_quotes_are_rejected_only_in_active_command_words() {
    use std::process::Command;
    for (cmd, reject) in [
        ("echo $'a\\nb'", true), ("echo key=$'a\\nb'", true),
        (r#"echo "$(echo $'a\\nb')""#, true),
        (r#"echo "$'x'""#, false), (r#"echo \$'x'"#, false),
        ("echo ok # $'x'", false), ("cat <<'END'\n$'x'\nEND", false),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_fastsh")).env("FASTSH_NO_METRICS","1")
            .args(["run","-q",cmd]).output().unwrap();
        assert_eq!(!result.status.success(), reject, "{cmd}");
        assert_eq!(String::from_utf8_lossy(&result.stderr).contains("ANSI-C quoting"), reject, "{cmd}");
    }
}
