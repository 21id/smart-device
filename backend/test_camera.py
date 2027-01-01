import hashlib
import json

import pytest
from fastapi.testclient import TestClient

import camera
import identity
import main
import store

SUBJ = "a" * 24
JPEG = b"\xff\xd8\xff" + b"0" * 100


def sha(t):
    return hashlib.sha256(t.encode()).hexdigest()


@pytest.fixture
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("SMART_DB", str(tmp_path / "cam.db"))
    monkeypatch.setenv("SMART_SETTINGS", json.dumps({
        "campuses": [{"id": "a", "name": "A", "timezone": "UTC", "durations": [30, 60]}],
        "devices": [{"id": 1, "campus": "a", "token_sha256": sha("dev"), "rooms": [], "camera_ids": ["k1"]}],
        "cameras": [{"id": "k1", "token_sha256": sha("cam1"), "room_id": 1, "door_id": "d1"},
                    {"id": "k2", "token_sha256": sha("cam2"), "room_id": 1, "door_id": ""}],
    }))
    monkeypatch.setattr(camera, "clock", lambda: env.now)
    env.now = 1000.0
    env.seen = {"status": "approved", "subject": SUBJ, "nickname": "alex"}
    env.calls = []
    env.roster = ["alex"]
    env.applied = []
    env.allow = True

    def room_frame(jpeg, cid, h, v, mode, cands):
        env.calls.append((cid, h, v, mode, list(cands), len(jpeg)))
        if isinstance(env.seen, Exception):
            raise env.seen
        return env.seen

    monkeypatch.setattr(identity, "room_frame", room_frame)
    monkeypatch.setattr(store, "camera_roster", lambda room: env.roster)
    monkeypatch.setattr(store, "camera_apply",
                        lambda room, s, n, button, event_id=None: env.applied.append((room, s, n, button)) or env.allow)
    camera._cameras.clear()
    with TestClient(main.app, base_url="https://t") as c:
        env.client = c
        yield env


n = [0]


def send(env, token="cam1", room="1", door="d1", mode="auto", data=JPEG, nonce=None, **extra):
    n[0] += 1
    env.now += 1
    h = {"Authorization": "Bearer " + token, "Content-Type": "image/jpeg", "X-Room-Id": room,
         "X-Door-Id": door, "X-Mode": mode, "X-Nonce": nonce or "%032x" % n[0]} | extra
    return env.client.post("/v1/camera/frame", content=data, headers=h)


def test_auth_scope_and_binding(env):
    assert send(env, token="bad").status_code == 401
    assert send(env, room="2").status_code == 403  # room comes from settings, not the client
    assert send(env, door="other").status_code == 403
    assert not env.calls


def test_approved_unlocks_only_with_door_and_after_roster_recheck(env):
    r = send(env, nonce="ab" * 16)
    assert r.json() == {"status": "approved", "unlock": True, "nonce": "ab" * 16}
    assert r.headers["cache-control"] == "no-store"
    assert env.calls[0][4] == ["alex"] and env.applied == [(1, SUBJ, "alex", False)]
    r = send(env, token="cam2", door="")
    assert r.json()["status"] == "approved" and r.json()["unlock"] is False  # door disabled


def test_not_authorized_or_outside_roster_denied(env):
    env.allow = False
    assert send(env).json()["unlock"] is False
    env.now += 10
    env.allow = True
    env.seen = {"status": "approved", "subject": SUBJ, "nickname": "mallory"}
    r = send(env).json()
    assert r["status"] == "denied" and r["unlock"] is False


def test_nonce_replay_and_rate_and_cooldown(env):
    assert send(env, nonce="cd" * 16).status_code == 200
    assert send(env, nonce="cd" * 16).status_code == 409
    r = send(env)
    assert r.json()["status"] == "idle"  # unlock cooldown: no new decision
    assert len(env.calls) == 1


