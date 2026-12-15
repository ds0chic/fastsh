# Native MCP shim microbenchmark (not a release)

This branch exists only to compare two isolated implementation changes against
the exact r2 baseline, using the real executable and stdio connection. No default
fastsh entry point, installed configuration, main branch, tag, or stable release
changes. No combined variant is evaluated here.

| Role | Commit | Tree |
| --- | --- | --- |
| Baseline | `65b146f0468af6ac1a4106fd6ca3b8c9cc903abf` | `91dd5be3533fb211e0d62ba74eb2cbed78224615` |
| Reused one-frame ACK channel | `570c2546693e3f67709644728dfdfa7baff23b06` | `dcfec77533e1ae594a302578048f7efe98d15925` |
| Persistent stdout writer lock | `449e2d05517cac33e3ae875c3e863a530fa8a357` | `f9f37670381816341a9468d57f26192c01a7439d` |

The first comparison tests *replacement by a reusable bounded return channel*;
it cannot separate allocator cost from the different channel implementation.
The second only extends the lock's lifetime; frame validation and per-frame flush
still happen before an ID is settled.

## Build and functional gates

- Compile only on ordinary GitHub-hosted Windows and Linux x64. Rust 1.100.1,
  locked crates, identical optimized flags for all three shim executables.
  Source SHA and tree checked from each detached worktree. Each variant must
  pass its unit tests, strict Clippy and the existing full real fastsh plus
  synthetic two-generation acceptance script before measuring.
- `build-native.sh` checks the wrapper's pinned merge parents and worktrees.
  It produces a receipt with the workflow SHA, attempt, native host, sources,
  trees, and hashes of all binaries and benchmark scripts.
- Linux measurements run on the same hosted runner. On Windows, the hosted job
  produces only short-retention **test inputs**, not an installer or release
  asset. Verify the artifact and its manifest against the exact run, attempt,
  source, architecture and per-file hashes. Run it only on the explicitly authorized desktop, supplying the expected host as a private CLI argument, using the
  authorized temporary directory. No Windows compilation or installed fastsh
  lookup. Do not publish that desktop's raw measurements with the CI job.
- Existing fixture coverage includes typed cancellation, abandoned cancellation,
  half-close drain, session pinning, lock competition, atomic cutover, high
  request traffic, 32 MiB preservation, truncated output and candidate failure.
  Additional benchmark preflight closes an ordinary client's output pipe
  while the fixture replies; fail if the relay does not close without hanging.
  No real project, metrics ledger, or data is read.

## Measurement

Use Python standard library. Run only against manifest-verified binaries using
isolated temp HOME, AppData/XDG, current directory and `--root`, with metrics off.
The two shims in each pair launch the same hash of the engine on that host;
an equal-count set of short warmups is excluded. Pipe write+flush through the
last newline is timed, then ID, contents and exit status are validated.

Each platform runs three fresh-process rounds. **Per candidate in each round**:
2,000 paired real warm short echo calls, 200 paired batches, 200 paired groups
of four concurrent requests, and four paired 32 MiB frames. Frames are checked
against the r2 fixture's exact SHA-256 on every sample. No variants or platforms
are pooled when scoring. Within each workload exactly half of pairs execute
AB and half BA, shuffled from a recorded seed. Process launch and workload
order alternate; the candidate order alternates and the A/A calibration rotates
between candidates. A/A uses 400 paired short calls in each round, timing two
independent connections to the baseline binary.

Windows preflight samples CPU load without GUI input; a busy host stops the
experiment, and six consecutive busy monitoring samples stop a run rather than
competing with foreground work. No affinity, clock, security or power settings
are changed. On either host the report includes CPU observations, individual
durations and order, elapsed p50/p95/p99, per-round summaries and large-frame
throughput. Peak memory is the shim process's high-water mark (Windows
PeakWorkingSetSize / Linux VmHWM), including startup; not the child or
whole machine. With only 12 measured large pairs per variant, its p95/p99
are descriptive only.

The primary effect is candidate-minus-baseline paired median RTT. Report a
95% bootstrap interval, resampling contiguous 50-pair blocks within each
round (1,200 replications); the interval is conditional on these runs, not an
estimate across machines. A win needs a negative median in every round and
the top of the interval at or below minus the largest of 10 µs, 2% of the
baseline short p50, and the largest |A/A round median|. Guardrails reject
short p95/p99 regressions over max(20 µs, 5%), batch/parallel p50/p95 over
max(50 µs, 5%), large throughput down >5%, or large peak memory up >1 MiB.
Passing on both hosts is required to recommend any change. A combined variant
requires positive independent results for both and a separately reviewed test.

No timing result is implied before these native measurements run. This protocol
does not measure ARM or a proprietary MCP client.
