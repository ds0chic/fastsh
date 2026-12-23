# AGENTS.md — AI Agent Guide for `fastsh`

Guide for coding agents using `fastsh` MCP or modifying this repository.

---

## 1. Using `fastsh` MCP

Strictly **3 tools** (zero `anyOf`/`oneOf`):

| Tool | Use | Key Parameters & Defaults |
| --- | --- | --- |
| `run` | Single POSIX/bash command | `cmd`, `cwd?`, `timeout_ms?`, `compact?` (`false`), `max_output_bytes?` (`16384` Claude Code/Desktop, Codex and Cursor; `8800` all others including unknown clients) |
| `run_batch` | Parallel (`cmds`) or DAG (`jobs`: `id`, `after`, `after_any`, `$OUT_<id>`, `$FILE_<id>`) | Default budget **`8,800 B`** (`%TEMP%\fastsh-out-*.txt` spill if exceeded) |
| `session` | Background servers, watchers, REPLs | `action` (`start\|read\|write\|kill\|list`), `id?`, `cmd?`, `cwd?`, `input?`, `wait_for?` (regex / `port:<N>`) |

- **Batch independent work in 1 call** (`run_batch` with top-level `cwd` + `cmds`); keep `8,800 B` cap.
- **Prefer zero-spawn built-ins over `python -c`:** `rg --counts`, `rg -E cp932`, `rg -N -I`, `fd -H --no-ignore -t f`, `fd ... | xargs wc -l | grep -v ' total$' | sort -rn`, `outline --match 'fn run_' src`, `slice a:1-80 b:20-90`, `awk`, `jq`, `sed`, `iconv`, `diff`, `sha256sum`, `compact`.
- **Two-step `fetch`:** `fetch <url>` for the `L...` structural map (1-hour cache + `ETag` `304`), then `--query`, `--section`, `--find`, or `--lines A-B` (< 10 ms; `--fresh` bypasses cache).
- **Fallback & opt-out:** On `shell parse error` or `unsupported flag`, check the syntax first. Only without `--root` or `FASTSH_ROOT` can `FASTSH_NO_BUILTIN` select external tools. A configured root keeps registered built-ins internal.

---

## 2. Source Architecture (`x86_64-pc-windows-msvc`, `+crt-static`)

