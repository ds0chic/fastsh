"""Fastsh warm-cache, end-to-end CLI comparison; prints paired samples to the CI log."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile
import time


def fixture(cwd):
    expected = {}
    payload = b"#" * 1031
    root = cwd / "tree"
    (root / "empty").mkdir(parents=True)
    for i in range(48):
        label = f"tree/b{i:02}"
        for j in range(8):
            leaf = cwd / label / f"d{j:02}"
            leaf.mkdir(parents=True)
            for k in range(8):
                (leaf / f"f{k:02}").write_bytes(payload)
        expected[label] = math.ceil(64 * len(payload) / 1024)
    expected["tree/empty"] = 0
    expected["tree"] = math.ceil(48 * 64 * len(payload) / 1024)
    return expected


def run(exe, cmd, cwd, env):
    start = time.perf_counter_ns()
    p = subprocess.run([exe, "run", "-q", cmd], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                       capture_output=True, timeout=45)
    ms = (time.perf_counter_ns() - start) / 1e6
    if p.returncode != 0 or p.stderr:
        raise AssertionError((exe.name, cmd, p.returncode, p.stderr[:512]))
    return p.stdout, ms


def validate(data, oracle):
    rows = [row.split("\t") for row in data.decode("utf-8").splitlines()]
    parsed = {label.replace("\\", "/"): int(size) for size, label in rows}
    if len(rows) != len(oracle) or parsed != oracle:
        raise AssertionError(("synthetic KiB oracle mismatch", parsed, oracle))


def compare(exes, cmd, cwd, env, oracle):
    ref, _ = run(exes[0], cmd, cwd, env)
    validate(ref, oracle)
    pairs = []
    for i in range(54):  # 4 warmup pairs, 50 recorded AB/BA pairs.
        times = [None, None]
        for side in ((0, 1) if i % 2 == 0 else (1, 0)):
            out, times[side] = run(exes[side], cmd, cwd, env)
            if out != ref:
                raise AssertionError((cmd, "stdout changed", out[:512], ref[:512]))
        if i >= 4:
            pairs.append(times)
    print("DU_PAIRED_MS", json.dumps({"command": cmd, "base_then_candidate_columns": pairs,
          "first_pair_order": "AB", "stdout_sha256": hashlib.sha256(ref).hexdigest()}))
    for which, samples in zip(("base", "candidate"), zip(*pairs)):
        print("DU_STATS", cmd, which, "median_ms", round(statistics.median(samples), 3),
              "p95_nearest_rank_ms", round(sorted(samples)[math.ceil(.95*len(samples))-1], 3))
    deltas = [100*(b-a)/a for a,b in pairs]
    print("DU_PAIRED", cmd, "median_pct_change", round(statistics.median(deltas), 3),
          "candidate_faster_pairs", sum(d < 0 for d in deltas), "/", len(deltas), flush=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for pos in ("base", "candidate"):
        p.add_argument(pos, type=lambda s: Path(s).resolve(strict=True))
    args = p.parse_args()
    env = dict(os.environ, FASTSH_NO_METRICS="1", FASTSH_QUIET="1")
    print("DU_CONTEXT", platform.platform(), platform.machine(),
          "48 groups * 8 directories * 8 files * 1031 bytes, one empty directory",
          "local temp volume; warmed tree, new CLI process per sample; no timing gate")
    with tempfile.TemporaryDirectory(prefix="fastsh-du-paired-") as tmp:
        cwd = Path(tmp).resolve()
        oracle = fixture(cwd)
        for cmd, want in (("du -s tree", {"tree": oracle["tree"]}), ("du -d 1 tree", oracle)):
            compare((args.base, args.candidate), cmd, cwd, env, want)
