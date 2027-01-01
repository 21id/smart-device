import json

import httpx
import pytest
from fastapi import HTTPException

import identity

SUB = "a" * 23 + "1"
TOK = "T" * 40
RTOK = "R" * 40


@pytest.fixture
def up(monkeypatch):
    for k, v in dict(ID_ISSUER="https://id.test", ID_CLIENT_ID="dev", ID_AUTH_API="https://id.test/auth",
                     HARDWARE_PORTAL_TOKEN=TOK, HARDWARE_READER_TOKEN=RTOK).items():
        monkeypatch.setenv(k, v)
    u = type("U", (), {})()
    u.calls, u.token, u.card, u.userinfo = [], (400, {"error": "authorization_pending"}), {}, None

    def h(req: httpx.Request):
        path = req.url.path
        body = req.content.decode()
        u.calls.append((path, req.headers.get("authorization"), body))
        if path == "/oauth2/device/auth":
            return httpx.Response(200, json={"device_code": "DC", "user_code": "X",
                "verification_uri_complete": "https://id.test/d?c=1", "expires_in": 120, "interval": 5})
        if path == "/oauth2/token":
            return httpx.Response(u.token[0], json=u.token[1])
        if path == "/userinfo":
            return httpx.Response(200, json=u.userinfo or {"sub": SUB, "name": "Ada", "surname": "L"})
        if path == "/auth/hardware/card/options":
            return u.card.get("options", httpx.Response(200, json={"ceremony": "C" * 43, "expires_in": 120}))
        if path == "/auth/hardware/reader/start":
            return httpx.Response(200, json={"exchange": "E" * 43, "command": "af0a638559fc7737f9f15d7862ebbe967a"}) \
                if json.loads(body)["uid"].startswith("04") else httpx.Response(403, json={})
        if path == "/auth/hardware/reader/finish":
            return httpx.Response(200, json={"ok": True})
        if path == "/auth/hardware/card/poll":
            return httpx.Response(200, json={"status": "approved", "proof": "P" * 43})
        if path == "/auth/hardware/proof/consume":
            return httpx.Response(200, json={"subject": SUB, "id": "x", "method": "id_card"})
        return httpx.Response(200, json={"ok": True})

    monkeypatch.setattr(identity, "_client", httpx.Client(transport=httpx.MockTransport(h)))
    return u


UID4 = "3f2b8c1e-5d4a-4b7e-9a10-1c2d3e4f5a6b"


@pytest.fixture
def term(up, monkeypatch):
    monkeypatch.setenv("TERMINAL_API_TOKEN", "X" * 40)
    inner = identity._client._transport.handler
    t = type("T", (), {})()
    t.qr, t.poll = f"https://auth.21id.uz/auth/scan#{UID4}", (200, {"status": "pending"})
    t.calls = []

    def h(req):
        if req.url.path == "/auth/terminal/issue":
            t.calls.append((req.url.path, req.headers.get("authorization")))
            return httpx.Response(200, json={"qr": t.qr, "poll": "p" * 43, "interval": 3, "expires_in": 120})
        if req.url.path == "/auth/terminal/poll":
            return httpx.Response(*t.poll[:1], json=t.poll[1])
        if req.url.path == "/auth/terminal/cancel":
            t.calls.append((req.url.path, json.loads(req.content)))
            return httpx.Response(200, json={"ok": True})
        return inner(req)

    monkeypatch.setattr(identity, "_client", httpx.Client(transport=httpx.MockTransport(h)))
    return t


def test_terminal_flow(term):
    s, qr, interval, exp = identity.begin()
    assert (qr, interval, exp) == (term.qr, 3, 120)
    assert term.calls[0] == ("/auth/terminal/issue", "Bearer " + "X" * 40)
    assert identity.poll(s) == ("pending", None, None)
    term.poll = (200, {"status": "approved", "subject": SUB, "display": "ada"})
    assert identity.poll(s) == ("approved", SUB, "ada")


def test_terminal_rejects_bad_links(term):
    for bad in (f"https://evil.test/auth/scan#{UID4}", f"https://auth.21id.uz/auth/scan#{UID4.upper()}",
                f"https://auth.21id.uz/scan#{UID4}", f"https://auth.21id.uz/auth/scan?x=1#{UID4}",
                "https://auth.21id.uz/auth/scan#" + "A" * 43):
        term.qr = bad
        with pytest.raises(HTTPException) as e:
            identity.begin()
        assert e.value.status_code == 502


