# fastsh-mcp-shim (opt-in development build)

The stable host command runs **one serving `fastsh mcp` per client connection**.
This is an optional, independent Rust crate, not a change to fastsh's default
binary, update command, installers, protocol, tool schemas or caches. No listener,
shared daemon, network download, custom worker protocol or extra MCP dependency.

## Local setup and updates

Use trusted native binaries and a **new private local directory** under a
user-controlled parent, separate from your project, shell root and downloads.
Use absolute paths, including for the host executable. Where applicable, supply
the executable's verified SHA-256 (not the digest of the archive containing it).
Staging runs that binary's `--version` after checking its digest and architecture.
A caller-supplied digest checks identity, not publisher authenticity.

```text
fastsh-mcp-shim --store ABS_DIR stage MAJOR.MINOR.PATCH SHA256 ABS_FASTSH_BINARY
fastsh-mcp-shim --store ABS_DIR mcp [--root PATH]
```

1. Stage the known-good engine. The first stage creates `active.json`; later
   stages publish only `candidate.json` with a new revision. Executables live
   at `engines/SHA256/fastsh[.exe]` and are never overwritten in place.
2. Point the MCP client's executable and argument array at the second command.
   Keep the original working directory, environment and any `--root` argument.
   Reconnect once. Existing direct MCP connections cannot acquire a shim in place.
   This first version is only for **ordinary stdio MCP** entries, not in-process
   servers or OMP essential. Essential mode binds its managed executable and
   tool registration from its extension; changing only the executable or args
   in OMP's mcp.json can disable the extension's expected ownership/binding.
   Leave that configuration and its registered tool schema unchanged.
3. To upgrade, stage the new trusted executable in the same store. To roll back,
   restage the trusted prior binary. Staging is not proof of activation: look for
   `serving revision N` on stderr. The shim checks the local records about once
   per second. It promotes only after handshake, compatibility and drain gates.
   If no eligible connection exists, the previous default remains in effect.
   A new connection starts from that default before checking for a candidate.

Staging writers and promotions serialize under a per-store file lock. The last
revision wins. A busy lock defers activation, not the candidate's compatibility.
Several eligible connections can adopt the same revision independently. Files use same-directory replacement, not a cross-file transaction
or a guarantee against disk failure. Unix directories must be user-owned and
private; Windows uses a current-user ACL. No network shares, shared accounts or
untrusted state directories. The store does not defend against other processes
running as the same user. Do not move, edit or clean it while in use. There is no
automatic engine cleanup. A startup failure stops that connection rather than
selecting an unverified engine. Use a fresh store to replace a broken default or
to adopt an incompatible schema. A host update still requires reconnecting.

## Connection behavior

- The same environment, directory and arguments reach every engine. Original
  `initialize` and `notifications/initialized` bytes are replayed, never a tool
  call. Both engines receive a private `tools/list` probe. The candidate's
  stdout stays private until cutover. Only the original server handshake reaches
  the host. Engine stderr remains diagnostic, not protocol output.
- Protocol version, capabilities, server identity (excluding version), three tool
  names, required inputs, existing types, constraints, defaults and metadata must
  match. Pure documentation edits and optional top-level input additions may pass.
  The connection keeps its original catalog. Only a changed control reply to
  `tools/list` is re-encoded after a switch; no synthetic change event. Reconnect
  to see additions. OMP essential also needs its separately registered extension
  refreshed. Schema comparison cannot prove semantic compatibility.
- An active request, including a whole batch, stays on its original engine.
  Typed IDs, outstanding writes, incomplete frames and unflushed host output
  prevent cutover. The dispatch loop exclusively owns routing. A candidate
  that fails, exits early, times out or is superseded does not replace the
  serving worker. Restage after a failed probe. A ready standby waiting on a
  long call is retired after the warmup budget and reconsidered at idle.
- **Cancellation is not completion.** A matching cancellation goes to the
  original engine; a late cancellation is ignored. Only an unambiguous terminal
  result or error, flushed to the host, frees its ID. A cancellation without a
  valid requestId is ignored. Some rmcp paths swallow
  the terminal response on cancellation: the connection still serves other IDs
  but cannot switch until reconnect. There is no timeout-based inference of
  completion. Never retry a side-effecting call just because the transport ended.
- Forwarding even one `session.start` pins the connection until reconnect,
  including after failure, exit or kill. No parsing of session text, no session
  migration or ID changes. Stateless calls without an initialized lifecycle also
  pin. A pre-init ping or failed `server/discover` is only a probe; a successful
  discover can cache the first client identity, so switching requires the same
  identity on the later initialize. Windows parent-executable-only Antigravity
  attribution may not survive the extra process; supply normal clientInfo.
- An unexpected serving-engine loss closes the connection. Outstanding results
  are unknown; no automatic replay. On host stdin EOF, the shim stops admitting
  and switching, half-closes worker stdin after queued writes and drains complete
  replies through stdout EOF. The 8-second relay deadline allows for rmcp's
  5-second response drain plus transport time; any unsettled IDs are reported
  as unknown. A child still present at cleanup gets at most two more seconds
  before forced reap. Windows adds a per-worker job.
  This does not promise recovery from host termination or application crashes.
- The host accepts newline-delimited JSON-RPC 2.0, not batches or server-initiated
  requests. At most 1,024 outstanding requests; signed 64-bit or up to 2,048-byte
  string IDs; up to 16 MiB per host frame including newline. Replayable control
  frames are limited to 256 KiB; oversized control inputs disable hot switching.
  Normal replies reuse buffers. Replies above 256 KiB spill to a private
  anonymous temporary file under the store. Worker output must be complete,
  valid UTF-8 and structurally valid before the sole stdout writer forwards it.
  Tool results are scanned but not rebuilt as JSON; disk space and pipe copying
  still cost time. No new fixed cap on tool output or change to `max_output_bytes`.
- The shim does not change fastsh's shared on-disk web cache. Concurrent cache
  writers and format migrations are not addressed here.

## GitHub-only verification plan

Run on native Windows, Linux and macOS runners with the project's pinned
toolchain; the shim uses Rust 1.89+ file locking. Keep the root crate and this
crate's lockfiles separate. Build real fastsh in debug and release profiles for
two distinct binaries of the same source version. Build the test-only native
fixture in both profiles to exercise a genuine version change (0.0.1 → 0.0.2).

```text
cargo fmt --manifest-path mcp-shim/Cargo.toml --check
cargo test --manifest-path mcp-shim/Cargo.toml --locked --all-targets
cargo clippy --manifest-path mcp-shim/Cargo.toml --locked --all-targets -- -D warnings
cargo build --manifest-path mcp-shim/Cargo.toml --locked --release --bins --examples
cargo build --manifest-path mcp-shim/Cargo.toml --locked --example engine_fixture
cargo build --locked --bin fastsh --release
cargo build --locked --bin fastsh
python3 mcp-shim/tests/acceptance.py SHIM FIXTURE_DEBUG FIXTURE_RELEASE FASTSH_RELEASE FASTSH_DEBUG
```

The Python stdio harness uses synthetic data only. It checks direct versus shim
behavior, real tool calls across a switch, hidden and failed probes, typed
cancellation with and without terminal replies, session pinning, prior-default
retention, two-connection lock contention, repeated input during a candidate
probe, byte-exact 32 MiB output, EOF drain and incomplete-frame shutdown. Diagnostics
include interleaved warm echo round trips and snapshots of the shim process's
resident memory, not peak or whole-tree figures. These are not results until
the native jobs run. This harness is not a test of authenticated GUI clients.
