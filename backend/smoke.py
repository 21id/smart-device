"""Local acceptance fixture for the room terminal (test-only; never deploy).

Run from backend/:   python smoke.py [--auto-approve SECONDS]

Starts, on loopback only, with a throwaway temp dir (SMART_DB/SMART_SETTINGS) and no outbound network:
  * the real FastAPI app (main.app) on http://127.0.0.1:18761
  * a fake 21ID OAuth issuer on http://127.0.0.1:18762 (device flow + userinfo) so QR actions can be approved
    without any upstream. Open the action's `qr` URL (curl it) to approve as alice, add &user=bob for bob,
    or use /deny?code=... ; --auto-approve N approves every action as alice after N seconds.
The card path stays disabled (no hardware tokens), so card routes answer 409/403.

Synthetic test-only secrets (printed again at startup):
  device 1 (kzn, rooms 1+2)  token smoke-device-1-token
  device 2 (msk, room 3)     token smoke-device-2-token
  device 3 (kzn, room 1)     token smoke-device-3-token
  admin    Basic admin:smoke-admin-token-0000   at /admin
Seed (relative to start time): room 1 has 1 current + 5 upcoming events (overflow), room 2 one upcoming event,
room 3 one current + one upcoming. alice (sub a11ce0000000000000000001) owns the room 1 current and room 2 events.

Firmware check:  SMART_API_URL=http://localhost:18761 SMART_DEVICE_TOKEN=smoke-device-1-token \\
                 cargo run --manifest-path ../firmware/Cargo.toml -- --shot /tmp/shot.png
"""
import hashlib
import json
import os
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

API_PORT, ISSUER_PORT = 18761, 18762
TOKENS = {1: "smoke-device-1-token", 2: "smoke-device-2-token", 3: "smoke-device-3-token"}
ADMIN = "smoke-admin-token-0000"
USERS = {
    "alice": ("a11ce0000000000000000001", "Alice", "Tester"),
    "bob": ("b0b000000000000000000002", "Bob", "Tester"),
}


def sha(t):
    return hashlib.sha256(t.encode()).hexdigest()


def configure(tmp):
    os.environ["SMART_DB"] = os.path.join(tmp, "smoke.db")
    os.environ["SMART_ADMIN_TOKEN"] = ADMIN
    os.environ["SMART_SETTINGS"] = json.dumps({
        "campuses": [
            {"id": "kzn", "name": "Kazan", "timezone": "Europe/Moscow", "durations": [30, 60, 90, 120]},
            {"id": "nsk", "name": "Novosibirsk", "timezone": "Asia/Novosibirsk", "durations": [45, 90]},
        ],
        # room ids are 1..3 on the fresh database created below
        "devices": [
            {"id": 1, "campus": "kzn", "token_sha256": sha(TOKENS[1]), "rooms": []},
            {"id": 2, "campus": "nsk", "token_sha256": sha(TOKENS[2]), "rooms": []},
            {"id": 3, "campus": "kzn", "token_sha256": sha(TOKENS[3]), "rooms": [1]},
        ],
    })
    os.environ["ID_ISSUER"] = f"http://127.0.0.1:{ISSUER_PORT}"
    os.environ["ID_CLIENT_ID"] = "smoke-client"
    for k in ("ID_AUTH_API", "HARDWARE_PORTAL_TOKEN", "HARDWARE_READER_TOKEN"):
        os.environ.pop(k, None)


def seed(store):
    store.init()
    r1 = store.add_room("kzn", "Aurora", "Floor 2, east", 6)
    r2 = store.add_room("kzn", "Borealis", "Floor 2, west", 10)
    r3 = store.add_room("nsk", "Cosmos", "Floor 1", 4)
    assert (r1, r2, r3) == (1, 2, 3), "seed expects a fresh database"
    now = int(time.time())
    m = 60

    def book(dev, room, start, dur, sub, name):
        res = store.apply(dev, {"action": "book", "room_id": room, "start": start, "duration": dur}, sub, name)
        assert res == "approved", (room, start, res)

    alice = USERS["alice"]
    book(1, r1, now - 10 * m, 60, alice[0], "Alice Tester")        # current (checkin window open)
    for i in range(5):                                              # overflow: 5 upcoming
        book(1, r1, now + (80 + i * 40) * m, 30, "%024x" % (0xC0FFEE00 + i), "Guest %d" % (i + 1))
    book(1, r2, now + 120 * m, 60, alice[0], "Alice Tester")
    book(2, r3, now - 20 * m, 45, "%024x" % 0xD00D, "Dana Resident")  # nsk durations 45/90
    book(2, r3, now + 90 * m, 90, "%024x" % 0xBEEF, "Boris Resident")


