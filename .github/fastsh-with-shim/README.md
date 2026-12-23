# fastsh v1.6.0 with optional MCP shim 0.1.0

This archive includes the native shim and the **same fastsh 1.6.0 engine binary** as the standalone CLI for this platform, not the engine from the earlier Dev release. BUILD.json identifies both binaries, the exact CLI producer, source, target and SHA-256 values. Verify the downloaded archive with the consolidated v1.6.0 SHA256SUMS.txt before using its contents. Extract into a fresh directory; do not overwrite a running shim or engine. The optional Windows dashboard is a separate download on the same release.

For direct CLI use, run engine/fastsh (engine/fastsh.exe on Windows) as normal. Nothing installs itself, updates your settings or redirects an existing MCP connection.

For ordinary stdio MCP only: follow MCP-SHIM.md. Put the shim at a stable absolute path and create a **new, private local store** outside your projects. Stage the bundled engine with its executable SHA-256 from BUILD.json:

    ABS_SHIM --store ABS_PRIVATE_STORE stage 1.6.0 ENGINE_EXE_SHA256 ABS_ENGINE
    ABS_SHIM --store ABS_PRIVATE_STORE mcp [--root EXISTING_ROOT]

After staging, explicitly change the selected host's ordinary stdio command/argument array to the second command, preserving its working directory, environment and optional root. Reconnect that entry once. Do not configure OMP essential this way. Subsequent compatible engine updates can be staged in the same store; stderr's serving revision is the activation evidence, not the stage result. In-flight calls drain; sessions stay pinned until reconnect. Restage a trusted prior engine to roll it back, or restore the original direct CLI command/args and reconnect to bypass the shim. Updating the shim executable itself requires reconnecting. No remote download, daemon, user-data capture, automatic old-engine deletion or config migration.

Apple Silicon (macos-arm64) only: neither program in this bundle was ever executed on Apple Silicon. The shim was cross-compiled on Linux with zig as the linker, the engine on an Intel Mac. The bundle did not go through the acceptance test that the other platforms passed. Only CPU type, minimum macOS version, linked libraries, ad-hoc code signature and checksums were checked; see `note` and `static_checks` in BUILD.json. If the shim does not start, use engine/fastsh directly.

LICENSE, THIRD_PARTY_LICENSES.txt and licenses/ accompany these binaries.
