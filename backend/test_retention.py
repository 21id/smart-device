"""Old bookings and reports, which hold nicknames, are deleted; nothing live is."""

import hashlib
import json
import threading

import pytest

import retention
import sessions
import store

NOW = 2_000_000_000
DAY = 86400
SUB = "a" * 24


@pytest.fixture
def db(tmp_path, monkeypatch):
    monkeypatch.setenv("SMART_DB", str(tmp_path / "r.db"))
    monkeypatch.setenv("SMART_SETTINGS", json.dumps({
        "campuses": [{"id": "a", "name": "A", "timezone": "UTC"}],
        "devices": [{"id": 1, "campus": "a", "token_sha256": hashlib.sha256(b"t").hexdigest()}]}))
    monkeypatch.delenv("SMART_RETENTION_DAYS", raising=False)
    monkeypatch.setattr(store, "clock", lambda: NOW)
    store.init()
    sessions.init()
    store.add_room("a", "Room", "L", 4)
    con = store._db()
    yield con
    con.close()


def event(con, end, cancelled=0):
    eid = con.execute(
        "INSERT INTO events(room_id,start,end,title,subject,display,cancelled,created)"
        " VALUES(1,?,?,'ada',?,'ada',?,?)", (end - 3600, end, SUB, cancelled, end - 3600)).lastrowid
    con.execute("INSERT INTO participants VALUES(?,?,'bob')", (eid, "b" * 24))
    return eid


def report(con, created, event_id=None):
    return con.execute(
        "INSERT INTO reports(room_id,device_id,subject,display,created,event_id)"
        " VALUES(1,1,?,'eve',?,?)", (SUB, created, event_id)).lastrowid


def ids(con, table, column="id"):
    return {r[0] for r in con.execute(f"SELECT {column} FROM {table}")}


def test_only_bookings_that_ended_more_than_thirty_days_ago_go(db):
    edge = event(db, NOW - 30 * DAY)
    old = event(db, NOW - 30 * DAY - 1)
    old_cancelled = event(db, NOW - 40 * DAY, cancelled=1)
    recent, active, future = event(db, NOW - DAY), event(db, NOW + 1800), event(db, NOW + 10 * DAY)
    report(db, NOW - DAY, old)  # filed late about an old booking: goes with it
    kept = report(db, NOW - DAY, recent)
    report(db, NOW - 31 * DAY)
    kept_edge = report(db, NOW - 30 * DAY)

    retention.purge()

    assert ids(db, "events") == {edge, recent, active, future}
    assert ids(db, "participants", "event_id") == {edge, recent, active, future}
    assert ids(db, "reports") == {kept, kept_edge}
    assert old_cancelled not in ids(db, "events")


def test_grants_stay_and_only_expired_site_sessions_go(db):
    store.grant_add(1, SUB, "ada")
    db.execute("UPDATE grants SET created=?", (NOW - 400 * DAY,))
    for sid, expires in (("dead", NOW), ("live", NOW + 1)):
        db.execute("INSERT INTO site_sessions VALUES(?,?,'ada','c',?,?)", (sid, SUB, NOW - DAY, expires))

    retention.purge()

    assert [g["nickname"] for g in store.grants(1)] == ["ada"]
    assert store.camera_roster(1) == ["ada"]
    assert ids(db, "site_sessions", "sid_hash") == {"live"}


def test_a_second_run_changes_nothing(db):
    event(db, NOW - 31 * DAY)
    event(db, NOW + DAY)
    assert retention.purge() > 0
    before = list(db.iterdump())
    assert retention.purge() == 0
    assert list(db.iterdump()) == before


def test_the_period_is_a_setting_but_never_hides_recent_history(db, monkeypatch):
    week, hour = event(db, NOW - 7 * DAY), event(db, NOW - 3600)
    monkeypatch.setenv("SMART_RETENTION_DAYS", "1")
    retention.purge()
    assert week not in ids(db, "events") and hour in ids(db, "events")


@pytest.mark.parametrize("value", ["0", "-1", "soon"])
def test_a_nonsense_period_is_refused_at_start(db, monkeypatch, value):
    monkeypatch.setenv("SMART_RETENTION_DAYS", value)
    with pytest.raises(ValueError):
        retention.start()


def test_a_large_table_is_purged_in_batches_and_check_in_gets_through(db, monkeypatch):
    db.execute("BEGIN")
    for _ in range(1200):
        event(db, NOW - 31 * DAY)
    db.execute("COMMIT")
    current = event(db, NOW + 3600)
    db.execute("UPDATE events SET start=? WHERE id=?", (NOW, current))
    seen = []

    def between(_):
        if not seen:
            result = store.apply(1, {"action": "checkin", "room_id": 1, "event_id": current}, SUB, "ada")
            seen.append((result, len(ids(db, "events"))))

    monkeypatch.setattr(retention.time, "sleep", between)

    retention.purge()

    (result, left), = seen
    assert result == "approved"
    assert left > 1, "the check-in ran while old rows were still waiting"
    assert ids(db, "events") == {current}


def test_start_runs_once_now_and_only_one_loop(db, monkeypatch):
    ran = threading.Event()
    calls = []

    def purge():
        calls.append(1)
        ran.set()
        return 0

    monkeypatch.setattr(retention, "purge", purge)
    monkeypatch.setattr(retention, "_thread", None)
    retention.start()
    retention.start()
    assert ran.wait(5) and calls == [1]
