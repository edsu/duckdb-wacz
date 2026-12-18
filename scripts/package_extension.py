"""Append DuckDB's extension metadata footer to a built library.

DuckDB reads the last 512 bytes of an extension file: eight 32-byte fields
(stored in reverse order) followed by a 256-byte signature. Unsigned builds
leave the signature zeroed and must be loaded with `allow_unsigned_extensions`.
The layout matches ParseExtensionMetaData in DuckDB's extension_load.cpp.

Usage: python3 scripts/package_extension.py LIB OUT PLATFORM EXT_VERSION CAPI_VERSION
"""
import os
import shutil
import sys


def field(s: str) -> bytes:
    b = s.encode("ascii")
    if len(b) > 32:
        raise SystemExit(f"metadata field too long: {s!r}")
    return b + b"\0" * (32 - len(b))


def main(lib, out, platform, ext_version, capi_version):
    # Write a new file rather than overwriting in place: macOS caches code
    # signatures per inode, and loading a library whose bytes changed under
    # the same inode gets the process killed (SIGKILL, exit 137).
    if os.path.exists(out):
        os.remove(out)
    shutil.copyfile(lib, out)
    # Fields 1..8 in file order are written last-to-first.
    fields = [
        "",              # 8 unused
        "",              # 7 unused
        "",              # 6 unused
        "C_STRUCT",      # 5 ABI type: stable C API
        ext_version,     # 4 extension version
        capi_version,    # 3 minimum C API version
        platform,        # 2 platform
        "4",             # 1 magic / metadata version
    ]
    with open(out, "ab") as fh:
        # WebAssembly custom-section header, so the footer is also valid in
        # Wasm builds; native loaders ignore it.
        fh.write(b"\x00\x93\x04\x10duckdb_signature\x80\x04")
        for f in fields:
            fh.write(field(f))
        fh.write(b"\0" * 256)


if __name__ == "__main__":
    if len(sys.argv) != 6:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
