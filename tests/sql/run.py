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

    require fd-limit N        run duckdb with at most N open files

    links
    ----
    target<TAB>name<TAB>count  symlink ${DATA}/target as ${TMP}/name; with a
                              count, make that many, with {i} in the name

Blocks are separated by blank lines. `statement ok` blocks run as setup for
every later block in the same file. ${DATA} is the fixture directory.

Usage: python3 tests/sql/run.py path/to/wacz.duckdb_extension [test files...]
"""
import os
import resource
import shutil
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
        # Generous, for slow CI runners; fail fast if the server dies.
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"range server exited with status {self.proc.returncode}")
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.5).close()
                return
            except OSError:
                time.sleep(0.1)
        self.proc.kill()
        raise RuntimeError("range server did not start within 30 seconds")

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


def limit_fds(n):
    def f():
        _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        resource.setrlimit(resource.RLIMIT_NOFILE, (n, hard))
    return f


def make_links(tmp, lines):
    for line in lines:
        target, name, *count = line.split("\t")
        names = [name.replace("{i}", str(i)) for i in range(int(count[0]))] if count else [name]
        for n in names:
            dest = Path(tmp) / n
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.symlink_to(DATA / target)


def run_sql(ext, setup, sql, needs_http, fd_limit=None):
    preamble = (["LOAD httpfs;"] if needs_http else []) + [f"LOAD '{ext}';"]
    script = "\n".join(preamble + setup + [sql]) + "\n"
    p = subprocess.run(
        [DUCKDB, "-no-agent", "-unsigned", "-batch", "-list", "-noheader", "-separator", "\t", "-nullvalue", "NULL"],
        input=script, capture_output=True, text=True,
        preexec_fn=limit_fds(fd_limit) if fd_limit else None,
    )
    return p.returncode, p.stdout, p.stderr


def run_file(ext, path):
    text = path.read_text()
    server = None
    tmp = tempfile.mkdtemp()
    fd_limit = None
    subs = {"${DATA}": str(DATA), "${TMP}": tmp}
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
            if head.startswith("require fd-limit "):
                fd_limit = int(head.split()[-1])
                continue
            if head == "links":
                make_links(tmp, expected)
                continue
            if head == "reset http-log":
                server.log.write_text("")
                continue

            sql = sub(sql)
            code, out, err = run_sql(ext, setup, sql, server is not None, fd_limit)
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
        shutil.rmtree(tmp, ignore_errors=True)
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
