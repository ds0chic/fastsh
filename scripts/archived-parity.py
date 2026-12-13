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
  "fastsh-linux-arm64": {
    "A": {
      "binsha": "a944afe7f5600b6f35382ac9635335b6bb5179ea130932899f67d8e43c86206a",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16679398993,
      "run": 49122472464,
      "tarsha": "aabb547cda9a0cb76ad4f79315da312997d088ad4d3fb888bd9ac8e2beada303",
      "zipsha": "d9cc5eb857c824b5c0123b6968943b67b2cab74e5283989651c2307197c5c762"
    },
    "B": {
      "binsha": "a74d3632e66e48cb0af3d199bc7ba14b3a352c87da5b87fbb324ebb4ae76cd69",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16686744700,
      "run": 49140607946,
      "tarsha": "053ec8eb07275645e34cc0cd01b0efa56437a440cba36f149f7c6764baaecf4c",
      "zipsha": "c8645b5d2701d02d67347270e70e021b42f59c33b248891d8569552fce207f4d"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "binsha": "32adf251748805c90404e636968ea32e8a1e5c387b60e7ff97de8b658a407e4c",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16679467877,
      "run": 49122472464,
      "tarsha": "652ba1d9888cd008fb6a417d38dd55627cdbed696e86c80c07fd455ec715c2e0",
      "zipsha": "234fc16c392615b3fec226ff93906c19eaf9d6ea6be18c6f66130b875eac78ac"
    },
    "B": {
      "binsha": "6e03cf16385f28f6d87c07cd638ff057dba7501f84aa0bff2ff96080d604ef3c",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16686679515,
      "run": 49140607946,
      "tarsha": "be4b1764c5027559e51fcebadfcf1934b0378c8d9436e76dbe2e46f285b867d7",
      "zipsha": "56d2079f23c67d3da5c963474fa90cecff8af76ae9988f27776e6f0bcae4a39e"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "binsha": "8d1d6bfcfe7cd1f2af24d324315fa7dcb1b28de1600db5d6cc3edc02b9dcc7e6",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16679823028,
      "run": 49122472464,
      "tarsha": "9acef5cffde55950fcbbe03144935a65f81e58af41e9d6b0abcf507274bd4915",
      "zipsha": "6e828998508de010dff290fa76138ba60d45500d03d7f9ee563f0e9080366398"
    },
    "B": {
      "binsha": "8783a134cd42b8ac955b4e66dc4466e3149dbdbd669caa7db1311ceec1d294da",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16688271367,
      "run": 49140607946,
      "tarsha": "0202429a58c789f32d2487ac788bb910e97c6ecf56db4e834856d2c6604a2def",
      "zipsha": "21c51bfa76a988390985c34293261fce4d84af7d255f2fd815e72e43772936a5"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "binsha": "0b4999da476e3c62be6712bc4e26b17b306d6af9b1f8fa08f8e5d747110ca6f9",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16680481307,
      "run": 49122472464,
      "tarsha": "127e14b3148e534b534ed3ec9dd0050a209c542dddc44a55f1d3158d2f428c71",
      "zipsha": "02ecc99d3691c88a038d538193779b1c9a5d82bcefe63eb0dcd0f5707ddfb931"
    },
    "B": {
      "binsha": "f9e38491a5ae7481c305ff9ff4d0e87cc7e223a80792df2f7317406b8f328531",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16686978852,
      "run": 49140607946,
      "tarsha": "c625c69a31af4bedc3dcf4473b13f1c7b597202db5b3ae687a9948f65ed29ec3",
      "zipsha": "23bd15846786c34b47fcf5798fdf98c8d9513182a4b12c3d70f76edbccaae8af"
    }
  },
  "fastsh-windows-amd64": {
    "A": {
      "binsha": "1ecedcc070d10442c9d481ea8430f2231602690bbdb04270a37c4de8f93177bf",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16679029858,
      "run": 49122469381,
      "zipsha": "6f8cbfdb263c1a2ca122128e8e9a436ce1186032865e213bdc47a230fffe87f1"
    },
    "B": {
      "binsha": "a43fba4dd756c6a9cca97a7da1469f83b0911dad6c62f4acf9a6f6a275ca8985",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16687946337,
      "run": 49140605425,
      "zipsha": "9d3ff43d41d2f7627581607b84e83009214c20ef8a29d8e1c8bc283aac70b993"
    }
  },
  "fastsh-windows-arm64": {
    "A": {
      "binsha": "f00813b0896e628f9a170c996ba31f9fe4622a73a33193a64ae852cd40b26616",
      "branch": "release/fastsh-1.5.1",
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "id": 16679124618,
      "run": 49122469381,
      "zipsha": "0472d6c8e4d00fd96c87e76dcf1069a8a798bd64c07bdb8bac77acd26ec14f6b"
    },
    "B": {
      "binsha": "b28a1d96aabb26d0017d55a8fb4ca339ad8e5948d6b55e91a551d2994edbe4c2",
      "branch": "release/fastsh-1.5.2",
      "commit": "11fcc73e6e4c413affd30eecf6e84201c24fa693",
      "id": 16687587913,
      "run": 49140605425,
      "zipsha": "83975aee91946312d597fb5044e37422beb304d69aee3ae7ea6fd5ea2c897874"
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
            check(info["version"] == ("1.5.1" if side == "A" else "1.5.2"), "manifest version")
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

    expected="fastsh 1.5.1" if side == "A" else "fastsh 1.5.2"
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
