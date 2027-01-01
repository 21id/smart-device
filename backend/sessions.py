"""Booking site auth: 21ID OAuth (authorization code + PKCE S256) and opaque server-side sessions in SQLite."""
import base64
import hashlib
import hmac
import secrets
from urllib.parse import urlencode, urlsplit

import httpx
from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import JSONResponse, RedirectResponse

import admin
import identity
import store

router = APIRouter(prefix="/site", include_in_schema=False)
SID, PKCE_COOKIE = "booking_sid", "booking_oauth"
SESSION_TTL, PENDING_TTL = 8 * 3600, 600
SCOPE = "openid profile"
CALLBACK_PATH = "/site/callback"

SCHEMA = """
CREATE TABLE IF NOT EXISTS site_sessions(
  sid_hash TEXT PRIMARY KEY, subject TEXT NOT NULL, nickname TEXT NOT NULL,
  csrf TEXT NOT NULL, created INTEGER NOT NULL, expires INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS site_sess_exp ON site_sessions(expires);
CREATE TABLE IF NOT EXISTS site_oauth(
  state_hash TEXT PRIMARY KEY, binding_hash TEXT NOT NULL, verifier TEXT NOT NULL, expires INTEGER NOT NULL);
"""
_ready = None


def init():
    con = store._db()
    try:
        con.executescript(SCHEMA)
    finally:
        con.close()


def _db():
    global _ready
    key = __import__("os").environ.get("SMART_DB", "smart.db")
    if _ready != key:
        init()
        _ready = key
    return store._db()


def _h(v: str) -> str:
    return hashlib.sha256(v.encode()).hexdigest()


def _origin() -> str:
    v = identity._env("BOOKING_ORIGIN").rstrip("/")
    u = urlsplit(v)
    if not identity._secure_url(v) or u.path or u.query:
        raise HTTPException(503, "Sign-in unavailable")
    return v


def _issuer() -> str:
    v = (identity._env("BOOKING_ISSUER") or "https://auth.21id.uz").rstrip("/")
    if not identity._secure_url(v):
        raise HTTPException(503, "Sign-in unavailable")
    return v


def _client_id() -> str:
    v = identity._env("BOOKING_CLIENT_ID")
    if not v:
        raise HTTPException(503, "Sign-in unavailable")
    return v


def _secure_cookie() -> bool:
    return urlsplit(_origin()).scheme == "https"


def _set(resp, name, value, max_age):
    resp.set_cookie(name, value, max_age=max_age, httponly=True, secure=_secure_cookie(), samesite="lax", path="/")


def _is_admin(subject: str) -> bool:
    sub = identity._env("BOOKING_ADMIN_SUB")
    return bool(sub) and hmac.compare_digest(sub.encode(), subject.encode())


def _session(request: Request):
    sid = request.cookies.get(SID, "")
    if not sid or len(sid) > 128:
        return None
    now = int(store.clock())
    con = _db()
    try:
        row = con.execute("SELECT subject,nickname,csrf FROM site_sessions WHERE sid_hash=? AND expires>?",
                          (_h(sid), now)).fetchone()
    finally:
        con.close()
    return dict(row) if row else None


def _user(s) -> dict:
    return {"subject": s["subject"], "nickname": s["nickname"], "admin": _is_admin(s["subject"])}


def optional_user(request: Request):
    s = _session(request)
    if s:
        request.state.csrf = s["csrf"]
    return _user(s) if s else None


def _csrf_ok(request: Request, s) -> bool:
    return hmac.compare_digest(request.headers.get("x-csrf", "").encode(), s["csrf"].encode())


def require_user(request: Request) -> dict:
    s = _session(request)
    if not s:
        raise HTTPException(401, "Sign in required")
    if request.method not in ("GET", "HEAD", "OPTIONS") and not _csrf_ok(request, s):
        raise HTTPException(403, "Invalid CSRF token")
    return _user(s)


def require_admin(request: Request) -> dict:
    u = require_user(request)
    if not u["admin"]:
        raise HTTPException(403, "Admin only")
    return u


def _json(data, status=200):
    return JSONResponse(data, status, {"Cache-Control": "no-store"})


@router.get("/me")
def me(request: Request):
    s = _session(request)
    if not s:
        return _json({"user": None, "csrf": ""})
    u = _user(s)
    return _json({"user": {"nickname": u["nickname"], "admin": u["admin"]}, "csrf": s["csrf"]})


