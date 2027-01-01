import io

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from PIL import Image

import floors
import sessions
import store


def png(size=(40, 20), mode="RGB", **kw):
    b = io.BytesIO()
    Image.new(mode, size, "white").save(b, "PNG", **kw)
    return b.getvalue()


@pytest.fixture
def c(tmp_path, monkeypatch):
    monkeypatch.setenv("SMART_DB", str(tmp_path / "s.db"))
    monkeypatch.setenv("SMART_SETTINGS", '{"campuses":[{"id":"a","name":"A","timezone":"UTC"},{"id":"b","name":"B","timezone":"UTC"}]}')
    store.init()
    floors.init()
    state = {"admin": True}
    app = FastAPI()
    app.include_router(floors.router)

    def adm():
        if not state["admin"]:
            from fastapi import HTTPException
            raise HTTPException(403, "Admin only")
        return {}
    app.dependency_overrides[sessions.require_admin] = adm
    cl = TestClient(app)
    cl.state = state
    return cl


def mk(c):
    ba = c.post("/site/buildings", json={"campus": "a", "name": "Main"}).json()["id"]
    bb = c.post("/site/buildings", json={"campus": "b", "name": "Other"}).json()["id"]
    fa = c.post("/site/floors", data={"building_id": ba, "name": "1"}, files={"file": ("x.png", png(), "image/png")}).json()["id"]
    fb = c.post("/site/floors", data={"building_id": bb, "name": "1"}, files={"file": ("x.png", png(), "image/png")}).json()["id"]
    return fa, fb


def test_catalog_roundtrip_and_box(c):
    fa, fb = mk(c)
    rid = store.add_room("a", "R1", "L", 4)
    assert c.put(f"/site/rooms/{rid}/box", json={"floor_id": fa, "box": [0.1, 0.2, 0.3, 0.4]}).json() == {"ok": True}
    cat = c.get("/site/catalog").json()
    assert cat["rooms"][0]["box"] == [0.1, 0.2, 0.3, 0.4] and cat["rooms"][0]["floor_id"] == fa
    assert cat["floors"][0]["image_url"] == f"/site/floors/{fa}/image"
    assert c.put(f"/site/rooms/{rid}/box", json={"floor_id": fa, "box": None}).status_code == 422
    assert c.put(f"/site/rooms/{rid}/box", json={"floor_id": None, "box": None}).status_code == 200
    assert c.get("/site/catalog").json()["rooms"][0]["box"] is None


def test_box_rejections(c):
    fa, fb = mk(c)
    rid = store.add_room("a", "R1", "L", 4)
    for body in ({"floor_id": fb, "box": [0, 0, .5, .5]},          # other campus
                 {"floor_id": fa, "box": [0.8, 0, .5, .5]},        # overflow
                 {"floor_id": fa, "box": [0, 0, 0, .5]},
                 {"floor_id": 999, "box": [0, 0, .5, .5]}):
        assert c.put(f"/site/rooms/{rid}/box", json=body).status_code == 422


def test_image_reencoded_metadata_stripped(c):
    ba = c.post("/site/buildings", json={"campus": "a", "name": "M"}).json()["id"]
    b = io.BytesIO()
    im = Image.new("RGB", (30, 30), "red")
    from PIL import PngImagePlugin
    meta = PngImagePlugin.PngInfo(); meta.add_text("secret", "GPSDATA")
    im.save(b, "PNG", pnginfo=meta)
    assert b"GPSDATA" in b.getvalue()
    r = c.post("/site/floors", data={"building_id": ba, "name": "1"}, files={"file": ("x.png", b.getvalue() + b"<script>trail", "image/png")})
    assert r.status_code == 200
    out = c.get(f"/site/floors/{r.json()['id']}/image")
    assert out.headers["content-type"] == "image/png" and b"GPSDATA" not in out.content and b"<script>" not in out.content
    assert Image.open(io.BytesIO(out.content)).size == (30, 30)


@pytest.mark.parametrize("payload", [
    b'<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>',
    b"GIF89a" + b"\0" * 50, b"", b"\x89PNG\r\n\x1a\n" + b"junk" * 10, b"\xff\xd8\xff" + b"junk" * 10,
])
def test_non_images_rejected(c, payload):
    ba = c.post("/site/buildings", json={"campus": "a", "name": "M"}).json()["id"]
    r = c.post("/site/floors", data={"building_id": ba, "name": "1"}, files={"file": ("x.png", payload, "image/png")})
    assert r.status_code == 422


def test_truncated_png_and_oversize(c, monkeypatch):
    ba = c.post("/site/buildings", json={"campus": "a", "name": "M"}).json()["id"]
    r = c.post("/site/floors", data={"building_id": ba, "name": "1"}, files={"file": ("x.png", png((200, 200))[:-30], "image/png")})
    assert r.status_code == 422
    monkeypatch.setattr(floors, "MAX_UPLOAD", 100)
    r = c.post("/site/floors", data={"building_id": ba, "name": "2"}, files={"file": ("x.png", png((200, 200)), "image/png")})
    assert r.status_code == 413
    monkeypatch.setattr(floors, "MAX_UPLOAD", 8 << 20)
    monkeypatch.setattr(floors, "MAX_PIXELS", 100)
    assert c.post("/site/floors", data={"building_id": ba, "name": "3"}, files={"file": ("x.png", png((50, 50)), "image/png")}).status_code == 422


def test_admin_required_and_unknown_campus(c):
    assert c.post("/site/buildings", json={"campus": "zzz", "name": "M"}).status_code == 422
    c.state["admin"] = False
    assert c.post("/site/buildings", json={"campus": "a", "name": "M"}).status_code == 403
    assert c.put("/site/rooms/1/box", json={"floor_id": None, "box": None}).status_code == 403
