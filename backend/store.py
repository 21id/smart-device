"""SQLite store for smart-device room bookings. Env: SMART_SETTINGS (JSON path or inline JSON), SMART_DB."""
import hashlib
import hmac
import json
import os
import re
import sqlite3
import time
from datetime import datetime
from zoneinfo import ZoneInfo

clock = time.time  # overridable in tests

DEFAULTS = {
    "durations": [30, 60, 90, 120],
    "max_active_per_user": 3,
    "max_advance_days": 14,
    "checkin_before_min": 10,
    "checkin_after_min": 15,
    "report_cooldown_min": 30,
    "history_hours": 12,
}

SCHEMA = """
CREATE TABLE IF NOT EXISTS rooms(
  id INTEGER PRIMARY KEY AUTOINCREMENT, campus TEXT NOT NULL, name TEXT NOT NULL,
  location TEXT NOT NULL, capacity INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY AUTOINCREMENT, room_id INTEGER NOT NULL REFERENCES rooms(id),
  start INTEGER NOT NULL, end INTEGER NOT NULL, title TEXT NOT NULL,
  subject TEXT NOT NULL, display TEXT NOT NULL,
  cancelled INTEGER NOT NULL DEFAULT 0, checked_in INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS ev_room ON events(room_id, start);
CREATE INDEX IF NOT EXISTS ev_subj ON events(subject, end);
CREATE TABLE IF NOT EXISTS reports(
  id INTEGER PRIMARY KEY AUTOINCREMENT, room_id INTEGER NOT NULL,
  device_id INTEGER NOT NULL, subject TEXT NOT NULL, display TEXT NOT NULL,
  created INTEGER NOT NULL, event_id INTEGER REFERENCES events(id));
CREATE INDEX IF NOT EXISTS rep_subj ON reports(subject, room_id, created);
CREATE TABLE IF NOT EXISTS participants(
  event_id INTEGER NOT NULL REFERENCES events(id), subject TEXT NOT NULL, nickname TEXT NOT NULL,
  PRIMARY KEY(event_id, subject));
CREATE TABLE IF NOT EXISTS grants(
  room_id INTEGER NOT NULL REFERENCES rooms(id), subject TEXT NOT NULL, nickname TEXT NOT NULL,
  created INTEGER NOT NULL, PRIMARY KEY(room_id, subject));
CREATE TABLE IF NOT EXISTS site_campuses(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, timezone TEXT NOT NULL, created INTEGER NOT NULL);
"""

_campuses = {}
_devices = {}
_cameras = {}
NICK = re.compile(r"^[a-z]{1,8}$")
SUBJECT = re.compile(r"^[a-f0-9]{24}$")


def _load_settings():
    raw = os.environ.get("SMART_SETTINGS", "settings.json")
    if raw.lstrip().startswith("{"):
        data = json.loads(raw)
    elif os.path.exists(raw):
        with open(raw) as f:
            data = json.load(f)
    else:
        data = {}  # empty config: campuses come from the database, no devices
    _campuses.clear()
    _devices.clear()
    _cameras.clear()
    for c in data.get("campuses", []):
        cfg = {**DEFAULTS, **c}
        ZoneInfo(cfg["timezone"])
        if not cfg["durations"] or any(int(d) <= 0 for d in cfg["durations"]):
            raise ValueError("invalid durations for campus " + cfg["id"])
        _campuses[cfg["id"]] = cfg
    for d in data.get("devices", []):
        if d["campus"] not in _campuses:
            raise ValueError("device %s: unknown campus" % d["id"])
        _devices[int(d["id"])] = {
            "campus": d["campus"],
            "hash": d["token_sha256"].lower(),
            "rooms": [int(r) for r in d.get("rooms", [])],
            "camera_ids": [str(x) for x in d.get("camera_ids", [])],
        }
    for c in data.get("cameras", []):
        _cameras[str(c["id"])] = {
            "hash": c["token_sha256"].lower(), "room_id": int(c["room_id"]),
            "door_id": str(c.get("door_id", "")),
        }


def _db():
    con = sqlite3.connect(os.environ.get("SMART_DB", "smart.db"), timeout=30, isolation_level=None)
    con.row_factory = sqlite3.Row
    con.execute("PRAGMA foreign_keys=ON")
    return con


