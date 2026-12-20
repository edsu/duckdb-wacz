"""A static file server with HTTP Range support and a request log.

Used by the SQL tests to exercise remote reads. Every request is appended to
the log file as a JSON line with the method, path, range, and bytes sent, so
tests can assert how much a query fetched.

Usage: python3 tests/range_server.py ROOT PORT LOGFILE [--no-ranges] [--delay-ms=N]

--delay-ms adds N milliseconds to every request, to stand in for network
latency when timing remote queries.
"""
import json
import os
import re
import socketserver
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT, PORT, LOG = os.path.abspath(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
NO_RANGES = "--no-ranges" in sys.argv
DELAY = next((int(a.split("=", 1)[1]) for a in sys.argv if a.startswith("--delay-ms=")), 0) / 1000


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def record(self, rng, sent):
        with open(LOG, "a") as fh:
            fh.write(json.dumps({"method": self.command, "path": self.path, "range": rng, "bytes": sent}) + "\n")

    def resolve(self):
        path = os.path.normpath(os.path.join(ROOT, self.path.split("?")[0].lstrip("/")))
        if not path.startswith(os.path.abspath(ROOT)) or not os.path.isfile(path):
            return None
        return path

    def do_HEAD(self):
        self.serve(head=True)

    def do_GET(self):
        self.serve(head=False)

    def serve(self, head):
        if DELAY:
            time.sleep(DELAY)
        path = self.resolve()
        if path is None:
            self.send_response(404)
            self.end_headers()
            self.record(None, 0)
            return
        size = os.path.getsize(path)
        rng = self.headers.get("Range")
        m = re.fullmatch(r"bytes=(\d*)-(\d*)", rng or "")
        if m and not NO_RANGES:
            a, b = m.groups()
            if a == "":
                start, end = max(0, size - int(b)), size - 1
            else:
                start, end = int(a), min(int(b) if b else size - 1, size - 1)
            if start > end or start >= size:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.end_headers()
                self.record(rng, 0)
                return
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        else:
            start, end = 0, size - 1
            self.send_response(200)
        length = end - start + 1
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "none" if NO_RANGES else "bytes")
        self.send_header("Content-Type", "application/octet-stream")
        self.end_headers()
        sent = 0
        if not head:
            with open(path, "rb") as fh:
                fh.seek(start)
                data = fh.read(length)
                self.wfile.write(data)
                sent = len(data)
        self.record(rng, sent)


class Server(ThreadingHTTPServer):
    def server_bind(self):
        # HTTPServer.server_bind looks up the host's name with
        # socket.getfqdn, before the socket listens. On GitHub's macOS
        # runners that reverse lookup of 127.0.0.1 can hang for more than 30
        # seconds, refusing connections all the while. The name is unused.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


Server(("127.0.0.1", PORT), Handler).serve_forever()
