# fastsh desktop dashboard

The desktop app is the optional Windows x86_64 dashboard accompanying fastsh v1.5.6. It does not install the CLI, register MCP clients, start agents, or upload metrics. It reads the CLI's local JSONL ledger; it can save desktop preferences and the alerts-cleared marker locally.

Download the separate **fastsh-desktop-windows-x86_64.zip** from the same GitHub release, verify its SHA-256 against the release checksums, then extract and open **fastsh-desktop.exe**. The first desktop build is unsigned; Windows may show a warning. Use the fastsh CLI assets separately on other platforms.

The dashboard normally shows records from **%LOCALAPPDATA%/fastsh/metrics.jsonl**. It honors **FASTSH_METRICS_PATH** when set to a nonblank path. An explicit **--ledger <path>** overrides both. The desktop preferences stay at their normal location when you view a different ledger.

The desktop is a standalone Rust crate with its own Cargo.lock. Its Windows build uses the Windows SDK resource compiler. The CLI build and installation path are unchanged.
