"""Run the SQL tests against a built extension using the duckdb CLI.

A small subset of sqllogictest syntax:

    # comment
    require http              start the range server; ${HTTP} is its base URL
    require http-no-ranges    same, but the server ignores Range headers

    statement ok
    SQL

    statement error
    SQL
    ----
    substring expected in the error

    query
    SQL
    ----
    expected rows, tab-separated, NULL for nulls

    reset http-log            clear the request log; ${HTTP_LOG} is its path

Blocks are separated by blank lines. `statement ok` blocks run as setup for
every later block in the same file. ${DATA} is the fixture directory.

Usage: python3 tests/sql/run.py path/to/wacz.duckdb_extension [test files...]
"""
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = HERE.parent / "data"
DUCKDB = os.environ.get("DUCKDB", "duckdb")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    def __init__(self, no_ranges):
        self.port = free_port()
        self.log = Path(tempfile.mkstemp(suffix=".jsonl")[1])
        args = [sys.executable, str(HERE.parent / "range_server.py"), str(DATA), str(self.port), str(self.log)]
        if no_ranges:
            args.append("--no-ranges")
        self.proc = subprocess.Popen(args)
        for _ in range(50):
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.1).close()
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("range server did not start")

    def stop(self):
        self.proc.terminate()
        self.proc.wait()
        self.log.unlink(missing_ok=True)


def parse(text):
    blocks = []
    for chunk in text.strip().split("\n\n"):
        lines = [l for l in chunk.splitlines() if not l.startswith("#")]
        if not lines:
            continue
        head, rest = lines[0].strip(), lines[1:]
        if "----" in rest:
            i = rest.index("----")
            sql, expected = "\n".join(rest[:i]), rest[i + 1 :]
        else:
            sql, expected = "\n".join(rest), []
        blocks.append((head, sql, expected))
    return blocks


def run_sql(ext, setup, sql, needs_http):
    preamble = (["LOAD httpfs;"] if needs_http else []) + [f"LOAD '{ext}';"]
    script = "\n".join(preamble + setup + [sql]) + "\n"
    p = subprocess.run(
        [DUCKDB, "-no-agent", "-unsigned", "-batch", "-list", "-noheader", "-separator", "\t", "-nullvalue", "NULL"],
        input=script, capture_output=True, text=True,
    )
    return p.returncode, p.stdout, p.stderr


def run_file(ext, path):
    text = path.read_text()
    server = None
    subs = {"${DATA}": str(DATA)}
    setup, failures = [], 0
    try:
        for head, sql, expected in parse(text):
            def sub(s):
                for k, v in subs.items():
                    s = s.replace(k, v)
                return s

            if head.startswith("require http"):
                server = Server(no_ranges=head == "require http-no-ranges")
                subs["${HTTP}"] = f"http://127.0.0.1:{server.port}"
                subs["${HTTP_LOG}"] = str(server.log)
                continue
            if head == "reset http-log":
                server.log.write_text("")
                continue

            sql = sub(sql)
            code, out, err = run_sql(ext, setup, sql, server is not None)
            where = f"{path.name}: {sql.splitlines()[0][:70]}"
            if head == "statement ok":
                if code != 0 or err.strip():
                    print(f"FAIL {where}\n  {err.strip()}")
                    failures += 1
                setup.append(sql)
            elif head == "statement error":
                want = sub("\n".join(expected)).strip()
                if code == 0 and not err.strip():
                    print(f"FAIL {where}\n  expected an error containing {want!r}, got success")
                    failures += 1
                elif want not in err:
                    print(f"FAIL {where}\n  expected error containing {want!r}\n  got: {err.strip()}")
                    failures += 1
            elif head == "query":
                want = [sub(l) for l in expected]
                got = out.rstrip("\n").split("\n") if out.strip() else []
                if code != 0 or err.strip():
                    print(f"FAIL {where}\n  {err.strip()}")
                    failures += 1
                elif got != want:
                    print(f"FAIL {where}")
                    print("  expected:\n    " + "\n    ".join(want))
                    print("  got:\n    " + "\n    ".join(got))
                    failures += 1
            else:
                print(f"FAIL {path.name}: unknown block {head!r}")
                failures += 1
    finally:
        if server:
            server.stop()
    return failures


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    ext = str(Path(sys.argv[1]).resolve())
    files = [Path(f) for f in sys.argv[2:]] or sorted(HERE.glob("*.test"))
    total = 0
    for f in files:
        n = run_file(ext, f)
        print(f"{'ok  ' if n == 0 else 'FAIL'} {f.name}" + (f" ({n} failures)" if n else ""))
        total += n
    sys.exit(1 if total else 0)


if __name__ == "__main__":
    main()
