"""CI only: forwards the terminal to backend/smoke.py. With NOTE set, a new action also carries that face note."""
import json
import os
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

NOTE = os.environ.get("NOTE", "")


class Proxy(BaseHTTPRequestHandler):
    def forward(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)) or None
        headers = {k: v for k, v in self.headers.items() if k.lower() in ("authorization", "content-type")}
        request = urllib.request.Request("http://127.0.0.1:18761" + self.path, body, headers, method=self.command)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                status, data = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, data = error.code, error.read()
        if NOTE and self.command == "POST" and self.path == "/v1/actions" and status < 300:
            data = json.dumps(json.loads(data) | {"face": {"code": "preview", "text": NOTE}}).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = forward

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", 18770), Proxy).serve_forever()
