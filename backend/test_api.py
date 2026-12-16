import hashlib
import json
import threading
import time

import pytest
from fastapi.testclient import TestClient

import main
import store


class SlowDown(Exception):
    pass


class FakeIdentity:
    SlowDown = SlowDown

    def __init__(self):
        self.result = ("pending", None, None)
        self.cancelled = []
        self.raise_slow = False

    def begin(self):
        return object(), "https://id.example/qr", 0, 60

    def poll(self, state):
        if self.raise_slow:
            raise SlowDown()
        return self.result

    def finish(self, state, exchange, response):
        return self.result

    def start(self, state, uid, challenge):
        return {"exchange": "E1", "command": "00A4"}

    def cancel(self, state):
        self.cancelled.append(state)


@pytest.fixture
def env(tmp_path, monkeypatch):
    sha = lambda t: hashlib.sha256(t.encode()).hexdigest()
    monkeypatch.setenv("SMART_DB", str(tmp_path / "api.db"))
    monkeypatch.setenv("SMART_SETTINGS", json.dumps({
        "campuses": [{"id": "a", "name": "A", "timezone": "UTC", "durations": [30, 60]},
                     {"id": "b", "name": "B", "timezone": "UTC", "durations": [30, 60]}],
        "devices": [{"id": 1, "campus": "a", "token_sha256": sha("tok-a"), "rooms": []},
                    {"id": 2, "campus": "b", "token_sha256": sha("tok-b"), "rooms": []}]}))
    store.init()
    store.add_room("a", "Room A", "L1", 4)
    store.add_room("b", "Room B", "L2", 4)
    fake = FakeIdentity()
    monkeypatch.setattr(main, "identity", fake)
    main._actions.clear()
    main._reserved.clear()
    client = TestClient(main.app)
    return client, fake, {"Authorization": "Bearer tok-a"}, {"Authorization": "Bearer tok-b"}


def room_id(c, h):
    return c.get("/v1/schedule", headers=h).json()["rooms"][0]["id"]


def report(c, h):
    """Request body reporting a real event (created directly in the store) in the device's room."""
    r = room_id(c, h)
    dev_tok = h["Authorization"].split()[1]
    dev = store.device(dev_tok)
    evs = c.get("/v1/schedule", headers=h).json()["rooms"][0]["events"]
    if not evs:
        assert store.apply(dev, {"action": "book", "room_id": r, "start": int(time.time()) + 3600 + 7200 * (ord(h["Authorization"][-1]) % 50),
                                 "duration": 60}, "seed-" + dev_tok, "Seed " + dev_tok) == "approved"
        evs = c.get("/v1/schedule", headers=h).json()["rooms"][0]["events"]
    return {"room_id": r, "action": "report", "event_id": evs[0]["id"]}


def test_requires_token(env):
    c, *_ = env
    assert c.get("/v1/schedule").status_code == 401
    assert c.get("/v1/schedule", headers={"Authorization": "Bearer nope"}).status_code == 401


def test_approved_applies_once(env):
    c, f, h, _ = env
    r = room_id(c, h)
    start = int(time.time()) + 3600
    a = c.post("/v1/actions", headers=h,
               json={"room_id": r, "action": "book", "start": start, "duration": 60}).json()
    assert a["qr"]
    assert c.post(f"/v1/actions/{a['id']}/poll", headers=h).json() == {"status": "pending"}
    assert c.get("/v1/schedule", headers=h).json()["rooms"][0]["events"] == []
    f.result = ("approved", "sub", "Name")
    for _ in range(3):
        assert c.post(f"/v1/actions/{a['id']}/poll", headers=h).json() == {"status": "approved"}
    ev = c.get("/v1/schedule", headers=h).json()["rooms"][0]["events"]
    assert len(ev) == 1 and ev[0]["start"] == start and ev[0]["owner"] == "Name"
    assert ev[0]["end"] == start + 3600


def test_conflict_from_db(env):
    c, f, h, _ = env
    r = room_id(c, h)
    start = int(time.time()) + 3600
    body = {"room_id": r, "action": "book", "start": start, "duration": 60}
    f.result = ("approved", "u1", "One")
    a1 = c.post("/v1/actions", headers=h, json=body).json()
    assert c.post(f"/v1/actions/{a1['id']}/poll", headers=h).json() == {"status": "approved"}
    f.result = ("approved", "u2", "Two")
    a2 = c.post("/v1/actions", headers=h, json=body).json()
    assert c.post(f"/v1/actions/{a2['id']}/poll", headers=h).json() == {"status": "conflict"}
    assert len(c.get("/v1/schedule", headers=h).json()["rooms"][0]["events"]) == 1


def test_isolation(env):
    c, f, h1, h2 = env
    r = room_id(c, h1)
    a = c.post("/v1/actions", headers=h1, json=report(c, h1)).json()
    assert c.post(f"/v1/actions/{a['id']}/poll", headers=h2).status_code == 404
    assert c.delete(f"/v1/actions/{a['id']}", headers=h2).status_code == 404


