"""Public catalog plus buildings, floor plans and room map boxes for the booking site."""
import io
import math
import sqlite3
from typing import Optional

from fastapi import APIRouter, Depends, File, Form, HTTPException, Response, UploadFile
from PIL import Image, UnidentifiedImageError
from pydantic import BaseModel

import sessions
import store

router = APIRouter(prefix="/site", include_in_schema=False)
MAX_UPLOAD = 8 * 1024 * 1024
MAX_PIXELS = 36_000_000
MAX_SIDE = 4096
Image.MAX_IMAGE_PIXELS = MAX_PIXELS

SCHEMA = """
CREATE TABLE IF NOT EXISTS buildings(
  id INTEGER PRIMARY KEY AUTOINCREMENT, campus TEXT NOT NULL, name TEXT NOT NULL,
  UNIQUE(campus, name));
CREATE TABLE IF NOT EXISTS floors(
  id INTEGER PRIMARY KEY AUTOINCREMENT, building_id INTEGER NOT NULL REFERENCES buildings(id),
  name TEXT NOT NULL, mime TEXT NOT NULL, image BLOB NOT NULL, created INTEGER NOT NULL,
  UNIQUE(building_id, name));
"""


def init():
    """Create tables and room map columns; call after store.init()."""
    con = store._db()
    try:
        con.executescript(SCHEMA)
        cols = [r["name"] for r in con.execute("PRAGMA table_info(rooms)")]
        if "floor_id" not in cols:
            con.execute("ALTER TABLE rooms ADD COLUMN floor_id INTEGER REFERENCES floors(id)")
        if "box_x" not in cols:
            for c in ("box_x", "box_y", "box_w", "box_h"):
                con.execute(f"ALTER TABLE rooms ADD COLUMN {c} REAL")
    finally:
        con.close()


def _name(v, what):
    if not isinstance(v, str) or not v.strip() or len(v.strip()) > 100 or any(ord(c) < 32 for c in v):
        raise HTTPException(422, f"Invalid {what}")
    return v.strip()


def _bad(msg):
    return HTTPException(422, msg)


@router.get("/catalog")
def catalog(response: Response):
    response.headers["Cache-Control"] = "no-store"
    con = store._db()
    try:
        buildings = [dict(r) for r in con.execute("SELECT id,campus,name FROM buildings ORDER BY id")]
        floors = [{"id": r["id"], "building_id": r["building_id"], "name": r["name"],
                   "image_url": f"/site/floors/{r['id']}/image"}
                  for r in con.execute("SELECT id,building_id,name FROM floors ORDER BY id")]
        rooms = []
        for r in con.execute("SELECT id,campus,name,location,capacity,floor_id,box_x,box_y,box_w,box_h FROM rooms ORDER BY id"):
            box = None if r["box_x"] is None else [r["box_x"], r["box_y"], r["box_w"], r["box_h"]]
            rooms.append({"id": r["id"], "campus": r["campus"], "name": r["name"], "location": r["location"],
                          "capacity": r["capacity"], "floor_id": r["floor_id"], "box": box})
    finally:
        con.close()
    return {"campuses": store.site_campuses(), "buildings": buildings, "floors": floors, "rooms": rooms}


class BuildingIn(BaseModel):
    campus: str
    name: str


@router.post("/buildings")
def add_building(body: BuildingIn, _=Depends(sessions.require_admin)):
    if body.campus not in {c["id"] for c in store.site_campuses()}:
        raise _bad("Unknown campus")
    name = _name(body.name, "name")
    con = store._db()
    try:
        cur = con.execute("INSERT INTO buildings(campus,name) VALUES(?,?)", (body.campus, name))
        return {"ok": True, "id": cur.lastrowid}
    except sqlite3.IntegrityError:
        raise HTTPException(409, "Building exists")
    finally:
        con.close()