def init():
    _load_settings()
    con = _db()
    try:
        con.execute("PRAGMA journal_mode=WAL")
        con.execute("PRAGMA synchronous=FULL")
        con.executescript(SCHEMA)
        if "event_id" not in [r["name"] for r in con.execute("PRAGMA table_info(reports)")]:
            con.execute("ALTER TABLE reports ADD COLUMN event_id INTEGER REFERENCES events(id)")
        for r in con.execute("SELECT id,name,timezone FROM site_campuses ORDER BY created,id"):
            if r["id"] not in _campuses:  # file config wins over dynamic rows
                _campuses[r["id"]] = {**DEFAULTS, "id": r["id"], "name": r["name"], "timezone": r["timezone"]}
    finally:
        con.close()


def device(token):
    if not isinstance(token, str) or not token:
        return None
    h = hashlib.sha256(token.encode()).hexdigest()
    found = None
    for did, d in _devices.items():  # no early exit: constant-ish time
        if hmac.compare_digest(h, d["hash"]):
            found = did
    return found


def camera(token):
    """Camera id for a bearer token, else None."""
    if not isinstance(token, str) or not token:
        return None
    h = hashlib.sha256(token.encode()).hexdigest()
    found = None
    for cid, c in _cameras.items():
        if hmac.compare_digest(h, c["hash"]):
            found = cid
    return found


def camera_info(camera_id):
    c = _cameras.get(camera_id)
    return {"room_id": c["room_id"], "door_id": c["door_id"]} if c else None


def camera_allowed(device_id, camera_id, room_id):
    d, c = _devices.get(device_id), _cameras.get(camera_id)
    return bool(d and c and camera_id in d["camera_ids"] and c["room_id"] == room_id)


def _room_cfg(con, room_id):
    r = con.execute("SELECT campus FROM rooms WHERE id=?", (room_id,)).fetchone()
    return _campuses[r["campus"]] if r else None


def _current(con, room_id, now):
    """Events of the room inside their entry window (checkin lead time .. end)."""
    cfg = _room_cfg(con, room_id)
    if cfg is None:
        return []
    return con.execute(
        "SELECT * FROM events WHERE room_id=? AND cancelled=0 AND end>? AND start-?<=?",
        (room_id, now, int(cfg["checkin_before_min"]) * 60, now)).fetchall()


def _member(con, ev, subject):
    return ev["subject"] == subject or con.execute(
        "SELECT 1 FROM participants WHERE event_id=? AND subject=?", (ev["id"], subject)).fetchone() is not None


def camera_roster(room_id):
    """Nickname hints for face matching. Authority is re-checked by subject in camera_apply."""
    con = _db()
    try:
        now = int(clock())
        names = set()
        for ev in _current(con, room_id, now):
            d = (ev["display"] or "").lower()
            if NICK.match(d):
                names.add(d)
            names.update(r["nickname"] for r in con.execute(
                "SELECT nickname FROM participants WHERE event_id=?", (ev["id"],)))
        names.update(r["nickname"] for r in con.execute("SELECT nickname FROM grants WHERE room_id=?", (room_id,)))
        return sorted(n for n in names if NICK.match(n))
    finally:
        con.close()


def camera_apply(room_id, subject, nickname, button, event_id=None):
    """Door decision for a camera-recognised stable subject. Auto = entry only; button = meeting check-in."""
    if not isinstance(subject, str) or not SUBJECT.match(subject):
        return False
    con = _db()
    try:
        _tx(con)
        try:
            now = int(clock())
            cfg = _room_cfg(con, room_id)
            evs = [e for e in _current(con, room_id, now) if _member(con, e, subject)]
            if not button:
                ok = bool(evs) or con.execute(
                    "SELECT 1 FROM grants WHERE room_id=? AND subject=?", (room_id, subject)).fetchone() is not None
            else:
                evs = [e for e in evs if not e["checked_in"]
                       and e["start"] - int(cfg["checkin_before_min"]) * 60 <= now <= e["start"] + int(cfg["checkin_after_min"]) * 60
                       and (event_id is None or e["id"] == event_id)]
                ok = len(evs) == 1
                if ok:
                    con.execute("UPDATE events SET checked_in=1 WHERE id=?", (evs[0]["id"],))
        except BaseException:
            con.execute("ROLLBACK")
            raise
        con.execute("COMMIT" if ok else "ROLLBACK")
        return ok
    finally:
        con.close()