def test_terminal_status_validation(term):
    s, *_ = identity.begin()
    term.poll = (200, {"status": "approved", "subject": "nope"})
    assert identity.poll(s) == ("denied", None, None)
    s, *_ = identity.begin()
    term.poll = (200, {"status": "weird"})
    assert identity.poll(s)[0] == "denied"
    s, *_ = identity.begin()
    term.poll = (200, {"status": "expired"})
    assert identity.poll(s)[0] == "expired"


def test_terminal_cancel(term):
    s, *_ = identity.begin()
    identity.cancel(s)
    assert ("/auth/terminal/cancel", {"poll": "p" * 43}) in term.calls


def test_oauth_fallback_without_terminal_token(up):
    s, qr, *_ = identity.begin()
    assert qr == "https://id.test/d?c=1" and s.terminal is None


def test_begin_and_qr_flow(up):
    s, qr, interval, exp = identity.begin()
    assert (qr, interval, exp) == ("https://id.test/d?c=1", 5, 120)
    assert identity.poll(s) == ("pending", None, None)
    up.token = (200, {"access_token": "AT"})
    assert identity.poll(s) == ("approved", SUB, "Ada L")
    userinfo = [c for c in up.calls if c[0] == "/userinfo"][0]
    assert userinfo[1] == "Bearer AT"


def test_slow_down_and_denied(up):
    s, *_ = identity.begin()
    up.token = (400, {"error": "slow_down"})
    with pytest.raises(identity.SlowDown):
        identity.poll(s)
    up.token = (400, {"error": "access_denied"})
    assert identity.poll(s)[0] == "denied"


def test_expired(up):
    s, *_ = identity.begin()
    up.token = (400, {"error": "expired_token"})
    assert identity.poll(s)[0] == "expired"


def test_foreign_subject_rejected(up):
    s, *_ = identity.begin()
    up.token = (200, {"access_token": "AT"})
    up.userinfo = {"sub": "pairwise-opaque"}
    assert identity.poll(s) == ("denied", None, None)


def test_card_flow_binds_and_uses_server_tokens(up):
    s, *_ = identity.begin()
    start = identity.start(s, "04aabbccddeeff", "af0000000000000000")
    assert start == {"exchange": "E" * 43, "command": "AF0A638559FC7737F9F15D7862EBBE967A"}
    assert identity.finish(s, "wrong", "000000000000000000")[0] == "pending"
    assert identity.finish(s, "E" * 43, "000000000000000000") == ("approved", SUB, "21ID card ····" + SUB[-4:])
    auth = {c[0]: c[1] for c in up.calls}
    assert auth["/auth/hardware/reader/start"] == f"Bearer {RTOK}"
    assert auth["/auth/hardware/card/poll"] == f"Bearer {TOK}"
    binds = {json.loads(c[2]).get("binding") for c in up.calls if c[0].startswith("/auth/hardware/card")
             or c[0].endswith("consume")}
    assert binds == {s.binding} and len(s.binding) >= 32


def test_exchange_single_use_and_unknown_uid(up):
    s, *_ = identity.begin()
    with pytest.raises(HTTPException):
        identity.start(s, "07aabbccddeeff", "AF0000000000000000")
    identity.start(s, "04AABBCCDDEEFF", "AF0000000000000000")
    identity.finish(s, "E" * 43, "000000000000000000")
    s.done = None
    assert identity.finish(s, "E" * 43, "000000000000000000")[0] == "pending"


def test_short_command_rejected(up):
    s, *_ = identity.begin()
    up.card["start"] = True
    real = identity._hw
    identity._hw = lambda *a, **k: httpx.Response(200, json={"exchange": "E" * 43, "command": "AF" + "00" * 8})
    try:
        with pytest.raises(HTTPException) as e:
            identity.start(s, "04AABBCCDDEEFF", "AF0000000000000000")
    finally:
        identity._hw = real
    assert e.value.status_code == 403


def test_qr_only_when_card_disabled(up, monkeypatch):
    monkeypatch.delenv("HARDWARE_READER_TOKEN")
    s, qr, *_ = identity.begin()
    assert qr and s.ceremony is None
    assert not any(c[0].startswith("/auth/hardware") for c in up.calls)
    with pytest.raises(HTTPException):
        identity.start(s, "04AABBCCDDEEFF", "AF0000000000000000")


def test_card_unavailable_upstream_keeps_qr(up):
    up.card["options"] = httpx.Response(503, json={})
    s, qr, *_ = identity.begin()
    assert qr and s.ceremony is None


