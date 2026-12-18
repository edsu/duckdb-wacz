"""Build small WACZ fixtures for tests.

Run: uv run --python 3.12 --with warcio --with wacz python tests/corpus/make_corpus.py
"""
import io
import json
import random
import subprocess
import sys
from pathlib import Path

from warcio.statusandheaders import StatusAndHeaders
from warcio.warcwriter import WARCWriter

HERE = Path(__file__).parent
OUT = HERE.parent / "data"
OUT.mkdir(exist_ok=True)

PAGES = [
    ("https://example.com/", 200, "text/html", b"<html><body><a href='/a'>a</a></body></html>", "20240101120000"),
    ("https://example.com/a", 200, "text/html", b"<html><body>page a</body></html>", "20240101120005"),
    ("https://example.com/style.css", 200, "text/css", b"body { color: red }", "20240101120006"),
    ("https://example.com/missing", 404, "text/html", b"<html>not found</html>", "20240101120007"),
    ("https://example.com/old", 301, "text/html", b"", "20240101120008"),
    ("https://other.org/?q=1", 200, "application/json", b'{"q": 1}', "20240101120010"),
    # Large and incompressible, so the WARC is bigger than the ZIP tail read
    # and remote tests can tell whether WARC bytes were fetched.
    ("https://example.com/big.bin", 200, "application/octet-stream", random.Random(42).randbytes(300_000), "20240101120011"),
]


def warc_date(ts):
    return f"{ts[0:4]}-{ts[4:6]}-{ts[6:8]}T{ts[8:10]}:{ts[10:12]}:{ts[12:14]}Z"


def write_warc(path):
    with open(path, "wb") as fh:
        w = WARCWriter(fh, gzip=True)
        for url, status, mime, body, ts in PAGES:
            reason = {200: "OK", 404: "Not Found", 301: "Moved Permanently"}[status]
            headers = [("Content-Type", mime), ("Content-Length", str(len(body)))]
            if status == 301:
                headers.append(("Location", "https://example.com/a"))
            http = StatusAndHeaders(f"{status} {reason}", headers, protocol="HTTP/1.1")
            rec = w.create_warc_record(
                url, "response", payload=io.BytesIO(body), http_headers=http,
                warc_headers_dict={"WARC-Date": warc_date(ts)},
            )
            w.write_record(rec)
        # a revisit of the home page
        url, _, mime, body, _ = PAGES[0]
        http = StatusAndHeaders("200 OK", [("Content-Type", mime)], protocol="HTTP/1.1")
        rec = w.create_revisit_record(
            url, digest=None or "sha1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            refers_to_uri=url, refers_to_date=warc_date(PAGES[0][4]), http_headers=http,
        )
        rec.rec_headers.replace_header("WARC-Date", warc_date("20240102120000"))
        w.write_record(rec)


def write_pages(path):
    with open(path, "w") as fh:
        fh.write(json.dumps({"format": "json-pages-1.0", "id": "pages", "title": "All Pages"}) + "\n")
        fh.write(json.dumps({"id": "p1", "url": "https://example.com/", "ts": "2024-01-01T12:00:00Z", "title": "Example", "text": "a"}) + "\n")
        fh.write(json.dumps({"id": "p2", "url": "https://example.com/a", "ts": "2024-01-01T12:00:05Z", "title": "Page A"}) + "\n")
        fh.write(json.dumps({"id": "p3", "url": "https://example.com/never-captured", "ts": "2024-01-01T12:00:09Z"}) + "\n")


