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
      "run": 49080749521,
      "id": 16662236336,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "89bc94b45e70b261be4bed27f7f76dec4f85c489bf814de2de6a73cd9906181f",
      "binsha": "ebe4075a4a9aeb19f33238f49b96ae620de76aea92caf8e32e36894d9904daa9",
      "tarsha": "74bd4a82f9224132994d7de4cede74c7f9a8a677db5e048db17160ea8ac11d55"
    },
    "B": {
      "run": 49084203026,
      "id": 16663408557,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "2e27572f485f1dbe119255436d696a6384dfdaf3b4feb6b06d1cd474710ea337",
      "binsha": "30276a6d1d97bc7b1cdd5b1e6a7c4297543d2578f254c9bd7f0e49b907e66eab",
      "tarsha": "2b3c4873a9669d3e5d89c6a5c85485d33267d1c40776fe45b7fbaf0262897720"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "run": 49080749521,
      "id": 16662316930,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "0ae5ea5ff66c73fb7b1a557a3037ff06f5b2b27944f2dca1ae6981d4e8463e6f",
      "binsha": "41e9fb4a1d23383afd422129874e76ee4b27dfa1be2245eaba8850ec474ed280",
      "tarsha": "63679901cd26a55fd0f13f43243f8bb5b7edad1f57a8b848527c5231e66767bf"
    },
    "B": {
      "run": 49084203026,
      "id": 16663184619,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "02c4339f68eae63fdc2fc4e5d4535e25810423912a7b0043ef95a5d94d15387b",
      "binsha": "ed8d31d040a8dde9e8c64f6fa0e352bec8fd46b787a32f07b3c4e5ec7475bcfe",
      "tarsha": "8481229e796441e88f624866551456ba314a2d3de3f17d579f3d157330330a27"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "run": 49080749521,
      "id": 16662895231,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "e2623c9e8fea882d25a5bffea54eb3cbe32c4c1b951a17e648a2ff2f7aee980c",
      "binsha": "c95a5e2acdfa32317a67e4049433f0636c9f49b7dab1f00af5d274daa95c46ed",
      "tarsha": "741fe4b7ce0bc4e8d9717964b7b9b8e6dda78c3b4dffa181b69b1a9d8fbc7d62"
    },
    "B": {
      "run": 49084203026,
      "id": 16664080533,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "d2a0bc5b66d6f74454ed490acdf4eb71a34e110ecf55fbe00fde7a4bf2d0ad91",
      "binsha": "293a7a89b2a39e946e5add7470ce8599496d811f44554630850c22b54921c9a5",
      "tarsha": "2dfc9b055c001624d25b1fb3f5d52ce91f75ba76f98f7e8f3b27e097c71e9189"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "run": 49080749521,
      "id": 16662941126,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "a485593b47edcdc81d3c1134799381753740ff06f1d1643356e52616151406de",
      "binsha": "3eb938ae623555a2bce438f3ce5750f00d35a4e8facaf795a0ab61c49ec81080",
      "tarsha": "1371da08035673faf8fceee1e4c17d5c2cf230b57535f25d6c50d7fbc6b15d88"
    },
    "B": {
      "run": 49084203026,
      "id": 16663867068,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "d74caebff94908889ffcb53fa8d094e164c8b5b82f37719c67525346f08c7e99",
      "binsha": "7e14cdcc35088a4809d16f36aa4830f34bba72ab1d33e6f056426b5fe6af873a",
      "tarsha": "4631d519de619876b7e89d1382781ae493c8d49c4a630cae47ab39df078e4776"
    }
  },
  "fastsh-windows-amd64": {
    "A": {
      "run": 49080746606,
      "id": 16662970187,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "10fc50e9e37a00a2810975a8fd0f7d0d38d70d7b2f68c40398dc177c76b24936",
      "binsha": "8965774ac66139f66b490b0cfd27947590ef67740b2719f969a2b663b761fc69"
    },
    "B": {
      "run": 49084200335,
      "id": 16663906809,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "44c6f91beb91121c805528a5d260f67fc1ac2c77c3cf219f05386842f1e0aa39",
      "binsha": "8051fe6db184fa45bd6b37df6ecaa79764988dc1254b5224be95ef687c5d48bf"
    }
  },
  "fastsh-windows-arm64": {
    "A": {
      "run": 49080746606,
      "id": 16661409903,
      "commit": "99be28ae415f51890a57ac4b2b736fe747953fe9",
      "branch": "opt/fastsh-transfer-reliability",
      "zipsha": "fa078a0035d8221aed1c30f6cbfdfa2fd3b368254ad0a6255ae82be063138dc5",
      "binsha": "09979c9c0e5317bed4b2bb44bd56394497ed742f1b5ee39aab1e4a42393fd780"
    },
    "B": {
      "run": 49084200335,
      "id": 16663573928,
      "commit": "8c5d63739223044015d2992157494ee753ec59cb",
      "branch": "opt/fastsh-safe-transfer-outcomes",
      "zipsha": "ba8fda5ab75f49d89a7cd6f90bbc24bac55965d07f8f3af1e573dae71298b019",
      "binsha": "629535f4d5f7d6bb1ff818ff417287667c085519b33aef2a7c9a38c5713fc112"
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





def local_cache_mcp(exe,root,env):
    """Own fixed loopback origin and a fresh private cache; no external URLs."""
    import http.server
    home=Path(env["HOME"])/"cache-only-home"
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
            self.send_response(200)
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
                record("B MCP: loopback 304 with conflicting body not republished; next GET and warm hit verified")
                prior=disk.with_suffix(".prior")
                disk.rename(prior)
                disk.mkdir()
                try:
                    get(send,"FRAME_4",fresh=True)
                    check(not meta.exists(),"failed 200 should retire only its old manifest")
                finally:
                    disk.rmdir()
                    prior.rename(disk)
                get(send,"FRAME_4")
                check(len(seen)==4,"memory-only response must remain fresh")
            with serve(exe,root,opts) as send:
                get(send,"FRAME_5")
            check(seen==[None,'"v1"',None,None,None],"new process must fetch instead of reviving old disk bytes")
            record("B MCP: failed 200 publication stayed in memory, and a new process refetched instead of reviving disk")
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


def loopback_capability(folder):
    """Read only the just-created file on this disposable worker's own SMB loopback.
    Do not set up shares, authenticate explicitly, or try any other host or file.
    """
    import ctypes as c
    import msvcrt
    path=folder/"local-capability-check.txt"
    path.write_bytes(os.urandom(24))
    native=windows_caps(path)
    record("Local probe: "+json.dumps(native,sort_keys=True))
    if not re.fullmatch("[A-Za-z]:",folder.drive):
        record("SMB loopback: no suitable local fixture; unmeasured")
        return
    local=Path("\\\\127.0.0.1\\"+folder.drive[0]+"$",*path.parts[1:])
    try:
        with local.open("rb") as f:
            check(f.read()==path.read_bytes(),"unexpected loopback fixture")
            k=c.WinDLL("kernel32",use_last_error=True)
            info=(c.c_uint8*160)()
            ok=k.GetFileInformationByHandleEx(c.c_void_p(msvcrt.get_osfhandle(f.fileno())),
                                              13,c.byref(info),c.sizeof(info))
            _,_,protocol,major,minor,_,_,flags=struct.unpack_from("<HHIHHHHI",info)
            if not ok or protocol!=0x20000 or not flags&1:
                record("SMB loopback: Windows did not confirm local SMB; unmeasured")
                return
            result=windows_caps(local)
            record(f"SMB loopback v{major}.{minor} probe only: "+json.dumps(result,sort_keys=True))
    except OSError as e:
        record(f"SMB loopback unavailable, OS status {e.winerror}; unmeasured")

def windows_caps(source):
    # The only reported values are supported/not supported and an OS status,
    # not any drive serial, file identifier, account or path.
    import ctypes as c
    import msvcrt
    k=c.WinDLL("kernel32",use_last_error=True)
    raw=(c.c_uint8*24)()
    flags=c.c_uint32()
    fs=c.create_unicode_buffer(64)
    with source.open("rb") as stream:
        handle=c.c_void_p(msvcrt.get_osfhandle(stream.fileno()))
        queried=k.GetFileInformationByHandleEx(handle,18,c.byref(raw),c.sizeof(raw))
        err=c.get_last_error() if not queried else 0
        volume=k.GetVolumeInformationByHandleW(handle,None,0,None,None,c.byref(flags),fs,len(fs))
        vol_err=c.get_last_error() if not volume else 0
    return {"fs":fs.value if volume else "unknown","id_api":bool(queried),
            "nonzero_id":bool(queried and any(raw[8:])),"id_error":err,
            "posix_unlink":bool(volume and flags.value&0x400),"volume_error":vol_err}


def blank_vhd(path):
    """Create a new, unformatted, unparented 128 MiB test image. Never open an existing disk."""
    import ctypes as c
    import uuid
    check(not path.exists() and path.suffix==".vhd", "new image required")
    guid=c.c_uint8*16
    class Kind(c.Structure):
        _fields_=[("device",c.c_uint32),("vendor",guid)]
    class OptionsV1(c.Structure):
        _fields_=[("id",guid),("size",c.c_uint64),("block",c.c_uint32),("sector",c.c_uint32),
                  ("parent",c.c_void_p),("source",c.c_void_p)]
    class Options(c.Structure):
        _fields_=[("version",c.c_uint32),("v1",OptionsV1),("reserved",c.c_uint8*128)]
    provider=uuid.UUID("ec984aec-a0f9-47e9-901f-71415a66345b")
    kind=Kind(2,guid.from_buffer_copy(provider.bytes_le))
    options=Options()
    options.version=1
    options.v1.id=guid.from_buffer_copy(uuid.uuid4().bytes_le)
    options.v1.size=128*1024*1024
    options.v1.sector=512
    handle=c.c_void_p()
    create=c.WinDLL("virtdisk").CreateVirtualDisk
    create.restype=c.c_uint32
    error=create(c.byref(kind),c.c_wchar_p(str(path)),0x003f0000,None,0,0,
                 c.byref(options),None,c.byref(handle))
    if error:
        raise c.WinError(error)
    check(c.WinDLL("kernel32").CloseHandle(handle), "close new VHD")


# All objects below come from the one freshly created image. No enumerating
# disks or selecting an existing number, drive letter or unrelated mount.
MOUNT = r"""
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$img=Get-Item -LiteralPath $env:FIXTURE_PATH
if ($img.FullName -ne $env:FIXTURE_PATH -or $img.Extension -ne '.vhd' -or
    $img.Name -notin @('FAT32.vhd','exFAT.vhd') -or $img.Directory.Name -notlike 'fastsh-vhd-*' -or
    $img.Directory.Parent.FullName -ne $env:FIXTURE_BASE -or
    ($img.Attributes -band [IO.FileAttributes]::ReparsePoint)) {throw 'unexpected fixture'}
$image=Mount-DiskImage -ImagePath $img.FullName -NoDriveLetter -StorageType VHD -PassThru
if ($image.ImagePath -ne $img.FullName) {throw 'unexpected image'}
$disks=@(Get-DiskImage -ImagePath $img.FullName | Get-Disk)
if ($disks.Count -ne 1) {throw 'ambiguous image'}
$d=$disks[0]
if ([string]$d.BusType -notin @('15','File Backed Virtual','FileBackedVirtual') -or $d.PartitionStyle -ne 'RAW' -or
    $d.Size -lt 120MB -or $d.Size -gt 128MB -or $d.IsBoot -or $d.IsSystem -or
    $d.NumberOfPartitions -ne 0 -or !$d.Path) {throw 'not a blank file-backed disk'}
$initialized=Initialize-Disk -InputObject $d -PartitionStyle MBR -PassThru -Confirm:$false
if ($initialized.Path -ne $d.Path -or $initialized.Number -ne $d.Number) {throw 'unexpected disk'}
$part=New-Partition -InputObject $initialized -UseMaximumSize -AssignDriveLetter
$verify=@(Get-DiskImage -ImagePath $img.FullName | Get-Disk)
if ($verify.Count -ne 1 -or $verify[0].Path -ne $d.Path -or [string]$verify[0].BusType -notin @('15','File Backed Virtual','FileBackedVirtual') -or
    $verify[0].IsBoot -or $verify[0].IsSystem -or $verify[0].Number -ne $d.Number -or
    $part.DiskNumber -ne $d.Number -or $part.IsSystem -or $part.IsBoot -or
    $part.Size -gt 128MB -or $part.Size -lt 110MB) {throw 'unexpected partition'}
$vol=Format-Volume -Partition $part -FileSystem $img.BaseName -NewFileSystemLabel 'FASTSHCHK' -Force -Confirm:$false
if ($vol.FileSystemLabel -ne 'FASTSHCHK' -or $vol.FileSystem -ne $img.BaseName -or
    $vol.DriveLetter -notmatch '^[A-Z]$') {throw 'unexpected volume'}
Write-Output ('TESTDRIVE=' + $vol.DriveLetter)
"""
DISMOUNT = r"""
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$image=Get-DiskImage -ImagePath $env:FIXTURE_PATH
if ($image.ImagePath -ne $env:FIXTURE_PATH) {throw 'unexpected image'}
if ($image.Attached) {Dismount-DiskImage -ImagePath $env:FIXTURE_PATH | Out-Null}
if ((Get-DiskImage -ImagePath $env:FIXTURE_PATH).Attached) {throw 'fixture still mounted'}
"""


def volume_tests(exe,root,env):
    """Only a disposable hosted VM; no user disk or remote target is accepted."""
    if not WINDOWS or NAME!="fastsh-windows-amd64":
        return
    check(os.environ.get("RUNNER_ENVIRONMENT")=="github-hosted"
          and os.environ.get("GITHUB_ACTIONS")=="true" and os.environ.get("GITHUB_REPOSITORY")==REPO
          and os.environ.get("GITHUB_REF_NAME")=="opt/fastsh-safe-transfer-verification",
          "isolated hosted runner required")
    loopback_capability(root)
    parent=Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    ps=Path(os.environ["SystemRoot"])/"System32/WindowsPowerShell/v1.0/powershell.exe"
    for kind in ["FAT32","exFAT"]:
        with tempfile.TemporaryDirectory(dir=parent,prefix="fastsh-vhd-") as tmp:
            path=Path(tmp).resolve(strict=True)/(kind+".vhd")
            check(path.parent.parent==parent and not path.exists(),"unexpected image path")
            opts=dict(env,FIXTURE_PATH=str(path),FIXTURE_BASE=str(parent))
            def ps_run(command):
                return subprocess.run([ps,"-NoLogo","-NoProfile","-NonInteractive","-Command",command],
                                      env=opts,cwd=parent,capture_output=True,timeout=110,check=True)
            try:
                blank_vhd(path)
            except OSError as err:
                record(f"{kind}: hosted VHD creation unavailable, OS status {err.winerror}; unmeasured")
                continue
            try:
                try:
                    proc=ps_run(MOUNT)
                except subprocess.CalledProcessError as err:
                    print("Fixture setup stopped:",err.stderr.decode("utf-8","replace")[:380],flush=True)
                    record(f"{kind}: isolated mounting unavailable; unmeasured")
                    continue
                letter=re.search(rb"(?m)^TESTDRIVE=([A-Z])\s*$",proc.stdout)
                check(letter,"no fixture volume")
                volume=Path(letter[1].decode()+":/")
                check(volume.drive.lower()!=root.drive.lower(),"not a separate volume")
                with tempfile.TemporaryDirectory(dir=volume,prefix="only-our-data-") as folder:
                    work=Path(folder)
                    src=work/"source.txt"
                    copy=work/"copy.txt"
                    dst=root/(kind+"-destination.txt")
                    src.write_bytes(b"payload")
                    caps=windows_caps(src)
                    check(caps["fs"].lower()==kind.lower() or caps["volume_error"],"unexpected filesystem")
                    record(kind+" probe: "+json.dumps(caps,sort_keys=True))
                    def invoke(cmd):
                        return subprocess.run([exe,"run","-q",cmd],cwd=work,env=env,
                             stdin=subprocess.DEVNULL,capture_output=True,timeout=20)
                    copy.write_bytes(b"old")
                    test=invoke("cp -f source.txt copy.txt")
                    check(test.returncode==0 and src.read_bytes()==copy.read_bytes()==b"payload",
                          (kind,"ordinary copy",test.stderr[:130]))
                    same=invoke("cp source.txt source.txt")
                    check(same.returncode==1 and b"same file" in same.stderr and src.read_bytes()==b"payload",
                          (kind,"same-path copy",same.stderr[:130]))
                    record(kind+": normal overwrite cp and same-path refusal passed")
                    check("'" not in dst.as_posix(),"unexpected quote")
                    for ro in [False,True]:
                        src.write_bytes(b"payload")
                        dst.write_bytes(b"prior")
                        if ro:
                            src.chmod(0o444)
                        try:
                            mv=invoke("mv source.txt '"+dst.as_posix()+"'")
                            if mv.returncode==0:
                                check(caps["nonzero_id"] and (not ro or caps["posix_unlink"]) and
                                      dst.read_bytes()==b"payload" and not src.exists(),(kind,"move result"))
                                status="moved"
                            else:
                                check(src.read_bytes()==b"payload" and dst.read_bytes()==b"prior"
                                      and not list(root.glob(".fastsh-transfer-*")),
                                      (kind,"failure must preserve source and old destination",mv.stderr[:180]))
                                status="refused before publication"
                                if not caps["nonzero_id"]:
                                    check(b"source file identity" in mv.stderr,(kind,"identity diagnostic",mv.stderr[:100]))
                                elif ro and not caps["posix_unlink"] and not caps["volume_error"]:
                                    check(b"read-only file by handle" in mv.stderr,(kind,"readonly diagnostic",mv.stderr[:100]))
                                else:
                                    print(kind,"declined:",mv.stderr[:220],flush=True)
                            record(f"{kind} to native: readonly={ro}: {status}")
                        finally:
                            for f in [src,dst]:
                                if f.exists():
                                    f.chmod(0o600)
                    rebound=work/"received.txt"
                    dst.write_bytes(b"from native volume")
                    command="mv '"+dst.as_posix()+"' received.txt"
                    moved=invoke(command)
                    check(moved.returncode==0 and not dst.exists() and rebound.read_bytes()==b"from native volume"
                          and not list(work.glob(".fastsh-transfer-*")),(kind,"incoming move",moved.stderr[:150]))
                    record("Native to "+kind+": writable source moved, bytes intact")
            finally:
                ps_run(DISMOUNT)



def sample_committed_cancellation(exe,root,env,other):
    """A bounded timing sample, not a required race. Deterministic proof is in
    the Windows unit test. Operate only on two native test directories."""
    check(root.stat().st_dev != other.stat().st_dev and
          other.name.startswith("fastsh-volume-") and root.name=="files-B",
          "expected a dedicated temporary volume pair")
    marker="destination committed before cancellation; source was left intact"
    # Responses to explicit client cancellation may be suppressed by the MCP
    # client. Use genuine short command deadlines so there is a response.
    for channel in ("CLI","MCP"):
        attempts=0
        timed=0
        observed=0
        ctx=serve(exe,root,env,rooted=False) if channel=="MCP" else contextlib.nullcontext()
        with ctx as send:
            for trial,ms in enumerate((8,16,24,12,20,11,17,23,10,19,7,14)):
                attempts+=1
                key=f"deadline-{channel}-{trial}"
                a,b=root/key,other/key
                a.mkdir()
                b.mkdir()
                items={f"d{i:02}.txt":f"sample {i}\n".encode("ascii") for i in range(32)}
                for fname,data in items.items():
                    (a/fname).write_bytes(data)
                cmd="mv "+" ".join(items)+" '"+b.as_posix()+"'"
                if send is None:
                    result=subprocess.run([exe,"run","-q","--timeout-ms",str(ms),cmd],cwd=a,env=env,
                                          stdin=subprocess.DEVNULL,capture_output=True,timeout=10)
                    detail=result.stderr.decode("utf-8","replace")
                    check(result.returncode in (0,124),(channel,result.returncode,detail[:180]))
                    aborted=result.returncode==124
                else:
                    response,_=send("tools/call",{"name":"run","arguments":{
                        "cmd":cmd,"cwd":str(a),"timeout_ms":ms,"max_output_bytes":8192}})
                    detail="\n".join(part["text"] for part in response["content"])
                    aborted=bool(response.get("isError"))
                    check(not aborted or "timed out" in detail,(channel,detail[:180]))
                timed+=int(aborted)
                duplicates=[]
                for fname,data in items.items():
                    originals=[path for path in [a/fname,b/fname] if path.is_file()]
                    check(originals and all(path.read_bytes()==data for path in originals),
                          (channel,"missing or changed data",fname))
                    if len(originals)==2:
                        duplicates.append(fname)
                check(not list(b.glob(".fastsh-transfer-*")),(channel,"unfinished staging directory"))
                if duplicates or marker in detail:
                    check(aborted and len(duplicates)==1 and marker in detail and duplicates[0] in detail,
                          (channel,"after-commit evidence",aborted,duplicates,detail[:200]))
                    observed=1
                    record(f"Windows {channel}: after-publication cancellation observed; "+
                           f"warning, retained source and exact target verified, timeout={ms}ms")
                    break
        record(f"Windows {channel}: bounded move checks={attempts}, timed out={timed}, "+
               f"post-commit cancellation observed={observed}, zero missing or altered files")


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
            sample_committed_cancellation(exe,root,env,target.parent)
            return
    record("Windows: no second hosted volume; staged-copy unit checks only")


def behavior(exe, root, env, side):
    root.mkdir()
    def cli(*args):
        proc = subprocess.run([exe, *args], env=env, cwd=root, timeout=12,
                              stdin=subprocess.DEVNULL, capture_output=True)
        check(proc.returncode == 0, (args, proc.returncode, proc.stderr[:150]))
        return proc.stdout.decode("utf-8").replace("\r\n","\n")

    check(cli("--version").strip()=="fastsh 1.5.0", "version")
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
        local_cache_mcp(exe,root,env)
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
        volume_tests(exe,root,env)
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
