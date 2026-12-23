# Native macOS and Linux builds

The Unix builds use the same Rust CLI, MCP server, parser and built-in search engine as Windows. Download **one** matching archive and `SHA256SUMS.txt` from [fastsh v1.6.0](https://github.com/ds0chic/fastsh/releases/tag/v1.6.0). The included `BUILD.json` identifies the version, source commit, build run, native target and executable checksum.

| Release archive | Native CI environment | Runtime |
| --- | --- | --- |
| `fastsh-macos-arm64.tar.gz` | macOS 15, Apple Silicon; cross-compiled on Intel, and not run, if `BUILD.json` has `cross_compiled_on` | Mach-O arm64 |
| `fastsh-macos-x86_64.tar.gz` | macOS 15, Intel | Mach-O x86_64 |
| `fastsh-linux-x86_64.tar.gz` | Ubuntu 24.04, AMD64 | GNU/Linux, glibc and OpenSSL 3 |
| `fastsh-linux-arm64.tar.gz` | Ubuntu 24.04, ARM64 | GNU/Linux, glibc and OpenSSL 3 |

The Mac binaries are **not Developer ID signed or notarized**. Follow the normal macOS security prompts; a managed Mac may block execution. Linux builds are dynamically linked, not static musl/Alpine builds. Compatibility with older macOS or glibc versions is not implied. No home directory, configuration files, signing keys or local build toolchain are needed just to download the artifacts.

## Verify and try

Place the archive and checksum list in an empty directory. Compare the full hash of your archive with its matching line. Extract and run it only if they match.

```sh
# macOS
shasum -a 256 fastsh-*.tar.gz
# Linux
sha256sum fastsh-*.tar.gz
# Either platform
grep -F "  $(basename fastsh-*.tar.gz)" SHA256SUMS.txt
```

```sh
tar -xzf fastsh-*.tar.gz
./fastsh --version
./fastsh doctor
./fastsh run -q "printf 'hello from fastsh\\n'"
```

The release archive preserves the executable bit. It includes the binary, license and dependency inventory, these notes, and the source/build identity. The checksum detects a corrupt download; it is not a signature. Trust only the expected repository and run. The CI tests the extracted executable, not just the source build.

## MCP and optional installation

Run the executable directly or, to copy it to `~/.local/bin/fastsh` for the current user:

```sh
./fastsh install --dry-run
./fastsh install
"$HOME/.local/bin/fastsh" run -q "echo ready"
```

No shell startup file or PATH is edited. The Unix default does **not** register any agent. For example, to inspect the changes for a detected Cursor profile, run `./fastsh install --only cursor --dry-run`. Only repeat without `--dry-run` if you want that profile changed. Optional `--with-rules` requires a named `--only` selection on Unix and never installs enforcement hooks. Unix profile layouts can differ between client editions. For a manual MCP connection, use the absolute executable path as the command and `["mcp", "--root", "/absolute/path/to/project"]` as the arguments, without a shell wrapper.

`uninstall --dry-run` previews cleanup across detected profiles, **not** just the last `--only` selection. `uninstall` removes fastsh configuration, not the executable. Remove or replace your own copy manually. Unix `update` and `update --check` are unavailable. To upgrade, verify a new release archive before replacing your binary or running its installer. Windows installation and updates are separate.

## Runtime boundaries

- The same three MCP tools are exposed: `run`, `run_batch`, and `session`. Commands use the existing POSIX-like subset, not an interactive bash/zsh or a TTY.
- `--root` or `FASTSH_ROOT` guards built-in filesystem operations and the working directory. When a root is set, registered built-ins ignore `FASTSH_NO_BUILTIN` and do not fall back to external programs. It is **not** an OS sandbox for child processes or network access. Grant only the filesystem and OS permissions needed for the work.
- External programs run with native pipes and process groups. Cleanup covers the managed group, not a process that detaches into another group. Windows continues to use Job Objects.
- Unix searches revalidate cached file contents against open descriptors and enumerate current directory contents. They do **not** reuse unchecked Windows-specific directory-watcher snapshots. Do not extrapolate Windows cache timings to Unix. Set `FASTSH_NO_CACHE=1` to disable caching.
- Local usage metrics can be disabled with `FASTSH_NO_METRICS=1`. The default state directory is `~/Library/Application Support/fastsh` on macOS and `$XDG_STATE_HOME/fastsh` (default `~/.local/state/fastsh`) on Linux.

## Provenance

The native Unix adaptation incorporates selected MIT-licensed work by **GodModeAI2025** from [QwinkleTee/fastsh#115](https://github.com/QwinkleTee/fastsh/pull/115), [source commit aa07386](https://github.com/GodModeAI2025/fastsh/commit/aa07386f6890ce88847f81788b20bce3de99d5bb). That work informed the macOS process runner, hashing, cache validation, filesystem and client integration, and smoke tests. The port adapts those pieces to this fork's current capture, search and metrics code and adds the Linux backend; it does not include an upstream release or signing workflow. The accompanying MIT license and copyright notice apply.
