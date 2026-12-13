"""Paired Windows x64 MCP parity and response-time check, no compilation or install."""
import contextlib
import hashlib
import io
import json
import math
import os
from pathlib import Path
import random
import re
import statistics
import struct
import subprocess
import tempfile
import threading
import time
import zipfile

REPO = "ds0chic/fastsh"
STABLE_COMMIT = "15ea9faafb09f6c75f2787ef426e7ba4da3ce102"
STABLE_DIGEST = "2de08d3283bfe1fb1fe6fc21335d088e968e659600ae75dd428b1b3563dd81bd"
CANDIDATE_COMMIT = "d807fab3c64a6ccd16e833d97b16392d2fd9cf83"
CANDIDATE_RUN = 49071569998
CANDIDATE_ARTIFACT = 16658815644
CANDIDATE_ZIP_SHA256 = "bb336047693ae5b3a3a443e0a644ec6305c97547d95755ba79355205dd50135b"
CANDIDATE_DIGEST = "86a4c67d279d0aec414868ed1a9556d7a80feefda2b577e4bd54f2cd15240516"
EXE = "fastsh-windows-x86_64.exe"
PAIRS = 30
COUNT = "rg --counts -F -e AUDIT_MATCH src tests"
WORK = [
    ("cold", COUNT), ("second", COUNT), ("warm1", COUNT), ("warm2", COUNT), ("warm3", COUNT),
    ("single_listing", "rg --files -g '*.rs' src"),
    ("merged_listing", "rg --files -g '*.rs' tests src src"),
    ("filtered_search", "rg -l -g '*.rs' AUDIT_MATCH tests src"),
    ("outline", "outline --match audit_fn --max-lines 0 src/unit_00"),
    ("find", "find src tests -mindepth 2 -type f -iname '*.rs'"),
]

def check(ok, detail):
    if not ok:
        raise ValueError(detail)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def gh_api(path):
    return subprocess.check_output(
        ["gh", "api", "--allow-escape-sequences", f"repos/{REPO}/{path}"], timeout=120)


def acquire(base):
    check(os.name == "nt", "native Windows only")
    tag = json.loads(gh_api("git/ref/tags/v1.5.0"))
    check(tag["object"]["sha"] == STABLE_COMMIT, "unexpected tag")
    old = subprocess.check_output([
        "curl.exe", "-q", "--silent", "--show-error", "--fail", "--location",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "2",
        f"https://github.com/{REPO}/releases/download/v1.5.0/{EXE}",
    ], timeout=120)
    check(digest(old) == STABLE_DIGEST, "unexpected release hash")
    run = json.loads(gh_api(f"actions/runs/{CANDIDATE_RUN}"))
    check(run["head_sha"] == CANDIDATE_COMMIT and run["conclusion"] == "success"
          and run["head_branch"] == "opt/fastsh-audit-integrated", "unexpected build")
    item = json.loads(gh_api(f"actions/artifacts/{CANDIDATE_ARTIFACT}"))
    check(item["name"] == "fastsh-windows-amd64" and not item["expired"]
          and item["workflow_run"]["id"] == CANDIDATE_RUN
          and item["workflow_run"]["head_sha"] == CANDIDATE_COMMIT, "wrong artifact")
    blob = gh_api(f"actions/artifacts/{CANDIDATE_ARTIFACT}/zip")
    check(item["digest"] == "sha256:" + CANDIDATE_ZIP_SHA256
          and digest(blob) == CANDIDATE_ZIP_SHA256, "wrong zip hash")
    with zipfile.ZipFile(io.BytesIO(blob)) as z:
        new = z.read(EXE)
        check(digest(new) == CANDIDATE_DIGEST, "unexpected exe hash")
        check(z.read("SHA256SUMS-amd64.txt") == f"{CANDIDATE_DIGEST}  {EXE}\n".encode(),
              "wrong embedded checksum")
    for side, exe in [("A", old), ("B", new)]:
        off = struct.unpack_from("<I", exe, 60)[0]
        check(exe[:2] == b"MZ" and exe[off:off+6] == b"PE\0\0\x64\x86", "not x64 PE")
        folder = base / side
        folder.mkdir()
        (folder / EXE).write_bytes(exe)


def prepare(root):
    paths = []
    for group in ("src", "tests"):
        for d in range(24):
            parent = root / group / f"unit_{d:02}"
            parent.mkdir(parents=True)
            for i in range(20):
                if i % 2 == 0:
                    name = f"source_{i:02}.rs"
                    first = f"pub fn audit_fn_{d}_{i}() {{ }}\n"
                    paths.append(f"{group}/unit_{d:02}/{name}")
                else:
                    name = f"source_{i:02}.ts"
                    first = f"export function module_{d}_{i}() {{ }}\n"
                data = first + "// AUDIT_MATCH\n" + ("// " + "sample line " * 8 + "\n") * 32
                (parent / name).write_bytes(data.encode("ascii"))
    return sorted(paths)


def env_for(base):
    keep = {"SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS"}
    env = {k:v for k,v in os.environ.items() if k.upper() in keep}
    home = base / "home"
    home.mkdir(exist_ok=True)
    for key in ("USERPROFILE", "LOCALAPPDATA", "APPDATA", "HOME", "TEMP", "TMP"):
        env[key] = str(home)
    env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32")
    env["FASTSH_NO_METRICS"] = "1"
    return env


