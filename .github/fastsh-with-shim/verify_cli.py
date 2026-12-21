"""Verify only expected archive entries; copy no paths from archive."""
import hashlib, io, json, os, re, subprocess, tarfile
from pathlib import Path
e=os.environ
def sha(b):return hashlib.sha256(b).hexdigest()
p=Path("cli-input")
f=Path("verified-engine")
f.mkdir()
win=e["RUNNER_OS"]=="Windows"
plat=e["PLATFORM"]
if win:
    asset="fastsh-"+plat+".exe"
    tail="arm64" if plat.endswith("arm64") else "amd64"
    sums="SHA256SUMS-"+tail+".txt"
    expected={asset,sums,"THIRD_PARTY_LICENSES-"+tail+".txt"}
else:
    asset="fastsh-"+plat+".tar.gz"
    sums="SHA256SUMS.txt"
    expected={asset,sums,"BUILD.json"}
assert {x.name for x in p.iterdir()}==expected and all(x.is_file() and not x.is_symlink() for x in p.iterdir())
packed=(p/asset).read_bytes()
assert (p/sums).read_text().split()==[sha(packed),asset]
if win:
    binary=packed
else:
    with tarfile.open(fileobj=io.BytesIO(packed),mode="r:gz") as tar:
        assert sorted(tar.getnames())==["BUILD.json","LICENSE","THIRD_PARTY_LICENSES.txt","UNIX.md","fastsh"] and all(i.isfile() for i in tar)
        assert tar.getmember("fastsh").mode==0o755
        binary=tar.extractfile("fastsh").read()
        build=json.loads(tar.extractfile("BUILD.json").read())
        assert build==json.loads((p/"BUILD.json").read_bytes()) and build["commit"]==e["SOURCE_SHA"] and build["version"]=="1.5.8" and build["target"]==e["NATIVE_TARGET"] and str(build["run"])==e["CLI_RUN"] and build["sha256"]==sha(binary)
        assert build["workflow_commit"]==e["CLI_WORKFLOW_SHA"] and str(build["run_attempt"])==e["CLI_RUN_ATTEMPT"]
# Independently downloaded and byte-checked from this exact R4 run before freeze.
lock=json.loads(Path(__file__).with_name("producer-lock.json").read_bytes())
observed=dict(name=asset,target=e["NATIVE_TARGET"],asset_bytes=len(packed),asset_sha256=sha(packed),
              binary_bytes=len(binary),binary_sha256=sha(binary))
if lock["native_payloads"].get(e["CLI_ARTIFACT"]) != observed:
    raise ValueError("CLI asset or extracted engine disagrees with independent native payload readback")
exe=f/("fastsh.exe" if win else "fastsh")
exe.write_bytes(binary)
exe.chmod(0o755)
assert subprocess.check_output([exe.resolve(),"--version"],text=True).strip()=="fastsh 1.5.8"
receipt=dict(source=e["SOURCE_SHA"],workflow_commit=e["CLI_WORKFLOW_SHA"],run_attempt=e["CLI_RUN_ATTEMPT"],target=e["NATIVE_TARGET"],run_id=e["CLI_RUN"],job_id=e["CLI_JOB"],artifact_id=e["CLI_ARTIFACT_ID"],artifact_digest=e["CLI_ARTIFACT_SHA"],name=asset,asset_sha256=sha(packed),binary_sha256=sha(binary))
(f/"receipt.json").write_text(json.dumps(receipt)+"\n",encoding="utf8")
print(receipt)
