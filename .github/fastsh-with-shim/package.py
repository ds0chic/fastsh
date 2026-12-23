"""Build no code: package and byte-verify the two already-built native executables."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tarfile
import zipfile

import check_macho

TAG = "v1.6.0"
SHIM_VERSION = "0.1.0"
ENGINE_VERSION = "1.6.0"
TARGETS = {
    "x86_64-pc-windows-msvc": ("windows-x86_64", ".exe", ".zip"),
    "x86_64-unknown-linux-gnu": ("linux-x86_64", "", ".tar.gz"),
    "aarch64-unknown-linux-gnu": ("linux-arm64", "", ".tar.gz"),
    "aarch64-pc-windows-msvc": ("windows-arm64", ".exe", ".zip"),
    "aarch64-apple-darwin": ("macos-arm64", "", ".tar.gz"),
}
# GitHub had no Mac for this release, so x86_64 Linux builds that shim, with zig as the linker. It cannot run it.
CROSS_HOSTS = {"aarch64-apple-darwin": "x86_64-unknown-linux-gnu"}
ZIG_TOOLS = {"cargo_zigbuild": "cargo-zigbuild 0.25.1", "zig": "0.17.1"}
ROOT = Path.cwd()
RECIPE = ROOT.parent / "recipe" / ".github" / "fastsh-with-shim"
MANIFESTS = {"fastsh": "Cargo.toml", "fastsh-mcp-shim": "mcp-shim/Cargo.toml"}
NOTICE_NAME = re.compile(r"^(license|licence|copying|copyright|notice|unlicense)(?:[-_. ].*)?$", re.I)
PACKAGE_ID = re.compile(r"^[A-Za-z0-9_.+-]+$")

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
# Registry manifests can declare a workspace's license without including the file.
# These explicit, checksum-verified texts were cross-checked against upstream.
# The published sys_traits_macros 0.1.0 recorded a dirty source tree. Cite the
# matching 0.1.0 MIT manifest and license in the later, exact companion package's
# workspace, not an invented clean source commit for the published macro.
NOTICE_FALLBACKS = {
    ("alloc-stdlib", "0.3.0"): (
        ("alloc-no-stdlib", "3.0.0"), "LICENSE",
        "c0c56f26d9c051cac4d200c34c84e7ae9aaa853e01a982a1df08b09931e518ae",
        "https://github.com/dropbox/rust-alloc-no-stdlib/blob/0a81fd6928ea3b33c8cd484aa4575d50ffb98012/LICENSE",
    ),
    ("deno_error_macro", "0.7.3"): (
        ("deno_error", "0.7.3"), "LICENSE",
        "e70487678a799f089f7f78db7302e779d5dc7320ccd02cc13f494a4fb8b88300",
        "https://github.com/denoland/deno_error/blob/ad8072187d4d9be7ca7f56a477bb0030967450fc/LICENSE",
    ),
    ("sys_traits_macros", "0.1.0"): (
        ("sys_traits", "0.1.30"), "LICENSE",
        "429efaf45c4004a7e0b589b1938755dad03ad649a813bd7305457d3f8ee8035f",
        "https://github.com/dsherret/sys_traits/blob/05aaf1938bb6d56fcad289cdf91d0fdc88a2af64/LICENSE",
    ),
    ("r-efi", "6.0.0"): (
        ("r-efi", "6.0.0"), "AUTHORS",
        "d027e91dbc9cdbb2f1190068e498bd6b61cff022b6a032b191021ba658d96111",
        "https://github.com/r-efi/r-efi/blob/7e1b0322d31d625f81a5656096330934f9cd835d/AUTHORS",
    ),
}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def command(*args):
    return subprocess.check_output(args, cwd=ROOT).decode("utf-8").strip()


def licenses(target):
    packages = {}
    registry = {}
    for component, manifest in MANIFESTS.items():
        meta = json.loads(command("cargo", "metadata", "--locked", "--filter-platform", target,
                                  "--format-version", "1", "--manifest-path", manifest))
        nodes = {n["id"]: n["deps"] for n in meta["resolve"]["nodes"]}
        info = {p["id"]: p for p in meta["packages"]}
        registry.update({(p["name"], p["version"]): p for p in info.values() if p["source"] == REGISTRY})
        root = meta["resolve"]["root"]
        version = SHIM_VERSION if component == "fastsh-mcp-shim" else ENGINE_VERSION
        if (info[root]["name"], info[root]["version"]) != (component, version):
            raise ValueError("unexpected package identity")
        unseen = [root]
        seen = set()
        while unseen:
            key = unseen.pop()
            if key in seen:
                continue
            seen.add(key)
            for dep in nodes[key]:
                if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]):
                    unseen.append(dep["pkg"])
            if key != root:
                pkg = info[key]
                if key not in packages:
                    packages[key] = (pkg, set())
                packages[key][1].add(component)
    index = [
        "Third-party dependencies of the supplied native Rust binaries.",
        "Conservative resolved set: includes build-time dependencies; excludes tests.",
        "Linux system libraries, including OpenSSL, are required at runtime, not shipped.",
        "",
    ]
    files = {}
    for pkg, components in sorted(packages.values(), key=lambda p: (p[0]["name"], p[0]["version"])):
        name, version = pkg["name"], pkg["version"]
        if not PACKAGE_ID.fullmatch(name) or not PACKAGE_ID.fullmatch(version):
            raise ValueError("unexpected Cargo package name or version")
        identifier = f"{name}-{version}"
        project = Path(pkg["manifest_path"]).parent.resolve(strict=True)
        paths = {p.resolve(strict=True) for p in project.iterdir()
                 if p.is_file() and NOTICE_NAME.fullmatch(p.name)}
        if pkg["license_file"]:
            paths.add((project / pkg["license_file"]).resolve(strict=True))
        label = pkg["license"] or f"license file {pkg['license_file']}"
        index.append(f"{identifier} | {label} | {', '.join(sorted(components))} | {pkg['source']}")
        if not paths:
            supplemental = NOTICE_FALLBACKS.get((name, version)) if pkg["source"] == REGISTRY else None
            if supplemental is None:
                raise ValueError(f"no license file shipped in dependency {identifier}; review before distribution")
            companion, filename, expected, url = supplemental
            if companion not in registry:
                raise ValueError(f"unavailable checksum-locked license source {companion} for {identifier}")
            data = (Path(registry[companion]["manifest_path"]).parent / filename).read_bytes()
            if sha(data) != expected:
                raise ValueError(f"wrong supplemental license bytes for {identifier}")
            files[f"licenses/{identifier}/{filename}"] = data
            index.append(f"  Notice supplied from {companion[0]} {companion[1]}, {url}, SHA-256 {expected}.")
            continue
        for path in sorted(paths):
            if not path.is_relative_to(project) or not path.is_file() or not PACKAGE_ID.fullmatch(path.name):
                raise ValueError(f"unsafe license file path in {identifier}: {path.name}")
            destination = f"licenses/{identifier}/{path.name}"
            if destination in files:
                raise ValueError(f"conflicting license filename: {destination}")
            files[destination] = path.read_bytes()
    files["THIRD_PARTY_LICENSES.txt"] = ("\n".join(index) + "\n").encode()
    return files


def verify_native_image(data, target):
    arm = target.startswith("aarch64-")
    if "windows" in target:
        if len(data) < 64 or data[:2] != b"MZ":
            raise ValueError("expected native PE")
        pos = struct.unpack_from("<I", data, 60)[0]
        expected = 0xaa64 if arm else 0x8664
        if data[pos:pos+4]!=b"PE\0\0" or struct.unpack_from("<H",data,pos+4)[0]!=expected or struct.unpack_from("<H",data,pos+24)[0]!=0x20b:
            raise ValueError("target PE machine mismatch")
    elif "linux" in target:
        if not data.startswith(b"\x7fELF\x02\x01") or struct.unpack_from("<H",data,18)[0] != (183 if arm else 62):
            raise ValueError("target ELF machine mismatch")
    elif target=="aarch64-apple-darwin":
        if data[:4]!=b"\xcf\xfa\xed\xfe" or struct.unpack_from("<I",data,4)[0]!=0x0100000c:
            raise ValueError("expected arm64 Mach-O")
    else:
        raise ValueError("unknown target")


def pack(archive, payload, executables):
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
            for name, content in sorted(payload.items()):
                z.writestr(name, content)
        with zipfile.ZipFile(archive) as z:
            if sorted(z.namelist()) != sorted(payload):
                raise ValueError("ZIP member mismatch")
            return {name: z.read(name) for name in payload}
    with archive.open("xb") as out, gzip.GzipFile(filename="", mode="wb", fileobj=out, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            for name, content in sorted(payload.items()):
                info = tarfile.TarInfo(name)
                info.size = len(content)
                info.mode = 0o755 if name in executables else 0o644
                tar.addfile(info, io.BytesIO(content))
    with tarfile.open(archive) as tar:
        entries = tar.getmembers()
        if sorted(m.name for m in entries) != sorted(payload):
            raise ValueError("tar member mismatch")
        restored = {}
        for m in entries:
            mode = 0o755 if m.name in executables else 0o644
            stream = tar.extractfile(m) if m.isfile() and m.mode == mode else None
            if stream is None:
                raise ValueError(f"unexpected tar entry type or permissions: {m.name}")
            with stream:
                restored[m.name] = stream.read()
        return restored


def main(target):
    platform, suffix, ext = TARGETS[target]
    windows = platform.startswith("windows")
    host = CROSS_HOSTS.get(target, target)
    shim_build = ROOT / "mcp-shim" / "target" / (target if host != target else "") / "release"
    stem = f"fastsh-{TAG}-with-shim-{platform}"
    executables = {
        f"fastsh-mcp-shim{suffix}": shim_build / f"fastsh-mcp-shim{suffix}",
        f"engine/fastsh{suffix}": ROOT.parent / "verified-engine" / f"fastsh{suffix}",
    }
    product_source = command("git", "rev-parse", "HEAD")
    product_tree = command("git", "rev-parse", "HEAD^{tree}")
    rustc = command("rustc", "-vV")
    if (product_source != os.environ["SOURCE_SHA"] or product_tree != os.environ["SOURCE_TREE"]
            or f"host: {host}" not in rustc.splitlines()
            or (os.name == "nt") != windows):
        raise ValueError("mismatched source/toolchain/environment")
    payload = {name: path.read_bytes() for name, path in executables.items()}
    for data in payload.values():
        verify_native_image(data, target)
    payload.update(licenses(target))
    for name, path in {
        "LICENSE": ROOT / "LICENSE",
        "MCP-SHIM.md": ROOT / "mcp-shim" / "README.md",
        "README.md": RECIPE / "README.md",
    }.items():
        payload[name] = path.read_bytes()
    provenance = {
        "release_tag": TAG,
        "shim_version": SHIM_VERSION,
        "bundled_engine_version": ENGINE_VERSION,
        "source_commit": product_source,
        "source_tree": product_tree,
        "workflow_commit": os.environ["GITHUB_SHA"],
        "workflow_ref": os.environ["GITHUB_WORKFLOW_REF"],
        "run_id": os.environ["GITHUB_RUN_ID"],
        "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
        "target": target,
        "rustc": rustc.splitlines(),
        "files": {name: {"bytes": len(data), "sha256": sha(data)}
                  for name, data in sorted(payload.items())},
    }
    provenance["cli_artifact"] = json.loads((ROOT.parent / "verified-engine" / "receipt.json").read_bytes())
    if provenance["cli_artifact"]["binary_sha256"] != provenance["files"][f"engine/fastsh{suffix}"]["sha256"]:
        raise ValueError("packaged engine is not the approved standalone CLI")
    if host != target:
        tools = {"cargo_zigbuild": command("cargo-zigbuild", "--version"),
                 "zig": command(os.environ["CARGO_ZIGBUILD_PYTHON_PATH"], "-m", "ziglang", "version")}
        if tools != ZIG_TOOLS or provenance["cli_artifact"]["cross_compiled_on"] != "x86_64-apple-darwin":
            raise ValueError("unexpected cross toolchain or engine producer")
        provenance["cross_compiled_on"] = {
            "fastsh-mcp-shim": {"host": host, "linker": "zig, without an Apple SDK", **tools},
            "engine/fastsh": {"host": provenance["cli_artifact"]["cross_compiled_on"], "linker": "Apple ld"},
        }
        provenance["executed_on_apple_silicon"] = {name: False for name in executables}
        provenance["acceptance_test"] = False
        provenance["static_checks"] = {name: check_macho.check(payload[name]) for name in executables}
        provenance["note"] = (
            "Neither program was executed on Apple Silicon. fastsh-mcp-shim was cross-compiled on Linux with zig as the "
            "linker. engine/fastsh was cross-compiled on an Intel Mac. This bundle did not go through the shim acceptance "
            "test. Only CPU type, minimum macOS version, linked libraries, ad-hoc code signature and checksums were checked."
        )
    payload["BUILD.json"] = (json.dumps(provenance, indent=2) + "\n").encode()
    out = ROOT.parent / "package-out"
    verify = ROOT.parent / "package-check"
    out.mkdir()
    verify.mkdir()
    archive = out / (stem + ext)
    restored = pack(archive, payload, executables)
    if restored != payload:
        raise ValueError("archive integrity mismatch")
    for name, data in restored.items():
        path = verify / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as f:
            f.write(data)
        if not windows and name in executables:
            path.chmod(0o755)
    line = f"{sha(archive.read_bytes())}  {archive.name}\n"
    (out / f"SHA256-{platform}.txt").write_bytes(line.encode("ascii"))
    print(f"{len(executables)} native binaries; {len(payload)} archive members; {archive.stat().st_size} bytes")
    print(line, end="")


if __name__ == "__main__":
    main(sys.argv[1])