@router.get("/login")
def login():
    origin, cid, issuer = _origin(), _client_id(), _issuer()
    state, binding, verifier = (secrets.token_urlsafe(32) for _ in range(3))
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    now = int(store.clock())
    con = _db()
    try:
        con.execute("DELETE FROM site_oauth WHERE expires<=?", (now,))
        con.execute("INSERT INTO site_oauth VALUES(?,?,?,?)", (_h(state), _h(binding), verifier, now + PENDING_TTL))
    finally:
        con.close()
    q = urlencode({"response_type": "code", "client_id": cid, "redirect_uri": origin + CALLBACK_PATH,
                   "scope": SCOPE, "state": state, "code_challenge": challenge, "code_challenge_method": "S256"})
    resp = RedirectResponse(issuer + "/oauth2/auth?" + q, 302, {"Cache-Control": "no-store"})
    _set(resp, PKCE_COOKIE, binding, PENDING_TTL)
    return resp


def _fail(origin: str):
    resp = RedirectResponse(origin + "/?login=failed", 303, {"Cache-Control": "no-store"})
    resp.delete_cookie(PKCE_COOKIE, path="/")
    return resp


def _exchange(code: str, verifier: str) -> dict:
    """Token endpoint + TLS userinfo; returns verified {subject, nickname}. ValueError on any failure."""
    try:
        t = identity._http().post(_issuer() + "/oauth2/token", data={
            "grant_type": "authorization_code", "code": code, "client_id": _client_id(),
            "redirect_uri": _origin() + CALLBACK_PATH, "code_verifier": verifier})
        tok = t.json() if t.status_code == 200 and len(t.content) <= 16384 else None
        if not isinstance(tok, dict) or not isinstance(tok.get("access_token"), str) \
                or str(tok.get("token_type", "")).lower() != "bearer":
            raise ValueError("token")
        u = identity._http().get(_issuer() + "/userinfo", headers={"Authorization": "Bearer " + tok["access_token"]})
        info = u.json() if u.status_code == 200 and len(u.content) <= 16384 else None
    except (httpx.HTTPError, ValueError, HTTPException):
        raise ValueError("exchange failed")
    if not isinstance(info, dict) or not isinstance(info.get("sub"), str):
        raise ValueError("userinfo")
    nick = next((info[k] for k in ("login", "nickname", "preferred_username") if isinstance(info.get(k), str)), "")
    who = admin.resolve(nick.strip().lower())  # raises ValueError unless a verified student
    if who["subject"] != info["sub"]:
        raise ValueError("subject mismatch")
    return who


@router.get("/callback")
def callback(request: Request, code: str = "", state: str = "", error: str = ""):
    origin = _origin()
    binding = request.cookies.get(PKCE_COOKIE, "")
    if error or not code or not state or not binding or max(len(code), len(state), len(binding)) > 2048:
        return _fail(origin)
    now = int(store.clock())
    con = _db()
    try:
        row = con.execute("SELECT binding_hash,verifier,expires FROM site_oauth WHERE state_hash=?", (_h(state),)).fetchone()
        if row:
            con.execute("DELETE FROM site_oauth WHERE state_hash=?", (_h(state),))  # single use
    finally:
        con.close()
    if not row or row["expires"] <= now or not hmac.compare_digest(row["binding_hash"], _h(binding)):
        return _fail(origin)
    try:
        who = _exchange(code, row["verifier"])
    except ValueError:
        return _fail(origin)
    sid, csrf = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
    con = _db()
    try:
        con.execute("DELETE FROM site_sessions WHERE expires<=?", (now,))
        con.execute("INSERT INTO site_sessions VALUES(?,?,?,?,?,?)",
                    (_h(sid), who["subject"], who["nickname"], csrf, now, now + SESSION_TTL))
    finally:
        con.close()
    resp = RedirectResponse(origin + "/", 303, {"Cache-Control": "no-store"})
    resp.delete_cookie(PKCE_COOKIE, path="/")
    _set(resp, SID, sid, SESSION_TTL)
    return resp


@router.post("/logout")
def logout(request: Request):
    s = _session(request)
    if s and not _csrf_ok(request, s):
        raise HTTPException(403, "Invalid CSRF token")
    if s:
        con = _db()
        try:
            con.execute("DELETE FROM site_sessions WHERE sid_hash=?", (_h(request.cookies[SID]),))
        finally:
            con.close()
    resp = _json({"ok": True})
    resp.delete_cookie(SID, path="/")
    return resp
