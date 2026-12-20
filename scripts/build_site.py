"""Assemble the GitHub Pages site: the web page plus a DuckDB extension
repository.

DuckDB's INSTALL ... FROM '<repo>' fetches
<repo>/<duckdb version>/<platform>/wacz.duckdb_extension.gz. The extension is
built on the stable C API, so one binary per platform loads in every DuckDB
release from the minimum C API version up; it is copied under each of those
version folders.

Usage: python3 scripts/build_site.py ASSETS OUT MIN_VERSION [DUCKDB_VERSION...]

ASSETS holds wacz-<platform>.duckdb_extension files (it may be empty or
missing, for a page-only deploy). DUCKDB_VERSION arguments are release tags
such as v2.0.1; those older than MIN_VERSION are skipped.
"""
import gzip
import re
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def semver(tag):
    m = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", tag)
    return tuple(map(int, m.groups())) if m else None


def main(assets, out, min_version, *versions):
    assets, out = Path(assets), Path(out)
    floor = semver(min_version)
    if floor is None:
        raise SystemExit(f"bad minimum version: {min_version}")
    keep = sorted({v for v in versions if semver(v) and semver(v) >= floor}, key=semver)

    if out.exists():
        shutil.rmtree(out)
    shutil.copytree(ROOT / "site", out)

    builds = sorted(assets.glob("wacz-*.duckdb_extension")) if assets.is_dir() else []
    if builds and not keep:
        # Publishing builds under no version folder would break INSTALL for
        # everyone, so fail instead.
        raise SystemExit(f"no DuckDB versions at or above {min_version} in {versions!r}")
    for build in builds:
        platform = build.name.removeprefix("wacz-").removesuffix(".duckdb_extension")
        data = gzip.compress(build.read_bytes(), compresslevel=9, mtime=0)
        for v in keep:
            dest = out / v / platform / "wacz.duckdb_extension.gz"
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(data)
    print(f"{len(builds)} platform(s) x {len(keep)} DuckDB version(s): {', '.join(keep) or 'none'}")


if __name__ == "__main__":
    if len(sys.argv) < 4:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