def test_cancel(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    assert c.delete(f"/v1/actions/{a['id']}", headers=h).status_code == 204
    assert len(f.cancelled) == 1
    assert c.post(f"/v1/actions/{a['id']}/poll", headers=h).status_code == 404


def test_expiry(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    main._actions[a["id"]].deadline = 0
    assert c.post(f"/v1/actions/{a['id']}/poll", headers=h).json() == {"status": "expired"}


def test_slowdown(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    f.raise_slow = True
    r = c.post(f"/v1/actions/{a['id']}/poll", headers=h)
    assert r.status_code == 429 and "retry-after" in r.headers


def test_card_flow_denied(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    s = c.post(f"/v1/actions/{a['id']}/card/start", headers=h, json={"uid": "04AA", "challenge": "FF"})
    assert s.json() == {"exchange": "E1", "command": "00A4"}
    f.result = ("denied", None, None)
    r = c.post(f"/v1/actions/{a['id']}/card/finish", headers=h, json={"exchange": "E1", "response": "9000"})
    assert r.json() == {"status": "denied"}


@pytest.mark.parametrize("body", [
    {"action": "book"}, {"action": "book", "start": 1}, {"action": "book", "start": 1, "duration": 0},
    {"action": "book", "start": 1, "duration": 30, "event_id": 1},
    {"action": "checkin"}, {"action": "cancel", "event_id": 1, "start": 5},
    {"action": "report"}, {"action": "report", "event_id": 1, "start": 5}, {"action": "report", "event_id": 1, "extra": 1}])
def test_invalid_fields_rejected_before_begin(env, body):
    c, f, h, _ = env
    began = []
    f.begin = lambda: began.append(1)
    assert c.post("/v1/actions", headers=h, json={"room_id": room_id(c, h), **body}).status_code == 422
    assert not began and not main._actions


def test_pending_cap_per_device(env):
    c, f, h, h2 = env
    mk = lambda hh: c.post("/v1/actions", headers=hh, json=report(c, hh))
    for _ in range(main.MAX_PENDING):
        assert mk(h).status_code == 200
    assert mk(h).status_code == 429
    assert mk(h2).status_code == 200


def test_concurrent_begin_bounded(env):
    from concurrent.futures import ThreadPoolExecutor
    c, f, h, _ = env
    body = report(c, h)
    gate = threading.Barrier(2, timeout=0.3)
    orig = f.begin
    def slow():
        try:
            gate.wait()
        except threading.BrokenBarrierError:
            pass
        return orig()
    f.begin = slow
    with ThreadPoolExecutor(main.MAX_PENDING * 3) as ex:
        codes = list(ex.map(lambda _: c.post("/v1/actions", headers=h,
                    json=body).status_code, range(main.MAX_PENDING * 3)))
    assert codes.count(200) == main.MAX_PENDING


def test_card_start_limit(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    codes = [c.post(f"/v1/actions/{a['id']}/card/start", headers=h,
                    json={"uid": "04AA", "challenge": "FF"}).status_code
             for _ in range(main.MAX_CARD_STARTS + 1)]
    assert codes == [200] * main.MAX_CARD_STARTS + [429]


def test_abandoned_expired_on_sweep(env):
    c, f, h, _ = env
    a = c.post("/v1/actions", headers=h, json=report(c, h)).json()
    main._actions[a["id"]].deadline = 0
    c.get("/v1/schedule", headers=h)
    c.post("/v1/actions", headers=h, json=report(c, h))
    assert main._actions[a["id"]].status == "expired" and len(f.cancelled) == 1


def test_apply_error_not_reapplied(env, monkeypatch):
    c, f, h, _ = env
    calls = []
    def boom(*a):
        calls.append(1)
        raise RuntimeError("db")
    body = report(c, h)
    monkeypatch.setattr(main.store, "apply", boom)
    a = c.post("/v1/actions", headers=h, json=body).json()
    f.result = ("approved", "s", "S")
    with pytest.raises(RuntimeError):
        c.post(f"/v1/actions/{a['id']}/poll", headers=h)
    assert c.post(f"/v1/actions/{a['id']}/poll", headers=h).json() == {"status": "conflict"}
    assert len(calls) == 1


def test_cameras_cap_is_eight_and_only_for_checkin(env):
    c, _, a, _ = env
    r = room_id(c, a)
    cams = [{"id": f"c{i}", "horizontal": 60, "vertical": 60} for i in range(9)]
    assert c.post("/v1/actions", headers=a, json={"room_id": r, "action": "checkin", "event_id": 1,
                                                  "cameras": cams}).status_code == 422
    body = report(c, a)
    body["cameras"] = cams[:1]
    assert c.post("/v1/actions", headers=a, json=body).status_code == 422


def test_unallowed_camera_rejected_without_leaving_pending(env):
    c, _, a, _ = env
    r = room_id(c, a)
    res = c.post("/v1/actions", headers=a, json={"room_id": r, "action": "checkin", "event_id": 1,
                                                 "cameras": [{"id": "nope", "horizontal": 60, "vertical": 60}]})
    assert res.status_code == 403
    assert not main._actions
