//! The names of the standard streams must never reach the streams of fastsh itself.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

fn fastsh(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fastsh"));
    command.env("FASTSH_NO_METRICS", "1").env_remove("FASTSH_ROOT").args(args);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    id: u64,
}

impl Server {
    fn start(args: &[&str]) -> Self {
        let mut child = fastsh(args).spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = channel();
        std::thread::spawn(move || stdout.lines().map_while(Result::ok).try_for_each(|line| send.send(line)));
        let mut server = Self { stdin: child.stdin.take(), child, lines, id: 0 };
        server.request("initialize", json!({
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}
        }));
        server.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /// The next line of the server must be the answer.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}));
        let line = self.lines.recv_timeout(Duration::from_secs(30));
        let line = line.unwrap_or_else(|_| panic!("no answer to {method} {params}"));
        let answer: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("stray line {line:?} after {params}"));
        assert_eq!(answer["id"], self.id, "{line}");
        answer
    }

    fn run(&mut self, cmd: &str) -> String {
        let params = json!({"name": "run", "arguments": {"cmd": cmd, "timeout_ms": 5000}});
        let answer = self.request("tools/call", params);
        answer["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }

    /// Ends with its input and leaves nothing unread.
    fn finish(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
        assert_eq!(self.lines.recv_timeout(Duration::from_secs(30)).ok(), None);
    }
}

#[test]
fn commands_cannot_reach_the_protocol_of_the_server() {
    let dir = std::env::temp_dir();
    for args in [&["mcp"][..], &["mcp", "--root", dir.to_str().unwrap()]] {
        let mut server = Server::start(args);
        for (cmd, expected) in [
            ("echo one > /dev/stdout", "one\n["),
            ("(echo one) > /dev/fd/1", "one\n["),
            ("echo one > /dev/stderr", "one\n["),
            ("echo one | tee /dev/stdout | wc -l", "2\n["),
            ("cat /dev/stdin", "["),
            ("cat < /dev/stdin", "["),
            ("echo one | cat /dev/stdin", "one\n["),
            ("echo done", "done\n["),
        ] {
            let text = server.run(cmd);
            assert!(text.starts_with(expected) && !text.contains("exit"), "{args:?} {cmd}: {text}");
        }
        server.finish();
    }
}

/// Spellings that no check of names finds end at the null device and in the log.
#[cfg(unix)]
#[test]
fn the_protocol_is_not_on_the_standard_descriptors() {
    let mut server = Server::start(&["mcp"]);
    assert!(server.run("cat /dev/./stdin").starts_with('['));
    assert!(server.run("echo hidden > /dev/./stdout").starts_with('['));
    assert!(server.run("/bin/sh -c 'cat; echo child; echo log >&2'").starts_with("child\n[stderr]\nlog\n"));
    server.finish();
}

#[test]
fn too_many_wrappers_do_not_end_the_server() {
    let mut server = Server::start(&["mcp"]);
    for wrapper in ["env ", "time ", "xargs "] {
        let text = server.run(&format!("echo x | {}echo", wrapper.repeat(5000)));
        assert!(text.contains("nested commands") && text.contains("exit 125"), "{text}");
    }
    assert!(server.run("echo alive").starts_with("alive\n"));
    server.finish();
}

fn cli(args: &[&str], input: &[u8]) -> Output {
    // The code page of a Windows console might make text of any bytes.
    let mut child = fastsh(args).env("FASTSH_FALLBACK_ENCODING", "none").spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn redirected_cli_output_keeps_bytes_that_are_not_text() {
    // No NUL among them: that alone used to keep the bytes.
    let bytes: Vec<u8> = (1..=255).rev().cycle().take(10_000).collect();
    for cmd in ["cat", "cat /dev/stdin", "cat | cat; true", "env cat -"] {
        let out = cli(&["run", "-q", "--stdin", cmd], &bytes);
        assert!(out.status.success(), "{cmd}");
        assert!(out.stdout == bytes, "{cmd}: {} bytes", out.stdout.len());
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{cmd}");
    }
}

#[test]
fn stdin_of_a_cli_command_is_that_of_its_pipe() {
    let out = cli(&["run", "-q", "--stdin", "echo inner | cat /dev/stdin; cat /dev/stdin"], b"outer\n");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "inner\nouter\n");
}