class Issuer(BaseHTTPRequestHandler):
    codes = {}
    lock = threading.Lock()
    auto = None

    def log_message(self, *a):
        pass

    def send(self, status, obj):
        b = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_POST(self):
        form = parse_qs(self.rfile.read(int(self.headers.get("Content-Length", 0))).decode())
        path = urlparse(self.path).path
        with self.lock:
            if path == "/oauth2/device/auth":
                code = "dc-%d-%s" % (len(self.codes), os.urandom(4).hex())
                self.codes[code] = {"state": "pending", "user": "alice", "t": time.time()}
                return self.send(200, {
                    "device_code": code, "user_code": code[-8:], "expires_in": 300, "interval": 1,
                    "verification_uri_complete": f"http://127.0.0.1:{ISSUER_PORT}/approve?code={code}"})
            if path == "/oauth2/token":
                c = self.codes.get(form.get("device_code", [""])[0])
                if c is None:
                    return self.send(400, {"error": "invalid_grant"})
                if c["state"] == "pending" and self.auto is not None and time.time() - c["t"] >= self.auto:
                    c["state"] = "approved"
                if c["state"] == "approved":
                    return self.send(200, {"access_token": "tok:" + form["device_code"][0], "token_type": "bearer"})
                if c["state"] == "denied":
                    return self.send(400, {"error": "access_denied"})
                return self.send(400, {"error": "authorization_pending"})
        self.send(404, {"error": "not_found"})

    def do_GET(self):
        u = urlparse(self.path)
        q = parse_qs(u.query)
        with self.lock:
            if u.path in ("/approve", "/deny"):
                c = self.codes.get(q.get("code", [""])[0])
                if c is None:
                    return self.send(404, {"error": "unknown code"})
                c["state"] = "approved" if u.path == "/approve" else "denied"
                c["user"] = q.get("user", ["alice"])[0] if q.get("user", ["alice"])[0] in USERS else "alice"
                return self.send(200, {"ok": True, "state": c["state"], "user": c["user"]})
            if u.path == "/userinfo":
                tok = self.headers.get("Authorization", "")[len("Bearer tok:"):]
                c = self.codes.get(tok)
                if c is None or c["state"] != "approved":
                    return self.send(401, {"error": "invalid_token"})
                sub, name, surname = USERS[c["user"]]
                return self.send(200, {"sub": sub, "name": name, "surname": surname, "login": c["user"]})
        self.send(404, {"error": "not_found"})


def main():
    if "-h" in sys.argv or "--help" in sys.argv:
        print(__doc__)
        return
    if "--auto-approve" in sys.argv:
        Issuer.auto = float(sys.argv[sys.argv.index("--auto-approve") + 1])
    with tempfile.TemporaryDirectory(prefix="smart-smoke-") as tmp:
        configure(tmp)
        import store  # after env is set
        seed(store)
        import uvicorn
        from main import app

        issuer = ThreadingHTTPServer(("127.0.0.1", ISSUER_PORT), Issuer)
        threading.Thread(target=issuer.serve_forever, daemon=True).start()
        print(__doc__)
        print(f"API http://127.0.0.1:{API_PORT}  fake issuer http://127.0.0.1:{ISSUER_PORT}  tmp {tmp}", flush=True)
        try:
            uvicorn.run(app, host="127.0.0.1", port=API_PORT, log_level="warning")
        finally:
            issuer.shutdown()


if __name__ == "__main__":
    main()
