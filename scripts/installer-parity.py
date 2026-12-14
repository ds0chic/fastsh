"""Run the exact archived executables on disposable native hosts. No compilation or persistent installation."""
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
SURFACE={}


def record(message):
    CHECKS.append(message)
    print(message,flush=True)


PINS = {
  "fastsh-linux-arm64": {
    "A": {
      "id": 16710549477,
      "run": 49198400685,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "27a45ae679cce833e38c56530c5d4ee0eefea3161f8556acd05c96aa14956ec9",
      "binsha": "451b4d07d6a068b4fec643bd6040162a823b82b5075f297a48311b3d002193ef",
      "tarsha": "136a4e35e5372f0428cdacdf746dae764f4fe3045aa64d60dea0c22823936b5a"
    },
    "B": {
      "id": 16717633660,
      "run": 49214066651,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "b13f7e5ae71b540ff1eccbf0e36cf3ed4184b66c75f9eb9c78e0115a2e5cd7a3",
      "binsha": "46aed6ef262ede2a24374c5d3fd8a20dca42df05d16da61720f370dd942d437c",
      "tarsha": "d5b9242d582f2ac1de05d06b854dbeb22104c6879f5ac8132d514e0854fe0c2e"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "id": 16711891945,
      "run": 49198400685,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "8826c2142efb1b53ba5c04bf475ec21727b8108fe6499ca4d505f604ee1601e5",
      "binsha": "3b1c74d8dc444fa8e0519c123cd7523503992962639802a9d4dc8cdf80598e82",
      "tarsha": "d3b131967dce58da38b107134587aae960f7c12aec3f377ac8c0d9319eeda3c0"
    },
    "B": {
      "id": 16717993536,
      "run": 49214066651,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "6ccc3b33e463982e3ec7959f86c187e86428a62a3c36ec783590f5de8263e855",
      "binsha": "6253066a297cdad286ac90524b25564bcb03bc3df5b3cefcc780fcc53e898624",
      "tarsha": "85b1affc5dfdb8a4b998bf1beefd64743bb6c253c5d58a620f3a287348f5d629"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "id": 16711304630,
      "run": 49198400685,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "6581cd2ab5ca82c3bcf73e60ced3e1712ef8ff3c657a63ae772de2c8dbf116e7",
      "binsha": "5dcd8ded73f1510ac47d9d064a9c24c3abc1ec9538b334504411a941fa6cc37a",
      "tarsha": "b63e8500a1b7887870103cfedc44c7bdc7ee417f004ee6eecdde7b9639b5b224"
    },
    "B": {
      "id": 16717804189,
      "run": 49214066651,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "a2cd6716ed43f17152f3f9defacb2f8a5aabcb3b9fbbadac021af36564363fd8",
      "binsha": "a1397e0001e98a739b26f8580e897019ab1958593df45c7dc656445596d45b38",
      "tarsha": "f913caeb7bf0258b2fb0fa3283854b6e420035b6c2273c3c4ac51c6bdb707d91"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "id": 16711478946,
      "run": 49198400685,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "4ff1e7a186321ddff78fed6cc419ae6f9a3bcf1b1d89468e01d6d0b2d8a9f6c0",
      "binsha": "dc50876463f71097b812dde8569714641e178761dea2ff17287be50f693f0daa",
      "tarsha": "2a187824f0cdc30d7a23017b057dd1882dfa2f435a5c1f13c497a480052520f8"
    },
    "B": {
      "id": 16718686115,
      "run": 49214066651,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "ac84ccd9c5a80a3191fc6a9b310e80fe3d6db9b50d61826d7133e6d9fb0e802d",
      "binsha": "b3bac1994489787bba42d97bb9924aaa42947261941a36639da09dd9c95acb6d",
      "tarsha": "9bece9f66a4524b8c05f4988296049b2c61996f221cb67aac27c378777a75c70"
    }
  },
  "fastsh-windows-amd64": {
    "A": {
      "id": 16711382792,
      "run": 49198397270,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "f2c9e36d8f2b9c5077aa51fe14b413a6bf473ce6cbaced5ca06b058f2b545a00",
      "binsha": "3c9d7c8f536dc32f94b1d2f84df376b9ff3a7950b5767ef032b521a157a9423d"
    },
    "B": {
      "id": 16718700789,
      "run": 49214063259,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "49ccaf0e8baf365b9929b1ade8b302367782d3b00a51d9cb8fcb4b89f920cfcb",
      "binsha": "12935c9b858793826d0a3e458fe4a088d620a9c57d334e78706c0e4f2041a64c"
    }
  },
  "fastsh-windows-arm64": {
    "A": {
      "id": 16711203272,
      "run": 49198397270,
      "commit": "4e17764e120cfbc9f857cd3c2f3ed3604ed25add",
      "branch": "release/fastsh-1.5.4",
      "zipsha": "30c3c099ae1fca631059fe25a032abad9d3ee4b41ca36da2266aa1b01ea641ab",
      "binsha": "ac7bbc34cd7b41071220bfff1136808136d8576cbaeef0e61e29cba00b24cd57"
    },
    "B": {
      "id": 16718042391,
      "run": 49214063259,
      "commit": "60f5060b57c2d8fdc4723cfb70ab42086dc73cc4",
      "branch": "release/fastsh-1.5.5",
      "zipsha": "d9f665ac893772245e868047e88ecb5e534a712f3c70a41f75b62684c2d72ace",
      "binsha": "b8d1236d6ce37023ee2c21a8dd8f23d17821e10cac65b5dcd9424b32255c9ec0"
    }
  }
}