def grant_add(room_id, subject, nickname):
    if not SUBJECT.match(subject or "") or not NICK.match(nickname or ""):
        raise ValueError("invalid subject/nickname")
    con = _db()
    try:
        if con.execute("SELECT 1 FROM rooms WHERE id=?", (room_id,)).fetchone() is None:
            raise ValueError("unknown room")
        con.execute("INSERT OR REPLACE INTO grants(room_id,subject,nickname,created) VALUES(?,?,?,?)",
                    (room_id, subject, nickname, int(clock())))
    finally:
        con.close()


def grant_remove(room_id, subject):
    con = _db()
    try:
        return con.execute("DELETE FROM grants WHERE room_id=? AND subject=?", (room_id, subject)).rowcount > 0
    finally:
        con.close()


def grants(room_id):
    con = _db()
    try:
        return [dict(r) for r in con.execute(
            "SELECT subject,nickname FROM grants WHERE room_id=? ORDER BY nickname", (room_id,))]
    finally:
        con.close()


def participant_add(event_id, subject, nickname):
    if not SUBJECT.match(subject or "") or not NICK.match(nickname or ""):
        raise ValueError("invalid subject/nickname")
    con = _db()
    try:
        if con.execute("SELECT 1 FROM events WHERE id=? AND cancelled=0", (event_id,)).fetchone() is None:
            raise ValueError("unknown event")
        con.execute("INSERT OR REPLACE INTO participants(event_id,subject,nickname) VALUES(?,?,?)",
                    (event_id, subject, nickname))
    finally:
        con.close()


def participant_remove(event_id, subject):
    con = _db()
    try:
        return con.execute("DELETE FROM participants WHERE event_id=? AND subject=?", (event_id, subject)).rowcount > 0
    finally:
        con.close()


def _tx(con):
    con.execute("BEGIN IMMEDIATE")


def _room_ids(con, dev):
    """Rooms visible to a device: its campus, narrowed by its room list."""
    rows = con.execute("SELECT id FROM rooms WHERE campus=? ORDER BY id", (dev["campus"],)).fetchall()
    ids = [r["id"] for r in rows]
    if dev["rooms"]:
        ids = [i for i in ids if i in dev["rooms"]]
    return ids


def schedule(device_id):
    dev = _devices[device_id]
    cfg = _campuses[dev["campus"]]
    now = int(clock())
    off = int(datetime.fromtimestamp(now, ZoneInfo(cfg["timezone"])).utcoffset().total_seconds())
    since = now - int(cfg["history_hours"]) * 3600
    con = _db()
    try:
        rooms = []
        for rid in _room_ids(con, dev):
            r = con.execute("SELECT * FROM rooms WHERE id=?", (rid,)).fetchone()
            evs = con.execute(
                "SELECT * FROM events WHERE room_id=? AND cancelled=0 AND end>? ORDER BY start",
                (rid, since)).fetchall()
            rooms.append({
                "id": r["id"], "name": r["name"], "location": r["location"],
                "capacity": r["capacity"], "durations": [int(d) for d in cfg["durations"]],
                "events": [{
                    "id": e["id"], "start": e["start"], "end": e["end"], "title": e["title"],
                    "owner": e["display"],
                    "participants": [e["display"]] + [p["nickname"] for p in con.execute(
                        "SELECT nickname FROM participants WHERE event_id=? ORDER BY nickname", (e["id"],))],
                    "checked_in": bool(e["checked_in"]),
                } for e in evs],
            })
        return {"now": now, "offset": off, "rooms": rooms}
    finally:
        con.close()


def apply(device_id, action, subject, display):
    """Returns 'approved' | 'denied' | 'conflict'. ValueError on malformed action."""
    dev = _devices[device_id]
    cfg = _campuses[dev["campus"]]
    kind = action.get("action")
    if kind not in ("book", "checkin", "cancel", "report"):
        raise ValueError("unknown action")
    if not subject:
        raise ValueError("subject required")
    room_id = action.get("room_id")
    if not isinstance(room_id, int):
        raise ValueError("room_id required")
    now = int(clock())
    con = _db()
    try:
        _tx(con)
        try:
            res = _apply(con, dev, cfg, kind, room_id, action, subject, display or subject, now)
        except BaseException:
            con.execute("ROLLBACK")
            raise
        con.execute("COMMIT" if res == "approved" else "ROLLBACK")
        return res
    finally:
        con.close()


