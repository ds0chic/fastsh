"""Prepare a private-test-runner copy; do not modify product sources or tested binaries."""
import hashlib
import inspect
from pathlib import Path
import sys


def windows_child_working_set(host, expected):
    # Current WorkingSetSize (bytes) for the actual live Popen child, not peak or a descendant.
    import ctypes as c
    from pathlib import Path

    p = host.proc
    if p.poll() is not None or expected.name.casefold() != "fastsh-mcp-shim.exe" or not Path(p.args[0]).samefile(expected):
        raise RuntimeError("RSS sampler requires this harness's live packaged shim")
    H, U32, B32, SZ = c.c_void_p, c.c_uint32, c.c_int32, c.c_size_t

    class Counters(c.Structure):
        _fields_ = [("cb", U32), ("PageFaultCount", U32)] + [
            (name, SZ) for name in ("PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
                                    "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage",
                                    "QuotaNonPagedPoolUsage", "PagefileUsage", "PeakPagefileUsage")]

    if c.sizeof(H) != 8 or c.sizeof(Counters) != 72 or Counters.WorkingSetSize.offset != 16:
        raise RuntimeError("unexpected 64-bit PROCESS_MEMORY_COUNTERS layout")
    k = c.WinDLL("kernel32.dll", use_last_error=True)

    def bind(name, ret, *args):
        fn = getattr(k, name)
        fn.restype, fn.argtypes = ret, list(args)
        return fn

    current = bind("GetCurrentProcess", H)()
    dup = bind("DuplicateHandle", B32, H, H, H, c.POINTER(H), U32, B32, U32)
    close = bind("CloseHandle", B32, H)
    getid = bind("GetProcessId", U32, H)
    image = bind("QueryFullProcessImageNameW", B32, H, U32, c.POINTER(c.c_wchar), c.POINTER(U32))
    memory = bind("K32GetProcessMemoryInfo", B32, H, c.POINTER(Counters), U32)
    h = H()
    # Do not enumerate/open by PID or close the handle owned by Popen. Our sole duplicate is
    # non-inheritable and has only PROCESS_QUERY_LIMITED_INFORMATION on the existing child.
    if not dup(current, H(int(p._handle)), current, c.byref(h), 0x1000, 0, 0):
        raise c.WinError(c.get_last_error())
    try:
        pid = getid(h)
        if not pid:
            raise c.WinError(c.get_last_error())
        buf = c.create_unicode_buffer(32768)
        cap = U32(len(buf))
        if not image(h, 0, buf, c.byref(cap)):
            raise c.WinError(c.get_last_error())
        if pid != p.pid or not Path(buf.value).samefile(expected):
            raise RuntimeError("child PID or image differs from the packaged shim")
        counts = Counters()
        counts.cb = c.sizeof(counts)
        if not memory(h, c.byref(counts), counts.cb):
            raise c.WinError(c.get_last_error())
        value = int(counts.WorkingSetSize)
        if value <= 0 or p.poll() is not None:
            raise RuntimeError("missing working set from live packaged shim")
    finally:
        if not close(h):
            raise c.WinError(c.get_last_error())
    print(f"WIN32_CHILD_WORKING_SET pid={pid} image=fastsh-mcp-shim.exe bytes={value}", flush=True)
    return value


def prepare(source):
    # read_text normalizes checkout CRLF to the pinned project's LF before identity verification.
    if hashlib.sha256(source.encode("utf8")).hexdigest() != "4bd623f3dc226a85b3eb471a01d1c446afc5fbac87ce4895d90a04dbafc56227":
        raise ValueError("wrong source acceptance script")
    if source.count("1.5.7") != 3:
        raise ValueError("unexpected native release proof markers")
    source = source.replace("1.5.7", "1.5.9")
    needle = '''        result = subprocess.check_output(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                                          f"(Get-Process -Id {pid}).WorkingSet64"], timeout=20)
        return int(result.strip())'''
    marker = "def rss_bytes(host):\n"
    if source.count(needle) != 1 or source.count(marker) != 1:
        raise ValueError("unexpected source sampler")
    return source.replace(needle, "        return windows_child_working_set(host, SHIM)").replace(
        marker, inspect.getsource(windows_child_working_set) + "\n\n" + marker)


if __name__ == "__main__":
    # Refuse to overwrite any prior file; this is a fresh runner-temp copy, not the source.
    source, destination = map(Path, sys.argv[1:])
    updated = prepare(source.read_text(encoding="utf8"))
    compile(updated, str(destination), "exec")
    with destination.open("x", encoding="utf8", newline="\n") as output:
        output.write(updated)
    print("Native QA acceptance copy SHA256", hashlib.sha256(updated.encode("utf8")).hexdigest())
