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
      "run": 49090734457,
      "id": 16666562004,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "6ea3e31b52cce1ba93708b32c1ce7a7c62edd17be789290419f6cf1503a094ca",
      "binsha": "64eb485bc4c62bcb89b51cbe3f582229cd9da2f14c605bf3d6aaef7a8a0bf48c",
      "tarsha": "8a719507c98b0c0456ee0a842b6490652a8fd0524609dba153bfca7c71e2c6ff"
    },
    "B": {
      "run": 49122472464,
      "id": 16679398993,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "d9cc5eb857c824b5c0123b6968943b67b2cab74e5283989651c2307197c5c762",
      "tarsha": "aabb547cda9a0cb76ad4f79315da312997d088ad4d3fb888bd9ac8e2beada303",
      "binsha": "a944afe7f5600b6f35382ac9635335b6bb5179ea130932899f67d8e43c86206a"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "run": 49090734457,
      "id": 16666865964,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "8efcb6fe14843658839a9d88519abf0ba0313d25e69c5695e71354f781829730",
      "binsha": "ad8461b53da304fd434e85be862ede83ceabcc3642a09e13ee98becd42264068",
      "tarsha": "db15ca7ee420c7e87c1911a59e794ec18254313be2677d104f5ae98814042d8f"
    },
    "B": {
      "run": 49122472464,
      "id": 16679467877,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "234fc16c392615b3fec226ff93906c19eaf9d6ea6be18c6f66130b875eac78ac",
      "tarsha": "652ba1d9888cd008fb6a417d38dd55627cdbed696e86c80c07fd455ec715c2e0",
      "binsha": "32adf251748805c90404e636968ea32e8a1e5c387b60e7ff97de8b658a407e4c"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "run": 49090734457,
      "id": 16666392323,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "55b4ee9381ba543c58d5237d121ba7844001451180f5bcd1e6ea5d6e2229484a",
      "binsha": "78d69fb71d1aea830358b21dc940cf1e684b341a5a00eec837d7ac942d7537df",
      "tarsha": "be1c3e597ee28647195c393815b6e23be3c23d95a7f023f4e31c3f1b7b4c4d69"
    },
    "B": {
      "run": 49122472464,
      "id": 16679823028,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "6e828998508de010dff290fa76138ba60d45500d03d7f9ee563f0e9080366398",
      "tarsha": "9acef5cffde55950fcbbe03144935a65f81e58af41e9d6b0abcf507274bd4915",
      "binsha": "8d1d6bfcfe7cd1f2af24d324315fa7dcb1b28de1600db5d6cc3edc02b9dcc7e6"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "run": 49090734457,
      "id": 16666797538,
      "commit": "04f679ea21f256b2439a6ffa95c7e6953310bd6f",
      "branch": "opt/fastsh-disposition-cache-guards",
      "zipsha": "6b764297583fbe4794f6e4068c9767e474202a43b40dc2a0b62aad187fcb0e6a",
      "binsha": "0503c93431590035ca9ce676fb8873aa08379c0d0828e127ed1499d717d08483",
      "tarsha": "5427b57b024256fbde6a67d6e21ffb76f1853b5f29842562cd8645b04d9da1f0"
    },
    "B": {
      "run": 49122472464,
      "id": 16680481307,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "02ecc99d3691c88a038d538193779b1c9a5d82bcefe63eb0dcd0f5707ddfb931",
      "tarsha": "127e14b3148e534b534ed3ec9dd0050a209c542dddc44a55f1d3158d2f428c71",
      "binsha": "0b4999da476e3c62be6712bc4e26b17b306d6af9b1f8fa08f8e5d747110ca6f9"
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
      "run": 49122469381,
      "id": 16679029858,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "6f8cbfdb263c1a2ca122128e8e9a436ce1186032865e213bdc47a230fffe87f1",
      "binsha": "1ecedcc070d10442c9d481ea8430f2231602690bbdb04270a37c4de8f93177bf"
    }
  },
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
      "run": 49122469381,
      "id": 16679124618,
      "commit": "a553eca1983b2a2d97b80eb1d19969b0db966b6f",
      "branch": "release/fastsh-1.5.1",
      "zipsha": "0472d6c8e4d00fd96c87e76dcf1069a8a798bd64c07bdb8bac77acd26ec14f6b",
      "binsha": "f00813b0896e628f9a170c996ba31f9fe4622a73a33193a64ae852cd40b26616"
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
            check(info["version"] == ("1.5.0" if side=="A" else "1.5.1"), "manifest version")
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


