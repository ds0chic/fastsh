"""Check an arm64 macOS executable without a Mac: header, minimum OS, libraries and ad-hoc signature.

Linux has no lipo, otool or codesign. This reads the file and nothing else. It recomputes every page hash, as macOS does
when it loads the pages, but it does not execute the file and it does not ask macOS for its opinion.
"""
import hashlib
from pathlib import Path
import struct
import sys

# The first macOS on Apple Silicon. A higher value would lock out Macs that the release supports.
MAX_MINOS = (11, 0, 0)
LIBRARY_DIRS = ("/usr/lib/", "/System/Library/Frameworks/")
LC_REQ_DYLD = 0x80000000
SEGMENT_64, CODE_SIGNATURE, BUILD_VERSION, LOAD_DYLIB, MAIN = 0x19, 0x1d, 0x32, 0xc, 0x28 | LC_REQ_DYLD
LOAD_DYLINKER = 0xe
# Weak, re-exported, lazy and upward libraries are not expected here; neither are search paths or dyld variables.
FORBIDDEN = {0x18 | LC_REQ_DYLD: "weak library", 0x1f | LC_REQ_DYLD: "re-exported library", 0x20: "lazy library",
             0x23 | LC_REQ_DYLD: "upward library", 0x1c | LC_REQ_DYLD: "library search path", 0x27: "dyld variable",
             0x24: "old minimum version", 0x25: "iOS version", 0x2f: "tvOS version", 0x30: "watchOS version",
             0x21: "encrypted segment", 0x2c: "encrypted segment"}
SUPERBLOB, DIRECTORY, CMS = 0xfade0cc0, 0xfade0c02, 0xfade0b01
ADHOC_FLAGS = (0x2, 0x20002)  # ad hoc, and ad hoc by a linker


def need(ok, message):
    if not ok:
        raise ValueError(message)


def text(data, start, end):
    stop = data.find(b"\0", start, end)
    need(start < stop, "unterminated or empty string")
    return data[start:stop].decode("ascii")


def commands(data):
    need(len(data) > 32 and data[:4] == b"\xcf\xfa\xed\xfe", "not a thin little-endian 64-bit Mach-O file")
    _, cpu, subtype, kind, count, size, flags, _ = struct.unpack_from("<8I", data)
    need(cpu == 0x0100000c and subtype == 0, "CPU type is not plain arm64")
    need(kind == 2 and flags & 0x200000, "not a position-independent executable")
    need(32 + size <= len(data), "load commands leave the file")
    at, end, found = 32, 32 + size, []
    for _ in range(count):
        need(at + 8 <= end, "load commands are cut short")
        command, length = struct.unpack_from("<2I", data, at)
        need(length >= 8 and length % 8 == 0 and at + length <= end, "bad load command size")
        found.append((command, at, length))
        at += length
    need(at == end, "load command sizes do not add up")
    return found