def _apply(con, dev, cfg, kind, room_id, a, subject, display, now):
    if dev is None:  # site user: any existing room, no device scoping
        if con.execute("SELECT 1 FROM rooms WHERE id=?", (room_id,)).fetchone() is None:
            return "denied"
    elif room_id not in _room_ids(con, dev):
        return "denied"
    if kind == "book":
        start, dur = a.get("start"), a.get("duration")
        if not isinstance(start, int) or not isinstance(dur, int):
            raise ValueError("start and duration required")
        if dur not in [int(d) for d in cfg["durations"]]:
            return "denied"
        end = start + dur * 60
        if end <= now or start > now + int(cfg["max_advance_days"]) * 86400:
            return "denied"
        if con.execute("SELECT 1 FROM events WHERE room_id=? AND cancelled=0 AND start<? AND end>?",
                       (room_id, end, start)).fetchone():
            return "conflict"
        if con.execute("SELECT 1 FROM events WHERE subject=? AND cancelled=0 AND end>? AND start<? AND end>?",
                       (subject, now, end, start)).fetchone():
            return "conflict"  # user already busy in that slot
        active = con.execute("SELECT COUNT(*) FROM events WHERE subject=? AND cancelled=0 AND end>?",
                             (subject, now)).fetchone()[0]
        if active >= int(cfg["max_active_per_user"]):
            return "denied"
        con.execute("INSERT INTO events(room_id,start,end,title,subject,display,created) VALUES(?,?,?,?,?,?,?)",
                    (room_id, start, end, display, subject, display, now))
        return "approved"
    if kind == "report":
        eid = a.get("event_id")
        if not isinstance(eid, int):
            raise ValueError("event_id required")
        if con.execute("SELECT 1 FROM events WHERE id=? AND room_id=? AND cancelled=0", (eid, room_id)).fetchone() is None:
            return "denied"
        cd = int(cfg["report_cooldown_min"]) * 60
        if con.execute("SELECT 1 FROM reports WHERE subject=? AND room_id=? AND created>?",
                       (subject, room_id, now - cd)).fetchone():
            return "denied"
        con.execute("INSERT INTO reports(room_id,device_id,subject,display,created,event_id) VALUES(?,?,?,?,?,?)",
                    (room_id, dev_id(dev), subject, display, now, eid))
        return "approved"
    eid = a.get("event_id")
    if not isinstance(eid, int):
        raise ValueError("event_id required")
    ev = con.execute("SELECT * FROM events WHERE id=? AND room_id=? AND cancelled=0", (eid, room_id)).fetchone()
    if ev is None or ev["end"] <= now:
        return "denied"
    if kind == "cancel" and ev["subject"] != subject:
        return "denied"
    if kind == "checkin" and not _member(con, ev, subject):
        return "denied"  # owner or listed participant only; room grants never check in
    if kind == "cancel":
        con.execute("UPDATE events SET cancelled=1 WHERE id=?", (eid,))
        return "approved"
    # checkin
    if ev["checked_in"]:
        return "denied"
    if not (ev["start"] - int(cfg["checkin_before_min"]) * 60 <= now <= ev["start"] + int(cfg["checkin_after_min"]) * 60):
        return "denied"
    con.execute("UPDATE events SET checked_in=1 WHERE id=?", (eid,))
    return "approved"


def dev_id(dev):
    for k, v in _devices.items():
        if v is dev:
            return k


def campuses():
    return [{"id": c["id"], "name": c["name"]} for c in _campuses.values()]


def rooms():
    con = _db()
    try:
        return [dict(r) for r in con.execute(
            "SELECT id,campus,name,location,capacity FROM rooms ORDER BY id")]
    finally:
        con.close()


def add_room(campus, name, location, capacity):
    if campus not in _campuses:
        raise ValueError("unknown campus")
    if not isinstance(name, str) or not name.strip() or not isinstance(location, str):
        raise ValueError("invalid name/location")
    if not isinstance(capacity, int) or isinstance(capacity, bool) or capacity <= 0:
        raise ValueError("invalid capacity")
    con = _db()
    try:
        cur = con.execute("INSERT INTO rooms(campus,name,location,capacity) VALUES(?,?,?,?)",
                          (campus, name.strip(), location.strip(), capacity))
        return cur.lastrowid
    finally:
        con.close()


