import importlib
import json
import os
import sys
import tempfile
import threading
import types
from datetime import datetime, timezone

import pytest
from fastapi import FastAPI, Header, HTTPException
from fastapi.testclient import TestClient

import store

NOW = 1_800_000_000  # fixed clock
SUBJ = {"alice": "a" * 24, "bob": "b" * 24}


def _stub():
    def optional_user(x_user: str = Header("")):
        if not x_user:
            return None
        n, _, adm = x_user.partition(":")
        return {"subject": SUBJ[n], "nickname": n, "admin": adm == "admin"}

    def require_user(x_user: str = Header("")):
        u = optional_user(x_user)
        if u is None:
            raise HTTPException(401, "login required")
        return u

    def require_admin(x_user: str = Header("")):
        u = require_user(x_user)
        if not u["admin"]:
            raise HTTPException(403, "admin only")
        return u

    m = types.ModuleType("sessions")
    m.optional_user, m.require_user, m.require_admin = optional_user, require_user, require_admin
    return m


@pytest.fixture
def env(monkeypatch):
    d = tempfile.mkdtemp()
    monkeypatch.setenv("SMART_DB", os.path.join(d, "s.db"))
    monkeypatch.setenv("SMART_SETTINGS", "")  # empty config: no campuses, no devices
    monkeypatch.setattr(store, "clock", lambda: NOW)
    monkeypatch.setitem(sys.modules, "sessions", _stub())
    monkeypatch.delitem(sys.modules, "site_booking", raising=False)
    store.init()
    sb = importlib.import_module("site_booking")
    app = FastAPI()
    app.include_router(sb.router)
    c = TestClient(app)
    monkeypatch.setattr(sb.admin, "resolve", lambda n: {"subject": SUBJ[n], "nickname": n} if n in SUBJ else (_ for _ in ()).throw(ValueError("no verified student with that nickname")))
    yield c
    monkeypatch.delitem(sys.modules, "site_booking", raising=False)


ADM = {"X-User": "alice:admin"}
U1, U2 = {"X-User": "alice"}, {"X-User": "bob"}


def setup_room(c):
    assert c.post("/site/campuses", headers=ADM, json={"id": "kzn", "name": "Kazan", "timezone": "Europe/Moscow"}).json()["ok"]
    r = c.post("/site/rooms", headers=ADM, json={"campus": "kzn", "name": "R1", "location": "L1", "capacity": 4})
    return r.json()["id"]


def day_of(ts, tz="Europe/Moscow"):
    from zoneinfo import ZoneInfo
    return datetime.fromtimestamp(ts, ZoneInfo(tz)).date().isoformat()


def test_empty_config_and_campus_persist(env):
    assert store.site_campuses() == []
    setup_room(env)
    assert store.site_campuses() == [{"id": "kzn", "name": "Kazan", "timezone": "Europe/Moscow"}]
    store.init()  # reload from the database
    assert store.site_campuses()[0]["timezone"] == "Europe/Moscow"
    assert env.post("/site/campuses", headers=ADM, json={"id": "kzn", "name": "x", "timezone": "UTC"}).status_code == 422
    assert env.post("/site/campuses", headers=ADM, json={"id": "q", "name": "x", "timezone": "No/Zone"}).status_code == 422


def test_admin_guards(env):
    body = {"id": "x", "name": "X", "timezone": "UTC"}
    assert env.post("/site/campuses", json=body).status_code == 401
    assert env.post("/site/campuses", headers=U1, json=body).status_code == 403
    rid = setup_room(env)
    for method, path, js in [("post", "/site/rooms", {"campus": "kzn", "name": "n", "location": "l", "capacity": 1}),
                             ("post", "/site/grants", {"room_id": rid, "nickname": "bob", "action": "add"}),
                             ("post", "/site/participants", {"event_id": 1, "nickname": "bob", "action": "add"}),
                             ("get", f"/site/grants?room_id={rid}", None)]:
        kw = {"json": js} if js else {}
        assert getattr(env, method)(path, **kw).status_code == 401
        assert getattr(env, method)(path, headers=U2, **kw).status_code == 403


