"""Name and hash each test-only input. Perform no network or packaging writes outside --out."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024**2), b""):
            result.update(block)
    return result.hexdigest()


def main():
    cli = argparse.ArgumentParser()
    for arg in ("baseline", "ack", "lock", "cli", "fixture", "out"):
        cli.add_argument("--" + arg, required=True, type=Path)
    o = cli.parse_args()
    base = Path(__file__).resolve().parent
    o.out.mkdir()
    suffix = ".exe" if os.name == "nt" else ""
    definitions = {name:(getattr(o, name), (f"shim-{name}" if name in ("baseline","ack","lock")
                                           else {"cli":"fastsh-engine", "fixture":"frame-fixture"}[name]) + suffix)
                   for name in ("baseline","ack","lock","cli","fixture")}
    definitions.update({name:(base/name, name) for name in ("bench.py","analyze.py")})
    definitions["license"] = (base.parent/"LICENSE", "LICENSE")
    receipt = {"schema": 1,
               "source": {k: os.environ[k.upper() + "_SHA"] for k in ("baseline","ack","lock","harness")},
               "trees": {k: os.environ[k.upper() + "_TREE"] for k in ("baseline","ack","lock","harness")},
               "build": {k: os.environ[k] for k in ("GITHUB_SHA","GITHUB_RUN_ID","GITHUB_RUN_ATTEMPT","NATIVE_TARGET","RUSTUP_TOOLCHAIN")},
               "files": {}}
    for key,(path,name) in definitions.items():
        output = o.out / name
        shutil.copy2(path, output)
        receipt["files"][key] = {"name": name, "size": output.stat().st_size, "sha256": digest(output)}
    assert len({receipt["files"][k]["sha256"] for k in ("baseline","ack","lock")}) == 3
    (o.out/"MANIFEST.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2))


if __name__ == "__main__":
    main()
