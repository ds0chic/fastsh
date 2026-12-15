//! Test-only stdio fixture. Debug and release profiles are distinct generations.
//! No commands are executed. Only generated test data in the provided root is used.
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use serde_json::{json, Value};

const B: bool = !cfg!(debug_assertions);
const GENERATION: &str = if B { "b" } else { "a" };
const VERSION: &str = if B { "0.0.2" } else { "0.0.1" };

fn catalog(narrow: bool) -> Value {
    let mut tools = vec![];
    for name in ["run", "run_batch", "session"] {
        let mut properties = json!({"cmd":{"type":"string"}, "mode":{"enum":["full","brief"]}});
        if B {
            properties["optional"] = json!({"type":"boolean"});
            if narrow {
                properties["mode"]["enum"] = json!(["brief"]);
            }
        }
        tools.push(json!({"name":name, "description":GENERATION,
            "inputSchema":{"type":"object","required":["cmd"],"properties":properties}}));
    }
    json!({"tools":tools})
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if matches!(&args[..], [arg] if arg == "--version") {
        println!("fastsh {VERSION}");
        return Ok(());
    }
    ensure!(env::var("FASTSH_SHIM_FIXTURE")? == "synthetic");
    if let [cmd, path] = args.as_slice() {
        if cmd == "--hold-store-lock" {
            let lock = OpenOptions::new().write(true).open(path)?;
            lock.lock()?;
            println!("locked");
            io::stdout().flush()?;
            io::stdin().read_line(&mut String::new())?;
            return Ok(());
        }
    }
    ensure!(args.len() == 3 && args[0] == "mcp" && args[1] == "--root");
    let dir = PathBuf::from(&args[2]);
    ensure!(dir.canonicalize()? == env::current_dir()?.canonicalize()?);
    let mut log = OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join(format!("{GENERATION}.jsonl")))?;
    let mut hold = Vec::new();
    let mut until_eof = Vec::new();
    let mut out = io::stdout().lock();
    let mut input = io::stdin().lock();
    let mut raw = String::new();
    loop {
        raw.clear();
        if input.read_line(&mut raw)? == 0 {
            break;
        }
        let request: Value = serde_json::from_str(&raw)?;
        let method = request["method"].as_str().unwrap();
        let id = &request["id"];
        let params = &request["params"];
        let cmd = params["arguments"]["cmd"].as_str().unwrap_or("");
        log.write_all(raw.as_bytes())?;
        log.flush()?;
        let result = match method {
            "server/discover" if params["_meta"].is_null() => {
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"metadata required"}})
                )?;
                out.flush()?;
                continue;
            }
            "initialize" => {
                json!({"protocolVersion":params["protocolVersion"], "capabilities":{"tools":{}},
                "serverInfo":{"name":"fastsh-fixture","version":VERSION}})
            }
            "notifications/initialized" => continue,
            "tools/list" => {
                if B && dir.join("wait").exists() {
                    fs::write(dir.join(format!("warming-{}", std::process::id())), b"")?;
                    let start = Instant::now();
                    while dir.join("wait").exists() {
                        ensure!(start.elapsed() < Duration::from_secs(8));
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                if B && dir.join("stop").exists() {
                    return Ok(());
                }
                catalog(dir.join("narrow").exists())
            }
            "tools/call" if cmd == "large" => {
                out.write_all(b"{\"result\":{\"text\":\"")?;
                let block = [b'x'; 65536];
                for _ in 0..512 {
                    out.write_all(&block)?;
                }
                write!(out, "\"}}, \"jsonrpc\":\"2.0\", \"id\":{id}}}\r\n")?;
                out.flush()?;
                continue;
            }
            "tools/call" if cmd == "partial" => {
                out.write_all(b"{\"jsonrpc\":\"2.0\",\"result\":{\"text\":\"unfinished")?;
                out.flush()?;
                return Ok(());
            }
            "tools/call" if cmd == "after-eof" => {
                until_eof.push(id.clone());
                continue;
            }
            "tools/call" if matches!(cmd, "settle" | "swallow") => {
                hold.push((id.clone(), cmd == "settle"));
                continue;
            }
            "notifications/cancelled" => {
                let target = &params["requestId"];
                if let Some(pos) = hold.iter().position(|(id, _)| id == target) {
                    let (id, settle) = hold.remove(pos);
                    if settle {
                        writeln!(
                            out,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32800,"message":"cancelled"}})
                        )?;
                        out.flush()?;
                    }
                }
                continue;
            }
            _ => json!({"engine":GENERATION}),
        };
        writeln!(out, "{}", json!({"jsonrpc":"2.0","result":result,"id":id}))?;
        out.flush()?;
    }
    for id in until_eof {
        writeln!(
            out,
            "{}",
            json!({"jsonrpc":"2.0","result":{"engine":GENERATION},"id":id})
        )?;
    }
    out.flush()?;
    Ok(())
}