def signature(data, start, size, text_segment):
    """The one code directory must be ad hoc and its hashes must match all bytes in front of the signature."""
    def blob(at, limit):
        need(at + 8 <= limit, "signature blob is cut short")
        magic, length = struct.unpack_from(">2I", data, at)
        need(length >= 8 and at + length <= limit, "signature blob leaves its area")
        return magic, length

    magic, total = blob(start, start + size)
    need(magic == SUPERBLOB and total >= 12, "no embedded signature")
    need(not any(data[start + total:start + size]), "unexpected bytes behind the signature")
    count, = struct.unpack_from(">I", data, start + 8)
    need(0 < count < 16 and 12 + 8 * count <= total, "bad signature index")
    blobs = {}
    for i in range(count):
        slot, offset = struct.unpack_from(">2I", data, start + 12 + 8 * i)
        need(slot not in blobs and offset >= 12 + 8 * count, "bad signature index entry")
        blobs[slot] = (start + offset, *blob(start + offset, start + total))
    at, magic, length = blobs.pop(0, (0, 0, 0))
    need(magic == DIRECTORY and length >= 88, "no code directory")
    if 0x10000 in blobs:
        _, magic, cms = blobs.pop(0x10000)
        need(magic == CMS and cms == 8, "signed with a certificate, not ad hoc")
    first = min([at] + [where for where, _, _ in blobs.values()])
    need(not any(data[start + 12 + 8 * count:first]), "unexpected bytes in the signature")
    (version, flags, hashes, name, special, pages, limit, hash_size, hash_type, platform, page_bits, spare, scatter,
     team, spare3, limit64, exec_base, exec_limit, exec_flags) = struct.unpack_from(">7I4B4I4Q", data, at + 8)
    need(version in (0x20400, 0x20500, 0x20600), "unknown code directory version")
    need(flags in ADHOC_FLAGS, f"signature is not ad hoc, flags {flags:#x}")
    need(hash_type == 2 and hash_size == 32, "page hashes are not SHA-256")
    need(not any((platform, spare, scatter, team, spare3, limit64)), "unexpected code directory fields")
    need(limit == start, "code limit is not the start of the signature")
    need(page_bits in (12, 14), "unexpected page size")
    page = 1 << page_bits
    need(pages == -(-limit // page), "page count does not match the code limit")
    need(hashes >= 88 + 32 * special and hashes + 32 * pages <= length, "hash table leaves the code directory")
    need(88 <= name and text(data, at + name, at + hashes - 32 * special).isprintable(), "bad identifier")
    need((exec_base, exec_limit) == text_segment and exec_flags == 1, "signature describes another main program")
    for i in range(pages):
        entry = at + hashes + 32 * i
        actual = hashlib.sha256(data[i * page:min((i + 1) * page, limit)]).digest()
        need(data[entry:entry + 32] == actual, f"page {i} does not match its hash")
    for slot in range(1, special + 1):
        expected = data[at + hashes - 32 * slot:at + hashes - 32 * (slot - 1)]
        where = blobs.pop(slot, None)
        actual = hashlib.sha256(data[where[0]:where[0] + where[2]]).digest() if where else bytes(32)
        need(expected == actual, f"special slot {slot} does not match its hash")
    need(not blobs, "signature holds a blob that nothing covers")
    return pages, page, flags


def check(data):
    segments, single, libraries = {}, {}, []
    for command, at, length in commands(data):
        need(command not in FORBIDDEN, f"unexpected load command: {FORBIDDEN.get(command)}")
        if command == SEGMENT_64:
            need(length >= 72, "short segment command")
            name = data[at + 8:at + 24].rstrip(b"\0").decode("ascii")
            offset, size = struct.unpack_from("<2Q", data, at + 40)
            need(name not in segments and offset + size <= len(data), "bad segment")
            segments[name] = (offset, size)
        elif command == LOAD_DYLIB:
            need(length >= 24, "short library command")
            offset, = struct.unpack_from("<I", data, at + 8)
            need(24 <= offset < length, "bad library name")
            libraries.append(text(data, at + offset, at + length))
        elif command in (CODE_SIGNATURE, BUILD_VERSION, MAIN, LOAD_DYLINKER):
            need(command not in single and length >= 12, "repeated or short load command")
            single[command] = (at, length)
    need(set(single) == {CODE_SIGNATURE, BUILD_VERSION, MAIN, LOAD_DYLINKER},
         "missing signature, build version, entry point or dynamic linker")
    at, length = single[LOAD_DYLINKER]
    need(text(data, at + 12, at + length) == "/usr/lib/dyld", "unexpected dynamic linker")

    need("/usr/lib/libSystem.B.dylib" in libraries and len(set(libraries)) == len(libraries), "unexpected library list")
    for name in libraries:
        need(name.startswith(LIBRARY_DIRS) and ".." not in name, f"not a system library: {name}")

    at, length = single[BUILD_VERSION]
    need(length >= 24, "short build version command")
    platform, packed = struct.unpack_from("<2I", data, at + 8)
    minos = (packed >> 16, packed >> 8 & 0xff, packed & 0xff)
    need(platform == 1 and (10, 0, 0) <= minos <= MAX_MINOS, f"platform {platform}, minimum OS {minos}")

    at, length = single[CODE_SIGNATURE]
    need(length == 16, "bad signature command size")
    start, size = struct.unpack_from("<2I", data, at + 8)
    need(start % 16 == 0 and start + size == len(data), "signature is not the end of the file")
    need("__TEXT" in segments and "__LINKEDIT" in segments, "missing segment")
    offset, length = segments["__LINKEDIT"]
    need(offset <= start and offset + length == len(data), "signature is outside __LINKEDIT")
    need(segments["__TEXT"][0] == 0, "__TEXT does not start the file")
    pages, page, flags = signature(data, start, size, segments["__TEXT"])
    return (f"arm64 executable, macOS {'.'.join(map(str, minos))} or later, ad-hoc signature (flags {flags:#x}) with "
            f"{pages} matching hashes of {page}-byte pages over {start} bytes; libraries: {', '.join(libraries)}")


if __name__ == "__main__":
    need(len(sys.argv) > 1, "usage: check_macho.py FILE...")
    for argument in sys.argv[1:]:
        print(f"{argument}: {check(Path(argument).read_bytes())}")
