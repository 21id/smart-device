"""Daily deletion of rows that hold a nickname and have no further use.

Bookings (events) that ended more than SMART_RETENTION_DAYS (30) days ago, with their
participants and reports; other reports that old; expired site sessions. Room grants have
no end, so they stay until an administrator removes them.
"""

import logging
import os
import threading
import time

import store

BATCH = 500
INTERVAL = 86400
log = logging.getLogger(__name__)
_thread = None


def _days() -> int:
    days = int(os.environ.get("SMART_RETENTION_DAYS", "30"))
    if days < 1:
        raise ValueError("SMART_RETENTION_DAYS must be at least 1")
    return days


def _batch(con, table: str, key: str, where: str, value: int, children: tuple = ()) -> int:
    """Delete up to BATCH rows, and the rows that refer to them, in one short transaction."""
    store._tx(con)
    try:
        rows = [r[0] for r in con.execute(
            f"SELECT {key} FROM {table} WHERE {where} LIMIT {BATCH}", (value,))]
        marks = ",".join("?" * len(rows))
        deleted = 0
        for child in (*children, table):
            column = key if child == table else "event_id"
            deleted += con.execute(f"DELETE FROM {child} WHERE {column} IN ({marks})", rows).rowcount
    except BaseException:
        con.execute("ROLLBACK")
        raise
    con.execute("COMMIT")
    return deleted


def purge() -> int:
    """Run one cleanup and return the number of rows deleted."""
    now = int(store.clock())
    # The terminal's schedule shows `history_hours` of past bookings: never cut into that.
    shown = max((int(c["history_hours"]) * 3600 for c in store._campuses.values()), default=0)
    cutoff = now - max(_days() * 86400, shown)
    steps = (
        ("events", "id", "end<?", cutoff, ("reports", "participants")),
        ("reports", "id", "created<? AND (event_id IS NULL OR event_id NOT IN"
                          f" (SELECT id FROM events WHERE end>={cutoff}))", cutoff),
        ("site_sessions", "sid_hash", "expires<=?", now),
    )
    total = 0
    con = store._db()
    try:
        con.execute("PRAGMA secure_delete=ON")  # nicknames must not linger in free pages
        for step in steps:
            while deleted := _batch(con, *step):
                total += deleted
                time.sleep(0.05)  # let a waiting check-in take the write lock
    finally:
        con.close()
    return total


def _run() -> None:
    while True:
        try:
            log.info("retention: deleted %d rows", purge())
        except Exception:
            log.exception("retention failed")
        threading.Event().wait(INTERVAL)


def start() -> None:
    """Clean up now and then daily, in one background thread."""
    global _thread
    _days()  # a bad setting stops the service at startup, not silently in the thread
    if _thread is None or not _thread.is_alive():
        _thread = threading.Thread(target=_run, name="retention", daemon=True)
        _thread.start()