@contextlib.contextmanager
def serve(exe, root, env):
    proc = subprocess.Popen(
        [exe, "mcp", "--root", root], cwd=root, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        creationflags=subprocess.CREATE_NO_WINDOW)
    timer = threading.Timer(30, proc.kill)
    timer.start()
    serial = 0
    def request(method, params, notify=False):
        nonlocal serial
        body = {"jsonrpc":"2.0", "method":method, "params":params}
        if not notify:
            serial += 1
            body["id"] = serial
        line = (json.dumps(body, separators=(",", ":")) + "\n").encode("utf-8")
        start = time.perf_counter_ns()
        proc.stdin.write(line)
        proc.stdin.flush()
        if notify:
            return
        while True:
            data = proc.stdout.readline()
            elapsed = time.perf_counter_ns() - start
            check(data, f"{method} process lost")
            response = json.loads(data)
            if "id" not in response:
                continue
            check(response["id"]==serial and "result" in response, f"{method} bad frame")
            return response["result"], elapsed / 1_000_000
    try:
        info, _ = request("initialize", {"protocolVersion":"2024-11-05","capabilities":{},
                            "clientInfo":{"name":"native-audit-ab","version":"1"}})
        check(info.get("serverInfo") and "protocolVersion" in info, "unexpected initialize response")
        request("notifications/initialized", {}, notify=True)
        yield request
        proc.stdin.close()
        check(proc.wait(timeout=8)==0, "bad server exit")
    finally:
        timer.cancel()
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)


def session(exe, root, env, paths, reference):
    row = {}
    with serve(exe, root, env) as request:
        for label, command in WORK:
            response, ms = request("tools/call", {"name":"run", "arguments":{
                "cmd":command, "max_output_bytes":262144, "compact":False, "timeout_ms":10000}})
            text="\n".join(c["text"] for c in response["content"])
            check(not response.get("isError"), (label,"command failed",text[:160]))
            lines = text.splitlines()
            check(lines and re.match(r"^\[\d+(?:\.\d+)?ms \u00b7 built-in", lines[-1]),
                  (label,"expected built-in footer",lines[-1:] if lines else []))
            lines[-1] = re.sub(r"^\[[0-9.]+ms ", "[TIME ", lines[-1])
            payload = lines[:-1]
            if command == COUNT:
                check(payload==["AUDIT_MATCH\t960"], (label,payload[:4]))
            elif label == "outline":
                check(len(payload)==10 and all("audit_fn_" in x for x in payload), (label,payload[:4]))
            else:
                expected = paths if label!="single_listing" else [x for x in paths if x.startswith("src/")]
                check(payload==expected, (label,len(payload),len(expected),payload[:3],expected[:3]))
            normalized = re.sub(r"(?m)^\[[0-9.]+ms (?=\u00b7 built-in)", "[TIME ", text)
            fingerprint = digest(normalized.encode())
            check(reference.setdefault(label,fingerprint)==fingerprint, (label,"output drift"))
            row[label] = ms
    row["first2"] = row["cold"] + row["second"]
    row["steady"] = statistics.median(row[k] for k in ["warm1","warm2","warm3"])
    row["ten"] = sum(row[k] for k,_ in WORK)
    return row


def summary(records):
    result = {}
    def pct(a,b):
        return round((b/a-1)*100,2)
    def quantile(x):
        return sorted(x)[math.ceil(.95*len(x))-1]
    rng = random.Random(150)
    for metric in ("cold","first2","steady","single_listing","merged_listing","filtered_search","outline","find","ten"):
        old, new = ([row[side][metric] for row in records] for side in ("A","B"))
        pairs = list(zip(old,new))
        intervals = []
        for _ in range(1500):
            a,b = zip(*rng.choices(pairs,k=len(pairs)))
            intervals.append(pct(statistics.median(a),statistics.median(b)))
        intervals.sort()
        m0,m1 = statistics.median(old),statistics.median(new)
        t0,t1 = quantile(old),quantile(new)
        result[metric]={"median":[m0,m1],"median_pct":pct(m0,m1),"paired_ci95_pct":[intervals[37],intervals[1462]],
                        "p95":[t0,t1],"p95_pct":pct(t0,t1),"wins":sum(b<a for a,b in pairs)}
    return result


def run():
    with tempfile.TemporaryDirectory(prefix="fastsh-audit-ab-") as folder:
        base=Path(folder).resolve()
        acquire(base)
        workspace=base/"fixture"
        paths=prepare(workspace)
        env=env_for(base)
        ref={}
        samples=[]
        for side in "AB":
            exe=base/side/EXE
            check(subprocess.check_output([exe,"--version"],cwd=workspace,env=env,timeout=12).strip()==b"fastsh 1.5.0","unexpected version")
            session(exe,workspace,env,paths,ref)
        for round_no in (1,2):
            for i in range(PAIRS):
                order="AB" if (i+round_no)%2 else "BA"
                sample={"round":round_no,"i":i,"order":order}
                for side in order:
                    sample[side]=session(base/side/EXE,workspace,env,paths,ref)
                samples.append(sample)
            print("verified pairs:",len(samples),flush=True)
        out = {"A":STABLE_COMMIT, "B":CANDIDATE_COMMIT, "hashes":[STABLE_DIGEST,CANDIDATE_DIGEST],
               "fixture":"960 files (480 Rust and 480 TS) in 48 folders, generated locally",
               "measurement":"MCP request write to stdout readline, excludes handshake, JSON decoding and fixture generation. Fresh processes; warmed OS cache. Metrics disabled.",
               "commands":WORK, "response_digests":ref, "samples":samples, "overall":summary(samples),
               "by_round":[summary([p for p in samples if p["round"]==n]) for n in (1,2)],
               "by_order":{s:summary([p for p in samples if p["order"]==s]) for s in ("AB","BA")}}
        Path("audit-ab.json").write_text(json.dumps(out,indent=2)+"\n",encoding="utf-8")
        print(json.dumps(out["overall"]),flush=True)


if __name__=="__main__":
    run()
