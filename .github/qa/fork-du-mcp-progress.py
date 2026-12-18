"""Real stdio QA; accepts ENGINE BASE_SHIM [--second DISTINCT_COMPATIBLE_ENGINE]."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time


ENV = dict(os.environ, FASTSH_NO_METRICS="1", PYTHONUTF8="1")
PY = "python" if os.name == "nt" else "python3"
IDLE = 17.5
WAIT_SCRIPT = """from pathlib import Path
import sys, time
name, mode = sys.argv[1:]
with Path(name + '.starts').open('a') as trace:
    trace.write('start\\n')
deadline = time.monotonic() + 80
while not Path(name + '.go').exists():
    if time.monotonic() >= deadline:
        sys.exit('fixture release timed out')
    time.sleep(.04)
print('fixture-' + name, flush=True)
sys.exit(3 if mode == 'fail' else 0)
"""


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def stage(shim, store, engine):
    v = subprocess.check_output([engine, "--version"], env=ENV, timeout=15).decode().strip()
    require(v.startswith("fastsh "), v)
    subprocess.run([shim, "--store", store, "stage", v.split()[1], sha(engine), engine],
                   stdin=subprocess.DEVNULL, env=ENV, capture_output=True, check=True, timeout=40)


def active(store):
    return json.loads((store / "active.json").read_bytes())["revision"]


class Host:
    def __init__(self, cmd, root):
        self.proc = subprocess.Popen([*cmd, "mcp", "--root", root], cwd=root, env=ENV,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.q = queue.Queue()
        self.diag = []
        self.unknown_ok = False

        def read_frames():
            for line in self.proc.stdout:
                self.q.put((time.monotonic(), line))
            self.q.put((time.monotonic(), None))

        def read_diag():
            for line in self.proc.stderr:
                self.diag.append(line.decode("utf8", "replace"))

        self.readers = [threading.Thread(target=f, daemon=True) for f in (read_frames, read_diag)]
        for reader in self.readers:
            reader.start()

    def __enter__(self):
        return self

    def __exit__(self, error, *_):
        try:
            try:
                self.proc.stdin.close()
            except BrokenPipeError:
                pass
            try:
                rc = self.proc.wait(16)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(5)
                if not error:
                    raise
                return
            for reader in self.readers:
                reader.join(3)
            if not error:
                require(rc == 0 or (self.unknown_ok and rc != 0 and
                        "1 outstanding results unknown" in "".join(self.diag)),
                        ("bad shutdown", rc, self.diag[-6:]))
                require(self.q.get(timeout=3)[1] is None, "unexpected frame at shutdown")
        finally:
            self.proc.stdout.close()
            self.proc.stderr.close()

    def send(self, method, ident=None, **params):
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if ident is not None:
            msg["id"] = ident
        at = time.monotonic()
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()
        return at

    def read(self, timeout):
        at, raw = self.q.get(timeout=timeout)
        require(raw is not None, ("unexpected EOF", self.diag[-6:]))
        frame = json.loads(raw)
        require(frame.get("jsonrpc") == "2.0", frame)
        return at, frame

    def result(self, ident):
        _, frame = self.read(18)
        require(frame.get("id") == ident and "result" in frame and "error" not in frame, frame)
        return frame["result"]

    def start(self):
        self.send("initialize", "init", protocolVersion="2024-11-05", capabilities={},
                  clientInfo={"name": "codex-mcp-client", "version": "1"})
        self.result("init")
        self.send("notifications/initialized")
        return self.catalog("list")

    def catalog(self, ident):
        self.send("tools/list", ident)
        catalog = self.result(ident)
        require(sorted(t["name"] for t in catalog["tools"]) == ["run", "run_batch", "session"], catalog)
        return catalog

    def call(self, ident, tool, args, token=None):
        meta = {"_meta": {"progressToken": token}} if token is not None else {}
        return self.send("tools/call", ident, name=tool, arguments=args, **meta)

    def tick(self, token, previous=None):
        at, msg = self.read(34)
        require(msg.get("method") == "notifications/progress" and "id" not in msg, msg)
        p = msg["params"]
        require(type(p["progressToken"]) is type(token) and p["progressToken"] == token, msg)
        n = p["progress"]
        require(type(n) in (int, float) and math.isfinite(n) and (previous is None or n > previous)
                and p.get("total") is None, msg)
        return at, n

    def quiet(self, duration):
        try:
            _, msg = self.read(duration)
        except queue.Empty:
            return
        raise AssertionError(("unexpected frame during quiet period", msg))


def fixture_args(case, is_batch=False, fail=False):
    cmd = f"{PY} qa_wait.py {case} {'fail' if fail else 'ok'}"
    return {"cmds" if is_batch else "cmd": [cmd] if is_batch else cmd, "timeout_ms": 78000}


def release(root, name):
    (root / (name + ".go")).touch()


def text_result(result, marker, fail=False):
    require(bool(result.get("isError", False)) == fail, result)
    lines = "\n".join(c["text"] for c in result["content"] if c["type"] == "text").splitlines()
    require(lines.count(marker) == 1, (marker, lines))


def completed_calls(h, root, shim, store, second):
    schema = h.start()
    h.call(1, "run", {"cmd": "echo quick-marker"}, "quick-token")
    text_result(h.result(1), "quick-marker")
    # A genuine tokenless request outlives a heartbeat and returns its own tool error.
    h.call(2, "run", fixture_args("tokenless", fail=True))
    h.quiet(IDLE)
    release(root, "tokenless")
    text_result(h.result(2), "fixture-tokenless", fail=True)
    for ident, name, token in [(3, "run", 71), (4, "run_batch", "batch-token")]:
        begin = h.call(ident, name, fixture_args(name, name == "run_batch"), token)
        first, n = h.tick(token)
        require(first - begin >= 13, ("early first heartbeat", first - begin))
        swapping = shim and second and name == "run_batch"
        if swapping:
            stage(shim, store, second)
        at, n2 = h.tick(token, n)
        require(at - first >= 11, ("burst instead of periodic heartbeats", at - first))
        if swapping:
            require(active(store) == 1, "switched with a live request")
            require(any("waiting for pending requests" in line for line in h.diag),
                    ("candidate not proven waiting", h.diag[-6:]))
        release(root, name)
        text_result(h.result(ident), "fixture-" + name)
        require((root / (name + ".starts")).read_text().splitlines() == ["start"], "call replayed")
        print("PASS", "shim" if shim else "direct", name, "token", repr(token),
              "progress", n, n2, "seconds", round(first-begin, 2), round(at-begin, 2), flush=True)
        if swapping:
            deadline = time.monotonic() + 25
            while active(store) != 2 and time.monotonic() < deadline:
                time.sleep(.1)
            require(active(store) == 2, ("candidate did not promote after completion", h.diag[-6:]))
            require(h.catalog("after-swap") == schema, "post-swap catalog changed")
            h.call(5, "run", {"cmd": "echo switched-marker"})
            text_result(h.result(5), "switched-marker")
    h.quiet(IDLE)
    return schema


def cancelled_call(h, shim):
    h.start()
    token = "cancel-token"
    h.call(6, "run", fixture_args("cancel"), token)
    h.tick(token)
    h.send("notifications/cancelled", requestId=6, reason="QA cancellation")
    h.send("ping", "barrier")
    seen_ping = False
    terminal = None
    end = time.monotonic() + IDLE
    while time.monotonic() < end:
        try:
            _, msg = h.read(max(.01, end - time.monotonic()))
        except queue.Empty:
            break
        if msg.get("id") == 6 and terminal is None and ("result" in msg) != ("error" in msg):
            terminal = "result" if "result" in msg else "error"
        elif msg.get("id") == "barrier" and not seen_ping and "result" in msg:
            seen_ping = True
        else:
            raise AssertionError(("unexpected post-cancel frame", msg))
    require(seen_ping, "no ping response after cancel")
    h.unknown_ok = bool(shim and terminal is None)
    print("PASS", "shim" if shim else "direct", "cancel terminal:", terminal or "not observed", flush=True)


def exercise(engine, shim, second):
    with tempfile.TemporaryDirectory(prefix="fastsh-progress-") as tmp:
        root, store = Path(tmp).resolve(), Path(tmp).resolve() / "shim-store"
        (root / "qa_wait.py").write_text(WAIT_SCRIPT, encoding="ascii")
        if shim:
            stage(shim, store, engine)
        cmd = [shim, "--store", store] if shim else [engine]
        # A swallowed cancel terminal can legitimately pin a shim connection.
        # Do not reuse that connection for idle-switch acceptance.
        try:
            with Host(cmd, root) as host:
                cancelled_call(host, shim)
        finally:
            release(root, "cancel")
        with Host(cmd, root) as host:
            return completed_calls(host, root, shim, store, second)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for arg in ("engine", "base_shim", "--second"):
        ap.add_argument(arg, type=lambda s: Path(s).resolve(strict=True))
    args = ap.parse_args()
    if args.second:
        require(sha(args.engine) != sha(args.second), "identical before/after engines")
    print("CLI SHA256", sha(args.engine), "old shim SHA256", sha(args.base_shim),
          "second SHA256", sha(args.second) if args.second else "(not tested)", flush=True)
    with ThreadPoolExecutor(max_workers=2) as pool:
        direct = pool.submit(exercise, args.engine, None, None)
        via = pool.submit(exercise, args.engine, args.base_shim, args.second)
        require(direct.result() == via.result(), "direct and old shim catalogs differ")


if __name__ == "__main__":
    main()