CAMPUS_ID = re.compile(r"^[a-z0-9][a-z0-9_-]{0,31}$")


def site_campuses():
    return [{"id": c["id"], "name": c["name"], "timezone": c["timezone"]} for c in _campuses.values()]


def add_site_campus(cid, name, timezone):
    """Persist a campus with default booking rules; ValueError on bad input or duplicate id."""
    if not isinstance(cid, str) or not CAMPUS_ID.match(cid):
        raise ValueError("invalid campus id")
    if not isinstance(name, str) or not name.strip() or len(name) > 100:
        raise ValueError("invalid name")
    try:
        ZoneInfo(timezone)
    except (KeyError, ValueError, TypeError, OSError):
        raise ValueError("invalid timezone")
    con = _db()
    try:
        _tx(con)
        try:
            if cid in _campuses:
                raise ValueError("campus exists")
            con.execute("INSERT INTO site_campuses(id,name,timezone,created) VALUES(?,?,?,?)",
                        (cid, name.strip(), timezone, int(clock())))
        except BaseException:
            con.execute("ROLLBACK")
            raise
        con.execute("COMMIT")
        _campuses[cid] = {**DEFAULTS, "id": cid, "name": name.strip(), "timezone": timezone}
    except sqlite3.IntegrityError:
        raise ValueError("campus exists")
    finally:
        con.close()


def _day_bounds(tz, day):
    z = ZoneInfo(tz)
    a = datetime(day.year, day.month, day.day, tzinfo=z)
    nxt = day.fromordinal(day.toordinal() + 1)
    b = datetime(nxt.year, nxt.month, nxt.day, tzinfo=z)
    return int(a.timestamp()), int(b.timestamp())


def site_schedule(room_id, day, subject=None):
    """Free slots and anonymous busy intervals of a room for a campus-local date; None if unknown room."""
    con = _db()
    try:
        cfg = _room_cfg(con, room_id)
        if cfg is None:
            return None
        lo, hi = _day_bounds(cfg["timezone"], day)
        now = int(clock())
        durs = sorted(int(d) for d in cfg["durations"])
        step = durs[0] * 60
        evs = con.execute("SELECT id,start,end,subject FROM events WHERE room_id=? AND cancelled=0 AND start<? AND end>? ORDER BY start",
                          (room_id, hi, lo)).fetchall()
        limit = now + int(cfg["max_advance_days"]) * 86400
        slots = []
        t = lo
        while t < hi:
            ok = [d for d in durs if t + d * 60 > now and t + step > now and t <= limit
                  and not any(e["start"] < t + d * 60 and e["end"] > t for e in evs)]
            if ok:
                slots.append({"start": t, "durations": ok})
            t += step
        return {"slots": slots, "events": [
            {"id": e["id"], "start": e["start"], "end": e["end"],
             "mine": bool(subject) and e["subject"] == subject} for e in evs]}
    finally:
        con.close()


def site_book(room_id, start, duration, subject, display):
    """'approved' | 'denied' | 'conflict' under the terminal booking rules, atomically."""
    return _site_tx(room_id, "book", {"room_id": room_id, "start": start, "duration": duration}, subject, display)


def site_cancel(event_id, subject):
    """Owner-only cancel; 'approved' | 'denied'."""
    con = _db()
    try:
        r = con.execute("SELECT room_id FROM events WHERE id=?", (event_id,)).fetchone()
    finally:
        con.close()
    if r is None:
        return "denied"
    return _site_tx(r["room_id"], "cancel", {"room_id": r["room_id"], "event_id": event_id}, subject, subject)


def _site_tx(room_id, kind, action, subject, display):
    if not isinstance(subject, str) or not subject:
        raise ValueError("subject required")
    con = _db()
    try:
        _tx(con)
        try:
            cfg = _room_cfg(con, room_id)
            res = "denied" if cfg is None else _apply(con, None, cfg, kind, room_id, action, subject, display, int(clock()))
        except BaseException:
            con.execute("ROLLBACK")
            raise
        con.execute("COMMIT" if res == "approved" else "ROLLBACK")
        return res
    finally:
        con.close()
