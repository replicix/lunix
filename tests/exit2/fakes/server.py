#!/usr/bin/env python3
"""A tiny HTTP/1.1 server for the gate self-test: GET (body), HEAD, PUT/POST (echo length), DELETE (204); keep-alive."""
import http.server
import sys


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def body(self, code, data=b""):
        self.send_response(code)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.body(200, b"hello " + self.path.encode())

    def do_HEAD(self):
        self.send_response(200)
        self.send_header("Content-Length", "11")
        self.end_headers()

    def do_PUT(self):
        n = int(self.headers.get("Content-Length", "0"))
        got = self.rfile.read(n)
        self.body(200, str(len(got)).encode())

    do_POST = do_PUT

    def do_DELETE(self):
        self.send_response(204)
        self.end_headers()


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
