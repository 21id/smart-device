import base64
import json
import os
import tempfile

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

import store

TOKEN = "t" * 24
AUTH = {"Authorization": "Basic " + base64.b64encode(b"admin:" + TOKEN.encode()).decode()}


@pytest.fixture
def client(monkeypatch):
    d = tempfile.mkdtemp()
    monkeypatch.setenv("SMART_DB", os.path.join(d, "a.db"))
    monkeypatch.setenv("SMART_SETTINGS", json.dumps(
        {"campuses": [{"id": "a", "name": "Camp <A>", "timezone": "UTC", "durations": [30]}], "devices": []}))
    monkeypatch.setenv("SMART_ADMIN_TOKEN", TOKEN)
    store.init()
    import admin
    app = FastAPI()
    app.include_router(admin.router)
    return TestClient(app)


def csrf_of(c):
    r = c.get("/admin", headers=AUTH)
    assert r.status_code == 200
    return c.cookies["smart_csrf"]


def test_requires_auth(client):
    assert client.get("/admin").status_code == 401
    bad = {"Authorization": "Basic " + base64.b64encode(b"a:wrong").decode()}
    assert client.get("/admin", headers=bad).status_code == 401
    assert client.post("/admin/rooms", data={}).status_code == 401


def test_disabled_without_token(client, monkeypatch):
    monkeypatch.delenv("SMART_ADMIN_TOKEN")
    assert client.get("/admin", headers=AUTH).status_code == 503


def test_create_and_escape(client):
    t = csrf_of(client)
    r = client.post("/admin/rooms", headers=AUTH, follow_redirects=False,
                    data={"csrf": t, "campus": "a", "name": "<b>X</b>", "location": "L&1", "capacity": "5"})
    assert r.status_code == 303
    html = client.get("/admin", headers=AUTH).text
    assert "&lt;b&gt;X&lt;/b&gt;" in html and "<b>X</b>" not in html and "Camp &lt;A&gt;" in html
    assert len(store.rooms()) == 1


def test_csrf_enforced(client):
    csrf_of(client)
    r = client.post("/admin/rooms", headers=AUTH,
                    data={"csrf": "forged", "campus": "a", "name": "n", "location": "l", "capacity": "5"})
    assert r.status_code == 403 and store.rooms() == []


def test_invalid(client):
    t = csrf_of(client)
    for cap in ("0", "x", ""):
        r = client.post("/admin/rooms", headers=AUTH,
                        data={"csrf": t, "campus": "a", "name": "n", "location": "l", "capacity": cap})
        assert r.status_code == 422
    r = client.post("/admin/rooms", headers=AUTH,
                    data={"csrf": t, "campus": "zz", "name": "n", "location": "l", "capacity": "3"})
    assert r.status_code == 422 and store.rooms() == []


SUB = "a" * 24


def _verified(monkeypatch, nick="alice", subject=SUB):
    import admin
    monkeypatch.setattr(admin, "resolve", lambda n: {"subject": subject, "nickname": n}
                        if n == nick else (_ for _ in ()).throw(ValueError("no verified student with that nickname")))


def test_grant_add_remove(client, monkeypatch):
    _verified(monkeypatch)
    rid = store.add_room("a", "R", "L", 5)
    t = csrf_of(client)
    r = client.post("/admin/grants", headers=AUTH, follow_redirects=False,
                    data={"csrf": t, "op": "add", "room_id": str(rid), "nickname": "alice"})
    assert r.status_code == 303 and store.grants(rid) == [{"subject": SUB, "nickname": "alice"}]
    assert SUB in client.get("/admin", headers=AUTH).text
    r = client.post("/admin/grants", headers=AUTH, follow_redirects=False,
                    data={"csrf": t, "op": "remove", "room_id": str(rid), "subject": SUB})
    assert r.status_code == 303 and store.grants(rid) == []


def test_grant_unverified_and_csrf(client, monkeypatch):
    _verified(monkeypatch)
    rid = store.add_room("a", "R", "L", 5)
    t = csrf_of(client)
    r = client.post("/admin/grants", headers=AUTH,
                    data={"csrf": t, "op": "add", "room_id": str(rid), "nickname": "bob"})
    assert r.status_code == 422 and store.grants(rid) == []
    r = client.post("/admin/grants", headers=AUTH,
                    data={"csrf": "x", "op": "add", "room_id": str(rid), "nickname": "alice"})
    assert r.status_code == 403 and store.grants(rid) == []
    assert client.post("/admin/grants", data={}).status_code == 401


def test_participants_unknown_event(client, monkeypatch):
    _verified(monkeypatch)
    t = csrf_of(client)
    r = client.post("/admin/participants", headers=AUTH,
                    data={"csrf": t, "op": "add", "event_id": "999", "nickname": "alice"})
    assert r.status_code == 422


def test_resolve_requires_secure_url(monkeypatch):
    import admin
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "k" * 32)
    monkeypatch.setenv("ROOM_IDENTITY_URL", "http://example.com")
    with pytest.raises(ValueError):
        admin.resolve("alice")


def test_resolve_strict_reply(monkeypatch):
    import admin
    import identity
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "k" * 32)
    monkeypatch.setenv("ROOM_IDENTITY_URL", "http://127.0.0.1:1")
    import httpx

    def mk(body):
        return httpx.Client(transport=httpx.MockTransport(lambda req: httpx.Response(200, json=body)))
    monkeypatch.setattr(identity, "_http", lambda: mk({"subject": SUB, "nickname": "alice"}))
    assert admin.resolve("alice") == {"subject": SUB, "nickname": "alice"}
    monkeypatch.setattr(identity, "_http", lambda: mk({"subject": "bad", "nickname": "alice"}))
    with pytest.raises(ValueError):
        admin.resolve("alice")


def test_settings_cameras_preserved(monkeypatch):
    d = tempfile.mkdtemp()
    monkeypatch.setenv("SMART_DB", os.path.join(d, "b.db"))
    monkeypatch.setenv("SMART_SETTINGS", json.dumps({
        "campuses": [{"id": "a", "name": "A", "timezone": "UTC", "durations": [30]}],
        "devices": [{"id": 1, "campus": "a", "token_sha256": "0" * 64, "rooms": [], "camera_ids": ["c1"]}],
        "cameras": [{"id": "c1", "token_sha256": "1" * 64, "room_id": 1, "door_id": "d"}]}))
    store.init()
    store.add_room("a", "R", "L", 5)
    assert store.camera_allowed(1, "c1", 1) and store.camera_info("c1") == {"room_id": 1, "door_id": "d"}
