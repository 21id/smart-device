import base64
import hashlib
from urllib.parse import parse_qs, urlsplit

import pytest
from fastapi import Depends, FastAPI
from fastapi.testclient import TestClient

import admin
import sessions
import store

ORIGIN = "https://booking.example.test"
SUB = "a" * 24


class Resp:
    def __init__(self, data, status=200):
        self._d, self.status_code, self.content = data, status, b"{}"

    def json(self):
        return self._d


class FakeHttp:
    def __init__(self, userinfo):
        self.userinfo, self.token_form = userinfo, None

    def post(self, url, data):
        self.token_form = data
        return Resp({"access_token": "tok", "token_type": "bearer"})

    def get(self, url, headers):
        assert url.startswith("https://") and headers["Authorization"] == "Bearer tok"
        return Resp(self.userinfo)


@pytest.fixture
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("SMART_DB", str(tmp_path / "s.db"))
    monkeypatch.setenv("BOOKING_ORIGIN", ORIGIN)
    monkeypatch.setenv("BOOKING_CLIENT_ID", "booking")
    monkeypatch.setenv("BOOKING_ISSUER", "https://auth.example.test")
    monkeypatch.setenv("BOOKING_ADMIN_SUB", SUB)
    monkeypatch.setattr(sessions, "_ready", None)
    http = FakeHttp({"sub": SUB, "login": "daemonpr"})
    monkeypatch.setattr(sessions.identity, "_http", lambda: http)
    monkeypatch.setattr(admin, "resolve", lambda n: {"subject": SUB, "nickname": n} if n == "daemonpr"
                        else (_ for _ in ()).throw(ValueError("no")))
    app = FastAPI()
    app.include_router(sessions.router)

    @app.post("/w")
    def w(u=Depends(sessions.require_user)):
        return {"ok": True}

    @app.post("/a")
    def a(u=Depends(sessions.require_admin)):
        return {"ok": True}

    return TestClient(app, base_url=ORIGIN, follow_redirects=False), http


def _login(c):
    r = c.get("/site/login")
    q = parse_qs(urlsplit(r.headers["location"]).query)
    return r, q


def test_login_redirect_pkce(env):
    c, _ = env
    r, q = _login(c)
    assert r.headers["location"].startswith("https://auth.example.test/oauth2/auth?")
    assert q["redirect_uri"] == [ORIGIN + "/site/callback"] and q["code_challenge_method"] == ["S256"]
    assert "booking_oauth" in r.cookies


def test_full_flow_and_csrf(env):
    c, http = env
    _, q = _login(c)
    r = c.get("/site/callback", params={"code": "c", "state": q["state"][0]})
    assert r.status_code == 303 and r.headers["location"] == ORIGIN + "/"
    v = http.token_form["code_verifier"]
    assert base64.urlsafe_b64encode(hashlib.sha256(v.encode()).digest()).rstrip(b"=").decode() == q["code_challenge"][0]
    me = c.get("/site/me").json()
    assert me["user"] == {"nickname": "daemonpr", "admin": True} and me["csrf"]
    assert c.post("/w").status_code == 403
    assert c.post("/w", headers={"X-CSRF": "bad"}).status_code == 403
    assert c.post("/a", headers={"X-CSRF": me["csrf"]}).status_code == 200
    assert c.post("/site/logout").status_code == 403
    assert c.post("/site/logout", headers={"X-CSRF": me["csrf"]}).status_code == 200
    assert c.get("/site/me").json()["user"] is None


def test_state_needs_browser_binding_and_single_use(env):
    c, _ = env
    _, q = _login(c)
    c.cookies.clear()
    r = c.get("/site/callback", params={"code": "c", "state": q["state"][0]})
    assert r.headers["location"].endswith("login=failed") and "booking_sid" not in r.cookies
    # state was consumed even by the failed attempt
    _, q2 = _login(c)
    st = q2["state"][0]
    assert c.get("/site/callback", params={"code": "c", "state": st}).status_code == 303
    c.cookies.clear()
    assert c.get("/site/callback", params={"code": "c", "state": st}).headers["location"].endswith("login=failed")


def test_nickname_claim_never_grants_admin(env, monkeypatch):
    c, http = env
    other = "b" * 24
    http.userinfo = {"sub": other, "login": "daemonpr"}  # claims admin nickname, different subject
    _, q = _login(c)
    assert c.get("/site/callback", params={"code": "c", "state": q["state"][0]}).headers["location"].endswith("login=failed")
    monkeypatch.setattr(admin, "resolve", lambda n: {"subject": other, "nickname": n})
    _, q = _login(c)
    c.get("/site/callback", params={"code": "c", "state": q["state"][0]})
    me = c.get("/site/me").json()
    assert me["user"]["admin"] is False
    assert c.post("/a", headers={"X-CSRF": me["csrf"]}).status_code == 403


def test_unverified_nickname_rejected_and_expiry(env):
    c, http = env
    http.userinfo = {"sub": SUB, "login": "ghost"}
    _, q = _login(c)
    assert c.get("/site/callback", params={"code": "c", "state": q["state"][0]}).headers["location"].endswith("login=failed")
    http.userinfo = {"sub": SUB, "login": "daemonpr"}
    _, q = _login(c)
    c.get("/site/callback", params={"code": "c", "state": q["state"][0]})
    assert c.get("/site/me").json()["user"]
    real = store.clock
    store.clock = lambda: real() + sessions.SESSION_TTL + 5
    try:
        assert c.get("/site/me").json()["user"] is None
    finally:
        store.clock = real


def test_insecure_origin_disables_login(env, monkeypatch):
    c, _ = env
    monkeypatch.setenv("BOOKING_ORIGIN", "http://booking.example.test")
    assert c.get("/site/login").status_code == 503