def test_input_limits_and_fail_closed(env):
    assert send(env, data=JPEG + b"0" * 140000).status_code == 413
    assert send(env, data=b"nope").status_code == 415
    assert send(env, nonce="zz").status_code == 422
    assert send(env, **{"Content-Type": "text/plain"}).status_code == 415
    assert send(env, mode="x").status_code == 422
    env.seen = identity.RoomUnavailable()
    assert send(env).status_code == 503
    assert not env.applied


def test_timeout_before_commit_has_no_side_effects(env, monkeypatch):
    import threading
    release = threading.Event()
    orig = identity.room_frame

    def slow(*a):
        r = orig(*a)
        release.wait(5)
        return r

    monkeypatch.setattr(identity, "room_frame", slow)
    monkeypatch.setattr(camera, "DEADLINE", 0.2)
    r = send(env)
    release.set()
    assert r.status_code == 504
    import time
    time.sleep(0.3)  # let the worker finish; it must not mutate
    assert not env.applied
    assert camera._slots.acquire(blocking=False)  # slot released
    camera._slots.release()


def test_companion_checkin_gets_result_via_poll(env, monkeypatch):
    class Fake:
        SlowDown = identity.SlowDown
        begin = staticmethod(lambda: (object(), "https://id/qr", 0, 60))
        poll = staticmethod(lambda s: ("pending", None, None))
        cancel = staticmethod(lambda s: None)

    monkeypatch.setattr(main, "identity", Fake)
    monkeypatch.setattr(store, "apply", lambda did, action, s, d: "approved" if s == SUBJ else "denied")
    h = {"Authorization": "Bearer dev"}
    body = {"room_id": 1, "action": "checkin", "event_id": 5}
    assert env.client.post("/v1/actions", json={**body, "action": "cancel", "cameras": [
        {"id": "k1", "horizontal": 50, "vertical": 50}]}, headers=h).status_code == 422
    assert env.client.post("/v1/actions", json={**body, "cameras": [
        {"id": "k2", "horizontal": 50, "vertical": 50}]}, headers=h).status_code == 403
    aid = env.client.post("/v1/actions", json={**body, "cameras": [
        {"id": "k1", "horizontal": 40, "vertical": 30}]}, headers=h).json()["id"]
    env.seen = {"status": "approved", "subject": "b" * 24, "nickname": "bob"}
    env.roster = ["alex", "bob"]
    send(env)  # someone else is recognised: action stays pending
    assert env.client.post(f"/v1/actions/{aid}/poll", headers=h).json()["status"] == "pending"
    env.now += 10
    env.seen = {"status": "approved", "subject": SUBJ, "nickname": "alex"}
    send(env)
    assert env.calls[-1][1:4] == (40, 30, "button")
    assert env.client.post(f"/v1/actions/{aid}/poll", headers=h).json()["status"] == "approved"


def test_revoked_camera_binding_stops_companion_checkin(env, monkeypatch):
    class Fake:
        SlowDown = identity.SlowDown
        begin = staticmethod(lambda: (object(), "https://id/qr", 0, 60))
        poll = staticmethod(lambda s: ("pending", None, None))
        cancel = staticmethod(lambda s: None)

    monkeypatch.setattr(main, "identity", Fake)
    applied = []
    monkeypatch.setattr(store, "apply", lambda did, action, s, d: applied.append(s) or "approved")
    h = {"Authorization": "Bearer dev"}
    aid = env.client.post("/v1/actions", json={"room_id": 1, "action": "checkin", "event_id": 5, "cameras": [
        {"id": "k1", "horizontal": 40, "vertical": 30}]}, headers=h).json()["id"]
    monkeypatch.setattr(store, "camera_allowed", lambda *a: False)
    env.seen = {"status": "approved", "subject": SUBJ, "nickname": "alex"}
    env.roster = ["alex"]
    send(env)
    assert not applied
    assert env.client.post(f"/v1/actions/{aid}/poll", headers=h).json()["status"] == "pending"