def sanitize(raw: bytes):
    """Fully decode a PNG/JPEG and re-encode pixels only; returns (mime, bytes). HTTPException 422 otherwise."""
    if raw[:8] != b"\x89PNG\r\n\x1a\n" and raw[:3] != b"\xff\xd8\xff":
        raise _bad("Only PNG or JPEG images are allowed")
    try:
        im = Image.open(io.BytesIO(raw), formats=["PNG", "JPEG"])
        fmt = im.format
        if im.width * im.height > MAX_PIXELS or im.width < 1 or im.height < 1:
            raise _bad("Image too large")
        im.load()
        if im.width > MAX_SIDE or im.height > MAX_SIDE:
            im.thumbnail((MAX_SIDE, MAX_SIDE), Image.LANCZOS)
        out = io.BytesIO()
        if fmt == "JPEG":
            clean = Image.new("RGB", im.size)
            clean.paste(im.convert("RGB"))
            clean.save(out, "JPEG", quality=88, optimize=True)
            return "image/jpeg", out.getvalue()
        has_alpha = "A" in im.getbands() or im.mode == "P" and "transparency" in im.info
        clean = Image.new("RGBA" if has_alpha else "RGB", im.size)
        clean.paste(im.convert(clean.mode))
        clean.save(out, "PNG", optimize=True)
        return "image/png", out.getvalue()
    except HTTPException:
        raise
    except (UnidentifiedImageError, Image.DecompressionBombError, OSError, ValueError, SyntaxError, EOFError):
        raise _bad("Invalid image")


@router.post("/floors")
async def add_floor(building_id: int = Form(...), name: str = Form(...), file: UploadFile = File(...),
                    _=Depends(sessions.require_admin)):
    name = _name(name, "name")
    raw = await file.read(MAX_UPLOAD + 1)
    if len(raw) > MAX_UPLOAD:
        raise HTTPException(413, "Image too large")
    mime, data = sanitize(raw)
    con = store._db()
    try:
        if con.execute("SELECT 1 FROM buildings WHERE id=?", (building_id,)).fetchone() is None:
            raise _bad("Unknown building")
        cur = con.execute("INSERT INTO floors(building_id,name,mime,image,created) VALUES(?,?,?,?,?)",
                          (building_id, name, mime, data, int(store.clock())))
        return {"ok": True, "id": cur.lastrowid}
    except sqlite3.IntegrityError:
        raise HTTPException(409, "Floor exists")
    finally:
        con.close()


@router.get("/floors/{floor_id}/image")
def floor_image(floor_id: int):
    con = store._db()
    try:
        r = con.execute("SELECT mime,image FROM floors WHERE id=?", (floor_id,)).fetchone()
    finally:
        con.close()
    if r is None:
        raise HTTPException(404, "Not found")
    return Response(bytes(r["image"]), media_type=r["mime"], headers={
        "Cache-Control": "private, max-age=300", "X-Content-Type-Options": "nosniff",
        "Content-Security-Policy": "default-src 'none'; sandbox", "Content-Disposition": "inline"})


class BoxIn(BaseModel):
    floor_id: Optional[int] = None
    box: Optional[list[float]] = None


@router.put("/rooms/{room_id}/box")
def set_box(room_id: int, body: BoxIn, _=Depends(sessions.require_admin)):
    if (body.floor_id is None) != (body.box is None):
        raise _bad("floor_id and box must both be set or both null")
    vals = (None,) * 4
    if body.box is not None:
        b = body.box
        if len(b) != 4 or not all(math.isfinite(v) for v in b):
            raise _bad("Invalid box")
        x, y, w, h = b
        if x < 0 or y < 0 or w <= 0 or h <= 0 or x + w > 1 + 1e-9 or y + h > 1 + 1e-9:
            raise _bad("Box must lie within the plan (0..1)")
        vals = (x, y, w, h)
    con = store._db()
    try:
        room = con.execute("SELECT campus FROM rooms WHERE id=?", (room_id,)).fetchone()
        if room is None:
            raise HTTPException(404, "Room not found")
        if body.floor_id is not None:
            f = con.execute("SELECT b.campus FROM floors f JOIN buildings b ON b.id=f.building_id WHERE f.id=?",
                            (body.floor_id,)).fetchone()
            if f is None:
                raise _bad("Unknown floor")
            if f["campus"] != room["campus"]:
                raise _bad("Floor belongs to a different campus")
        con.execute("UPDATE rooms SET floor_id=?,box_x=?,box_y=?,box_w=?,box_h=? WHERE id=?",
                    (body.floor_id, *vals, room_id))
        return {"ok": True}
    finally:
        con.close()
