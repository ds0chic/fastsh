"""Collect the v1.6.0 release assets: this exact list, each compared with the lock or with this run's own bundles."""
import io
import json
import os
from pathlib import Path
import sys
import tarfile
import zipfile

from verify_cli import LOCK, inspect, need, only_files, sha

BUNDLES = {  # platform: (extension, CLI artifact)
    "windows-x86_64": (".zip", "fastsh-windows-amd64"),
    "windows-arm64": (".zip", "fastsh-windows-arm64"),
    "linux-x86_64": (".tar.gz", "fastsh-linux-x86_64"),
    "linux-arm64": (".tar.gz", "fastsh-linux-arm64"),
    "macos-arm64": (".tar.gz", "fastsh-macos-arm64-cross"),
}
DESKTOP = "fastsh-desktop-windows-x86_64"
NAMES = [
    "LICENSE", "SHA256SUMS.txt", "THIRD_PARTY_LICENSES.txt",
    "fastsh-desktop-windows-x86_64.zip",
    "fastsh-linux-arm64.tar.gz", "fastsh-linux-x86_64.tar.gz",
    "fastsh-macos-arm64.tar.gz", "fastsh-macos-x86_64.tar.gz",
    "fastsh-v1.6.0-with-shim-linux-arm64.tar.gz", "fastsh-v1.6.0-with-shim-linux-x86_64.tar.gz",
    "fastsh-v1.6.0-with-shim-macos-arm64.tar.gz",
    "fastsh-v1.6.0-with-shim-windows-arm64.zip", "fastsh-v1.6.0-with-shim-windows-x86_64.zip",
    "fastsh-windows-arm64.exe", "fastsh-windows-x86_64.exe",
]


def members(name, data):
    if name.endswith(".zip"):
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            files = [(i.filename, z.read(i)) for i in z.infolist()]
    else:
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
            entries = tar.getmembers()
            need(all(m.isfile() for m in entries), f"{name}: not only files")
            files = [(m.name, tar.extractfile(m).read()) for m in entries]
    need(len(dict(files)) == len(files), f"{name}: repeated member")
    return dict(files)


def bundle(folder, platform):
    extension, artifact = BUNDLES[platform]
    name = f"fastsh-v1.6.0-with-shim-{platform}{extension}"
    data = (folder / name).read_bytes()
    need((folder / f"SHA256-{platform}.txt").read_bytes() == f"{sha(data)}  {name}\n".encode(), f"{name}: wrong checksum file")
    files = members(name, data)
    build = json.loads(files.pop("BUILD.json"))
    need({n: {"bytes": len(d), "sha256": sha(d)} for n, d in files.items()} == build["files"], f"{name}: contents differ from BUILD.json")
    payload = LOCK["native_payloads"][artifact]
    suffix = ".exe" if extension == ".zip" else ""
    need(sha(files[f"engine/fastsh{suffix}"]) == payload["binary_sha256"], f"{name}: engine is not the standalone CLI")
    need(f"fastsh-mcp-shim{suffix}" in files and files["LICENSE"] and files["THIRD_PARTY_LICENSES.txt"], f"{name}: missing member")
    for key, value in dict(release_tag="v1.6.0", bundled_engine_version="1.6.0", target=payload["target"],
                           source_commit=LOCK["source"], source_tree=LOCK["source_tree"],
                           workflow_commit=os.environ["GITHUB_SHA"], run_id=os.environ["GITHUB_RUN_ID"]).items():
        need(build[key] == value, f"{name}: unexpected {key} in BUILD.json")
    return name, data


def main(cli, shim, documents, out):
    names = {kind: sorted(a for a, entry in LOCK["artifacts"].items() if entry["producer"] == kind) for kind in LOCK["producers"]}
    need({p.name for p in cli.iterdir()} == set(names), "unexpected CLI folders")
    for kind, expected in names.items():
        need(sorted(p.name for p in (cli / kind).iterdir()) == expected, f"unexpected artifacts in {kind}")
    assets = {}
    for artifact, payload in LOCK["native_payloads"].items():
        assets[payload["name"]], _ = inspect(cli / LOCK["artifacts"][artifact]["producer"] / artifact, artifact)
    desktop = cli / LOCK["artifacts"][DESKTOP]["producer"] / DESKTOP
    only_files(desktop, [f"{DESKTOP}.zip", "SHA256SUMS-desktop.txt"])
    only_files(documents, ["LICENSE", "THIRD_PARTY_LICENSES.txt"])
    for path in (desktop / f"{DESKTOP}.zip", documents / "LICENSE", documents / "THIRD_PARTY_LICENSES.txt"):
        assets[path.name] = path.read_bytes()
        need(sha(assets[path.name]) == LOCK["other_assets"][path.name], f"{path.name}: not the locked file")
    need((desktop / "SHA256SUMS-desktop.txt").read_text().split() == [sha(assets[f"{DESKTOP}.zip"]), f"{DESKTOP}.zip"],
         "wrong desktop checksum file")
    only_files(shim, [n for platform, (extension, _) in BUNDLES.items()
                      for n in (f"fastsh-v1.6.0-with-shim-{platform}{extension}", f"SHA256-{platform}.txt")])
    for platform in BUNDLES:
        name, data = bundle(shim, platform)
        assets[name] = data
    assets["SHA256SUMS.txt"] = "".join(f"{sha(data)}  {name}\n" for name, data in sorted(assets.items())).encode()
    need(sorted(assets) == NAMES and len(NAMES) == 15, f"unexpected asset list: {sorted(assets)}")
    out.mkdir()
    for name, data in assets.items():
        (out / name).write_bytes(data)
    need(sorted(p.name for p in out.iterdir()) == NAMES, "asset folder differs from the list")
    print(assets["SHA256SUMS.txt"].decode(), end="")


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:]))