def local_cache_mcp(exe,root,env,status):
    """Own fixed loopback origin and a fresh private cache; no external URLs."""
    import http.server
    home=Path(env["HOME"])/f"cache-only-{status}"
    home.mkdir()
    overrides={key:str(home) for key in ("HOME","USERPROFILE","LOCALAPPDATA","APPDATA") if key in env}
    opts=dict(env,**overrides,NO_PROXY="127.0.0.1",XDG_CACHE_HOME=str(home/".cache"))
    folder=home/("fastsh/cache/web" if WINDOWS else
                 "Library/Caches/fastsh/web" if sys.platform=="darwin" else ".cache/fastsh/web")
    seen=[]
    disk=None
    class Origin(http.server.BaseHTTPRequestHandler):
        def log_message(self,*args):
            pass
        def do_GET(self):
            if self.path!="/fixture.txt":
                self.send_error(404)
                return
            seen.append(self.headers.get("If-None-Match"))
            n=len(seen)
            if n==2:
                # Incoming stale snapshot had already been read. Model a
                # different cache writer replacing the body before revalidation.
                disk.write_bytes(disk.read_bytes().replace(b"FRAME_1",b"FRAME_X"))
                self.send_response(304)
                self.send_header("ETag",'"v1"')
                self.end_headers()
                return
            payload=f"FRAME_{n}\n".encode("ascii")
            if n==6:
                self.send_response(304)
                self.send_header("ETag",'"v5"')
                self.end_headers()
                return
            code=status if n in (4,5) else 200
            self.send_response(code)
            if code==206:
                self.send_header("Content-Range",f"bytes 0-{len(payload)-1}/{len(payload)}")
            self.send_header("ETag",f'"v{n}"')
            self.send_header("Content-Type","text/plain; charset=utf-8")
            self.send_header("Content-Length",str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
    with http.server.HTTPServer(("127.0.0.1",0),Origin) as server:
        thread=threading.Thread(target=server.serve_forever,daemon=True)
        thread.start()
        url=f"http://127.0.0.1:{server.server_port}/fixture.txt"
        def get(send,expected,fresh=False):
            cmd=f"fetch {url} --raw"+(" --fresh" if fresh else "")
            reply,_=send("tools/call",{"name":"run","arguments":{"cmd":cmd,"timeout_ms":8000}})
            body="\n".join(part["text"] for part in reply["content"])
            check(not reply.get("isError") and (expected is None or expected in body),
                  ("private cache",expected,body[:170]))
        try:
            with serve(exe,root,opts) as send:
                get(send,"FRAME_1")
            candidates=list(folder.glob("*.meta.json"))
            check(len(candidates)==1 and folder.resolve().is_relative_to(home.resolve()),"private manifest")
            meta=candidates[0]
            record_data=json.loads(meta.read_bytes())
            check(record_data["url"]==url and record_data["etag"]=='"v1"',"cache metadata")
            disk=meta.with_name(meta.name[:-len(".meta.json")]+".txt")
            check(b"FRAME_1" in disk.read_bytes(),"initial cached body")
            record_data["cached_at_secs"]=int(time.time())-7200
            meta.write_text(json.dumps(record_data),encoding="utf-8")
            with serve(exe,root,opts) as send:
                get(send,None)
                check(seen==[None,'"v1"'] and b"FRAME_X" in disk.read_bytes(),"conditional exchange")
                get(send,"FRAME_3")
                get(send,"FRAME_3")
                check(seen==[None,'"v1"',None],"mismatched 304 must be refetched, then reused")
                check(b"FRAME_3" in disk.read_bytes(),"refetched body was not persisted")
                prior=disk.with_suffix(".prior")
                disk.rename(prior)
                disk.mkdir()
                try:
                    get(send,"FRAME_4",fresh=True)
                    check(not meta.exists(),f"failed {status} should retire only its old manifest")
                finally:
                    disk.rmdir()
                    prior.rename(disk)
                get(send,"FRAME_4")
                check(len(seen)==4,"memory-only response must remain fresh")
            with serve(exe,root,opts) as send:
                get(send,"FRAME_5")
            check(seen==[None,'"v1"',None,None,None],"new process must fetch instead of reviving old disk bytes")
            check(disk.read_bytes()==b"FRAME_5\n","unexpected replacement content")
            confirmed=json.loads(meta.read_bytes())
            check(confirmed["status"]==status and confirmed["etag"]=='"v5"',"new successful publication")
            confirmed["cached_at_secs"]=int(time.time())-7200
            meta.write_text(json.dumps(confirmed),encoding="utf-8")
            with serve(exe,root,opts) as send:
                get(send,"FRAME_5")
                get(send,"FRAME_5")
            check(seen==[None,'"v1"',None,None,None,'"v5"'],"expected one conditional revalidation")
            refreshed=json.loads(meta.read_bytes())
            check(refreshed["cached_at_secs"]>confirmed["cached_at_secs"] and
                  refreshed["etag"]=='"v5"',"successful 304 did not refresh the right snapshot")
            record(f"B MCP: {status} failed write retained new response, invalidated old manifest, refetched on restart; conflicting and valid 304 checked")
        finally:
            server.shutdown()
            thread.join(timeout=3)


def same_file_cli(exe,root,env):
    src=root/"alias-source.txt"
    alias=root/"alias-name.txt"
    src.write_bytes(b"kept")
    os.link(src,alias)
    for cmd,readonly in [("cp alias-source.txt alias-source.txt",False),
                         ("cp alias-source.txt alias-name.txt",False),
                         ("cp -f alias-source.txt alias-name.txt",True)]:
        if readonly:
            src.chmod(0o444)
        try:
            proc=subprocess.run([exe,"run","-q",cmd],cwd=root,env=env,capture_output=True,
                                stdin=subprocess.DEVNULL,timeout=10)
            check(proc.returncode==1 and b"same file" in proc.stderr and
                  src.samefile(alias) and src.read_bytes()==alias.read_bytes()==b"kept",
                  (cmd,proc.returncode,proc.stderr[:140]))
            if readonly:
                check(not (src.stat().st_mode & 0o200),"readonly alias permission drift")
        finally:
            if readonly:
                src.chmod(0o600)
    record("B CLI: same path and distinct hard links rejected; read-only force preserved bytes and mode")
    # Preserve a real mv diagnostic emitted by the normal built-in path on
    # timeout. The much smaller post-commit interval has a deterministic Rust test.
    message="MISSING_OPERAND_CHECK"
    cmd=f"mv {message} never-created || sleep 5; echo UNEXPECTED_TAIL"
    result=subprocess.run([exe,"run","-q","--timeout-ms","500",cmd],cwd=root,env=env,
                          stdin=subprocess.DEVNULL,capture_output=True,timeout=10)
    check(result.returncode==124 and message.encode() in result.stderr
          and b"UNEXPECTED_TAIL" not in result.stdout and not (root/"never-created").exists(),
          ("CLI timeout stderr",result.returncode,result.stderr[:200]))
    record("B CLI: actual mv diagnostic preserved with timeout status 124")


def same_file_mcp(send,root):
    src=root/"nested/input/data"
    target=root/"copy/nested/input/data"
    src.parent.mkdir(parents=True)
    target.parent.mkdir(parents=True)
    src.write_bytes(b"same inode")
    os.link(src,target)
    for cmd in ["cp nested/input/data copy/nested/input/data","cp -r nested copy","cp -rf nested copy"]:
        reply,_=send("tools/call",{"name":"run","arguments":{"cmd":cmd}})
        body="\n".join(part["text"] for part in reply["content"])
        check(reply.get("isError") and "same file" in body and src.samefile(target)
              and src.read_bytes()==target.read_bytes()==b"same inode",(cmd,body[:200]))
    record("B MCP: direct, recursive and forced recursive hard-link refusals")
    msg="MISSING_MCP_OPERAND_CHECK"
    reply,_=send("tools/call",{"name":"run","arguments":{
        "cmd":f"mv {msg} never-created || sleep 5; echo UNEXPECTED_TAIL","timeout_ms":500}})
    body="\n".join(part["text"] for part in reply["content"])
    check(reply.get("isError") and msg in body and "timed out" in body
          and "UNEXPECTED_TAIL" not in body and not (root/"never-created").exists(),
          ("MCP timeout stderr",body[:220]))
    record("B MCP: actual mv diagnostic preserved in timed-out result")


@contextlib.contextmanager
def open_shared_reader(path):
    """Permit deletion but keep reading our own temporary file through its handle."""
    import ctypes as c
    import msvcrt
    k=c.WinDLL("kernel32",use_last_error=True)
    op=k.CreateFileW
    op.argtypes=[c.c_wchar_p,c.c_uint32,c.c_uint32,c.c_void_p,c.c_uint32,c.c_uint32,c.c_void_p]
    op.restype=c.c_void_p
    handle=op(str(path),0x80000000,7,None,3,0x80,None)
    if handle==c.c_void_p(-1).value:
        raise c.WinError(c.get_last_error())
    with os.fdopen(msvcrt.open_osfhandle(handle,os.O_RDONLY|os.O_BINARY),"rb") as reader:
        yield reader


def cross_volume(exe, root, env):
    """Try actual separate volumes, only in disposable hosted runner folders."""
    for key in ["RUNNER_TEMP", "LOCALAPPDATA", "GITHUB_WORKSPACE"]:
        if not os.environ.get(key):
            continue
        parent=Path(os.environ[key]).resolve()
        if not parent.is_dir() or parent.stat().st_dev == root.stat().st_dev:
            continue
        with tempfile.TemporaryDirectory(dir=parent,prefix="fastsh-volume-") as folder:
            target=Path(folder).resolve()/"target.txt"
            name=target.as_posix()
            check("'" not in name,"unexpected quote in test directory")
            source=root/"file-to-transfer.txt"
            source.write_bytes(b"transfer-complete\n")
            target.write_bytes(b"previous\n")
            moved=subprocess.run([exe,"run","-q",f"mv -f file-to-transfer.txt '{name}'"],
                                 cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
            check(moved.returncode==0 and not source.exists()
                  and target.read_bytes()==b"transfer-complete\n", ("cross-volume file", moved.stderr[:180]))
            # An ordinary Windows CRT reader does not grant DELETE sharing.
            # The destination must not be replaced if deletion cannot be reserved.
            source.write_bytes(b"deletion-blocked\n")
            with source.open("rb") as reader:
                blocked=subprocess.run([exe,"run","-q",f"mv -f file-to-transfer.txt '{name}'"],
                    cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
                check(blocked.returncode!=0 and reader.read()==b"deletion-blocked\n"
                      and source.read_bytes()==b"deletion-blocked\n"
                      and target.read_bytes()==b"transfer-complete\n", "denied delete must not commit")
            record("Windows: existing target retained on denied source deletion")
            source.write_bytes(b"shared payload")
            with open_shared_reader(source) as share:
                moved=subprocess.run([exe,"run","-q",f"mv file-to-transfer.txt '{name}'"],
                    cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
                check(moved.returncode==0 and not source.exists() and share.read()==b"shared payload"
                      and target.read_bytes()==b"shared payload",("shared reader",moved.stderr[:160]))
            record("Windows: ordinary move unlinked the name while a shared reader retained the original bytes")
            for verb in ("mv","mv -f"):
                source.write_bytes(b"readonly payload\n")
                source.chmod(0o444)
                if verb=="mv -f":
                    target.chmod(0o444)
                try:
                    moved=subprocess.run([exe,"run","-q",f"{verb} file-to-transfer.txt '{name}'"],
                        cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
                    check(moved.returncode==0 and not source.exists() and target.read_bytes()==b"readonly payload\n",
                          (verb,"readonly source",moved.stderr[:180]))
                    check(target.stat().st_file_attributes & 1,"readonly attribute lost")
                finally:
                    for f in (source,target):
                        if f.exists():
                            f.chmod(0o600)
            check(not list(target.parent.glob(".fastsh-transfer-*")), "staging leftovers")
            record("Windows: actual cross-volume readonly source mv and mv -f retained attributes, no leftovers")
            tree=root/"tree"
            tree.mkdir()
            (tree/"retained").write_bytes(b"source")
            refused=subprocess.run([exe,"run","-q",f"mv tree '{name}.dir'"],
                                   cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
            check(refused.returncode!=0 and (tree/"retained").read_bytes()==b"source"
                  and not Path(name+".dir").exists(),"directory must remain intact")
            record("Windows: different-volume file committed and directory move declined")
            return
    record("Windows: no second hosted volume; staged-copy unit checks only")


def behavior(exe, root, env, side):
    root.mkdir()
    def cli(*args):
        proc = subprocess.run([exe, *args], env=env, cwd=root, timeout=12,
                              stdin=subprocess.DEVNULL, capture_output=True)
        check(proc.returncode == 0, (args, proc.returncode, proc.stderr[:150]))
        return proc.stdout.decode("utf-8").replace("\r\n","\n")

    expected="fastsh 1.5.0" if side=="A" else "fastsh 1.5.1"
    reported=cli("--version").strip()
    check(reported==expected, ("version",side,reported))
    record(f"{side} archive executable: {reported}")
    (root/"input.json").write_bytes('{"flag":true,"x":"界"}\n"界"\n'.encode())
    check(cli("run","-q","jq -cr '.' input.json")=='{"flag":true,"x":"界"}\n界\n', "CLI compact and raw")
    source = root/"source.txt"
    target = root/"destination.txt"
    source.write_bytes(b"payload\n")
    target.write_bytes(b"old\n")
    cli("run","-q","cp -f source.txt destination.txt")
    check(source.read_bytes()==target.read_bytes()==b"payload\n", "regular copy")
    source.write_bytes(b"updated\n")
    cli("run","-q","mv -f source.txt destination.txt")
    check(not source.exists() and target.read_bytes()==b"updated\n", "regular move")
    if side=="B":
        same_file_cli(exe,root,env)
        for code in (200,203,206):
            local_cache_mcp(exe,root,env,code)
    if WINDOWS and side=="B":
        source.write_bytes(b"replacement\n")
        target.chmod(0o444)
        try:
            cli("run","-q","cp -f source.txt destination.txt")
            check(target.read_bytes()==b"replacement\n","readonly copy retry")
        finally:
            if target.exists():
                target.chmod(0o600)
        print("Windows: forced replacement of a read-only regular file",flush=True)
        source.write_bytes(b"new linked payload\n")
        link=root/"source-link.txt"
        try:
            link.symlink_to(source)
        except OSError as exc:
            if getattr(exc,"winerror",None)!=1314:
                raise
            record("Windows: file symlink privilege unavailable")
        else:
            target.chmod(0o444)
            try:
                cli("run","-q","cp -f source-link.txt destination.txt")
                check(target.read_bytes()==source.read_bytes() and link.is_symlink(),"file symlink copy")
            finally:
                if target.exists():
                    target.chmod(0o600)
            record("Windows: explicit file symlink to read-only destination")
        cross_volume(exe,root,env)
    print(side,"CLI: version, jq and regular overwrite transfers",flush=True)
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
            same_file_mcp(send,root)
            src=root/"project"/"sub"/"file.txt"
            dst=root/"archive"/"project"/"sub"/"file.txt"
            src.parent.mkdir(parents=True)
            dst.parent.mkdir(parents=True)
            src.write_bytes(b"new\n")
            dst.write_bytes(b"old\n")
            dst.chmod(0o444)
            try:
                call("run",cmd="cp -rf project archive")
                check(src.read_bytes()==dst.read_bytes()==b"new\n","nested force")
            finally:
                if dst.exists():
                    dst.chmod(0o600)
            copies=[root/f"dst{i}.txt" for i in range(6)]
            for item in copies:
                item.write_bytes(b"old\n")
                item.chmod(0o444)
            try:
                call("run_batch",cmds=[f"cp -f project/sub/file.txt {item.name}" for item in copies])
                check(all(item.read_bytes()==b"new\n" for item in copies),"parallel force copies")
                check(not list(root.glob(".fastsh-transfer-*")), "parallel staging leftovers")
            finally:
                for item in copies:
                    if item.exists():
                        item.chmod(0o600)
            record("B MCP: nested read-only cp -rf and six independent simultaneous cp -f")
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
