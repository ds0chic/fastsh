"""Package the Windows x64 desktop binary and its locked notices; never publishes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import tomllib
import zipfile


def verify_gui_pe(executable):
    with executable.open("rb") as f:
        if f.read(2) != b"MZ":
            raise ValueError("Expected a PE executable")
        f.seek(0x3C)
        pe = struct.unpack("<I", f.read(4))[0]
        f.seek(pe)
        if f.read(4) != b"PE\0\0" or struct.unpack("<H", f.read(2))[0] != 0x8664:
            raise ValueError("Expected a Windows x86_64 PE executable")
        f.seek(pe + 24)
        if struct.unpack("<H", f.read(2))[0] != 0x20B:
            raise ValueError("Expected a PE32+ executable")
        f.seek(pe + 24 + 68)
        if struct.unpack("<H", f.read(2))[0] != 2:
            raise ValueError("Expected a Windows GUI executable")


def collect_notices(metadata):
    packages = {p["id"]: p for p in metadata["packages"]}
    root = metadata["resolve"]["root"]
    # The CI invocation filters the locked graph to Windows x86_64. Include
    # its build and test dependencies in the inventory too, without claiming
    # that all are linked into the desktop executable.
    deps = [
        packages[node["id"]]
        for node in metadata["resolve"]["nodes"]
        if node["id"] != root
    ]
    lines = ["Locked Windows x86_64 dependency inventory (includes build/test crates).", ""]
    notices = {}
    has_apache = False
    has_lucide = False
    for package in sorted(deps, key=lambda p: (p["name"], p["version"])):
        name, version = package["name"], package["version"]
        license_name = package.get("license") or package.get("license_file") or "UNSPECIFIED"
        lines.append(f"{name} {version} | {license_name} | {package.get('repository') or ''}")
        package_dir = Path(package["manifest_path"]).resolve().parent
        sources = {
            path for path in package_dir.iterdir()
            if path.is_file() and path.name.upper().startswith(("LICENSE", "NOTICE", "COPYING"))
        }
        if package.get("license_file"):
            sources.add(package_dir / package["license_file"])
        for source in sorted(sources):
            if not source.is_file():
                raise FileNotFoundError(f"Declared notice missing for {name}: {source.name}")
            relative = source.resolve().relative_to(package_dir)
            key = f"third-party/{name}-{version}/{relative.as_posix()}"
            data = source.read_bytes()
            notices[key] = data
            if name.startswith("gpui-") and b"Apache License" in data and b"Version 2.0" in data:
                has_apache = True
            if name == "gpui-kit-assets" and source.name == "LICENSE-LUCIDE":
                has_lucide = True
    if not (deps and has_apache and has_lucide):
        raise ValueError("Missing locked dependency inventory or required GPUI Apache/Lucide texts")
    return packages[root]["version"], "\n".join(lines) + "\n", notices


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--metadata", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    repo = Path(__file__).resolve().parents[2]
    with (repo / "Cargo.toml").open("rb") as f:
        release_version = tomllib.load(f)["package"]["version"]
    sha = subprocess.check_output(
        ["git", "rev-parse", "--verify", "HEAD"], cwd=repo, text=True).strip()
    if sha != os.environ.get("SOURCE_SHA", sha):
        raise ValueError("Checked-out Desktop source does not match the pinned commit")
    if not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("Expected a pinned GitHub source commit")
    verify_gui_pe(args.exe)
    with args.metadata.open(encoding="utf-8-sig") as f:
        desktop_version, inventory, notices = collect_notices(json.load(f))

    exe_name = "fastsh-desktop.exe"
    exe_hash = hashlib.sha256(args.exe.read_bytes()).hexdigest()
    build = {
        "release_version": release_version,
        "desktop_version": desktop_version,
        "source_commit": sha,
        "workflow_commit": os.environ["GITHUB_SHA"],
        "target": "x86_64-pc-windows-msvc",
        "windows_sdk": os.environ["FASTSH_WINDOWS_SDK"],
        "github_run_id": os.environ["GITHUB_RUN_ID"],
        "github_run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
        "executable": {"name": exe_name, "sha256": exe_hash},
        "authenticode_signed": False,
    }
    args.out.mkdir(parents=True, exist_ok=True)
    archive = args.out / "fastsh-desktop-windows-x86_64.zip"
    with zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED) as z:
        z.write(args.exe, exe_name)
        z.write(repo / "LICENSE", "LICENSE")
        z.write(repo / "desktop" / "README.md", "README.md")
        z.writestr("BUILD.json", json.dumps(build, indent=2) + "\n")
        z.writestr("THIRD_PARTY_LICENSES.txt", inventory)
        for path, text in sorted(notices.items()):
            z.writestr(path, text)
    archive_hash = hashlib.sha256(archive.read_bytes()).hexdigest()
    (args.out / "SHA256SUMS-desktop.txt").write_text(f"{archive_hash}  {archive.name}\n", encoding="ascii")
    print(f"{archive_hash}  {archive.name}")


if __name__ == "__main__":
    main()
