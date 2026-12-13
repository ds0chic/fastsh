"""Run the exact archived executables on disposable native hosts. No compilation or install."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import re
import statistics
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zipfile

REPO = "ds0chic/fastsh"
CHECKS=[]


def record(message):
    CHECKS.append(message)
    print(message,flush=True)


PINS = {
  "fastsh-windows-arm64": {
    "A": {
      "run": 49090731405,
      "id": 16666805900,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "c5d16214f90abf9dc6d8070c4a763c3b191b809086017ef99d2aa0bd7d43a5ee",
      "binsha": "145da3b5f849665c5d6bfed99177dc7d766ca34e89ae8b747284f75bda6d692c"
    },
    "B": {
      "run": 49128724260,
      "id": 16682736188,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "21bc87f0a18e5f0891d824c5afb1cf2bd202b8352b2b108c554fea69a9e4bebe",
      "binsha": "8943da9b4c7c2876a86a862b2689c4cd3b61ed9f9d7b95261d4da3a97c5ce20d"
    }
  },
  "fastsh-windows-amd64": {
    "A": {
      "run": 49090731405,
      "id": 16666686653,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "1e3a50b9d076abfd9f1a9fd5e93c267729b27be26ddc5bf4c8ccc739e1eabeb1",
      "binsha": "290c76c04b2c0b4e13b2f0da72b4e802b34149a0482fe08b5085a7e35083e863"
    },
    "B": {
      "run": 49128724260,
      "id": 16682751100,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "d2fa76507ece402b7c3117a1f5c5851d9b0048e239f530515efe6e0eec45f004",
      "binsha": "053acd5e84b0f4bb687d4bf074ad15ad2de1e6f16b0d2b7c772f2baff745b0cc"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "run": 49090734457,
      "id": 16666392323,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "55b4ee9381ba543c58d5237d121ba7844001451180f5bcd1e6ea5d6e2229484a",
      "tarsha": "be1c3e597ee28647195c393815b6e23be3c23d95a7f023f4e31c3f1b7b4c4d69",
      "binsha": "78d69fb71d1aea830358b21dc940cf1e684b341a5a00eec837d7ac942d7537df"
    },
    "B": {
      "run": 49128728169,
      "id": 16682624530,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "1c94cd83293cbe4d2a58f744a66e6b59da8b92185cf3e0ded7274ff412b0a502",
      "tarsha": "86920c2dca220f19694e3422f175267fce5cf5c70633c8e3d606edf49c5b440e",
      "binsha": "eedb7ac9c0c63e1a9e32a664307408f26885ac8b0d73813d9399bc5289f3dec2"
    }
  },
  "fastsh-linux-arm64": {
    "A": {
      "run": 49090734457,
      "id": 16666562004,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "6ea3e31b52cce1ba93708b32c1ce7a7c62edd17be789290419f6cf1503a094ca",
      "tarsha": "8a719507c98b0c0456ee0a842b6490652a8fd0524609dba153bfca7c71e2c6ff",
      "binsha": "64eb485bc4c62bcb89b51cbe3f582229cd9da2f14c605bf3d6aaef7a8a0bf48c"
    },
    "B": {
      "run": 49128728169,
      "id": 16682795643,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "17d955a78986dfac9d9bfa05e230bb4b920c9b2ff81ba8c9164b0e7157cc56fd",
      "tarsha": "9818cb6b44f1965549a645c0326fe2242f2237d44ce3c35724d9ecaa4abefd5a",
      "binsha": "5cbd37b53f730ba90b10213b4326b0594713cdf5d84208300f0578a1df977a05"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "run": 49090734457,
      "id": 16666797538,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "6b764297583fbe4794f6e4068c9767e474202a43b40dc2a0b62aad187fcb0e6a",
      "tarsha": "5427b57b024256fbde6a67d6e21ffb76f1853b5f29842562cd8645b04d9da1f0",
      "binsha": "0503c93431590035ca9ce676fb8873aa08379c0d0828e127ed1499d717d08483"
    },
    "B": {
      "run": 49128728169,
      "id": 16682389916,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "e84ab4e2205125f515f95e348752e10dfef6cecb6e95a23295e672605bae341c",
      "tarsha": "af827503850665540a7b01e1d2e409f87bbedeb72af9a60bf66413190cab1929",
      "binsha": "5e9d4be476fcf91e45b51e6d95ac5c40ad74907ab83442eb353d754ae40ab0a6"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "run": 49090734457,
      "id": 16666865964,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "8efcb6fe14843658839a9d88519abf0ba0313d25e69c5695e71354f781829730",
      "tarsha": "db15ca7ee420c7e87c1911a59e794ec18254313be2677d104f5ae98814042d8f",
      "binsha": "ad8461b53da304fd434e85be862ede83ceabcc3642a09e13ee98becd42264068"
    },
    "B": {
      "run": 49128728169,
      "id": 16681849034,
      "commit": "a31d8443e3082fa869329a3caa18364f9463b945",
      "branch": "opt/fastsh-walk-cache-guards",
      "zipsha": "898f73d758f4c872a84edb0ec34c8dd871febbec7b529b6caa08893e1826b55a",
      "tarsha": "cf9f1d95a104a1742b0a61f26b54ad225657bb793eb39aa3df382a95da624f6e",
      "binsha": "a7d6c6a2e8cf21ffa424ea268e01b4a788d6cfb56c92d510907cccd20b6f9cd9"
    }
  }
}
NAME = os.environ["ASSET"]
WINDOWS = os.name == "nt"
EXE = (NAME.replace("amd64", "x86_64") + ".exe") if WINDOWS else "fastsh"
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


def acquire(side, base):
    pin = PINS[NAME][side]
    run_id, tag = pin["run"], pin["id"]
    run = json.loads(gh_api(f"actions/runs/{run_id}"))
    check(run["head_sha"] == pin["commit"] and run["conclusion"] == "success"
          and run["head_branch"] == pin["branch"], "unexpected build revision")
    item = json.loads(gh_api(f"actions/artifacts/{tag}"))
    check(item["name"] == NAME and not item["expired"]
          and item["workflow_run"]["id"] == run_id
          and item["workflow_run"]["head_sha"] == pin["commit"], "unexpected asset")
    data = gh_api(f"actions/artifacts/{tag}/zip")
    check(len(data) == item["size_in_bytes"] and digest(data) == pin["zipsha"]
          and item["digest"] == "sha256:" + pin["zipsha"], "zip mismatch")
    arm = NAME.endswith("arm64")
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        if WINDOWS:
            binary = archive.read(EXE)
            arch = NAME.split("-")[-1]
            check(archive.read(f"SHA256SUMS-{arch}.txt").decode().split() == [digest(binary), EXE],
                  "inner PE checksum")
            off = struct.unpack_from("<I", binary, 60)[0]
            check(binary[:2] == b"MZ" and binary[off:off+4] == b"PE\0\0"
                  and struct.unpack_from("<H",binary,off+4)[0] == (0xaa64 if arm else 0x8664), "PE CPU")
        else:
            filename = NAME + ".tar.gz"
            payload = archive.read(filename)
            check(digest(payload) == pin["tarsha"]
                  and archive.read("SHA256SUMS.txt").decode().split() == [digest(payload), filename],
                  "inner tar checksum")
            with tarfile.open(mode="r:gz", fileobj=io.BytesIO(payload)) as tar:
                check(tar.getmember(EXE).isfile() and tar.getmember(EXE).mode == 0o755, "archive mode")
                binary = tar.extractfile(EXE).read()
                info = json.loads(tar.extractfile("BUILD.json").read())
            check(info["version"] == "1.5.0", "manifest version")
            check(info["commit"] == pin["commit"] and info["run"] == str(run_id)
                  and info["sha256"] == digest(binary), "manifest")
            if sys.platform == "darwin":
                check(struct.unpack_from("<II",binary) == (0xfeedfacf,0x0100000c if arm else 0x01000007), "Mach CPU")
            else:
                check(binary[:6] == b"\x7fELF\x02\x01"
                      and struct.unpack_from("<H", binary, 18)[0] == (183 if arm else 62), "ELF CPU")
    check(digest(binary) == pin["binsha"], "executable SHA256")
    folder = base / side
    folder.mkdir()
    exe = folder / EXE
    exe.write_bytes(binary)
    if not WINDOWS:
        exe.chmod(0o755)
    print(side, pin["commit"], pin["binsha"], flush=True)
    return exe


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
    if os.name != "nt":
        home = base / "home"
        home.mkdir(exist_ok=True)
        return {"HOME": str(home), "TMPDIR": str(home), "PATH": "/usr/bin:/bin",
                "FASTSH_NO_METRICS": "1", "LANG": "en_US.UTF-8"}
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
def serve(exe, root, env, rooted=True):
    proc = subprocess.Popen(
        [exe, "mcp"] + (["--root", root] if rooted else []), cwd=root, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    timer = threading.Timer(30, proc.kill)
    timer.start()
    serial = 0
    cancelled = set()
    def request(method, params, notify=False, cancel=False):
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
        if cancel:
            time.sleep(0.12)
            cancelled.add(serial)
            request("notifications/cancelled", {"requestId":serial,"reason":"native test"}, notify=True)
            return
        while True:
            data = proc.stdout.readline()
            elapsed = time.perf_counter_ns() - start
            check(data, f"{method} process lost")
            response = json.loads(data)
            if "id" not in response or response["id"] in cancelled:
                continue
            check(response["id"]==serial and "result" in response, f"{method} bad frame")
            return response["result"], elapsed / 1_000_000
    try:
        info, _ = request("initialize", {"protocolVersion":"2024-11-05","capabilities":{},
                            "clientInfo":{"name":"native-artifact-parity","version":"1"}})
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


def mixed_root_search(call, root):
    # Ordinary workspace with siblings using different default filters.
    a=root/"app"
    b=root/"plain"
    for folder in (a,b/"target",b/"node_modules"):
        folder.mkdir(parents=True)
    (a/".ignore").write_bytes(b"ignored.rs\n")
    for path in (a/"main.rs",a/"ignored.rs",b/"lib.rs",b/"target"/"build.rs",b/"node_modules"/"dep.rs"):
        path.write_bytes(f"pub fn sym_{path.stem}() {{}}\n// NORMAL_MARKER\n".encode())
    combined=["app/main.rs","plain/lib.rs","plain/node_modules/dep.rs","plain/target/build.rs"]
    def expect(cmd,lines):
        full=call("run",cmd=cmd,compact=False,max_output_bytes=65536).splitlines()
        check(full and re.match(r"^\[[0-9.]+ms \u00b7 built-in",full[-1]) and full[:-1]==lines,
              (cmd,lines,full[:12]))
    expect("rg --files app plain",combined)
    expect("rg --files plain",["plain/lib.rs"])
    expect("rg --files app",["app/main.rs"])
    expect("rg -l NORMAL_MARKER plain app",combined)
    expect("fd -t f plain",["plain/lib.rs"])
    expect("rg --files --no-ignore plain",combined[1:])
    expect("rg --counts NORMAL_MARKER plain",["NORMAL_MARKER\t1"])
    expect("rg --counts NORMAL_MARKER app plain",["NORMAL_MARKER\t4"])
    expect("rg --files plain",["plain/lib.rs"])
    detail=call("run",cmd="outline plain",compact=False)
    check("sym_lib" in detail and "sym_dep" not in detail and "sym_build" not in detail,
          ("outline",detail[:200]))
    record("B: mixed roots cold, individually warm, reversed, count, no-ignore, fd and outline policies")
    sample=b/"lib.rs"
    for before,after in [("NORMAL_MARKER","CHANGED_SHORT"),("CHANGED_SHORT","EXPANDED_LONGER_MARKER"),
                         ("EXPANDED_LONGER_MARKER","NORMAL_MARKER")]:
        saved=sample.read_bytes()
        call("run",cmd=f"sed -i.bak 's/{before}/{after}/' plain/lib.rs")
        check((b/"lib.rs.bak").read_bytes()==saved and sample.read_bytes()==saved.replace(before.encode(),after.encode()),
              ("sed update",before,after))
        expect(f"rg --counts -g '*.rs' {after} plain",[f"{after}\t1"])
    record("B: repeated warm edits replace shorter and longer text, preserve previous bytes in backup")


def behavior(exe, root, env, side):
    root.mkdir()
    def cli(*args):
        proc = subprocess.run([exe, *args], env=env, cwd=root, timeout=12,
                              stdin=subprocess.DEVNULL, capture_output=True)
        check(proc.returncode == 0, (args, proc.returncode, proc.stderr[:150]))
        return proc.stdout.decode("utf-8").replace("\r\n","\n")

    expected="fastsh 1.5.0"
    reported=cli("--version").strip()
    check(reported==expected, ("version",side,reported))
    record(f"{side} archive executable: {reported}")
    (root/"input.json").write_bytes('{"flag":true,"x":"界"}\n"界"\n'.encode())
    check(cli("run","-q","jq -cr '.' input.json")=='{"flag":true,"x":"界"}\n界\n', "CLI compact and raw")
    print(side,"CLI: version, jq compact and raw",flush=True)
    with serve(exe,root,env) as send:
        def call(name,**args):
            reply,_=send("tools/call",{"name":name,"arguments":args})
            text="\n".join(part["text"] for part in reply["content"])
            check(not reply.get("isError"), (name,text[:160]))
            return text

        tools,_=send("tools/list",{})
        check(sorted(t["name"] for t in tools["tools"])==["run","run_batch","session"],"MCP surface")
        batch=call("run_batch",jobs=[{"id":"a","cmd":"printf payload"},
                        {"id":"b","after":["a"],"cmd":'echo "got:$OUT_a"'}])
        check("got:payload" in batch, "DAG")
        if side=="B":
            mixed_root_search(call,root)
            inside = root/"inside"
            inside.mkdir()
            ordinary=inside/"real.txt"
            ordinary.write_bytes(b"ALLOWED\n")
            link=inside/"shortcut.txt"
            try:
                link.symlink_to(ordinary)
            except OSError as exc:
                if not WINDOWS or getattr(exc,"winerror",None)!=1314:
                    raise
                record("B: in-root file symlink unavailable due to Windows runner privileges")
            else:
                for _ in range(2):
                    listing=call("run",cmd="fd -t l inside",compact=False).splitlines()
                    check(listing[:-1]==["inside/shortcut.txt"], ("allowed link",listing[:4]))
                record("B: allowed in-root file symlink listed twice within owned workspace")
            sample=root/"locked.txt"
            backup=root/"locked.txt.bak"
            sample.write_bytes(b"ORIGINAL\n")
            backup.write_bytes(b"PREVIOUS\n")
            sample.chmod(0o444)
            try:
                failed,_=send("tools/call",{"name":"run","arguments":{
                    "cmd":"sed -i.bak 's/ORIGINAL/EDITED/' locked.txt","timeout_ms":4000}})
                check(failed.get("isError") and sample.read_bytes()==b"ORIGINAL\n"
                      and backup.read_bytes()==b"PREVIOUS\n" and not list(root.glob("locked.txt*.tmp.*")),
                      "read-only in-place edit should fail without changing the prior backup")
            finally:
                sample.chmod(0o600)
            record("B: read-only target refused; earlier backup and original retained, no staged files")
            reply,elapsed=send("tools/call",{"name":"run","arguments":{
                "cmd":"echo READY; sleep 5; echo UNEXPECTED_TAIL", "timeout_ms":150}})
            payload="\n".join(part["text"] for part in reply["content"])
            check(reply.get("isError") and "timed out" in payload and "UNEXPECTED_TAIL" not in payload
                  and elapsed<4500,("compound deadline",elapsed,payload[:200]))
            check("NEXT_OK" in call("run",cmd="echo NEXT_OK"), "cannot retry after timeout")
            record("B MCP: compound timeout, no trailing output, immediate retry")
            send("tools/call", {"name":"run","arguments":{"cmd":"echo BEGIN; sleep 10; echo END"}},cancel=True)
            check("RETRY_OK" in call("run",cmd="echo RETRY_OK"), "unresponsive after client cancellation")
            record("B MCP: cancellation notification and responsive retry")
        before=b"alpha\nold\r\n\nlast"
        sample=root/"mixed.txt"
        sample.write_bytes(before)
        if side=="B":
            call("run",cmd="sed -i 's/unrelated/new/' mixed.txt")
            check(sample.read_bytes()==before, "mixed no-op drift")
        call("run",cmd="sed -i.bak 's/^old$/new/' mixed.txt")
        check(sample.read_bytes()==before.replace(b"old",b"new"), "in-place update")
        check((root/"mixed.txt.bak").read_bytes()==before,"backup not byte-identical")
        for folder in ["left","right"]:
            (root/folder).mkdir()
            (root/folder/"a").write_bytes(b"CHECK\n")
        def count(n):
            out=call("run",cmd="rg --counts -F -e CHECK left right left")
            check(f"CHECK\t{n}" in out.splitlines(), ("unexpected match count",n,out[:100]))

        count(2)
        count(2)
        call("run",cmd="sed -i 's/CHECK/OTHER/' left/a")
        count(1)
        call("run",cmd="cp -f right/a left/a")
        count(2)
        start=call("session",action="start",cmd="cmd /q" if WINDOWS else "/bin/cat",wait_ms=150)
        match=re.search(r"session (\S+) started \(pid \d+\)",start)
        check(match, ("session start",start[:150]))
        sid=match.group(1)
        check(sid in call("session",action="list"),"missing session")
        text=call("session",action="write",id=sid,
                  input="echo ROUNDTRIP_OK\r\n" if WINDOWS else "ROUNDTRIP_OK\n",
                  wait_for="ROUNDTRIP_OK",timeout_ms=4000)
        check("ROUNDTRIP_OK" in text and "wait_for timed out" not in text,"session write")
        call("session",action="read",id=sid,wait_ms=10)
        call("session",action="kill",id=sid)
        check(sid not in call("session",action="list"),"session retained")
        print(side,"MCP: DAG, sed+backup, 4 warm/cold edit checks and interactive session",flush=True)


def run():
    with tempfile.TemporaryDirectory(prefix="fastsh-artifact-smoke-") as folder:
        base=Path(folder).resolve()
        executables={side:acquire(side,base) for side in "AB"}
        env=env_for(base)
        for side,exe in executables.items():
            behavior(exe,base/("files-"+side),env,side)
        workspace=base/"fixture"
        paths=prepare(workspace)
        reference={}
        samples=[]
        for i, order in enumerate(("AB","BA")):
            row={"round":1,"order":order,"i":i}
            for side in order:
                row[side]=session(executables[side],workspace,env,paths,reference)
            samples.append(row)
        check(len(reference)==len(WORK), "incomplete response set")
        result={"asset":NAME, "pins":PINS[NAME], "commands":WORK, "response_sha256":reference,
                "workload":"960 files, 48 subfolders, fresh MCP runners, no metrics. Output parity only.",
                "samples":samples,"checks":CHECKS}
        Path("native-parity.json").write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")
        print(NAME, "PASS: verified archived binaries; CLI and live MCP,",len(samples)*2,"x 10 matched normalized responses",flush=True)


if __name__ == "__main__":
    run()
