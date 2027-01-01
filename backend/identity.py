"""21ID identity bridge.

QR path: RFC 8628 device authorization against the 21ID OAuth server (Hydra),
then GET /userinfo. Card path: auth-api private hardware routes
(/auth/hardware/card/*, /auth/hardware/reader/*, /auth/hardware/proof/consume).
Credentials (portal and reader tokens) never leave this process.

Environment:
  ID_ISSUER            OAuth issuer base URL (https), serves /oauth2/*, /userinfo
  ID_CLIENT_ID         public device-flow client (grant device_code), no secret
  ID_SCOPE             default "openid profile"
  ID_AUTH_API          auth-api base URL for hardware routes (e.g. https://host/auth)
  HARDWARE_PORTAL_TOKEN, HARDWARE_READER_TOKEN
                       both required to enable the card path; otherwise QR only
"""
import ipaddress
import logging
import os
import re
import secrets
import threading
import time
from dataclasses import dataclass, field
from urllib.parse import urlsplit

import httpx
from fastapi import HTTPException

log = logging.getLogger(__name__)

DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"
CHALLENGE = re.compile(r"^AF[0-9A-F]{16}$")  # auth-api: first byte 0xAF
RESPONSE = re.compile(r"^00[0-9A-F]{16}$")  # auth-api: first byte 0x00
FRAME = re.compile(r"^AF[0-9A-F]{32}$")  # auth-api: AF + 16 bytes
TOKEN = re.compile(r"^[A-Za-z0-9_-]{43}$")
MAX_LINK = 2048
MAX_DISPLAY = 40
UID = re.compile(r"^04[0-9A-F]{12}$")
SUBJECT = re.compile(r"^[a-f0-9]{24}$")
UUID4 = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
POLL = re.compile(r"^[A-Za-z0-9_-]{32,256}$")
DEFAULT_TERMINAL_ORIGIN = "https://auth.21id.uz"


class SlowDown(Exception):
    """Upstream asked the device to poll less often (RFC 8628 slow_down)."""


@dataclass
class State:
    device_code: str
    binding: str
    ceremony: str | None
    deadline: float
    exchange: str | None = None
    done: tuple | None = None
    terminal: str | None = None
    lock: threading.Lock = field(default_factory=threading.Lock)


_client: httpx.Client | None = None


def _http() -> httpx.Client:
    global _client
    if _client is None:
        _client = httpx.Client(timeout=httpx.Timeout(8.0), follow_redirects=False)
    return _client


def _env(name: str, default: str = "") -> str:
    return os.environ.get(name, default).strip()


def _loopback(host: str) -> bool:
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def _secure_url(v: str) -> bool:
    """https, or http only to a literal loopback host; no credentials."""
    if not v or len(v) > MAX_LINK or any(c.isspace() or ord(c) < 32 or ord(c) == 127 for c in v):
        return False
    try:
        u = urlsplit(v)
        host = u.hostname
        u.port
    except ValueError:
        return False
    if not host or u.username is not None or u.password is not None or u.fragment:
        return False
    return u.scheme == "https" or (u.scheme == "http" and _loopback(host))


def _issuer() -> str:
    v = _env("ID_ISSUER").rstrip("/")
    if not v or not _env("ID_CLIENT_ID"):
        raise HTTPException(503, "identity provider is not configured")
    if not _secure_url(v):
        raise HTTPException(503, "identity provider must use https")
    return v


def _clean(v: str) -> str:
    v = " ".join("".join(c if c.isprintable() else " " for c in v).split())
    return v[:MAX_DISPLAY].rstrip()


def _hw(path: str, token_var: str, body: dict) -> httpx.Response:
    base = _env("ID_AUTH_API").rstrip("/")
    token = _env(token_var)
    if not base or len(token) < 32 or not _secure_url(base):
        raise HTTPException(409, "card authentication is not configured")
    return _http().post(
        f"{base}/hardware{path}", json=body, headers={"Authorization": f"Bearer {token}"}
    )


def _card_enabled() -> bool:
    return _secure_url(_env("ID_AUTH_API").rstrip("/")) and len(_env("HARDWARE_PORTAL_TOKEN")) >= 32 \
        and len(_env("HARDWARE_READER_TOKEN")) >= 32


def _terminal_enabled() -> bool:
    return len(_env("TERMINAL_API_TOKEN")) >= 32 and _secure_url(_env("ID_AUTH_API").rstrip("/"))