| Path | Responsibility |
| --- | --- |
| `build.rs` + `assets/fastsh.ico` | Zero-crate Win32 `.res` icon embedding for `fastsh.exe` |
| `src/main.rs` | Clap CLI + `rmcp` stdio MCP server (`run`, `run_batch`, `session` with `_meta.anthropic/alwaysLoad` + `2026-07-28` `clientInfo`) |
| `src/shell/` | `deno_task_shell` POSIX execution (`exec`, `batch`, `fs_ops`, `search`, `text_ops`, `fence`, `preprocess`, `heredoc`), Windows paths, `--root` fence, DAG `run_batch` |
| `src/builtins_text.rs`, `src/builtins_code.rs`, `src/diff.rs`, `src/encoding.rs`, `src/hash_ops.rs` | `awk`, `xargs`, `jq`, `outline` (incl. C#/Java/Kotlin/Markdown), `slice`, Myers `diff`, `iconv` & `rg -E`/`sed -i` transcoding, native Windows CNG `md5sum`/`sha*sum`, `fold`, `compact` |
| `src/runner_win.rs` | Isolated `CreateProcessW`, Job Objects, 150 ms orphan-pipe close, `NTFS`/`ReFS` check |
| `src/workspace_cache.rs`, `src/ignore_stamps.rs` | 64 MB LRU cache + overlapped `ReadDirectoryChangesW` watcher (`FASTSH_NO_CACHE=1` disables); cached file lists also check the ignore files that the watcher cannot see |
| `src/session.rs` | Background `SessionManager` + `fastsh doctor` |
| `src/web.rs`, `src/digest.rs`, `src/output.rs`, `src/update.rs` | SChannel HTTPS `fetch` (route-first proxy/WinINET + SSRF guard), `websearch`, `smart_digest`, UTF-8 byte capping & spills, explicit SHA-256-verified `fastsh update [--check]` |
| `src/local_time.rs` | Time zones (`TZ` of a command, C library, Win32) and `strftime` formats for `date` and `ls -l` |
| `src/atomic_fs.rs` | Shared fenced atomic file writer (`SafeAtomicFile` / `write_atomic_safe`) with transient Windows lock retry |
| `src/agents.rs` | Canonical `AgentSpec` registry for all 22 supported coding agents |
| `src/install.rs` | `AgentSpec`-driven 22-agent installer/uninstaller (`--only`, MSIX physical-exe resolution, span-preserving JSONC, Codex/Grok TOML, Hermes/DSH/Strata YAML), Win32 Start Menu `.lnk`, MCP-gated `--with-rules` & `PreToolUse` hooks/guards |
| `src/metrics.rs`, `src/ui.rs`, `src/ui.html` | Privacy-safe `metrics.jsonl` (`FASTSH_NO_METRICS=1`, known-verb allowlist, wrapper/preamble-aware attribution, shared `SavingsConfig`, structured alert params), loopback `127.0.0.1` server + CSRF/framing guards, behavioral dashboard |

---

## 3. Checks & Engineering Invariants

```powershell
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
.\target\release\fastsh.exe doctor
```

On Linux with `gawk`, `python3 scripts/verify-gnu.py [binary]` compares built-in `sed`, `awk` and `grep` with GNU. Add a case to `scripts/gnu_cases.py` with every change to them, and delete the known difference that you fix.

1. **Keep strictly 3 MCP tools** (`run`, `run_batch`, `session`) with **0** `anyOf`/`oneOf` and `_meta: {"anthropic/alwaysLoad": true}` (`mcp_schema_has_zero_anyof_and_keeps_three_tools` + CI live check).
2. **Route all built-in paths through `--root`:** `ctx.resolve_path(..., PathAccess::Read | Write | Unlink)`. Note that `--root` / `FASTSH_ROOT` is a built-in FS fence + `cwd` guardrail (not an OS process/network sandbox for spawned external binaries), and `fetch` enforces `LoopbackOnly` (+ optional `FASTSH_SSRF_ALLOW_CIDRS`) on direct `fetch` vs `Strict` (blocking loopback + IMDS/RFC1918) on cross-origin redirects and `websearch --fetch`, using route-first proxy/WinINET resolution.
3. **Invalidate `workspace_cache::global()`** on every file-mutating built-in.
4. **Never exceed UTF-8 `max_output_bytes`** or split mid-character / leave unclosed code fences.
5. **Stay dependency-lean & Windows-native:** Use `windows-sys`, Windows SChannel TLS (no OpenSSL/Perl/C toolchains), and zero PII/personal paths/unreleased model names in tests or docs.
6. **Never block the `LocalSet` thread in built-ins:** Built-in commands must never perform synchronous pipe I/O (`stdout`/`stderr`/`stdin`) or filesystem/PATH I/O directly on the single-threaded `LocalSet` executor; route pipe writes through `write_pipes_async` or offload execution + I/O into `tokio::task::spawn_blocking`.
7. **Fail loudly in `awk` and `sed`:** Syntax or semantics they do not support must exit 2 with a message, never print a result that differs from GNU.
8. **Closed readers stop external producers as in bash:** After `cmd | head -1`, the next write of `cmd` fails. If it ignores that, it runs on; only endless producers (`is_endless_producer`: `tail -f`, `ping -t`, ...) are ended on Windows, after five seconds. With `pipefail`, a `cmd` that ended this way reports a failure. Built-in `grep`, `sed` and `awk` print what each piece of piped input gives before they wait for more (`TextBlocks`, `PipedInput`). When their own reader has gone, they must not kill the build before them (`make | grep warning | head -5`): they read on and drop their output until the input ends, which gives the usual exit code, or until 4 KiB are dropped, which is when GNU filters notice (`filter_io`). Then they end silently with exit code 1. After an endless producer they do so at their next write or, on Unix, when no input arrives for a second. Only UTF-16 or binary text, `awk` with a regex `RS`, and an unfinished line or record are collected first.
9. **Never open the names of the standard streams:** `/dev/stdin`, `/dev/stdout`, `/dev/fd/1`, ... mean the streams of the command, not those of fastsh, where the MCP protocol runs. A built-in that reads or writes operands asks `fence::is_stdin` / `fence::std_stream` first; `ctx.resolve_path` refuses these names.
