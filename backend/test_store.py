import hashlib
import json
import os
import tempfile
import threading
import unittest

import store

NOW = 1_800_000_000


class T(unittest.TestCase):
    def setUp(self):
        d = tempfile.mkdtemp()
        os.environ["SMART_DB"] = os.path.join(d, "t.db")
        h = lambda t: hashlib.sha256(t.encode()).hexdigest()
        os.environ["SMART_SETTINGS"] = json.dumps({
            "campuses": [
                {"id": "a", "name": "A", "timezone": "Europe/Moscow", "durations": [30, 60]},
                {"id": "b", "name": "B", "timezone": "Asia/Tokyo", "durations": [45]}],
            "devices": [
                {"id": 1, "campus": "a", "token_sha256": h("t1"), "rooms": []},
                {"id": 2, "campus": "b", "token_sha256": h("t2"), "rooms": []},
                {"id": 3, "campus": "a", "token_sha256": h("t3"), "rooms": [1]}]})
        store.clock = lambda: NOW
        store.init()
        self.r1 = store.add_room("a", "R1", "f1", 4)
        self.r2 = store.add_room("a", "R2", "f2", 6)
        self.rb = store.add_room("b", "RB", "f1", 2)

    def book(self, dev=1, room=None, start=NOW + 3600, dur=60, who="u1"):
        return store.apply(dev, {"action": "book", "room_id": room or self.r1, "start": start, "duration": dur}, who, who.upper())

    def test_auth_and_scope(self):
        self.assertEqual(store.device("t2"), 2)
        self.assertIsNone(store.device("x"))
        self.assertEqual([r["id"] for r in store.schedule(1)["rooms"]], [self.r1, self.r2])
        self.assertEqual([r["id"] for r in store.schedule(3)["rooms"]], [self.r1])
        self.assertEqual(store.schedule(2)["offset"], 9 * 3600)
        self.assertEqual(store.schedule(1)["offset"], 3 * 3600)
        self.assertEqual(self.book(dev=2, room=self.r1, dur=45), "denied")
        self.assertEqual(self.book(dev=3, room=self.r2), "denied")

    def test_book_conflict_policy(self):
        self.assertEqual(self.book(), "approved")
        self.assertEqual(self.book(who="u2", start=NOW + 3600 + 1800), "conflict")
        self.assertEqual(self.book(room=self.r2), "conflict")  # same user same slot
        self.assertEqual(self.book(dur=45, who="u3"), "denied")
        self.assertEqual(self.book(start=NOW - 7200, who="u4"), "denied")
        ev = store.schedule(1)["rooms"][0]["events"]
        self.assertEqual(len(ev), 1)
        self.assertEqual(ev[0]["owner"], "U1")

    def test_limit(self):
        for i in range(3):
            self.assertEqual(self.book(start=NOW + 3600 * (i + 1) * 2), "approved")
        self.assertEqual(self.book(start=NOW + 3600 * 20), "denied")

    def test_ownership_checkin_cancel(self):
        self.book(start=NOW + 300)
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        mk = lambda k, who: store.apply(1, {"action": k, "room_id": self.r1, "event_id": eid}, who, who)
        self.assertEqual(mk("checkin", "u2"), "denied")
        self.assertEqual(mk("cancel", "u2"), "denied")
        self.assertEqual(mk("checkin", "u1"), "approved")
        self.assertTrue(store.schedule(1)["rooms"][0]["events"][0]["checked_in"])
        self.assertEqual(mk("checkin", "u1"), "denied")
        self.assertEqual(mk("cancel", "u1"), "approved")
        self.assertEqual(store.schedule(1)["rooms"][0]["events"], [])
        self.assertEqual(self.book(who="u2", start=NOW + 300), "approved")

    def test_checkin_window(self):
        self.book(start=NOW + 7200)
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        self.assertEqual(store.apply(1, {"action": "checkin", "room_id": self.r1, "event_id": eid}, "u1", "U1"), "denied")

    def test_report_cooldown(self):
        self.book(who="owner")
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        a = {"action": "report", "room_id": self.r1, "event_id": eid}
        self.assertEqual(store.apply(1, a, "u1", "U1"), "approved")
        self.assertEqual(store.apply(1, a, "u1", "U1"), "denied")
        self.assertEqual(store.apply(1, a, "u2", "U2"), "approved")

    def test_report_requires_room_event(self):
        self.book()
        self.book(room=self.r2, who="u2")
        ev1 = store.schedule(1)["rooms"][0]["events"][0]["id"]
        ev2 = store.schedule(1)["rooms"][1]["events"][0]["id"]
        rep = lambda eid, room=None: store.apply(1, {"action": "report", "room_id": room or self.r1, "event_id": eid}, "r", "R")
        self.assertEqual(rep(ev2), "denied")  # event in another room
        self.assertEqual(rep(9999), "denied")
        with self.assertRaises(ValueError):
            store.apply(1, {"action": "report", "room_id": self.r1}, "r", "R")
        store.apply(1, {"action": "cancel", "room_id": self.r1, "event_id": ev1}, "u1", "U1")
        self.assertEqual(rep(ev1), "denied")  # cancelled

    def test_report_migrates_old_db(self):
        import sqlite3
        con = sqlite3.connect(os.environ["SMART_DB"])
        con.executescript("DROP TABLE reports; CREATE TABLE reports(id INTEGER PRIMARY KEY AUTOINCREMENT,"
                          " room_id INTEGER NOT NULL, device_id INTEGER NOT NULL, subject TEXT NOT NULL,"
                          " display TEXT NOT NULL, created INTEGER NOT NULL);")
        con.close()
        store.init()
        self.book()
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        self.assertEqual(store.apply(1, {"action": "report", "room_id": self.r1, "event_id": eid}, "u2", "U2"), "approved")

    def test_malformed_and_admin(self):
        with self.assertRaises(ValueError):
            store.apply(1, {"action": "nope", "room_id": 1}, "u", "u")
        with self.assertRaises(ValueError):
            store.add_room("zz", "x", "y", 1)
        with self.assertRaises(ValueError):
            store.add_room("a", "x", "y", 0)
        self.assertEqual([c["id"] for c in store.campuses()], ["a", "b"])
        self.assertEqual(len(store.rooms()), 3)

    def test_durable(self):
        self.book()
        store.init()
        self.assertEqual(len(store.schedule(1)["rooms"][0]["events"]), 1)

    def test_concurrent_same_slot(self):
        res = []
        def go(i):
            res.append(self.book(who="c%d" % i))
        ts = [threading.Thread(target=go, args=(i,)) for i in range(16)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(res.count("approved"), 1)
        self.assertEqual(res.count("conflict"), 15)
        self.assertEqual(len(store.schedule(1)["rooms"][0]["events"]), 1)

    def test_concurrent_user_limit(self):
        res = []
        def go(i):
            res.append(self.book(start=NOW + 7200 * (i + 1)))
        ts = [threading.Thread(target=go, args=(i,)) for i in range(8)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(res.count("approved"), 3)

    def test_concurrent_cancel_once(self):
        self.book(start=NOW + 300)
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        res = []
        def go():
            res.append(store.apply(1, {"action": "cancel", "room_id": self.r1, "event_id": eid}, "u1", "U1"))
        ts = [threading.Thread(target=go) for _ in range(8)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(res.count("approved"), 1)


if __name__ == "__main__":
    unittest.main()


class Cam(T):
    test_auth_and_scope = test_book_conflict_policy = test_limit = None
    A, B = "a" * 24, "b" * 24

    def test_camera_flow(self):
        self.assertEqual(self.book(start=NOW + 300, who="alex"), "approved")
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        self.assertEqual(store.camera_roster(self.r1), ["alex"])
        store.participant_add(eid, self.B, "bob")
        self.assertEqual(store.schedule(1)["rooms"][0]["events"][0]["participants"], ["ALEX", "bob"])
        self.assertEqual(store.camera_roster(self.r1), ["alex", "bob"])
        self.assertFalse(store.camera_apply(self.r1, "c" * 24, "alex", False))  # nickname alone is not authority
        self.assertTrue(store.camera_apply(self.r1, self.B, "bob", False))
        self.assertFalse(store.camera_apply(self.r2, self.B, "bob", False))
        self.assertTrue(store.camera_apply(self.r1, self.B, "bob", True))
        self.assertFalse(store.camera_apply(self.r1, self.B, "bob", True))  # already checked in

    def test_participant_checks_in_via_apply_but_cannot_cancel_and_grant_cannot(self):
        self.book(start=NOW + 300, who="alex")
        eid = store.schedule(1)["rooms"][0]["events"][0]["id"]
        store.participant_add(eid, self.B, "bob")
        store.grant_add(self.r1, self.A, "carl")
        mk = lambda k, who: store.apply(1, {"action": k, "room_id": self.r1, "event_id": eid}, who, who)
        self.assertEqual(mk("checkin", self.A), "denied")
        self.assertEqual(mk("cancel", self.B), "denied")
        self.assertEqual(mk("checkin", self.B), "approved")
        self.assertEqual(mk("checkin", "alex"), "denied")

    def test_grant_entry_only(self):
        store.grant_add(self.r1, self.A, "carl")
        self.assertEqual(store.camera_roster(self.r1), ["carl"])
        self.assertTrue(store.camera_apply(self.r1, self.A, "carl", False))
        self.assertFalse(store.camera_apply(self.r1, self.A, "carl", True))
        self.assertTrue(store.grant_remove(self.r1, self.A))
        self.assertFalse(store.camera_apply(self.r1, self.A, "carl", False))

    def test_camera_allowed(self):
        store._devices[1]["camera_ids"] = ["k"]
        store._cameras["k"] = {"hash": "x", "room_id": self.r1, "door_id": ""}
        self.assertTrue(store.camera_allowed(1, "k", self.r1))
        self.assertFalse(store.camera_allowed(1, "k", self.r2))
        self.assertFalse(store.camera_allowed(2, "k", self.r1))