def test_book_schedule_and_owner_only_cancel(env):
    rid = setup_room(env)
    day = day_of(NOW + 3600)
    s = env.get(f"/site/schedule?room_id={rid}&day={day}").json()
    slot = next(x for x in s["slots"] if x["start"] > NOW + 600)
    assert 60 in slot["durations"]
    r = env.post("/site/bookings", headers=U1, json={"room_id": rid, "start": slot["start"], "duration": 60})
    assert r.status_code == 200
    anon = env.get(f"/site/schedule?room_id={rid}&day={day}").json()
    assert [e["mine"] for e in anon["events"]] == [False] and set(anon["events"][0]) == {"id", "start", "end", "mine"}
    assert env.get(f"/site/schedule?room_id={rid}&day={day}", headers=U1).json()["events"][0]["mine"] is True
    assert env.get(f"/site/schedule?room_id={rid}&day={day}", headers=U2).json()["events"][0]["mine"] is False
    assert all(not (x["start"] < slot["start"] + 3600 and x["start"] + 1800 > slot["start"]) for x in anon["slots"])
    eid = anon["events"][0]["id"]
    assert env.delete(f"/site/bookings/{eid}", headers=U2).status_code == 404
    assert env.delete(f"/site/bookings/{eid}").status_code == 401
    assert env.delete(f"/site/bookings/{eid}", headers=U1).status_code == 200
    assert env.get(f"/site/schedule?room_id={rid}&day={day}").json()["events"] == []
    assert env.delete(f"/site/bookings/{eid}", headers=U1).status_code == 404


def test_rules_denied_and_conflict(env):
    rid = setup_room(env)
    t = NOW + 3600
    ok = lambda h, start, dur=60, room=rid: env.post("/site/bookings", headers=h, json={"room_id": room, "start": start, "duration": dur}).status_code
    assert ok(U1, t, 45) == 403          # duration not allowed
    assert ok(U1, NOW - 7200) == 403     # already over
    assert ok(U1, NOW + 15 * 86400) == 403  # too far ahead
    assert ok(U1, t, 60, 999) == 403     # unknown room
    assert ok(U1, t) == 200
    assert ok(U2, t + 1800) == 409       # room overlap
    assert ok(U1, t + 7200) == 200 and ok(U1, t + 14400) == 200
    assert ok(U1, t + 21600) == 403      # max 3 active
    assert env.post("/site/bookings", json={"room_id": rid, "start": t, "duration": 60}).status_code == 401


def test_concurrent_booking_one_winner(env):
    rid = setup_room(env)
    t = NOW + 3600
    out = []

    def go(h):
        out.append(env.post("/site/bookings", headers=h, json={"room_id": rid, "start": t, "duration": 60}).status_code)
    th = [threading.Thread(target=go, args=(U1 if i % 2 else U2,)) for i in range(8)]
    [x.start() for x in th]
    [x.join() for x in th]
    assert sorted(out).count(200) == 1 and set(out) <= {200, 409}


def test_concurrent_per_user_limit(env):
    rid = setup_room(env)
    out = []

    def go(i):
        out.append(env.post("/site/bookings", headers=U1, json={"room_id": rid, "start": NOW + 3600 * (2 * i + 1), "duration": 60}).status_code)
    th = [threading.Thread(target=go, args=(i,)) for i in range(8)]
    [x.start() for x in th]
    [x.join() for x in th]
    assert out.count(200) == 3


def test_race_cancel_vs_foreign_cancel(env):
    rid = setup_room(env)
    env.post("/site/bookings", headers=U1, json={"room_id": rid, "start": NOW + 3600, "duration": 60})
    eid = env.get(f"/site/schedule?room_id={rid}&day={day_of(NOW + 3600)}").json()["events"][0]["id"]
    out = []
    th = [threading.Thread(target=lambda h=h: out.append(env.delete(f"/site/bookings/{eid}", headers=h).status_code))
          for h in [U1, U2, U2, U1]]
    [x.start() for x in th]
    [x.join() for x in th]
    assert out.count(200) == 1


def test_grants_and_participants(env):
    rid = setup_room(env)
    env.post("/site/bookings", headers=U1, json={"room_id": rid, "start": NOW + 3600, "duration": 60})
    eid = env.get(f"/site/schedule?room_id={rid}&day={day_of(NOW + 3600)}").json()["events"][0]["id"]
    g = {"room_id": rid, "nickname": "bob", "action": "add"}
    assert env.post("/site/grants", headers=ADM, json=g).status_code == 200
    assert env.get(f"/site/grants?room_id={rid}", headers=ADM).json() == {"grants": ["bob"]}
    assert env.post("/site/grants", headers=ADM, json={**g, "nickname": "ghost"}).status_code == 422
    assert env.post("/site/grants", headers=ADM, json={**g, "action": "remove"}).status_code == 200
    assert env.post("/site/grants", headers=ADM, json={**g, "action": "remove"}).status_code == 422
    p = {"event_id": eid, "nickname": "bob", "action": "add"}
    assert env.post("/site/participants", headers=ADM, json=p).status_code == 200
    assert store.camera_roster(rid) == []  # not yet in entry window
    assert env.post("/site/participants", headers=ADM, json={**p, "action": "remove"}).status_code == 200
    assert env.post("/site/participants", headers=ADM, json={**p, "event_id": 999}).status_code == 422
