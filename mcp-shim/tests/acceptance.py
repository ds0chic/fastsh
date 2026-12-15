"""Native GitHub runner acceptance: one host connection, real CLI and two fixture engines."""
import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import statistics
import subprocess
import tempfile
import threading
import time


def check(ok, detail):
    if not ok:
        raise AssertionError(detail)


def wait_for(condition, message, seconds=20):
    end = time.monotonic() + seconds
    while not condition():
        if time.monotonic() >= end:
            raise AssertionError(message)
        time.sleep(0.025)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def rss_bytes(host):
    # Snapshot of this test's own shim only, not peak usage or a worker total.
    pid = host.proc.pid
    if os.name == "nt":
        result = subprocess.check_output(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                                          f"(Get-Process -Id {pid}).WorkingSet64"], timeout=20)
        return int(result.strip())
    return 1024 * int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], timeout=5).strip())


def stage(path, version, *, expect=True, checksum=None):
    p = subprocess.run([SHIM, "--store", STATE, "stage", version, checksum or digest(path), path],
                       cwd=ROOT, env=ENV, stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    check((p.returncode == 0) == expect, (path, p.returncode, p.stderr))
    return p.stdout


def active():
    return json.loads((STATE / "active.json").read_bytes())["revision"]


def log(generation):
    path = ROOT / (generation + ".jsonl")
    return path.read_bytes().splitlines(keepends=True) if path.exists() else []


class Host:
    def __init__(self, binary=None):
        cmd = [binary] if binary else [SHIM, "--store", STATE]
        self.proc = subprocess.Popen(cmd + ["mcp", "--root", ROOT], env=ENV, cwd=ROOT,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.lines = queue.Queue()
        self.diagnostics = []

        def stdout():
            for line in self.proc.stdout:
                self.lines.put(line)
            self.lines.put(None)

        def stderr():
            for line in self.proc.stderr:
                self.diagnostics.append(line.decode("utf8", "replace"))

        self.readers = [threading.Thread(target=fn, daemon=True) for fn in (stdout, stderr)]
        for reader in self.readers:
            reader.start()

    def __enter__(self):
        return self

    def __exit__(self, exc, *_):
        with contextlib.suppress(BrokenPipeError):
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=12)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            raise
        for thread in self.readers:
            thread.join(timeout=3)
        if exc is None and not getattr(self, "expected_stop", False):
            check(self.proc.returncode == 0, self.diagnostics)
            check(self.lines.get(timeout=3) is None, "unrequested external frame")

    def note(self, text):
        wait_for(lambda: any(text in msg for msg in self.diagnostics), "missing diagnostic: " + text)

    def send(self, ident, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method, "params": params or {}}
        if ident is not None:
            msg["id"] = ident
        # Whitespace, CRLF and field order are intentional; probes must replay
        # exactly these bytes, not a regenerated client identity.
        self.proc.stdin.write((json.dumps(msg, ensure_ascii=False) + "\r\n").encode())
        self.proc.stdin.flush()

    def recv(self, ident, key="result"):
        line = self.lines.get(timeout=25)
        check(line, ("engine closed", self.diagnostics))
        msg = json.loads(line)
        check(msg.get("id") == ident and key in msg, str(msg)[:300])
        return msg[key]

    def rpc(self, ident, method, params=None, key="result"):
        self.send(ident, method, params)
        return self.recv(ident, key)

    def start(self):
        self.rpc("init", "initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                        "clientInfo": {"name": "codex-mcp-client", "version": "1"}})
        self.send(None, "notifications/initialized")
        view = self.rpc("user-catalog", "tools/list")
        check(sorted(t["name"] for t in view["tools"]) == ["run", "run_batch", "session"], view)
        return view

    def call(self, ident, name="run", **args):
        return self.rpc(ident, "tools/call", {"name": name, "arguments": args})

    def once(self, ident, name="run", **args):
        result = self.call(ident, name, **args)
        check(not result.get("isError"), result)
        return "\n".join(c["text"] for c in result["content"])


def stable_for_two_polls(host):
    end = time.monotonic() + 2.3
    n = 0
    while time.monotonic() < end:
        n += 1
        check(host.rpc("ping-" + str(n), "ping")["engine"] == "a", "serving generation changed")
        check(active() == 1, "default changed before settlement")
        time.sleep(0.1)


def switch():
    stage(A, "0.0.1")
    stage(B, "0.0.2", checksum="0" * 64, expect=False)
    stage(B, "0.0.3", expect=False)
    check(active() == 1 and not (STATE / "candidate.json").exists(), "failed stage changed pointers")
    with Host() as h:
        h.rpc("discover", "server/discover", key="error")
        view = h.start()
        (ROOT / "wait").touch()
        stage(B, "0.0.2")
        wait_for(lambda: any(ROOT.glob("warming-*")), "candidate not warming")
        h.send(7, "tools/call", {"name": "run", "arguments": {"cmd": "settle"}})
        check(h.call("7", cmd="progress")["engine"] == "a", "typed IDs or active routing")
        (ROOT / "wait").unlink()
        h.send(None, "notifications/cancelled", {"requestId": "7"})
        h.send(None, "notifications/cancelled", {})
        stable_for_two_polls(h)
        switched_at = time.perf_counter()
        h.send(None, "notifications/cancelled", {"requestId": 7})
        check(h.recv(7, "error")["code"] == -32800, "wrong cancellation target")
        h.note("serving revision 2")
        print("SETTLEMENT_TO_SWITCH_MS", round(1000 * (time.perf_counter() - switched_at), 3))
        check(active() == 2, "not promoted")
        check(h.call("after", cmd="ready")["engine"] == "b", "not switched")
        check(view == h.rpc("again", "tools/list"), "connection schema changed")
    # Neither a hidden probe nor candidate diagnostics reached client stdout.
    a, b = log("a"), log("b")
    check(a[1:3] == b[:2] and len(b) >= 3, "handshake replay changed bytes")
    requests = [json.loads(line) for line in a + b]
    check([r["params"]["requestId"] for r in requests if r["method"] == "notifications/cancelled"] == [7],
          "late or duplicate cancellation delivered")
    check([r["id"] for r in requests if r["method"] == "tools/call"] == [7, "7", "after"], "call replay")
    with Host() as fresh:
        check(fresh.start() != view, "new connection should discover the new optional argument")


def pinned(kind):
    stage(A, "0.0.1")
    with Host() as h:
        if kind == "stateless":
            meta = {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {"name": "codex-mcp-client", "version": "1"}}
            h.rpc("d", "server/discover", {"_meta": meta})
            h.rpc(1, "tools/list", {"_meta": meta})
            h.note("no replayable initialize")
        else:
            h.start()
            if kind == "session":
                h.call(2, "session", action="start")
                h.call(3, "session", action="kill", id="s1")
                h.note("session.start forwarded")
            else:
                h.send(2, "tools/call", {"name": "run", "arguments": {"cmd": "swallow"}})
                h.send(None, "notifications/cancelled", {"requestId": 2})
                h.rpc("barrier", "ping")
                check(any(json.loads(row)["method"] == "notifications/cancelled" for row in log("a")),
                      "notification was not delivered to original engine")
        stage(B, "0.0.2")
        if kind == "swallow":
            h.note("waiting for pending requests")
        stable_for_two_polls(h)
        if kind == "swallow":
            check(not any(json.loads(row)["method"] == "tools/call" for row in log("b")),
                  "standby received a user request")
            h.expected_stop = True
            h.proc.stdin.close()
            check(h.lines.get(timeout=20) is None, "cancel without terminal reply emitted a reply")
            check(h.proc.wait(timeout=10) != 0, "unknown request reported settled")
            h.note("1 outstanding results unknown")
        else:
            check(not log("b"), "pinned connection should not launch standby")


def discovery():
    stage(A, "0.0.1")
    with Host() as h:
        h.rpc("probe", "server/discover", {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "codex-mcp-client", "version": "1"}}})
        h.start()
        stage(B, "0.0.2")
        h.note("serving revision 2")
        check(h.call(2, cmd="ready")["engine"] == "b", "a matching probe is not stateless use")