def _terminal(path: str, body: dict) -> httpx.Response:
    base = _env("ID_AUTH_API").rstrip("/")
    token = _env("TERMINAL_API_TOKEN")
    if len(token) < 32 or not _secure_url(base):
        raise HTTPException(409, "terminal authentication is not configured")
    return _http().post(
        f"{base}/terminal{path}", json=body, headers={"Authorization": f"Bearer {token}"}
    )


def _terminal_link_ok(qr: object) -> bool:
    """Exactly <origin>/auth/scan#<lowercase uuid4>."""
    origin = (_env("TERMINAL_PUBLIC_ORIGIN") or DEFAULT_TERMINAL_ORIGIN).rstrip("/")
    prefix = f"{origin}/auth/scan#"
    if not isinstance(qr, str) or not qr.startswith(prefix) or not _secure_url(origin):
        return False
    return bool(UUID4.match(qr[len(prefix):]))


def _begin_terminal() -> tuple[State, str, int, int]:
    try:
        r = _terminal("/issue", {})
        r.raise_for_status()
        d = r.json()
        qr, poll_secret = d["qr"], d["poll"]
        interval, expires = d["interval"], d["expires_in"]
        if isinstance(interval, bool) or isinstance(expires, bool) \
                or not isinstance(interval, int) or not isinstance(expires, int) \
                or not 1 <= interval <= 60 or not 1 <= expires <= 600:
            raise ValueError("bad timing")
        if not isinstance(poll_secret, str) or not POLL.match(poll_secret):
            raise ValueError("bad poll secret")
    except (httpx.HTTPError, ValueError, KeyError, TypeError) as e:
        log.warning("terminal issue failed: %s", type(e).__name__)
        raise HTTPException(502, "identity provider unavailable")
    if not _terminal_link_ok(qr):
        raise HTTPException(502, "identity provider returned an invalid link")
    state = State("", secrets.token_urlsafe(32), None, time.monotonic() + expires, terminal=poll_secret)
    return state, qr, interval, expires


def _poll_terminal(state: State) -> tuple[str, str | None, str | None]:
    try:
        r = _terminal("/poll", {"poll": state.terminal})
        body = r.json()
    except (httpx.HTTPError, ValueError, HTTPException):
        return ("pending", None, None)
    if r.status_code >= 500:
        return ("pending", None, None)
    status = body.get("status") if r.status_code == 200 and isinstance(body, dict) else None
    if status == "pending":
        return ("pending", None, None)
    if status in ("expired", "denied"):
        state.done = (status, None, None)
    elif status == "approved":
        sub, display = body.get("subject"), body.get("display")
        if not isinstance(sub, str) or not SUBJECT.match(sub):
            state.done = ("denied", None, None)
        else:
            shown = _clean(display) if isinstance(display, str) else ""
            state.done = ("approved", sub, shown or "21ID user")
    else:
        state.done = ("denied", None, None)
    return state.done


def begin() -> tuple[State, str, int, int]:
    if _terminal_enabled():
        return _begin_terminal()
    issuer = _issuer()
    try:
        r = _http().post(
            f"{issuer}/oauth2/device/auth",
            data={"client_id": _env("ID_CLIENT_ID"),
                  "scope": _env("ID_SCOPE", "openid profile")},
        )
        r.raise_for_status()
        d = r.json()
        code, qr = d["device_code"], d["verification_uri_complete"]
        interval, expires = max(int(d.get("interval", 5)), 1), int(d["expires_in"])
    except (httpx.HTTPError, ValueError, KeyError, TypeError) as e:
        log.warning("device authorization failed: %s", type(e).__name__)
        raise HTTPException(502, "identity provider unavailable")
    if not isinstance(qr, str) or not _secure_url(qr):
        raise HTTPException(502, "identity provider returned an invalid link")
    binding = secrets.token_urlsafe(32)
    ceremony = None
    if _card_enabled():
        try:
            r = _hw("/card/options", "HARDWARE_PORTAL_TOKEN", {"binding": binding})
            if r.status_code == 200:
                d = r.json()
                if not isinstance(d["ceremony"], str) or not TOKEN.match(d["ceremony"]):
                    raise ValueError("bad ceremony")
                ceremony = d["ceremony"]
                expires = min(expires, int(d.get("expires_in", expires)))
            else:
                log.info("card path unavailable: HTTP %s", r.status_code)
        except (httpx.HTTPError, ValueError, KeyError, HTTPException) as e:
            log.info("card path unavailable: %s", type(e).__name__)
    return State(code, binding, ceremony, time.monotonic() + expires), qr, interval, expires