def test_cancel_cancels_ceremony(up):
    s, *_ = identity.begin()
    identity.cancel(s)
    assert any(c[0] == "/auth/hardware/card/cancel" for c in up.calls)


def test_insecure_urls_rejected(up, monkeypatch):
    for bad in ("http://id.test", "https://u:p@id.test", "http://127.0.0.1.evil.test", "ftp://x"):
        monkeypatch.setenv("ID_ISSUER", bad)
        with pytest.raises(HTTPException):
            identity.begin()
    monkeypatch.setenv("ID_ISSUER", "http://127.0.0.1:9000")
    identity.begin()
    monkeypatch.setenv("ID_ISSUER", "http://[::1]:9000")
    identity.begin()


def test_insecure_qr_link_rejected(up, monkeypatch):
    real = identity._secure_url
    assert not real("http://id.test/d") and not real("javascript:alert(1)")
    assert real("http://localhost:1/d") and real("https://id.test/d?c=1")


def test_card_disabled_on_insecure_auth_api(up, monkeypatch):
    monkeypatch.setenv("ID_AUTH_API", "http://id.test/auth")
    s, qr, *_ = identity.begin()
    assert qr and s.ceremony is None


def test_display_prefers_login_and_is_sanitized(up):
    s, *_ = identity.begin()
    up.token = (200, {"access_token": "AT"})
    up.userinfo = {"sub": SUB, "login": "ada\x00\n\u202e" + "x" * 100, "name": "Real", "surname": "Name"}
    st, sub, disp = identity.poll(s)
    assert st == "approved" and sub == SUB
    assert disp.isprintable() and len(disp) <= identity.MAX_DISPLAY and disp.startswith("ada")


def test_display_falls_back_to_name(up):
    s, *_ = identity.begin()
    up.token = (200, {"access_token": "AT"})
    up.userinfo = {"sub": SUB, "login": "  ", "name": "Ada", "surname": "L"}
    assert identity.poll(s)[2] == "Ada L"


def test_frame_prefixes_match_auth_api(up):
    s, *_ = identity.begin()
    with pytest.raises(HTTPException):
        identity.start(s, "04AABBCCDDEEFF", "000000000000000000")
    identity.start(s, "04AABBCCDDEEFF", "AF0000000000000000")
    assert identity.finish(s, "E" * 43, "AF0000000000000000")[0] == "pending"
    assert not any(c[0].endswith("reader/finish") for c in up.calls)


@pytest.mark.parametrize("status,code,shown", [
    (409, "face_recognition_refused", "face_recognition_refused"),
    (409, "face_not_enrolled", "face_not_enrolled"),
    (403, "student_blocked", "student_blocked"),
    (404, "student_not_found", "student_not_found"),
    (429, "rate_limited", "rate_limited"),
    (409, "something_new", "unavailable"),
    (500, None, "unavailable"),
])
def test_face_refusals_have_their_own_text_and_offer_the_qr(up, monkeypatch, status, code, shown):
    monkeypatch.setenv("ROOM_IDENTITY_URL", "https://app.test")
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "I" * 40)
    monkeypatch.setattr(identity, "_client", httpx.Client(transport=httpx.MockTransport(
        lambda req: httpx.Response(status, json={"code": code, "message": "server text"}))))
    result = identity.face_access("ada")
    assert result["ok"] is False and result["code"] == shown
    assert "QR" in result["text"] and "server text" not in result["text"]


def test_face_access_names_one_student_and_the_app(up, monkeypatch):
    monkeypatch.setenv("ROOM_IDENTITY_URL", "https://app.test")
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "I" * 40)
    seen = []

    def h(req):
        seen.append((req.method, req.url.path, req.headers["authorization"], json.loads(req.content)))
        return httpx.Response(200, json={"subject": SUB, "nickname": "ada"})

    monkeypatch.setattr(identity, "_client", httpx.Client(transport=httpx.MockTransport(h)))
    assert identity.face_access("ada") == {"ok": True, "subject": SUB, "nickname": "ada"}
    assert seen == [("POST", "/api/room-identity/resolve", "Bearer " + "I" * 40,
                     {"nickname": "ada", "purpose": "face", "app_id": "dev"})]
    assert identity.face_access("bob")["code"] == "unavailable"
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "")
    assert identity.face_access("ada")["code"] == "unavailable" and len(seen) == 2
