"""Verify only expected archive entries; copy no paths from archive."""
import hashlib, io, json, os, subprocess, tarfile
from pathlib import Path

# Taken from the build logs of the exact runs, not from the artifacts themselves.
LOCK = json.loads(Path(__file__).with_name("producer-lock.json").read_bytes())
CROSS_COMPILED_ON = {"fastsh-macos-arm64-cross": "x86_64-apple-darwin"}

def sha(b):
    return hashlib.sha256(b).hexdigest()

def need(ok, message):
    if not ok:
        raise ValueError(message)

def only_files(folder, names):
    found = list(folder.iterdir())
    need({x.name for x in found} == set(names) and all(x.is_file() and not x.is_symlink() for x in found),
         f"unexpected files in {folder}: {sorted(x.name for x in found)}")

def inspect(folder, artifact):
    """Return the release asset and the engine in it, after comparing both with the lock."""
    payload = LOCK["native_payloads"][artifact]
    entry = LOCK["artifacts"][artifact]
    producer = LOCK["producers"][entry["producer"]]
    asset = payload["name"]
    win = asset.endswith(".exe")
    if win:
        tail = artifact.removeprefix("fastsh-windows-")
        sums = f"SHA256SUMS-{tail}.txt"
        only_files(folder, [asset, sums, f"THIRD_PARTY_LICENSES-{tail}.txt"])
    else:
        sums = "SHA256SUMS.txt"
        only_files(folder, [asset, sums, "BUILD.json"])
    packed = (folder/asset).read_bytes()
    need((folder/sums).read_text().split() == [sha(packed), asset], f"{asset}: wrong checksum file")
    if win:
        binary = packed
    else:
        with tarfile.open(fileobj=io.BytesIO(packed), mode="r:gz") as tar:
            need(sorted(tar.getnames()) == ["BUILD.json","LICENSE","THIRD_PARTY_LICENSES.txt","UNIX.md","fastsh"]
                 and all(i.isfile() for i in tar) and tar.getmember("fastsh").mode == 0o755, f"{asset}: unexpected members")
            binary = tar.extractfile("fastsh").read()
            build = json.loads(tar.extractfile("BUILD.json").read())
        need(build == json.loads((folder/"BUILD.json").read_bytes()), f"{asset}: two different BUILD.json")
        expected = dict(version="1.6.0", commit=producer["built_commit"], workflow_commit=producer["built_commit"],
                        target=payload["target"], run=str(producer["run"]), run_attempt=str(entry["attempt"]), sha256=sha(binary))
        if artifact in CROSS_COMPILED_ON:
            expected["cross_compiled_on"] = CROSS_COMPILED_ON[artifact]
        need(build == expected, f"{asset}: BUILD.json does not name the approved build")
    observed = dict(name=asset, target=payload["target"], asset_sha256=sha(packed), binary_sha256=sha(binary))
    need(payload == observed, f"{asset}: asset or extracted engine disagrees with independent native payload readback")
    return packed, binary

def main():
    e = os.environ
    artifact, plat = e["CLI_ARTIFACT"], e["PLATFORM"]
    win = e["RUNNER_OS"] == "Windows"
    payload, entry = LOCK["native_payloads"][artifact], LOCK["artifacts"][artifact]
    producer = LOCK["producers"][entry["producer"]]
    need(payload["name"] == f"fastsh-{plat}" + (".exe" if win else ".tar.gz") and payload["target"] == e["NATIVE_TARGET"]
         and LOCK["source"] == e["SOURCE_SHA"] and LOCK["source_tree"] == e["SOURCE_TREE"], "CLI is for another platform or source")
    need([str(entry[k]) for k in ("job","attempt","artifact","digest")]
         == [e[k] for k in ("CLI_JOB","CLI_RUN_ATTEMPT","CLI_ARTIFACT_ID","CLI_ARTIFACT_SHA")], "CLI differs from the selected one")
    packed, binary = inspect(Path("cli-input"), artifact)
    f = Path("verified-engine")
    f.mkdir()
    exe = f/("fastsh.exe" if win else "fastsh")
    exe.write_bytes(binary)
    exe.chmod(0o755)
    # The Apple Silicon bundle is assembled on Linux, which can run neither of its binaries.
    if plat != "macos-arm64":
        need(subprocess.check_output([exe.resolve(),"--version"],text=True).strip() == "fastsh 1.6.0", "wrong engine version")
    else:
        print("NOT RUN: this runner cannot execute the arm64 engine. Its version is only read from BUILD.json.")
    receipt=dict(source=e["SOURCE_SHA"],source_tree=e["SOURCE_TREE"],workflow_commit=producer["built_commit"],
                 workflow=producer["workflow"],event=producer["event"],run_head_sha=producer["head_sha"],
                 run_attempt=e["CLI_RUN_ATTEMPT"],target=e["NATIVE_TARGET"],run_id=str(producer["run"]),job_id=e["CLI_JOB"],
                 artifact_id=e["CLI_ARTIFACT_ID"],artifact_digest=e["CLI_ARTIFACT_SHA"],
                 name=payload["name"],asset_sha256=sha(packed),binary_sha256=sha(binary))
    if artifact in CROSS_COMPILED_ON:
        receipt["cross_compiled_on"] = CROSS_COMPILED_ON[artifact]
    (f/"receipt.json").write_text(json.dumps(receipt)+"\n",encoding="utf8")
    print(receipt)

if __name__ == "__main__":
    main()