def write_handmade(path, warc, reference_wacz):
    """A WACZ built without py-wacz, covering cases it doesn't produce:

    - a plain (uncompressed) `indexes/index.cdxj`
    - a page that was never captured, plus an extra page list
    - ZIP64 extra fields in local headers but not in the central directory,
      so local and central extra-field lengths differ
    - a ZIP comment, so the end-of-central-directory scan has to look past it
    - a Browsertrix-style JSON-lines log, plus one plain-text line
    """
    import gzip
    import zipfile

    with zipfile.ZipFile(reference_wacz) as z:
        cdxj = gzip.decompress(z.read("indexes/index.cdx.gz"))

    pages = [
        {"format": "json-pages-1.0", "id": "pages", "title": "All Pages"},
        {"id": "p1", "url": "https://example.com/", "ts": "2024-01-01T12:00:00Z", "title": "Example", "seed": True, "depth": 0, "status": 200},
        {"id": "p2", "url": "https://example.com/a", "ts": "2024-01-01T12:00:05.250Z", "title": "Page A", "seed": False, "depth": 1},
        {"id": "p3", "url": "https://example.com/never-captured", "ts": "2024-01-01T12:00:09Z", "depth": 1},
    ]
    extra = [
        {"format": "json-pages-1.0", "id": "extra-pages", "title": "Extra Pages"},
        {"id": "x1", "url": "https://other.org/?q=1", "ts": "2024-01-01T12:00:10Z", "depth": 2},
    ]
    log = [
        {"timestamp": "2024-01-01T12:00:00.000Z", "logLevel": "info", "context": "general", "message": "Crawl starting", "details": {}},
        {"timestamp": "2024-01-01T12:00:01.500Z", "logLevel": "info", "context": "worker", "message": "Worker starting", "details": {"workerid": 0}},
        {"timestamp": "2024-01-01T12:00:09.000Z", "logLevel": "warn", "context": "pageStatus", "message": "Page Load Timeout", "details": {"page": "https://example.com/never-captured", "workerid": 0, "seconds": 90}},
        {"timestamp": "2024-01-01T12:00:10.000Z", "logLevel": "error", "context": "behaviorScript", "message": "Behavior error", "details": {"url": "https://example.com/a", "type": "autoscroll"}},
    ]
    jsonl = lambda rows: ("\n".join(json.dumps(r) for r in rows) + "\n").encode()

    members = [
        ("archive/example.warc.gz", warc.read_bytes(), zipfile.ZIP_STORED),
        ("indexes/index.cdxj", cdxj, zipfile.ZIP_STORED),
        ("pages/pages.jsonl", jsonl(pages), zipfile.ZIP_DEFLATED),
        ("pages/extraPages.jsonl", jsonl(extra), zipfile.ZIP_DEFLATED),
        ("logs/crawl-20240101120000.log", jsonl(log) + b"plain text line from another tool\n", zipfile.ZIP_STORED),
    ]
    resources = [
        {"name": n.split("/")[-1], "path": n, "hash": "sha256:" + __import__("hashlib").sha256(b).hexdigest(), "bytes": len(b)}
        for n, b, _ in members
    ]
    dp = {"profile": "data-package", "resources": resources, "title": "Handmade", "wacz_version": "1.1.1", "software": "make_corpus.py"}
    members.append(("datapackage.json", json.dumps(dp, indent=2).encode(), zipfile.ZIP_DEFLATED))

    with zipfile.ZipFile(path, "w") as z:
        z.comment = b"handmade fixture for duckdb-wacz"
        for name, data, method in members:
            info = zipfile.ZipInfo(name, date_time=(2024, 1, 1, 0, 0, 0))
            info.compress_type = method
            with z.open(info, "w", force_zip64=True) as fh:
                fh.write(data)


def write_noindex(path, pages):
    """A ZIP with a manifest and pages but no CDXJ index."""
    import zipfile

    with zipfile.ZipFile(path, "w") as z:
        z.writestr("datapackage.json", json.dumps({"profile": "data-package", "resources": []}))
        z.write(pages, "pages/pages.jsonl")


def main():
    warc = OUT / "example.warc.gz"
    pages = OUT / "pages.jsonl"
    write_warc(warc)
    write_pages(pages)
    wacz = OUT / "example.wacz"
    subprocess.run(
        ["wacz", "create", "-o", str(wacz), "-p", str(pages), "--title", "Example", str(warc)],
        check=True,
    )
    write_handmade(OUT / "handmade.wacz", warc, wacz)
    write_noindex(OUT / "noindex.wacz", pages)
    print(wacz, OUT / "handmade.wacz")


if __name__ == "__main__":
    sys.exit(main())