OMP_RELEASES = {
  "v19.0.0": {
    "omp-darwin-arm64": "a5ee90b2ffcc0c1f031dbd4bedd4ff8e0c884ec8e69b700f4c5d76a1eae89daf",
    "omp-darwin-x64": "bbb3e9333c31fa5b892ce353dc678e7a67c25667307f5400ea07bd928163fb29",
    "omp-linux-arm64": "6301041309d9bb26c19576ab116d828dba9c74654507cfa3594d62d310864626",
    "omp-linux-musl-arm64": "7280ec92ccccca71733ed9736c98dab463bb49159df0677e2b4115ee8f414dd3",
    "omp-linux-musl-x64": "eef7f44072aeede18ea562f34405754363f0ea4772c6ccf9b94c9878561d28a0",
    "omp-linux-x64": "c7cc5c8d505053c8ffaf180417e5d5c781235b9d936f286810560151120109bf",
    "omp-windows-arm64.exe": "2d884ed48bc3eeb313fd32d7dece4378c4f53840a4e2f3bf2aea7b27da05bc8f",
    "omp-windows-x64.exe": "36ac685c7b932f4bb81ccc5a7116abee90575d32110e74dd2a066e082690d941"
  },
  "v19.6.0": {
    "omp-darwin-arm64": "7766357b8afc38f3954371b4f873aad4cab09b85c441713bada035c3ad37e453",
    "omp-darwin-x64": "02651abca8ca3d324f486889948958743f288903e3b4583b2097c65764d6d5d8",
    "omp-linux-arm64": "dbb26b44da4a7ac87ce24fd83df46da4b735a43a9c873782c2fda9b29fb33172",
    "omp-linux-musl-arm64": "d58c5241da1b1aa9bb426ea809c1f95e554023fcbe2817d0418d884b87651d27",
    "omp-linux-musl-x64": "dbd567890f6a55c84543d620811e91d72000df6e31e08aa329eb90f479eaa892",
    "omp-linux-x64": "7e2a5ce837f9924b7f7f3fbd5f74577fdccf08f97e42876d4481472e27c26d7c",
    "omp-windows-arm64.exe": "417f0201eccd459b28d8baf643c1efb8d965096059d00436bf075d5e6ec1e513",
    "omp-windows-x64.exe": "691bdc9e554988fdaa74b6337c2f3d7873742452505c7c18a799e71667b3f4a3"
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
    # Retry transient failures on read-only GitHub downloads, never a tool execution.
    for attempt in range(4):
        try:
            return subprocess.check_output(
                ["gh", "api", "--allow-escape-sequences", f"repos/{REPO}/{path}"], timeout=120)
        except (subprocess.TimeoutExpired, subprocess.CalledProcessError):
            if attempt==3: raise
            time.sleep(2**attempt)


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
            check(info["version"] == ("1.5.4" if side=="A" else "1.5.5"), "manifest version")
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
    timer = threading.Timer(90, proc.kill)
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
        def batch_pair():
            # Two ordinary independent run_batch requests to one live MCP,
            # both submitted before reading either response. No hung reader.
            nonlocal serial
            expected={}
            for stream in ("L","R"):
                serial+=1
                items=[f"BATCH_{stream}_{i:02d}_OK" for i in range(16)]
                expected[serial]=items
                producer="cmd.exe /d /c echo" if WINDOWS else "/bin/echo"
                cmds=[f"{producer} {word} | grep BATCH_" for word in items]
                frame={"jsonrpc":"2.0","id":serial,"method":"tools/call","params":{"name":"run_batch",
                       "arguments":{"cmds":cmds,"max_concurrency":16,"timeout_ms":8000,
                                    "max_output_bytes":65536,"compact":False}}}
                proc.stdin.write((json.dumps(frame)+"\n").encode())
            proc.stdin.flush()
            results={}
            while expected:
                raw=proc.stdout.readline()
                check(raw,"concurrent run_batch lost process")
                reply=json.loads(raw)
                if "id" not in reply: continue
                idx=reply["id"]
                check(idx in expected and "result" in reply,"concurrent run_batch framing")
                want=expected.pop(idx)
                data=reply["result"]
                body="\n".join(c["text"] for c in data["content"])
                payload=[line for line in body.splitlines() if line.startswith("BATCH_")]
                got=[line.rstrip(" ") for line in payload]
                check(not data.get("isError") and got==want and "16 jobs · 16 external" in body and "too many pending" not in body
                      and not re.search(r" · (?:exit \d+|\d+ failed|error|timed out)",body),
                      ("batch missing payload or failed",len(got),body[:320]))
                results[want[0]] = digest(("\n".join(payload)+"\n").encode())
            return results
        request.batch_pair=batch_pair
        request.instructions=info.get("instructions","")
        request.contract={k:v for k,v in info.items() if k not in ("instructions","serverInfo")}
        request.contract["serverInfo"]={k:v for k,v in info["serverInfo"].items() if k!="version"}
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

    expected="fastsh 1.5.4" if side=="A" else "fastsh 1.5.5"
    reported=cli("--version").strip()
    check(reported==expected, ("version",side,reported))
    record(f"{side} archive executable: {reported}")
    (root/"input.json").write_bytes('{"flag":true,"x":"界"}\n"界"\n'.encode())
    check(cli("run","-q","jq -cr '.' input.json")=='{"flag":true,"x":"界"}\n界\n', "CLI compact and raw")
    print(side,"CLI: version, jq compact and raw",flush=True)
    in_place=root/"sed-option-value.txt"
    original=b"c\nother\n"
    in_place.write_bytes(original)
    cli("run","-q",f'sed "/c/p" -nie "{in_place}"')
    check(in_place.read_bytes()==b"c\n" and in_place.with_name(in_place.name+"e").read_bytes()==original,
          "sed -i optional suffix and line-selection preserved")
    record(side+": sed optional backup suffix retains the original bytes")
    if side=="B":
        original=env.copy()
        profile=root/"Mock Profile"
        profile.mkdir()
        env.pop("HOME",None)
        env["USERPROFILE"]=str(profile)
        absent=cli("run","-q",'echo "a:$HOME"; echo "b:${HOME}"; printenv HOME || echo not-exported; unset HOME; echo "u:$HOME"')
        auto=str(profile) if WINDOWS else ""
        check(absent.splitlines()==["a:"+auto,"b:"+auto,"not-exported","u:"],("fallback expansion and non-export",absent))
        explicit=root/"Explicit Home"
        explicit.mkdir()
        for value in ["",str(explicit)]:
            env["hOmE" if WINDOWS else "HOME"]=value
            text=cli("run","-q",'echo "a:$HOME"; echo "b:${HOME}"')
            check(text.splitlines()==["a:"+value,"b:"+value], ("explicit HOME must win",text))
        env.clear()
        env.update(original)
        record("B: HOME absent, explicit empty, explicit override, non-export and unset behavior checked")
        cmd="cmd.exe /d /c echo NATIVE_OK | grep NATIVE_OK" if WINDOWS else "/bin/echo NATIVE_OK | grep NATIVE_OK"
        check(cli("run","-q",cmd).strip()=="NATIVE_OK", "native command forwarding")
        record("B: ordinary native command to internal pipeline")
        if WINDOWS:
            # Read only public metadata. No credentials; no replacement.
            p=exe.with_name(exe.name+".tmp.4294967295")
            p.write_bytes(b"must remain")
            snap={path.name:digest(path.read_bytes()) for path in exe.parent.iterdir()}
            cp=subprocess.run([exe,"update","--check"],cwd=root,env=env,timeout=80,
                              stdin=subprocess.DEVNULL,capture_output=True)
            check(cp.returncode==0, ("check-only",cp.stderr[:300]))
            info=cp.stdout.decode("utf-8")
            check("No eligible ds0chic/fastsh update" in info and "latest: v1.5.4" in info,info[:300])
            check(snap=={path.name:digest(path.read_bytes()) for path in exe.parent.iterdir()},"check must not mutate siblings")
            record("B: read-only Windows update feed: "+info.strip())
            p.unlink()
        else:
            target=root/"replace"
            for op,opts in (("cp","-fp"),("mv","-f")):
                old=root/("old-"+op)
                new=root/("new-"+op)
                old.write_bytes(b"OLD")
                os.link(old,target)
                old.chmod(0o444)
                new.write_bytes(b"NEW")
                os.utime(new,(1700000000,1700000000))
                new.chmod(0o440)
                cli("run","-q",f"{op} {opts} {new.name} replace")
                check(old.read_bytes()==b"OLD" and (old.stat().st_mode & 0o777)==0o444
                      and not old.samefile(target),"shared links kept read-only")
                check(target.read_bytes()==b"NEW" and (target.stat().st_mode & 0o777)==0o440
                      and target.stat().st_mtime==1700000000 and new.exists()==(op=="cp"),
                      ("replacement mode/content/time",op,target.stat()))
                target.unlink()
            record("B: Unix cp -fp / mv -f replacement preserves old alias bytes and mode; new mode and mtime match")
    with serve(exe,root,env) as send:
        def call(name,**args):
            reply,_=send("tools/call",{"name":name,"arguments":args})
            text="\n".join(part["text"] for part in reply["content"])
            check(not reply.get("isError"), (name,text[:160]))
            return text

        def combined_list(dir_arg):
            file_out=root/"combined-list.txt"
            err_out=root/"combined-list.err"
            call("run",cmd=f'rg {dir_arg} &> "{file_out}" --files 2> "{err_out}"',compact=False)
            check(b"operand.txt" in file_out.read_bytes() and err_out.read_bytes()==b"",
                  "multi-redirection wrapper retains late --files")

        redirects=root/"redirect-work"
        redirects.mkdir()
        (redirects/"operand.txt").write_bytes(b"REDIRECT_RESULT\n")
        old_out=root/"single-list.txt"
        legacy,_=send("tools/call",{"name":"run","arguments":{
            "cmd":f'rg "redirect-work" &> "{old_out}" --files',"compact":False}})
        diag="\n".join(part["text"] for part in legacy["content"])
        check(legacy.get("isError") and "--files: command not found" in diag
              and "exit 127" in diag and old_out.read_bytes()==b"",
              (side,"unchanged single interposed redirect limitation",diag[:240]))
        record(side+": single interposed redirect still reports late --files as unsupported")
        if side=="A":
            combined_list('"redirect-work"')

        tools,_=send("tools/list",{})
        check(sorted(t["name"] for t in tools["tools"])==["run","run_batch","session"],"MCP surface")
        tool=next(t for t in tools["tools"] if t["name"]=="run")
        project={"name":tool["name"],"description":tool["description"],"parameters":tool["inputSchema"]}
        wire=lambda obj:json.dumps(obj,ensure_ascii=False,separators=(",",":"),sort_keys=True).encode()
        def structural(value):
            if isinstance(value,dict):
                return {k:structural(v) for k,v in value.items() if k!="description"}
            if isinstance(value,list): return [structural(v) for v in value]
            return value
        SURFACE[side]={"contract":send.contract,"project_bytes":len(wire(project)), "tool_bytes":len(wire(tool)),
                       "all_bytes":len(wire(tools["tools"])), "init_bytes":len(send.instructions.encode()),
                       "schema_sha256":digest(wire(structural(tools["tools"]))),
                       "description":tool["description"],"initial":send.instructions,
                       "summaries":{t["name"]:t["description"] for t in tools["tools"]},
                       "tools":tools["tools"]}
        SURFACE[side]["batch_pair"]=send.batch_pair()
        record(side+": two in-flight 16-job runs, 32 native-to-built-in pipelines completed with exact unique payloads")
        if side=="B":
            check(SURFACE["A"]["batch_pair"]==SURFACE["B"]["batch_pair"],"concurrent batch output mismatch")
            check(SURFACE["A"]["schema_sha256"]==SURFACE["B"]["schema_sha256"],"input schema must match v1.5.4")
            check(SURFACE["A"]["contract"]==SURFACE["B"]["contract"],"initialize capabilities differ")
            check("prefer run_batch" in send.instructions and "Pass one" in SURFACE["B"]["summaries"]["run_batch"],
                  "routing instructions")
            check(all(k in tool["description"] for k in ("awk","sed","outline","slice","fetch","websearch")),
                  "built-in hints")
            check("POSIX subset" in tool["description"] and "run_batch" in tool["description"]
                  and "process substitution" in tool["description"],"standalone run description")
            approved_run = "One command (POSIX subset). Run built-ins (rg, fd, jq, awk, sed, outline, slice, fetch, websearch) and CLI binaries directly, without cmd/PowerShell wrappers. No direct if/for/while/until/case, functions, process substitution or PowerShell cmdlets. Use run_batch for multiple commands, a script for control flow, or the host shell for cmdlets."
            expected_tools=[{**row,"description":approved_run} if row["name"]=="run" else row
                            for row in SURFACE["A"]["tools"]]
            check(tools["tools"]==expected_tools,"the complete MCP schema and metadata apart from run.description must match")
            check(tool["description"]==approved_run and SURFACE["A"]["initial"]==SURFACE["B"]["initial"]
                  and all(SURFACE["A"]["summaries"][k]==SURFACE["B"]["summaries"][k] for k in ("run_batch","session")),
                  "only approved run wording differs")
            for key,want in (("project_bytes",[928,1040]),("tool_bytes",[967,1079]),
                             ("all_bytes",[3904,4016]),("init_bytes",[115,115])):
                sizes=[SURFACE[k][key] for k in "AB"]
                check(sizes==want,("wrong description/projection size",key,sizes))
                record("A vs B: compact UTF-8 "+key+" "+str(sizes)+"; same structural tools")
        batch=call("run_batch",jobs=[{"id":"a","cmd":"printf payload"},
                        {"id":"b","after":["a"],"cmd":'echo "got:$OUT_a"'}])
        check("got:payload" in batch, "DAG")
        if side=="B":
            mixed_root_search(call,root)
            file=root/"literal pattern.txt"
            file.write_bytes(b"s:42\ns:abc\n")
            command=f'rg -N --regexp="s:\\d+" "{file}"'
            check(cli("run","-q",command)=="s:42\n","CLI pattern mixed with file operand")
            listing=call("run",cmd=command,compact=False).splitlines()
            check(listing[:-1]==["s:42"],("MCP literal pattern with real path",listing))
            record("B: CLI and MCP preserved the regex and found a file with a native path")
            late=root/"late-path"
            late.mkdir()
            (late/"operand.txt").write_bytes(b"LATE_OPTION_RESULT\n")
            native_dir=str(late)
            if WINDOWS and not any(c.isspace() for c in native_dir):
                native_dir+="\\"
            else:
                native_dir=f'"{native_dir}"'
            for verb,options,name in (("rg","--files","operand.txt"),("rg","-e LATE_OPTION_RESULT","LATE_OPTION_RESULT"),
                                      ("grep","-Ee LATE_OPTION_RESULT","LATE_OPTION_RESULT")):
                late_command=f"{verb} {native_dir} {options}"
                check(name in cli("run","-q",late_command),"CLI late options")
                check(name in call("run",cmd=late_command,compact=False),"MCP late options")
            draft=late/"~draft.txt"
            draft.write_bytes(b"SED_LATE_OPTION_RESULT\n")
            if WINDOWS:
                sed_arg=str(draft)
                check(not any(c.isspace() for c in sed_arg) and re.match(r"^[A-Za-z]:\\",sed_arg),
                      "ephemeral runner needs a native drive path without spaces")
            else:
                sed_arg=f'"{draft}"'
            sed=f"sed {sed_arg} -ne 'p'"
            check(cli("run","-q",sed)=="SED_LATE_OPTION_RESULT\n","late sed script")
            check(call("run",cmd=sed,compact=False).splitlines()[:-1]==["SED_LATE_OPTION_RESULT"],
                  "MCP late sed native file")
            combined_list(native_dir)
            record("B: normal late rg, grep and sed options preserve native paths and combined redirection")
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
        now=call("session",action="write",id=sid,
                 input="echo ZERO_WAIT_OK\r\n" if WINDOWS else "ZERO_WAIT_OK\n",wait_ms=0)
        if "ZERO_WAIT_OK" not in now:
            now=call("session",action="read",id=sid,wait_for="ZERO_WAIT_OK",timeout_ms=3000)
        check("ZERO_WAIT_OK" in now and "timed out" not in now,"uncontended zero-wait write and read")
        no_match=call("session",action="write",id=sid,
                      input="echo DIFFERENT_PROMPT\r\n" if WINDOWS else "DIFFERENT_PROMPT\n",
                      wait_for="A_MATCH_THAT_IS_NOT_OUTPUT",timeout_ms=150)
        check("wait_for timed out" in no_match,"session wait_for timeout")
        recovered=call("session",action="write",id=sid,
                       input="echo NEXT_PROMPT\r\n" if WINDOWS else "NEXT_PROMPT\n",wait_for="NEXT_PROMPT",timeout_ms=3000)
        check("NEXT_PROMPT" in recovered and "wait_for timed out" not in recovered,
              "session read after output wait timeout")
        record(side+": positive wait, zero-wait, wait_for timeout and recovery worked")
        call("session",action="kill",id=sid)
        check(sid not in call("session",action="list"),"session retained")
        print(side,"MCP: DAG, sed+backup, 4 warm/cold edit checks and interactive session",flush=True)



# Use a deterministic loopback-only model instead of any account or real prompts.
# Mirrors the public Oh My Pi RPC wire fixture. All three tool invocations are
# fixed, local and read-only. Never answer a host permission request.
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import Request, urlopen

TOOLS = [
    ("fastsh_run", {"cmd":"cat specimen.txt"}),
    ("fastsh_run_batch", {"cmds":["echo FIRST_BATCH", "echo SECOND_BATCH"]}),
    ("fastsh_session", {"action":"list"}),
]
NAMES = sorted(t[0] for t in TOOLS)


class LocalModel(BaseHTTPRequestHandler):
    def log_message(self,*a): pass
    def respond(self, data, kind="application/json"):
        if isinstance(data, dict):
            data = json.dumps(data).encode()
        self.send_response(200)
        self.send_header("Content-Type",kind)
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if not self.path.endswith("/models"):
            return self.send_error(404)
        self.respond({"object":"list","data":[{"id":"fake-model","object":"model","owned_by":"fake"}]})

    def do_POST(self):
        if not self.path.endswith("/chat/completions"):
            return self.send_error(404)
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = [tool["function"]["name"] for tool in req.get("tools",[]) if "function" in tool]
        offered = sorted(n for n in names if "fastsh" in n)
        msgs = req.get("messages",[])
        index = sum(m.get("role") == "tool" for m in msgs)
        if not names or not any(m.get("role") == "user" and "fixture_health" in str(m.get("content")) for m in msgs):
            index = len(TOOLS)
        elif offered != NAMES or "bash" not in names:
            self.server.failures.append(("expected three advertised tools + bash", offered, "bash" in names))
            index = len(TOOLS)
        else:
            self.server.invocations.append(index)
        base = dict(id="chatcmpl-fixture", object="chat.completion.chunk", created=10, model="fake-model")
        msg = {"role":"assistant"}
        if index < len(TOOLS):
            tool,args = TOOLS[index]
            call = {"id":"call_"+str(index),"type":"function","function":{"name":tool,"arguments":json.dumps(args)}}
            if req.get("stream"): call["index"]=0
            msg["tool_calls"] = [call]
            finish = "tool_calls"
        else:
            msg["content"] = "OK"
            finish = "stop"
        usage = {"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
        if not req.get("stream"):
            base.update(object="chat.completion",choices=[dict(index=0,message=msg,finish_reason=finish)],usage=usage)
            return self.respond(base)
        chunks = [
            dict(base,choices=[dict(index=0,delta=msg,finish_reason=None)]),
            dict(base,choices=[dict(index=0,delta={},finish_reason=finish)]),
            dict(base,choices=[],usage=usage),
        ]
        data = "".join("data: "+json.dumps(it)+"\n\n" for it in chunks)+"data: [DONE]\n\n"
        self.respond(data.encode(),"text/event-stream")


def run_omp(omp, workspace, agent, env, version, model, restriction=()):
    args=[omp, "--mode", "rpc", "--no-session", "--model", "fake/fake-model",
          "--append-system-prompt", "acp", *restriction]
    errpath=workspace.parent/"rpc-error.txt"
    with errpath.open("wb") as err:
        child=subprocess.Popen(args,cwd=workspace,env=env,stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE,stderr=err)
        guard=threading.Timer(95,child.kill)
        guard.start()
        seen=[]
        frames=[]
        def send(typ,**params):
            child.stdin.write((json.dumps({"type":typ,"id":typ,**params})+"\n").encode())
            child.stdin.flush()
        def read():
            line=child.stdout.readline()
            check(line,("RPC exited or timed out", child.poll(),frames[-12:]))
            frame=json.loads(line)
            if frame.get("type")=="rpc_chunk":
                chunks=[frame["data"]]
                for i in range(1,frame["count"]):
                    part=json.loads(child.stdout.readline())
                    check(part["chunkId"]==frame["chunkId"] and part["index"]==i,"split RPC data")
                    chunks.append(part["data"])
                frame=json.loads(base64.b64decode("".join(chunks)))
            typ=frame.get("type")
            frames.append(typ)
            if typ=="extension_error":
                raise AssertionError(("extension failed",str(frame.get("error"))[:700]))
            # OMP sends passive renderer-only frames even on startup.
            if typ=="extension_ui_request" and frame.get("method") not in (
                "notify","setStatus","setWidget","setTitle","set_editor_text"):
                raise AssertionError(("Unexpected permission or interactive request; no approval sent",frame.get("method")))
            if typ=="tool_execution_end":
                label=frame.get("toolName")
                result=json.dumps(frame.get("result"))
                check(not frame.get("isError"),(label,"tool error",result[:500]))
                if label=="fastsh_run": check("OMP_AVAILABLE" in result,("cwd",result[:250]))
                if label=="fastsh_run_batch":
                    check("FIRST_BATCH" in result and "SECOND_BATCH" in result,("batch",result[:250]))
                if label=="fastsh_session": check("content" in result,("session list",result[:250]))
                seen.append(label)
            if typ=="response" and frame.get("success") is False:
                raise AssertionError((frame.get("id"),"RPC failure",str(frame.get("error"))[:400]))
            return frame
        def until(typ,id=None):
            while True:
                frame=read()
                if frame.get("type")==typ and (id is None or id==frame.get("id")): return frame
        try:
            ready=until("ready")
            if 2 in ready.get("supportedProtocolVersions",[]):
                send("negotiate_protocol",protocolVersion=2)
                until("response","negotiate_protocol")
            send("get_state")
            status=until("response","get_state")["data"]
            names=[t["name"] for t in status["dumpTools"]]
            ours=sorted(n for n in names if "fastsh" in n)
            print("OMP",version,"get_state",restriction,"fastsh tools",ours,"bash", "bash" in names,flush=True)
            if restriction:
                check(not ours,"unexpected fastsh tools under restriction")
            else:
                check(ours==NAMES and "bash" in names,("effective tools",ours,"bash" in names))
                send("prompt",message="fixture_health")
                end=until("prompt_result","prompt")
                check(end["status"]=="completed",("prompt",end.get("status"),str(end.get("error"))[:400]))
                check(not model.failures and model.invocations==[0,1,2,3],(model.failures,model.invocations))
                check(seen==[t[0] for t in TOOLS],("tool completion order",seen,frames[-12:]))
            child.stdin.close()
            child.stdout.read()
            check(child.wait(timeout=10)==0,"OMP exit status")
        except Exception:
            err.flush()
            print("Isolated RPC diagnostics",errpath.read_text(encoding="utf-8",errors="replace")[-2000:],flush=True)
            raise
        finally:
            guard.cancel()
            if child.poll() is None: child.kill()
            child.wait(timeout=8)
    record(version+" real RPC: "+(", ".join(restriction)+" -> no fastsh" if restriction else
           "exactly three top-level tools + bash; real fastsh run, run_batch, session completed via loopback fixture"))


def official_omp(home, version):
    suffix = "arm64" if NAME.endswith("arm64") else "x64"
    kind = "windows" if WINDOWS else ("darwin" if sys.platform=="darwin" else "linux")
    fname = "omp-"+kind+"-"+suffix+(".exe" if WINDOWS else "")
    outfile = home / "omp" / ("omp.exe" if WINDOWS else "omp")
    outfile.parent.mkdir()
    url="https://github.com/can1357/oh-my-pi/releases/download/"+version+"/"+fname
    expected = OMP_RELEASES[version][fname]
    for attempt in range(3):
        try:
            checksum=hashlib.sha256()
            with urlopen(Request(url,headers={"User-Agent":"fastsh-hosted-compat"}),timeout=90) as resp:
                with outfile.open("wb") as dest:
                    for chunk in iter(lambda:resp.read(1024*1024),b""):
                        dest.write(chunk)
                        checksum.update(chunk)
            check(checksum.hexdigest()==expected,("unexpected OMP release digest",version,fname))
            break
        except OSError:
            if attempt==2: raise
            time.sleep(2+attempt)
    if not WINDOWS: outfile.chmod(0o755)
    record("Pinned official "+version+" "+fname+" sha256:"+expected)
    return outfile


def home_fixture(base, exe):
    base.mkdir()
    env=env_for(base)
    home=Path(env["HOME"])
    workspace=base/"my project"
    workspace.mkdir()
    (workspace/"specimen.txt").write_text("OMP_AVAILABLE\n",encoding="utf-8")
    def cli(*args):
        result=subprocess.run([exe,*args],stdin=subprocess.DEVNULL,capture_output=True,env=env,
                              cwd=workspace,timeout=45)
        check(result.returncode==0,("fixture command failed",args,result.stderr[:250]))
        return result.stdout.decode().replace("\r\n","\n")
    return env,home,workspace,cli


def write_json(path, value):
    path.parent.mkdir(parents=True,exist_ok=True)
    path.write_text(json.dumps(value,indent=2)+"\n",encoding="utf-8")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def smoke_omp(exe, base, version):
    env,home,workspace,cli=home_fixture(base/version,exe)
    agent=home/"profile"
    config=agent/"mcp.json"
    module=agent/"extensions"/"fastsh-tools.ts"
    receipt=agent/".fastsh-omp.json"
    marker=agent/"extensions"/"keep.txt"
    marker.parent.mkdir(parents=True)
    marker.write_bytes(b"example")
    original={"disabledServers":["retired"],"mcpServers":{}}
    write_json(config,original)
    env["PI_CODING_AGENT_DIR"]=str(agent)
    env["OMP_DAEMON_DIR"]=str(home/"omp-daemon")
    env.update({"NO_PROXY":"127.0.0.1,localhost","HTTP_PROXY":"http://127.0.0.1:1",
                "HTTPS_PROXY":"http://127.0.0.1:1","NO_COLOR":"1","CI":"true"})
    omp=official_omp(home,version)
    install=["install","--only","oh-my-pi","--root",str(workspace)]
    # Outside the official Windows standalone layout a version cannot be
    # established safely. Verify native registration first, without a bridge.
    check("native MCP" in cli(*install),"unknown version should leave MCP discoverable")
    check(not module.exists() and read_json(config)["disabledServers"]==["retired"],"fallback body")
    cli("uninstall")
    check(not receipt.exists() and read_json(config)==original,"fallback uninstall")
    env["PATH"]=str(omp.parent)+os.pathsep+env["PATH"]
    if not WINDOWS: install+=["--omp-essential"]
    install+=["--with-rules"]
    preview=cli(*install,"--dry-run")
    check("essential tools" in preview and not module.exists() and read_json(config)==original,("dry-run",preview[:950]))
    installed=cli(*install)
    check("essential tools" in installed,("essential registration",installed[:900]))
    settings=read_json(config)
    check(settings["disabledServers"]==["retired","fastsh"],"one override")
    check(module.is_file() and receipt.is_file(),"extension and receipt installed")
    check((agent/"extensions"/"fastsh-guard.ts").exists()==WINDOWS,"guard platform policy")
    run=settings["mcpServers"]["fastsh"]
    check(run["type"]=="stdio" and run["enabled"] and Path(run["command"]).is_file() and
          run["args"][:2]==["mcp","--root"] and Path(run["args"][2]).samefile(workspace),"typed rooted entry")
    initial=[f.read_bytes() for f in [config,module,receipt]]
    cli(*install)
    check(initial==[f.read_bytes() for f in [config,module,receipt]],"idempotent install")
    record("OMP native fallback + rooted essential install, dry-run, reinstall, platform guards, preserved settings")
    with ThreadingHTTPServer(("127.0.0.1",0),LocalModel) as model:
        model.failures=[]
        model.invocations=[]
        (agent/"models.yml").write_text(
            f"providers:\n  fake:\n    baseUrl: http://127.0.0.1:{model.server_port}/v1\n"
            "    auth: none\n    api: openai-completions\n    models:\n"
            "      - id: fake-model\n        name: Fake Model\n        reasoning: false\n",
            encoding="utf-8")
        thread=threading.Thread(target=model.serve_forever,daemon=True)
        thread.start()
        try:
            run_omp(omp,workspace,agent,env,version,model)
            if NAME=="fastsh-linux-x86_64":
                run_omp(omp,workspace,agent,env,version,model,("--no-extensions",))
                if version=="v19.6.0":
                    run_omp(omp,workspace,agent,env,version,model,("--only-mcp","other"))
        finally:
            model.shutdown()
            thread.join(timeout=4)
    changed=read_json(config)
    changed["mcpServers"]["fastsh"]["env"]={"FASTSH_NO_METRICS":"1"}
    write_json(config,changed)
    frozen=[p.read_bytes() for p in [config,module,receipt]]
    cli("uninstall")
    check([p.read_bytes() for p in [config,module,receipt]]==frozen,
          "modified disabled server, module and ownership receipt must stay together")
    record("OMP "+version+" --append-system-prompt acp works; edited disabled profile, extension and receipt retained")
    config.write_bytes(initial[0])
    cli("uninstall")
    check(not module.exists() and not receipt.exists(),"uninstall removed managed bits")
    check(not (agent/"extensions"/"fastsh-guard.ts").exists(),"guard removed")
    check(marker.read_bytes()==b"example" and read_json(config)==original,"preserved profile settings")
    alt=agent/".mcp.json"
    user={"mcpServers":{"fastsh":{"command":"personal"}}}
    write_json(alt,user)
    cli(*install)
    check(not module.exists() and read_json(alt)==user and read_json(config)==original,"compat config retained")
    # A freshly spawned Oh My Pi daemon keeps its image mapped through
    # the documented 3-second idle shutdown. Never signal other processes.
    limit=time.monotonic()+20
    while True:
        try:
            omp.unlink()
            break
        except PermissionError:
            if time.monotonic()>=limit: raise
            time.sleep(.25)
    record("OMP "+version+" preserved unrelated extension, compatibility entry and original disabledServers on uninstall")


def smoke_hosts(exe, base):
    env,home,workspace,cli=home_fixture(base/"host-rules",exe)
    with serve(exe,workspace,env) as request:
        reply,_=request("tools/list",{})
        tools=reply["tools"]
        check(sorted(t["name"] for t in tools)==["run","run_batch","session"],"MCP tool set")
        check(all(tool["_meta"]["anthropic/alwaysLoad"] is True for tool in tools),"Claude hints")
    record("Claude Code metadata: three real MCP tools with anthropic/alwaysLoad=true")
    agy=home/".gemini"/"config"/"mcp_config.json"
    agy.parent.mkdir(parents=True)
    write_json(agy,{"mcpServers":{"side":{"command":"keep"}}})
    cli("install","--only","antigravity")
    def entry():
        return read_json(agy)["mcpServers"]["fastsh"]
    check(entry()["tools"]=={"run":{"eager":True}},"only AGY run should request eager")
    overrides={"run":{"eager":False},"session":{"eager":False}}
    agy_data=read_json(agy)
    agy_data["mcpServers"]["fastsh"]["tools"]=overrides
    write_json(agy,agy_data)
    cli("install","--only","antigravity")
    check(entry()["tools"]==overrides and read_json(agy)["mcpServers"]["side"]=={"command":"keep"},"custom tools")
    record("Antigravity config: fresh eager run only, existing tool-loading preferences retained")

    cursor=home/".cursor"/"mcp.json"
    prior={"mcpServers":{"other":{"command":"keep"}}}
    write_json(cursor,prior)
    path=workspace/".cursor"/"rules"/"fastsh.mdc"
    path.parent.mkdir(parents=True)
    path.write_bytes(b"Project preference\n")
    codex=home/"custom-codex"
    env["CODEX_HOME"]=str(codex)
    codex.mkdir()
    settings=codex/"config.toml"
    guidance=codex/"AGENTS.md"
    override=codex/"AGENTS.override.md"
    settings.write_bytes(b'model = "demo"\n')
    guidance.write_bytes(b"Local convention.\n")
    override.write_bytes(b"Temporary precedence.\n")
    args=["install","--only","codex,cursor","--root",str(workspace)]
    normal=cli(*args)
    check("alwaysApply: true" not in normal and b"fastsh:start" not in guidance.read_bytes(),"opt-in")
    check("[mcp_servers.fastsh]" in settings.read_text() and "fastsh" in read_json(cursor)["mcpServers"],"client config")
    for more in [("--dry-run",),(),()]:
        out=cli(*args,"--with-rules",*more)
        check("alwaysApply: true" in out and "no project files written" in out,"copyable cursor project rule")
        check(path.read_bytes()==b"Project preference\n","existing project rule unchanged")
        if more: check(b"fastsh:start" not in guidance.read_bytes(),"dry run rules")
    text=guidance.read_text()
    check(text.count("<!-- fastsh:start -->")==1 and "tool search" in text
          and "approval requirements" in text and "Local convention." in text,"Codex block")
    check("alwaysLoad" not in settings.read_text() and "defer_loading" not in settings.read_text(),"no hidden toggles")
    check(override.read_bytes()==b"Temporary precedence.\n","user precedence unchanged")
    cli("uninstall")
    check("Local convention." in guidance.read_text() and "fastsh:start" not in guidance.read_text(),"Codex uninstall")
    check(read_json(cursor)==prior and path.read_bytes()==b"Project preference\n","Cursor uninstall")
    record("Codex + Cursor: only --with-rules adds discovery advice, respects existing AGENTS.override.md, "
           "copy-only project rule, no duplicate block, uninstall keeps unrelated content")


def smoke_anti_first_install(exe, base):
    for marker in ("antigravity","antigravity-cli","antigravity-ide"):
        env,home,workspace,cli=home_fixture(base/("fresh-"+marker),exe)
        gemini=home/".gemini"
        gemini.mkdir(parents=True)
        prefs=gemini/"settings.json"
        write_json(prefs,{"keep":True})
        primary=gemini/"config"/"mcp_config.json"
        previous=gemini/"antigravity"/"mcp_config.json"
        install=("install","--only","antigravity")
        if marker=="antigravity":
            preview=cli(*install,"--dry-run")
            check("not detected" in preview and "would update" not in preview
                  and not primary.exists() and not previous.exists(),
                  "only Gemini settings must not detect Antigravity")
        (gemini/marker).mkdir()
        if not WINDOWS:
            cli("install")
            check(not primary.exists() and not previous.exists(),"Unix default install stays binary-only")
        preview=cli(*install,"--dry-run")
        check(str(primary) in preview and not primary.exists() and not previous.exists(),
              (marker,"dry-run"))
        cli(*install)
        state=read_json(primary)["mcpServers"]["fastsh"]
        check(state["tools"]=={"run":{"eager":True}} and not previous.exists()
              and read_json(prefs)=={"keep":True} and not (primary.parent/"hooks.json").exists(),
              (marker,"shared config without default hooks"))
        old=primary.read_bytes()
        cli(*install)
        check(primary.read_bytes()==old,"Antigravity reinstall")
        cli("uninstall")
        check((not primary.exists() or "fastsh" not in read_json(primary).get("mcpServers",{})) and read_json(prefs)=={"keep":True},
              "uninstall retains unrelated Gemini config")
    _,home,_,cli=home_fixture(base/"existing-agy-legacy",exe)
    gemini=home/".gemini"
    previous=gemini/"antigravity"/"mcp_config.json"
    write_json(previous,{"mcpServers":{"local":{"command":"keep"},"fastsh":{"tools":{"run":{"eager":False}}}}})
    (gemini/"antigravity-cli").mkdir()
    cli("install","--only","antigravity")
    servers=read_json(previous)["mcpServers"]
    check(not (gemini/"config"/"mcp_config.json").exists() and servers["local"]=={"command":"keep"}
          and servers["fastsh"]["tools"]=={"run":{"eager":False}},"preserve legacy config selection and settings")
    primary=gemini/"config"/"mcp_config.json"
    write_json(primary,{"mcpServers":{"other":{"command":"other"},"fastsh":{"tools":{"session":{"eager":False}}}}})
    cli("install","--only","antigravity")
    legacy_servers=read_json(previous)["mcpServers"]
    modern_servers=read_json(primary)["mcpServers"]
    check(legacy_servers["local"]=={"command":"keep"} and legacy_servers["fastsh"]["tools"]=={"run":{"eager":False}}
          and modern_servers["other"]=={"command":"other"} and modern_servers["fastsh"]["tools"]=={"session":{"eager":False}},
          "coexisting profiles preserve their own policies")
    check(not (primary.parent/"hooks.json").exists(),"no hooks without rules")
    record("Antigravity App/CLI/IDE first install, Gemini-only negative, and unchanged legacy/dual policy verified")

def run():
    with tempfile.TemporaryDirectory(prefix="fastsh-artifact-smoke-",dir=os.environ.get("RUNNER_TEMP")) as folder:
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
        print("Verified 4 x 10 CLI/MCP responses. Starting installer and live OMP tests.",flush=True)
        smoke_hosts(executables["B"],base)
        smoke_anti_first_install(executables["B"],base)
        smoke_omp(executables["B"],base,"v19.6.0")
        if NAME=="fastsh-linux-x86_64": smoke_omp(executables["B"],base,"v19.0.0")
        result={"asset":NAME, "pins":PINS[NAME], "commands":WORK, "response_sha256":reference,
                "workload":"960 files, 48 subfolders, fresh MCP runners, no metrics. Output parity only.",
                "samples":samples,"checks":CHECKS,"surface":SURFACE}
        Path("native-parity.json").write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")
        print(NAME, "PASS: verified archived binaries; CLI and live MCP,",len(samples)*2,"x 10 matched normalized responses",flush=True)


if __name__ == "__main__":
    run()