def _profile(token: str) -> tuple[str, str]:
    r = _http().get(f"{_issuer()}/userinfo", headers={"Authorization": f"Bearer {token}"})
    r.raise_for_status()
    u = r.json()
    sub = u.get("sub")
    if not isinstance(sub, str) or not SUBJECT.match(sub):
        raise ValueError("userinfo subject is not a 21ID account id")
    login = u.get("login") if isinstance(u.get("login"), str) else ""
    parts = [u.get("name"), u.get("surname")]
    name = " ".join(p for p in parts if isinstance(p, str))
    return sub, _clean(login) or _clean(name) or "21ID user"


def poll(state: State) -> tuple[str, str | None, str | None]:
    if state.done:
        return state.done
    if state.terminal:
        return _poll_terminal(state)
    try:
        r = _http().post(
            f"{_issuer()}/oauth2/token",
            data={"grant_type": DEVICE_GRANT, "device_code": state.device_code,
                  "client_id": _env("ID_CLIENT_ID")},
        )
        body = r.json()
    except (httpx.HTTPError, ValueError):
        return ("pending", None, None)  # transient; the device retries
    if r.status_code == 200 and isinstance(body.get("access_token"), str):
        try:
            sub, display = _profile(body["access_token"])
        except (httpx.HTTPError, ValueError) as e:
            log.warning("userinfo rejected: %s", type(e).__name__)
            state.done = ("denied", None, None)
            return state.done
        state.done = ("approved", sub, display)
        return state.done
    err = body.get("error") if isinstance(body, dict) else None
    if err == "authorization_pending":
        return ("pending", None, None)
    if err == "slow_down":
        raise SlowDown()
    if err in ("expired_token", "invalid_grant"):
        state.done = ("expired", None, None)
    elif r.status_code >= 500:
        return ("pending", None, None)
    else:
        state.done = ("denied", None, None)
    return state.done


def start(state: State, uid: str, challenge: str) -> dict:
    if not state.ceremony:
        raise HTTPException(409, "card authentication is unavailable")
    uid, challenge = uid.strip().upper(), challenge.strip().upper()
    if not UID.match(uid) or not CHALLENGE.match(challenge):
        raise HTTPException(422, "malformed card frame")
    try:
        r = _hw("/reader/start", "HARDWARE_READER_TOKEN",
                {"ceremony": state.ceremony, "uid": uid, "challenge": challenge})
        d = r.json() if r.status_code == 200 else {}
    except (httpx.HTTPError, ValueError):
        raise HTTPException(502, "card service unavailable")
    if r.status_code != 200 or not isinstance(d.get("exchange"), str) \
            or not TOKEN.match(d["exchange"]) or not isinstance(d.get("command"), str) \
            or not FRAME.match(d["command"].upper()):
        # Unknown cards and rejected frames are indistinguishable by design.
        raise HTTPException(403, "card rejected")
    state.exchange = d["exchange"]
    return {"exchange": d["exchange"], "command": d["command"].upper()}


def finish(state: State, exchange: str, response: str) -> tuple[str, str | None, str | None]:
    if state.done:
        return state.done
    response = response.strip().upper()
    if not state.ceremony or not state.exchange \
            or not secrets.compare_digest(exchange, state.exchange) or not RESPONSE.match(response):
        return ("pending", None, None)
    state.exchange = None  # single use
    try:
        r = _hw("/reader/finish", "HARDWARE_READER_TOKEN",
                {"exchange": exchange, "response": response})
        if r.status_code != 200 or r.json().get("ok") is not True:
            return ("pending", None, None)  # card may retry; ceremony stays pending
        ceremony = {"ceremony": state.ceremony, "binding": state.binding}
        p = _hw("/card/poll", "HARDWARE_PORTAL_TOKEN", ceremony)
        pd = p.json()
        if p.status_code != 200 or pd.get("status") != "approved":
            state.done = ("expired", None, None) if pd.get("status") == "expired" else None
            return state.done or ("pending", None, None)
        if not isinstance(pd.get("proof"), str) or not TOKEN.match(pd["proof"]):
            return ("pending", None, None)
        c = _hw("/proof/consume", "HARDWARE_PORTAL_TOKEN",
                {"proof": pd["proof"], "binding": state.binding})
        cd = c.json()
        sub = cd.get("subject")
        if c.status_code != 200 or cd.get("method") != "id_card" \
                or not isinstance(sub, str) or not SUBJECT.match(sub):
            state.done = ("denied", None, None)
            return state.done
    except (httpx.HTTPError, ValueError, KeyError, HTTPException):
        return ("pending", None, None)
    state.done = ("approved", sub, f"21ID card ····{sub[-4:]}")
    return state.done


