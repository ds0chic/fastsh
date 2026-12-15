# fastsh MCP shim v0.1.0 Dev 1

Opt-in development preview for **ordinary MCP stdio**. This package includes a
shim and a matching fastsh 1.5.7 **test engine**, not a stable CLI release.
Tested packages are Windows x86-64 and Linux x86-64 (Ubuntu 24.04 with glibc
and OpenSSL 3). No macOS/ARM packages, GUI-client certification, automatic
update, automatic integration changes, or OMP essential support. Windows
binaries are unsigned.

## Start using the preview

1. Obtain the package and SHA256SUMS.txt from the same GitHub prerelease.
   Calculate the SHA-256 of the **archive** (PowerShell Get-FileHash or Linux
   sha256sum) and compare it with SHA256SUMS.txt before extracting. Extract
   into a new directory you control; don't overwrite your installed fastsh.
2. Choose a **new** private local store under a user-controlled directory
   that already exists. Do not place the store inside the MCP --root,
   or on a network share. The shim creates it with private permissions.
   Read BUILD.json for the **engine executable's** SHA-256. Do not pass the
   archive digest or the shim digest to the stage command.

Stage the package's engine:

    ABS_SHIM --store ABS_STORE stage 1.5.7 ENGINE_SHA256 ABS_ENGINE

On Windows the shim and bundled engine are fastsh-mcp-shim.exe and
engine/fastsh.exe; on Linux they are fastsh-mcp-shim and engine/fastsh.
Replace placeholders with absolute paths, and quote paths containing spaces.
Staging checks the digest, then runs the engine's version probe. Only stage
binaries you already trust; a matching digest alone is not publisher identity.

Set the MCP command to ABS_SHIM with arguments ["--store", "ABS_STORE", "mcp"].
Keep the existing MCP working directory and environment. If your current entry
sets --root, append the same --root and its path as two separate arguments.
Reconnect once (or start a fresh host chat if it cannot reconnect MCP).
For OMP essential, leave the existing integration untouched.

## Stage a later engine or go back

Run the same stage command with a later trusted binary, its exact version and
its verified binary digest. The client stays connected when an eligible idle
connection switches; the stderr line "serving revision N" confirms activation.
A pending call, incomplete cancellation or a session started on that connection
can prevent switching. It does not migrate sessions, replay commands, or
hot-replace the shim itself. The original tool catalog may remain visible until
reconnect. To roll back, restage the trusted prior binary and confirm activation.
To undo the preview, restore your previous MCP command/args and reconnect.
A failed default requires a fresh store; stored binaries are not auto-cleaned.

See MCP-SHIM.md for exact lifecycle, compatibility, and framing limits.
BUILD.json records product source, packaging workflow, toolchain, and digests.
LICENSE, THIRD_PARTY_LICENSES.txt and licenses/ accompany the binaries.
