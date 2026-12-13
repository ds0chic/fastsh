"""Run the exact archived executables on disposable native hosts. No compilation or install."""
import contextlib
import hashlib
import io
import json
import math
import os
import random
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
PINS = {
  "fastsh-linux-arm64": {
    "A": {
      "run": 49071572438,
      "id": 16659051333,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "d13a335ca7e46b5cc289b381ca5c40ab47420d9b6d6ed9cabd5efa7c95b0cd81",
      "binsha": "b1ff1c753df50be2c89f83e1bf4af93634cec70203ee7c987e4753dc52c0b9df",
      "tarsha": "678fa0664e498bed00ff7b6a70d8005af6d9a80a255395d99d5c618d56604fff"
    },
    "B": {
      "run": 49076031689,
      "id": 16660437092,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "b6aeb0e9c1f41fa6311d204fc7f4f6f289e8cb5bde86adab70b7be0c433563de",
      "binsha": "02a211a04f591da0dacf442c4c7898d987a072e1106489db99b286d138fb8f5a",
      "tarsha": "7f9fbc944898153f780523188d39b4bbfe0c3666f10a2f100bdc4f09af29f916"
    }
  },
  "fastsh-linux-x86_64": {
    "A": {
      "run": 49071572438,
      "id": 16658632297,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "b99ac92d469ec8d3dc310e9476c1eac467a345aeabae3b02c7cfb7f36f4d91fc",
      "binsha": "2c0d380fa3a63c857f8c0a327f1b9b8d73013da38070289d4989205e1b36e74e",
      "tarsha": "52b80fdcdec0e8f1b83ac6353eb3b22cdc5af42650218351433146df83a830e1"
    },
    "B": {
      "run": 49076031689,
      "id": 16660765224,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "d3d451fd2eed84f622d8f33c2d3a2dc3a11f952feabc061fa1146a3ecf309165",
      "binsha": "bad37c7e2970bc6c64242bb91d75f35b8c0f71ff51623b3cd592630349d34f4f",
      "tarsha": "445a2452ab5128636ae0f50dc6fdd9f265734d5b9ea7e7c0eefbc5d4dec6cdc2"
    }
  },
  "fastsh-macos-arm64": {
    "A": {
      "run": 49071572438,
      "id": 16658755386,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "4d84cbe13548258d1dc243490f42ec2bc3abfa28b7df6b2726e60a42ff8559f2",
      "binsha": "1b1201e934ed6f0a4043ef9e28d8e98917bccd0d140d16a01b3a0af31333e6f8",
      "tarsha": "291fefa5d6ff10f12803c7c652405b6d9777087afbe0b9a885ecf1014021ba45"
    },
    "B": {
      "run": 49076031689,
      "id": 16659728776,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "8bd821c86ee0065e821b73a566de77fe588dbae33db8e262b5646a23302b4329",
      "binsha": "9bb4dab8dbe603a95008202f27aac78dd52601564c91665fb90e8174fe8cc46e",
      "tarsha": "3c34d493c1e901fe6b73b0d4c597bd3ec53b1faad95ec38a4d763690f6199351"
    }
  },
  "fastsh-macos-x86_64": {
    "A": {
      "run": 49071572438,
      "id": 16659035890,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "66693b9007e3dbd13accc4dab34b4404dafa269f1e1a4ac939d825f8a595b291",
      "binsha": "942da03dd58be82c0f2fa32a4546d21a8b8d356fc4ea77fa55a0e957c1c2a1e3",
      "tarsha": "812cbcf671e421e497fdfe949def8812bf42516ee9d3dca10ba3b195ac6aca3f"
    },
    "B": {
      "run": 49076031689,
      "id": 16660114338,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "984b474c42ac737de6669b89d7d768521da037aee2b9f9bbd6546db0c6a32e40",
      "binsha": "7f2bc76f62d9d4cbbdde26d355dd835f8648f370630bd291e2b4def3f2c1e1ec",
      "tarsha": "48af14fe10bcbe07f0c5991bdbca61c304ff017d52e4fdee0533067202315401"
    }
  },
  "fastsh-windows-amd64": {
    "A": {
      "run": 49071569998,
      "id": 16658815644,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "bb336047693ae5b3a3a443e0a644ec6305c97547d95755ba79355205dd50135b",
      "binsha": "86a4c67d279d0aec414868ed1a9556d7a80feefda2b577e4bd54f2cd15240516"
    },
    "B": {
      "run": 49076029093,
      "id": 16660317479,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "0469102ad18f58a8c889929987da542fc970da0fd81ca9cc34555a60c5c6525f",
      "binsha": "eac006a624df7857a5ae56ff828256b76eb9969688c44ab90bdd1db7318e9df3"
    }
  },
  "fastsh-windows-arm64": {
    "A": {
      "run": 49071569998,
      "id": 16657569691,
      "commit": "d807fab3c64a6ccd16e833d97b16392d2fd9cf83",
      "branch": "opt/fastsh-audit-integrated",
      "zipsha": "48f3cd41c3f5e89e973b0d69f60e9d00b68a6541e58c738897a98bcc61646812",
      "binsha": "39dab77b25db90c7a1b530744050288f91dc4af9deb6fe4aeaaea839c9693aa8"
    },
    "B": {
      "run": 49076029093,
      "id": 16660223258,
      "commit": "90605951b9abc0c8b625b077bf66a80bb70ddd0a",
      "branch": "opt/fastsh-defensive-maintenance",
      "zipsha": "a6298f3f29cd05095aa95375a82e0eb42b16fbfb60b6fa49900fc3053a86c6c4",
      "binsha": "bb12b69070b3e4d8a76dfe7e381b3a9a8f3e23fec820b639f22020c0ef7199d7"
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
def serve(exe, root, env):
    proc = subprocess.Popen(
        [exe, "mcp", "--root", root], cwd=root, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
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
            tree=root/"tree"
            tree.mkdir()
            (tree/"retained").write_bytes(b"source")
            refused=subprocess.run([exe,"run","-q",f"mv tree '{name}.dir'"],
                                   cwd=root,env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=15)
            check(refused.returncode!=0 and (tree/"retained").read_bytes()==b"source"
                  and not Path(name+".dir").exists(),"directory must remain intact")
            print("Windows: different-volume file committed and directory move declined",flush=True)
            return
    print("Windows: no second hosted volume; staged-copy unit checks only",flush=True)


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
        before=b"alpha\nold\r\n\nlast" if side=="B" else b"alpha\r\nold\r\n\r\nlast"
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
        measure=NAME=="fastsh-windows-amd64"
        if measure:
            for side in "AB":
                session(executables[side],workspace,env,paths,reference)
        rounds, width=(2,30) if measure else (1,2)
        for no in range(1,rounds+1):
            for i in range(width):
                order="AB" if (i+no)%2 else "BA"
                row={"round":no,"order":order,"i":i}
                for side in order:
                    row[side]=session(executables[side],workspace,env,paths,reference)
                samples.append(row)
        check(len(reference)==len(WORK), "incomplete response set")
        result={"asset":NAME, "pins":PINS[NAME], "commands":WORK, "response_sha256":reference,
                "workload":"960 files, 48 subfolders. Paired native MCP requests; fresh process, warm OS cache, no metrics. Small runs are parity only.",
                "samples":samples}
        if measure:
            result["overall"]=summary(samples)
            result["rounds"]=[summary([r for r in samples if r["round"]==n]) for n in (1,2)]
            print(json.dumps(result["overall"]),flush=True)
        Path("native-parity.json").write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")
        print(NAME, "PASS: verified archived binaries; CLI and live MCP,",len(samples)*2,"x 10 matched normalized responses",flush=True)


if __name__ == "__main__":
    run()
