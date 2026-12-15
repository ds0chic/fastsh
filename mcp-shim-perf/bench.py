"""Paired native fastsh shim latency and frame measurements (no third-party Python packages)."""
import argparse
import contextlib
import ctypes
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time


ROUNDS = 3
CASES = {"short": 2000, "batch": 200, "parallel4": 200, "frame32m": 4}
SEED = 0x5F41C9
AUX = "aa"
MARK = "shim-benchmark-ok"
LARGE_SIZE = 33_554_487
LARGE_SHA = "b7f5ee2f64fa4ee04a02ff84e014ee7b076f09cfa0b494bfffe8a96f88141112"
WINDOWS = os.name == "nt"
if WINDOWS:
    from ctypes import wintypes as win

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)

    class Memory(ctypes.Structure):
        _fields_ = [("cb", win.DWORD), ("faults", win.DWORD)] + [
            (f, ctypes.c_size_t) for f in ("peak", "rss", "peak_paged", "paged", "peak_nonpaged",
                                          "nonpaged", "pagefile", "peak_pagefile")
        ]

    kernel.GetSystemTimes.argtypes = [ctypes.POINTER(win.FILETIME)] * 3
    kernel.GetSystemTimes.restype = win.BOOL
    kernel.OpenProcess.argtypes = [win.DWORD, win.BOOL, win.DWORD]
    kernel.OpenProcess.restype = win.HANDLE
    kernel.K32GetProcessMemoryInfo.argtypes = [win.HANDLE, ctypes.POINTER(Memory), win.DWORD]
    kernel.K32GetProcessMemoryInfo.restype = win.BOOL
    kernel.CloseHandle.argtypes = [win.HANDLE]
    kernel.CloseHandle.restype = win.BOOL


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def sha256(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def cpu_ticks():
    if WINDOWS:
        idle, system, user = win.FILETIME(), win.FILETIME(), win.FILETIME()
        if not kernel.GetSystemTimes(ctypes.byref(idle), ctypes.byref(system), ctypes.byref(user)):
            raise ctypes.WinError(ctypes.get_last_error())
        def convert(value):
            return (value.dwHighDateTime << 32) | value.dwLowDateTime
        return convert(idle), convert(system) + convert(user)
    with open("/proc/stat", encoding="ascii") as stat:
        first = [int(i) for i in stat.readline().split()[1:9]]
    return first[3] + first[4], sum(first)


def load_between(first, second):
    elapsed = second[1] - first[1]
    return min(100., max(0., 100 * (1 - (second[0] - first[0]) / max(elapsed, 1))))


def preflight():
    values = []
    before = cpu_ticks()
    for _ in range(5):
        time.sleep(0.60)
        after = cpu_ticks()
        values.append(round(load_between(before, after), 2))
        before = after
    if WINDOWS and (statistics.median(values) > 25 or sum(v > 45 for v in values) >= 2):
        raise RuntimeError(f"Windows host busy; no benchmark started. CPU samples: {values}")
    return values


def process_memory(pid):
    # Native process lifetime high-water mark, shim only. Includes startup.
    if WINDOWS:
        handle = kernel.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            mem = Memory()
            mem.cb = ctypes.sizeof(mem)
            if not kernel.K32GetProcessMemoryInfo(handle, ctypes.byref(mem), mem.cb):
                raise ctypes.WinError(ctypes.get_last_error())
            return {"current_bytes": mem.rss, "peak_bytes": mem.peak}
        finally:
            kernel.CloseHandle(handle)
    with open(f"/proc/{pid}/status", encoding="ascii") as status:
        rows = dict(line.split(":", 1) for line in status if ":" in line)
    return {"current_bytes": int(rows["VmRSS"].split()[0]) * 1024,
            "peak_bytes": int(rows["VmHWM"].split()[0]) * 1024}


class LoadSampler:
    def __init__(self):
        self.done = threading.Event()
        self.values = []
        self.fault = None

    def __enter__(self):
        def sample():
            try:
                prev = cpu_ticks()
                while not self.done.wait(0.35):
                    new = cpu_ticks()
                    self.values.append(round(load_between(prev, new), 2))
                    prev = new
            except (OSError, ValueError) as err:
                self.fault = err
        self.thread = threading.Thread(target=sample)
        self.thread.start()
        return self

    def check(self):
        if self.fault is not None:
            raise self.fault
        if WINDOWS and len(self.values) >= 6 and min(self.values[-6:]) > 55:
            raise RuntimeError("Windows host load stayed above 55%; stop this measurement instead of competing")

    def __exit__(self, *_):
        self.done.set()
        self.thread.join(timeout=2)


def encode(req_id, method, params):
    frame = {"jsonrpc": "2.0", "method": method, "params": params}
    if req_id is not None:
        frame["id"] = req_id
    return json.dumps(frame, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"


class Mcp:
    def __init__(self, shim, state, root, env):
        self.proc = subprocess.Popen([shim, "--store", state, "mcp", "--root", root], cwd=root, env=env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.stop = threading.Event()
        self.deadline = time.monotonic() + 20
        def watchdog():
            while not self.stop.wait(0.20):
                if time.monotonic() >= self.deadline:
                    with contextlib.suppress(OSError):
                        self.proc.kill()
                    return
        self.watcher = threading.Thread(target=watchdog, daemon=True)
        self.watcher.start()
        self.started = False

    def __enter__(self):
        try:
            _, (hello,) = self.raw(encode(-1, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                                              "clientInfo": {"name": "codex-mcp-client", "version": "1"}}))
            reply = json.loads(hello)
            require(reply.get("id") == -1 and reply["result"]["protocolVersion"] == "2024-11-05",
                    "initialize mismatch")
            self.proc.stdin.write(encode(None, "notifications/initialized", {}))
            self.proc.stdin.flush()
            _, (catalog,) = self.raw(encode(-2, "tools/list", {}))
            msg = json.loads(catalog)
            require(msg.get("id") == -2 and sorted(t["name"] for t in msg["result"]["tools"])
                    == ["run", "run_batch", "session"], "unusable tool catalog")
            self.started = True
            return self
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise

    def raw(self, frame, count=1, limit=1024 * 1024):
        self.deadline = time.monotonic() + 20
        start = time.perf_counter_ns()
        self.proc.stdin.write(frame)
        self.proc.stdin.flush()
        frames = [self.proc.stdout.readline(limit + 1) for _ in range(count)]
        stop = time.perf_counter_ns()
        require(all(raw and len(raw) <= limit and raw.endswith(b"\n") for raw in frames),
                "missing, oversized or incomplete response")
        return stop - start, frames

    def __exit__(self, exc, *_):
        try:
            with contextlib.suppress(BrokenPipeError):
                self.proc.stdin.close()
            try:
                self.proc.wait(timeout=12)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=3)
                raise
            if exc is None and self.started:
                require(self.proc.returncode == 0, "MCP failed on normal EOF")
                require(not self.proc.stdout.read(1), "unsolicited MCP frame")
        finally:
            self.stop.set()
            self.watcher.join(timeout=1)
            self.proc.stdout.close()


def stage(shim, state, engine, version, cwd, env):
    expected = [shim, "--store", state, "stage", version, sha256(engine), engine]
    r = subprocess.run(expected, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                       capture_output=True, timeout=45, check=False)
    require(r.returncode == 0, "staging failed: " + r.stderr.decode("utf-8", "replace")[-500:])


def request(case, pair):
    call = lambda ident, name, arguments: encode(ident, "tools/call", {"name": name, "arguments": arguments})
    if case == "parallel4":
        ids = [4 * pair + i for i in range(4)]
        markers = [MARK + str(i) for i in range(4)]
        return b"".join(call(i, "run", {"cmd": "echo " + m}) for i,m in zip(ids, markers)), dict(zip(ids, markers))
    ident = pair
    if case == "frame32m":
        # Matching fixture emits its ID last, with CRLF. Keep fixed ID so
        # every byte matches the already validated 32 MiB acceptance frame.
        return call("large", "run", {"cmd": "large", "max_output_bytes": 0}), {"large": ""}
    if case == "batch":
        return call(ident, "run_batch", {"cmds": ["echo bench-first", "echo bench-second", "echo bench-third"]}), {ident: ""}
    return call(ident, "run", {"cmd": f"echo {MARK}"}), {ident: MARK}


def sample(engine, case, pair):
    data, expected = request(case, pair)
    elapsed, frames = engine.raw(data, len(expected), LARGE_SIZE if case == "frame32m" else 1024**2)
    if case == "frame32m":
        require(len(frames[0]) == LARGE_SIZE and hashlib.sha256(frames[0]).hexdigest() == LARGE_SHA,
                "large frame is not byte-identical")
    else:
        seen = set()
        for frame in frames:
            msg = json.loads(frame)
            ident = msg.get("id")
            require(ident in expected and ident not in seen and "result" in msg, "wrong or missing JSON-RPC ID")
            seen.add(ident)
            body = msg["result"]
            require(not body.get("isError"), "tool failed")
            lines = "\n".join(c["text"] for c in body["content"]).splitlines()
            if case == "batch":
                require(all(lines.count(s) == 1 for s in ("bench-first", "bench-second", "bench-third"))
                        and re.fullmatch(r"\[\d+ms \u00b7 3 jobs \u00b7 3 built-in\]", lines[-1]),
                        "unexpected batch output or success footer")
            else:
                require(lines.count(expected[ident]) == 1, "missing echo output")
        require(seen == expected.keys(), "missing replies")
    return elapsed


def paired(case, first, second, count, rng, load):
    # Fresh connections per workload/round. Both sides see the same inputs and
    # same number of warmups. Each pair runs AB or BA, exactly half each.
    warm = 2 if case == "frame32m" else 24
    for n in range(warm):
        for shim in ((first, second) if n % 2 == 0 else (second, first)):
            sample(shim, case, -100 - n)
    order = [False] * (count // 2) + [True] * (count // 2)
    rng.shuffle(order)
    data = []
    for p, candidate_first in enumerate(order, 1):
        load.check()
        if candidate_first:
            b, a = sample(second, case, p), sample(first, case, p)
        else:
            a, b = sample(first, case, p), sample(second, case, p)
        data.append([a, b, "BA" if candidate_first else "AB"])
    return data


def temp_env(root):
    allowed = ("PATH", "SYSTEMROOT", "WINDIR", "SystemDrive", "ComSpec", "PATHEXT", "LANG", "LC_ALL")
    env = {name: os.environ[name] for name in allowed if name in os.environ}
    env.update(FASTSH_NO_METRICS="1", PYTHONUTF8="1")
    for name in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CACHE_HOME",
                 "XDG_CONFIG_HOME", "XDG_STATE_HOME", "TMP", "TEMP", "TMPDIR"):
        directory = root / name.lower()
        directory.mkdir(exist_ok=True)
        env[name] = str(directory)
    env["FASTSH_SHIM_FIXTURE"] = "synthetic"
    return env


def peer_close(shim, state, root, env):
    # Ordinary client disconnect while a valid large frame is in progress.
    # The response writer must not hang and must report loss, not success.
    host = Mcp(shim, state, root, env)
    with host:
        host.started = False
        host.proc.stdout.close()
        host.proc.stdin.write(request("frame32m", 1)[0])
        host.proc.stdin.flush()
        require(host.proc.wait(timeout=15) != 0, "closed stdout did not stop relay")


def run(options):
    host_cpu = platform.machine().lower()
    require(platform.system() in ("Windows", "Linux") and host_cpu in ("x86_64", "amd64")
            and struct.calcsize("P") == 8, "requires native x64 Windows or Linux")
    if WINDOWS:
        require(options.windows_host and os.environ.get("COMPUTERNAME", "").casefold() == options.windows_host.casefold(),
                "Windows benchmark is authorized only on the explicitly selected desktop")
    else:
        require(os.environ.get("GITHUB_ACTIONS") == "true", "Linux benchmark belongs on the hosted runner")
    inputs = {n: Path(getattr(options, n)).resolve(strict=True)
              for n in ("baseline", "ack", "lock", "cli", "fixture")}
    manifest = json.loads(options.manifest.read_bytes())
    fingerprints = {n: sha256(p) for n,p in inputs.items()}
    expected = {k: f["sha256"] for k,f in manifest["files"].items() if k in inputs}
    expected_refs = {
        "baseline": "65b146f0468af6ac1a4106fd6ca3b8c9cc903abf",
        "ack": "570c2546693e3f67709644728dfdfa7baff23b06",
        "lock": "449e2d05517cac33e3ae875c3e863a530fa8a357",
        "harness": options.harness,
    }
    target = "x86_64-pc-windows-msvc" if WINDOWS else "x86_64-unknown-linux-gnu"
    expected_build = {"GITHUB_SHA": options.workflow, "GITHUB_RUN_ID": options.run_id,
                      "GITHUB_RUN_ATTEMPT": "1", "NATIVE_TARGET": target,
                      "RUSTUP_TOOLCHAIN": "1.100.1-" + target}
    require(manifest["schema"] == 1 and manifest["source"] == expected_refs and manifest["build"] == expected_build,
            "wrong source set, build commit, run, attempt, architecture or toolchain")
    require(fingerprints == expected and sha256(Path(__file__).resolve()) == manifest["files"]["bench.py"]["sha256"],
            "executable or harness bytes do not match the receipt")
    require(len({fingerprints[k] for k in ("baseline", "ack", "lock")}) == 3, "variants must be distinct")
    pre = preflight()
    print("HOST", platform.platform(), host_cpu, os.cpu_count(), "initial CPU", pre, flush=True)
    rng = random.Random(SEED)
    result = {"schema": 1, "host": {"purpose": "authorized-windows-x64" if WINDOWS else "github-linux-x64",
              "system": platform.platform(), "machine": host_cpu, "cpus": os.cpu_count(), "python": sys.version,
              "cpu_preflight_pct": pre}, "manifest": manifest, "rounds": [],
              "seed": SEED, "frames": {"bytes": LARGE_SIZE, "sha256": LARGE_SHA}}
    with tempfile.TemporaryDirectory(prefix="fastsh-shim-bench-", dir=options.scratch) as tmp:
        root = Path(tmp).resolve()
        env = temp_env(root)
        cwd = root / "工作 reports"
        cwd.mkdir()
        mapping = dict(baseline=inputs["baseline"], ack=inputs["ack"], lock=inputs["lock"], aa=inputs["baseline"])
        states = {}
        for label, shim in mapping.items():
            for name, engine, version in (("real", inputs["cli"], "1.5.7"),
                                          ("fixture", inputs["fixture"], "0.0.1")):
                state = root / f"state-{label}-{name}"
                stage(shim, state, engine, version, cwd, env)
                states[label, name] = state
        for label in ("baseline", "ack", "lock"):
            peer_close(mapping[label], states[label, "fixture"], cwd, env)
        with LoadSampler() as cpu:
            for r in range(ROUNDS):
                order = ["ack", "lock"]
                if r % 2: order.reverse()
                order.insert(r, AUX)  # rotate the A/A noise control between variants
                record = {"round": r + 1, "order": order, "comparisons": {}}
                for label in order:
                    cases = [("short", 400)] if label == AUX else list(CASES.items())
                    if r % 2 and label != AUX:
                        cases[1], cases[2] = cases[2], cases[1]
                    items = {}
                    for case_index, (case, count) in enumerate(cases):
                        flavor = "fixture" if case == "frame32m" else "real"
                        before = len(cpu.values)
                        with contextlib.ExitStack() as stack:
                            started = {}
                            launch = ["baseline", label]
                            if (r + case_index) % 2:
                                launch.reverse()
                            for name in launch:
                                started[name] = stack.enter_context(Mcp(mapping[name], states[name, flavor], cwd, env))
                            a, b = started["baseline"], started[label]
                            pairs = paired(case, a, b, count, rng, cpu)
                            memory = [process_memory(s.proc.pid) for s in (a,b)]
                        items[case] = {"pairs_ns": pairs, "rss": memory, "load_pct": cpu.values[before:]}
                        print(f"ROUND {r+1} {label} {case}: {len(pairs)} pairs", flush=True)
                    record["comparisons"][label] = items
                result["rounds"].append(record)
            result["host"]["cpu_during_pct"] = cpu.values
    with options.output.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, ensure_ascii=False, separators=(",", ":"))
        stream.write("\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for arg in ("baseline", "ack", "lock", "cli", "fixture", "manifest", "output", "scratch"):
        parser.add_argument("--" + arg, type=Path, required=True)
    for arg in ("workflow", "run-id", "harness"):
        parser.add_argument("--" + arg, required=True)
    parser.add_argument("--windows-host")
    run(parser.parse_args())