def half_close():
    stage(A, "0.0.1")
    with Host() as h:
        h.start()
        h.send(1, "tools/call", {"name": "run", "arguments": {"cmd": "after-eof"}})
        h.send("2", "tools/call", {"name": "run", "arguments": {"cmd": "after-eof"}})
        h.proc.stdin.close()
        check(h.recv(1)["engine"] == "a" and h.recv("2")["engine"] == "a", "lost last complete responses")
        # The fixture only emits these after seeing its own stdin EOF.


def shared_store():
    stage(A, "0.0.1")
    with Host() as first, Host() as second:
        first.start()
        second.start()
        (ROOT / "wait").touch()
        stage(B, "0.0.2")
        wait_for(lambda: len(list(ROOT.glob("warming-*"))) == 2, "both candidates did not warm")
        guard = subprocess.Popen([A, "--hold-store-lock", STATE / "store.lock"], env=ENV,
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            # A single marker from the process that holds the actual file lock.
            ready = queue.Queue()
            read = threading.Thread(target=lambda: ready.put(guard.stdout.readline()), daemon=True)
            read.start()
            check(ready.get(timeout=6).strip() == b"locked", "fixture did not lock")
            (ROOT / "wait").unlink()
            for host in (first, second):
                host.note("activation lock busy")
                check(host.call("old", cmd="old")["engine"] == "a", "lost current worker on a busy lock")
            check(active() == 1, "pointer changed under external lock")
        finally:
            guard.stdin.close()
            try:
                guard.wait(timeout=8)
            except subprocess.TimeoutExpired:
                guard.kill()
                guard.wait()
                raise
        for host in (first, second):
            host.note("serving revision 2")
            check(host.call("new", cmd="new")["engine"] == "b", "shared-store connections did not converge")
        check(active() == 2, "candidate not promoted")


def frequent():
    stage(A, "0.0.1")
    with Host() as h:
        h.start()
        (ROOT / "wait").touch()
        stage(B, "0.0.2")
        end = time.monotonic() + 12
        n = 0
        while time.monotonic() < end:
            n += 1
            check(h.rpc(f"ping-{n}", "ping")["engine"] in ("a", "b"), "invalid ping result")
            if h.call(f"call-{n}", cmd="regular")["engine"] == "b":
                check(active() == 2 and n >= 3, "upgrade didn't occur under frequent input")
                return
            if n >= 3 and (ROOT / "wait").exists() and any(ROOT.glob("warming-*")):
                (ROOT / "wait").unlink()
            time.sleep(0.03)
        raise AssertionError("frequent MCP input starved upgrade")


def failed_candidate():
    stage(A, "0.0.1")
    with Host() as h:
        h.start()
        for name, diag in [("narrow", "compatibility check failed"), ("stop", "candidate stopped")]:
            (ROOT / name).touch()
            stage(B, "0.0.2")
            h.note(diag)
            check(active() == 1 and h.call(name, cmd="continue")["engine"] == "a", "lost original")
            (ROOT / name).unlink()
        stage(B, "0.0.2")
        h.note("serving revision 4")
        check(active() == 4 and h.call(4, cmd="continue")["engine"] == "b", "restage did not recover")


def frames():
    stage(A, "0.0.1")
    with Host() as h:
        h.start()
        before = rss_bytes(h)
        h.send("large", "tools/call", {"name": "run", "arguments": {"cmd": "large", "max_output_bytes": 0}})
        raw = h.lines.get(timeout=60)
        expected = hashlib.sha256(b'{"result":{"text":"')
        for _ in range(512):
            expected.update(b"x" * 65536)
        expected.update(b'"}, "jsonrpc":"2.0", "id":"large"}\r\n')
        check(hashlib.sha256(raw).digest() == expected.digest(), "large frame changed")
        print("LARGE_FRAME", len(raw), expected.hexdigest())
        print("SHIM_RSS_SNAPSHOT_BYTES", before, rss_bytes(h))
        h.expected_stop = True
        h.send("last", "tools/call", {"name": "run", "arguments": {"cmd": "partial"}})
        check(h.lines.get(timeout=20) is None, "partial frame escaped")
        check(h.proc.wait(timeout=10) != 0, "engine death reported as success")
        h.note("no calls replayed")


def native():
    version = subprocess.check_output([CLI, "--version"], timeout=10, env=ENV).decode().strip()
    check(version == "fastsh 1.5.7", version)
    check(digest(CLI) != digest(SECOND), "need distinct real CLI builds")
    check(subprocess.check_output([CLI, "run", "-q", "echo direct-ok"], cwd=ROOT,
                                  env=ENV, timeout=15).strip() == b"direct-ok", "CLI check")
    stage(CLI, "1.5.7")
    (ROOT / "report.txt").write_text("report-value\n", encoding="utf8")
    (ROOT / "echo_session.py").write_text(
        "import sys\nprint('session-ready', flush=True)\n"
        "for line in sys.stdin:\n    print('seen-' + line.strip(), flush=True)\n", encoding="ascii")
    with Host(CLI) as direct, Host() as shim:
        shim.rpc("probe", "server/discover", key="error")
        original = direct.start()
        check(original == shim.start(), "direct and shim tool views differ")
        samples = {direct: [], shim: []}
        for i in range(28):
            for h in ((direct, shim) if i % 2 == 0 else (shim, direct)):
                start = time.perf_counter_ns()
                output = h.once(i, cmd="echo equivalence")
                elapsed = (time.perf_counter_ns() - start) / 1e6
                check(output.splitlines().count("equivalence") == 1, output)
                if i >= 4:
                    samples[h].append(elapsed)
        for name, h in [("direct", direct), ("shim", shim)]:
            times = samples[h]
            print("WARM_ECHO_MS", name, "n", len(times), "median", round(statistics.median(times), 4),
                  "p95_nearest_rank", round(sorted(times)[22], 4))
            report = h.once(30, cmd="cat report.txt")
            check("report-value" in report.splitlines(), report)
            batch = h.once(31, "run_batch", cmds=["echo first-ok", "echo second-ok"])
            check(all(batch.splitlines().count(line) == 1 for line in ("first-ok", "second-ok")), batch)
            check(re.fullmatch(r"\[\d+ms \u00b7 2 jobs \u00b7 2 built-in\]", batch.splitlines()[-1]), batch)
            check("no active sessions" in h.once(32, "session", action="list"), "session list")
        print("SHIM_WARM_RSS_SNAPSHOT_BYTES", rss_bytes(shim))
        stage(SECOND, "1.5.7")
        shim.note("serving revision 2")
        check(shim.rpc(40, "tools/list") == original, "real post-switch schema")
        check("report-value" in shim.once(41, cmd="cat report.txt").splitlines(), "real switched run")
        python = "python" if os.name == "nt" else "python3"
        started = shim.once(42, "session", action="start", cmd=python + " -u echo_session.py",
                            wait_for="session-ready", timeout_ms=8000)
        found = re.search(r"\bs\d+\b", started)
        check(found and "session-ready" in started, started)
        sid = found.group()
        answer = shim.once(43, "session", action="write", id=sid, input="hello\n",
                           wait_for="seen-hello", timeout_ms=8000)
        check("seen-hello" in answer.splitlines() and "timed out" not in answer, answer)
        check("session " + sid + " killed" in shim.once(44, "session", action="kill", id=sid), "kill")
        check("no active sessions" in shim.once(45, "session", action="list"), "session cleanup")
        shim.note("session.start forwarded")
        shim.send(46, "tools/call", {"name": "run", "arguments": {"cmd": "echo final-ok"}})
        shim.proc.stdin.close()
        final = shim.recv(46)
        check(any("final-ok" in c["text"].splitlines() for c in final["content"]), final)
    print("NATIVE", version, digest(CLI), digest(SECOND))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for arg in ("shim", "fixture_a", "fixture_b", "cli", "second"):
        parser.add_argument(arg, type=lambda s: Path(s).resolve(strict=True))
    options = parser.parse_args()
    SHIM, A, B, CLI, SECOND = (options.shim, options.fixture_a, options.fixture_b, options.cli, options.second)
    ENV = dict(os.environ, FASTSH_SHIM_FIXTURE="synthetic", FASTSH_NO_METRICS="1", PYTHONUTF8="1")
    for case in ("native", "switch", "discovery", "session", "swallow", "stateless",
                 "half_close", "shared_store", "frequent", "failed_candidate", "frames"):
        with tempfile.TemporaryDirectory(prefix="fastsh-shim-") as scratch:
            ROOT = Path(scratch).resolve() / "工作 reports"
            ROOT.mkdir()
            STATE = ROOT.parent / "private state"
            if case in ("session", "swallow", "stateless"):
                pinned(case)
            else:
                globals()[case]()
            print("PASS", case, flush=True)