REASONS = ["face_recognition_refused", "face_not_enrolled", "student_blocked"]


@pytest.fixture
def named(env, monkeypatch):
    """A real booking and the web-app answering the named face check with `env.reason`."""
    import httpx
    import time
    monkeypatch.setenv("ROOM_IDENTITY_URL", "https://app.test")
    monkeypatch.setenv("ROOM_IDENTITY_TOKEN", "I" * 40)
    env.asked, env.reason = [], REASONS[0]

    def web_app(req):
        env.asked.append((req.url.path, json.loads(req.content)["nickname"]))
        if env.reason is None:
            return httpx.Response(200, json={"subject": SUBJ, "nickname": "alex"})
        return httpx.Response(409, json={"code": env.reason, "message": "server text"})

    monkeypatch.setattr(identity, "_client", httpx.Client(transport=httpx.MockTransport(web_app)))
    monkeypatch.setattr(identity, "begin", lambda: (identity.State("", "", None, 0), "https://id/qr", 0, 60))
    main._actions.clear()
    room = store.add_room("a", "Room", "L1", 4)
    con = store._db()
    now = int(time.time())
    env.event = con.execute(
        "INSERT INTO events(room_id,start,end,title,subject,display,created) VALUES(?,?,?,?,?,?,?)",
        (room, now, now + 1800, "Alex", SUBJ, "alex", now)).lastrowid
    con.close()

    def checkin(**body):
        camera_ref = [{"id": "k1", "horizontal": 50, "vertical": 50}]
        r = env.client.post("/v1/actions", headers={"Authorization": "Bearer dev"}, json={
            "room_id": room, "action": "checkin", "event_id": env.event, "cameras": camera_ref} | body)
        assert r.status_code == 200, r.text
        return r.json()

    env.checkin = checkin
    return env


@pytest.mark.parametrize("reason", [*REASONS, "something_new"])
def test_the_public_screen_never_learns_the_reason(named, caplog, reason):
    caplog.set_level("DEBUG")
    named.reason = reason
    out = named.checkin()
    assert out["qr"] == "https://id/qr"
    assert out["face"] == {"code": "camera_unavailable", "text":
                           "Camera check-in is not available for this booking. Scan the QR."}
    assert reason not in json.dumps(out) and "alex" not in json.dumps(out)
    assert named.asked == [("/api/room-identity/resolve", "alex")]
    assert not [r for r in caplog.records if "alex" in r.getMessage() or reason in r.getMessage()]


def test_a_slow_check_does_not_hold_up_the_qr(named, monkeypatch):
    import threading
    import time
    release = threading.Event()
    monkeypatch.setattr(identity, "face_access", lambda nick: release.wait(5) and {"ok": False})
    began = time.monotonic()
    out = named.checkin()
    took = time.monotonic() - began
    release.set()
    assert out["qr"] == "https://id/qr" and out["face"] is None
    assert took < 1.5


def test_no_face_note_when_the_camera_can_be_used_or_is_not_used(named):
    named.reason = None
    assert named.checkin()["face"] is None
    named.asked.clear()
    assert named.checkin(cameras=[])["face"] is None
    assert named.checkin(event_id=999)["face"] is None
    assert not named.asked


def test_a_shared_booking_never_says_who_refused(named):
    store.participant_add(named.event, "b" * 24, "bob")
    assert named.checkin()["face"] is None and not named.asked


def test_a_booking_without_a_nickname_is_not_asked_about(named):
    con = store._db()
    con.execute("UPDATE events SET display='21ID card ····aaaa'")
    con.close()
    assert named.checkin()["face"] is None and not named.asked


def test_a_roster_scan_never_says_who_refused(named):
    named.checkin()
    named.asked.clear()
    for status in ("idle", "denied"):
        named.seen = {"status": status}
        body = send(named, nonce=("ab" if status == "idle" else "cd") * 16).json()
        assert set(body) == {"status", "unlock", "nonce"} and body["status"] == status
    assert not named.asked
