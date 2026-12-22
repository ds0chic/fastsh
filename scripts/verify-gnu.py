"""Compare the built-in sed, awk and grep of fastsh with GNU sed, gawk and GNU grep.

Usage: python3 scripts/verify-gnu.py [target/release/fastsh]

Every case of gnu_cases.py must give the same output, exit code and file as the
GNU tool, unless the table says otherwise. fastsh takes other code paths for a
file, for a pipe and between two pipes, so it runs a case in all three forms.
Linux only: macOS and Windows runners have no GNU tools to compare with.
"""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from gnu_cases import AWK, GREP, INVALID, SED, Differs, Unsupported

GNU = {"sed": "GNU sed", "gawk": "GNU Awk", "grep": "GNU grep"}


def run(argv, tmp, data, path):
    """Run in a new directory. Return (exit code, stdout, stderr, data.txt afterwards)."""
    cwd = Path(tempfile.mkdtemp(dir=tmp))
    file = cwd / "data.txt"
    file.write_bytes(data)
    env = {"PATH": path, "HOME": str(cwd), "LC_ALL": "C.UTF-8", "TZ": "UTC",
           "FASTSH_NO_METRICS": "1", "GNU_CASE": "from env"}
    p = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    return p.returncode, p.stdout, p.stderr, file.read_bytes()


def judge(gnu, ours, expected, last):
    """Return what is wrong with `ours`, or None. If the tool is not the last one
    in the pipeline, the exit code is that of `cat`."""
    # Not an error: `grep` without a match, or `awk 'BEGIN{exit 3}'`.
    gnu_failed = gnu[0] != 0 and gnu[2] != b""
    if gnu_failed and expected is None:
        return "GNU rejects this, mark the case INVALID"
    if expected is INVALID and not gnu_failed:
        return "marked INVALID, but GNU accepts this"
    rejected = ours[0] == (2 if last else 0) and ours[2] != b"" and ours[3] == gnu[3]
    if expected is INVALID:
        return None if rejected else "GNU rejects this, so fastsh must exit 2 with a message"
    if isinstance(expected, Unsupported):
        return None if rejected and not ours[1] else "marked Unsupported, but fastsh does not exit 2 with a message"
    status = ours[0] == gnu[0] if last else (ours[2] != b"") == gnu_failed
    same = status and ours[1] == gnu[1] and ours[3] == gnu[3]
    if isinstance(expected, Differs):
        if same:
            return "the known difference is gone, delete it from the table"
        known = ours[1] == expected.output.encode() and ours[2] == b"" and ours[0] in (0, 1)
        return None if known else "differs from GNU, and not as the table says"
    return None if same else "differs from GNU"


def check(case, fastsh, tmp):
    """Return (problem, command, GNU result, fastsh result) for each wrong form."""
    command, text, expected = (*case, None)[:3]
    if "data.txt" in command:
        forms = [(command, command)]
    else:
        file, stdin = f"{command} data.txt", f"{command} < data.txt"
        forms = [(file, file), (stdin, f"cat data.txt | {command}"), (stdin, f"cat data.txt | {command} | cat")]
    references = {r: run(["/bin/bash", "-c", r], tmp, text.encode(), f"{tmp}/tools:/usr/bin:/bin")
                  for r, _ in forms}
    wrong = []
    for reference, ours in forms:
        gnu = references[reference]
        # An empty PATH, or fastsh would run the real tool for an option it does not know.
        result = run([fastsh, "run", "-q", "--no-stdin", ours], tmp, text.encode(), f"{tmp}/empty")
        problem = judge(gnu, result, expected, not ours.endswith("| cat"))
        if problem:
            wrong.append((problem, ours, gnu, result))
    return wrong


def main(fastsh):
    started = time.monotonic()
    cases = SED + AWK + GREP
    with tempfile.TemporaryDirectory(prefix="fastsh-gnu-") as tmp:
        os.mkdir(f"{tmp}/tools")
        for tool, name in GNU.items():
            path = shutil.which(tool, path="/usr/bin:/bin")
            version = path and subprocess.run([path, "--version"], capture_output=True, text=True).stdout
            if not version or name not in version.splitlines()[0]:
                sys.exit(f"{name} is required, found: {version or 'nothing'}")
            print(version.splitlines()[0])
        os.symlink(shutil.which("gawk", path="/usr/bin:/bin"), f"{tmp}/tools/awk")
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            results = list(pool.map(lambda case: check(case, fastsh, tmp), cases))
    failures = 0
    for case, wrong in zip(cases, results):
        for i, (problem, command, gnu, ours) in enumerate(wrong):
            if i and wrong[i - 1][2:] == (gnu, ours):
                print(f"  same for {command}")
                continue
            print(f"\nFAIL: {problem}\n  command  {command}\n  data.txt {case[1].encode()}")
            for name, (code, out, err, after) in (("GNU", gnu), ("fastsh", ours)):
                changed = f", data.txt {after}" if after != case[1].encode() else ""
                print(f"  {name:8} exit {code}, stdout {out}, stderr {err[:200]}{changed}")
        failures += bool(wrong)
    known = [case[2] for case in cases if len(case) > 2 and case[2] is not INVALID]
    unsupported = sum(isinstance(k, Unsupported) for k in known)
    bugs = sum(k.reason.startswith("BUG") for k in known)
    print(f"\n{len(SED)} sed, {len(AWK)} awk and {len(GREP)} grep cases in {time.monotonic() - started:.1f} s: "
          f"{failures} failed, known are {unsupported} unsupported, {bugs} bugs and "
          f"{len(known) - unsupported - bugs} accepted differences")
    return failures > 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1] if len(sys.argv) > 1 else "target/release/fastsh").resolve(strict=True)))