def cancel(state: State) -> None:
    state.done = state.done or ("denied", None, None)
    if state.terminal:
        try:
            _terminal("/cancel", {"poll": state.terminal})
        except (httpx.HTTPError, HTTPException):
            pass
    if state.ceremony:
        try:
            _hw("/card/cancel", "HARDWARE_PORTAL_TOKEN",
                {"ceremony": state.ceremony, "binding": state.binding})
        except (httpx.HTTPError, HTTPException):
            pass


class RoomUnavailable(Exception):
    """Room identity service unreachable, misconfigured or answered unexpectedly."""


_CAMERA_ID = re.compile(r"^[A-Za-z0-9_.-]{1,64}$")
_NICK = re.compile(r"^[a-z]{1,8}$")


def room_frame(jpeg: bytes, camera_id: str, horizontal: int, vertical: int, mode: str,
               candidates: list[str]) -> dict:
    """Forward one frame in memory to the web-app room identity service; strict reply check."""
    base = _env("ROOM_IDENTITY_URL").rstrip("/")
    token = _env("ROOM_IDENTITY_TOKEN")
    if len(token) < 32 or not _secure_url(base) or not _CAMERA_ID.match(camera_id) \
            or not all(_NICK.match(c) for c in candidates):
        raise RoomUnavailable()
    try:
        r = _http().post(
            base + "/api/room-identity/frame", content=jpeg,
            headers={"Authorization": "Bearer " + token, "Content-Type": "image/jpeg",
                     "X-Camera-Id": camera_id, "X-Horizontal": str(horizontal),
                     "X-Vertical": str(vertical), "X-Mode": mode,
                     "X-Candidates": ",".join(candidates)},
            timeout=httpx.Timeout(4.0, connect=2.0))
        if r.status_code != 200 or len(r.content) > 1024:
            raise RoomUnavailable()
        data = r.json()
    except (httpx.HTTPError, ValueError):
        raise RoomUnavailable() from None
    if not isinstance(data, dict) or data.get("status") not in ("idle", "left", "right", "approved", "denied"):
        raise RoomUnavailable()
    if data["status"] != "approved":
        return {"status": data["status"]}
    subject, nick = data.get("subject"), data.get("nickname")
    if not isinstance(subject, str) or not SUBJECT.match(subject) or not isinstance(nick, str) \
            or not _NICK.match(nick):
        raise RoomUnavailable()
    return {"status": "approved", "subject": subject, "nickname": nick}


# Why one named student cannot use the camera; every text sends them to the QR.
FACE_TEXT = {
    "student_not_found": "Student not found. Scan the QR code to sign in.",
    "student_blocked": "This app is blocked in your 21ID. Scan the QR code to sign in.",
    "face_not_enrolled": "Face ID is not set up. Scan the QR code to sign in.",
    "face_recognition_refused": "Face recognition is off in your 21ID. Scan the QR code to sign in.",
    "rate_limited": "Too many tries. Wait a minute or scan the QR code.",
}
FACE_FAILED = "Face recognition is unavailable. Scan the QR code to sign in."
# What the shared terminal screen gets for every reason above: whoever taps there is not
# identified, so the reason would tell a stranger about another student.
FACE_PUBLIC = {"code": "camera_unavailable",
               "text": "Camera check-in is not available for this booking. Scan the QR."}


def face_access(nickname: str) -> dict:
    """Whether the camera can recognise this student: {ok, subject, nickname} or {ok, code, text}."""
    failed = {"ok": False, "code": "unavailable", "text": FACE_FAILED}
    base = _env("ROOM_IDENTITY_URL").rstrip("/")
    token = _env("ROOM_IDENTITY_TOKEN")
    if len(token) < 32 or not _secure_url(base) or not _NICK.match(nickname):
        return failed
    body = {"nickname": nickname, "purpose": "face"}
    if app := _env("ID_CLIENT_ID"):
        body["app_id"] = app
    try:
        r = _http().post(base + "/api/room-identity/resolve", json=body,
                         headers={"Authorization": "Bearer " + token},
                         timeout=httpx.Timeout(4.0, connect=2.0))
        data = r.json() if len(r.content) <= 1024 else None
    except (httpx.HTTPError, ValueError):
        return failed
    if not isinstance(data, dict):
        return failed
    if r.status_code != 200:
        code = data.get("code")
        if not isinstance(code, str) or code not in FACE_TEXT:
            return failed
        return {"ok": False, "code": code, "text": FACE_TEXT[code]}
    subject = data.get("subject")
    if not isinstance(subject, str) or not SUBJECT.match(subject) or data.get("nickname") != nickname:
        return failed
    return {"ok": True, "subject": subject, "nickname": nickname}
