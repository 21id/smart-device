"""Campus room admin UI at /admin. Auth: HTTP Basic using the SMART_ADMIN_TOKEN setting. CSRF: double-submit cookie."""
import hmac
import os
import secrets
from html import escape

import httpx
from fastapi import APIRouter, Form, Request
from fastapi.responses import HTMLResponse, RedirectResponse

import identity
import store

router = APIRouter(prefix="/admin", include_in_schema=False)
COOKIE = "smart_csrf"
HEADERS = {
    "Cache-Control": "no-store",
    "X-Content-Type-Options": "nosniff",
    "X-Frame-Options": "DENY",
    "Referrer-Policy": "no-referrer",
    "Content-Security-Policy": "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
}


def _denied(status=401):
    h = dict(HEADERS)
    if status == 401:
        h["WWW-Authenticate"] = 'Basic realm="Smart device admin", charset="UTF-8"'
    return HTMLResponse("Unauthorized" if status == 401 else "Admin disabled", status, h)


def _authed(request: Request) -> bool:
    secret = os.environ.get("SMART_ADMIN_TOKEN", "")
    if len(secret) < 16:
        return False
    import base64
    try:
        kind, _, val = request.headers.get("authorization", "").partition(" ")
        if kind.lower() != "basic":
            return False
        _, _, pw = base64.b64decode(val, validate=True).decode().partition(":")
    except Exception:
        return False
    return hmac.compare_digest(pw.encode(), secret.encode())


def _gate(request: Request):
    if len(os.environ.get("SMART_ADMIN_TOKEN", "")) < 16:
        return _denied(503)
    return None if _authed(request) else _denied()


CSS = """
:root{color-scheme:light dark;--bg:#f5f6f8;--card:#fff;--ink:#14171c;--mut:#5d6672;--line:#dfe3e8;--acc:#1f6feb;--err:#b42318;--ok:#067647}
@media(prefers-color-scheme:dark){:root{--bg:#0f1216;--card:#181c22;--ink:#eef1f5;--mut:#9aa4b1;--line:#2a313a;--acc:#5b9dff;--err:#ff8a80;--ok:#4ade80}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.45 system-ui,sans-serif}
main{max-width:960px;margin:0 auto;padding:24px 16px 48px}h1{font-size:1.5rem;margin:0 0 4px}h2{font-size:1.05rem;margin:0 0 14px}
p.sub{color:var(--mut);margin:0 0 24px}.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:18px;margin-bottom:20px}
form{display:grid;gap:12px;grid-template-columns:repeat(auto-fit,minmax(180px,1fr));align-items:end}
label{display:grid;gap:4px;font-size:.85rem;color:var(--mut)}
input,select{font:inherit;color:var(--ink);background:var(--bg);border:1px solid var(--line);border-radius:8px;padding:10px;min-height:44px;width:100%}
input:focus,select:focus,button:focus-visible{outline:2px solid var(--acc);outline-offset:1px}
button{font:inherit;font-weight:600;min-height:44px;border:0;border-radius:8px;background:var(--acc);color:#fff;padding:0 18px;cursor:pointer}
.msg{padding:10px 14px;border-radius:8px;margin-bottom:16px;border:1px solid var(--line);background:var(--card)}.msg.err{color:var(--err)}.msg.ok{color:var(--ok)}
.wrap{overflow-x:auto}table{width:100%;border-collapse:collapse}th,td{text-align:left;padding:10px 8px;border-bottom:1px solid var(--line)}
th{font-size:.8rem;text-transform:uppercase;letter-spacing:.04em;color:var(--mut)}td.n{text-align:right}th.n{text-align:right}.empty{color:var(--mut);padding:12px 0}
"""


def _page(csrf: str, msg: str = "", ok: bool = False, status: int = 200, values=None) -> HTMLResponse:
    v = values or {}
    camps = store.campuses()
    names = {c["id"]: c["name"] for c in camps}
    opts = "".join(
        '<option value="%s"%s>%s</option>' % (
            escape(c["id"]), " selected" if c["id"] == v.get("campus") else "", escape(c["name"]))
        for c in camps)
    rows = "".join(
        "<tr><td>%d</td><td>%s</td><td>%s</td><td>%s</td><td class=n>%d</td></tr>" % (
            r["id"], escape(names.get(r["campus"], r["campus"])), escape(r["name"]),
            escape(r["location"]), r["capacity"])
        for r in store.rooms())
    table = ('<div class=wrap><table><thead><tr><th>ID<th>Campus<th>Room<th>Location<th class=n>Capacity</tr></thead>'
             "<tbody>%s</tbody></table></div>" % rows) if rows else '<p class=empty>No rooms yet.</p>'
    gr = ""
    for r in store.rooms():
        items = "".join(
            '<tr><td>%s</td><td><form method=post action=/admin/grants><input type=hidden name=csrf value="%s">'
            '<input type=hidden name=op value=remove><input type=hidden name=room_id value=%d>'
            '<input type=hidden name=subject value="%s"><button type=submit>Remove</button></form></td></tr>' % (
                escape(g["nickname"]), escape(csrf), r["id"], escape(g["subject"]))
            for g in store.grants(r["id"]))
        gr += "<h3>%s</h3>%s" % (escape(r["name"]), ("<div class=wrap><table><tbody>%s</tbody></table></div>" % items)
                                 if items else "<p class=empty>No grants.</p>")
    room_opts = "".join('<option value="%d">%s</option>' % (r["id"], escape(r["name"])) for r in store.rooms())
    note = '<div class="msg %s" role=status>%s</div>' % ("ok" if ok else "err", escape(msg)) if msg else ""
    body = f"""<!doctype html><html lang=en><head><meta charset=utf-8>
<meta name=viewport content="width=device-width,initial-scale=1"><title>Rooms · Smart device admin</title>
<style>{CSS}</style></head><body><main>
<h1>Campus rooms</h1><p class=sub>Rooms shown on smart devices. Devices see rooms of their campus.</p>{note}
<section class=card><h2>Add room</h2>
<form method=post action=/admin/rooms>
<input type=hidden name=csrf value="{escape(csrf)}">
<label>Campus<select name=campus required>{opts}</select></label>
<label>Name<input name=name maxlength=80 required value="{escape(v.get('name', ''))}"></label>
<label>Location<input name=location maxlength=120 required placeholder="Floor 2, east wing" value="{escape(v.get('location', ''))}"></label>
<label>Capacity<input name=capacity type=number min=1 max=1000 required inputmode=numeric value="{escape(str(v.get('capacity', '')))}"></label>
<button type=submit>Add room</button></form></section>
<section class=card><h2>Door access grants</h2>
<form method=post action=/admin/grants>
<input type=hidden name=csrf value="{escape(csrf)}"><input type=hidden name=op value=add>
<label>Room<select name=room_id required>{room_opts}</select></label>
<label>Nickname<input name=nickname maxlength=8 pattern="[a-z]{{1,8}}" required autocomplete=off></label>
<button type=submit>Verify and grant</button></form>{gr}</section>
<section class=card><h2>Meeting participants</h2>
<form method=post action=/admin/participants>
<input type=hidden name=csrf value="{escape(csrf)}">
<label>Event ID<input name=event_id type=number min=1 required inputmode=numeric></label>
<label>Nickname<input name=nickname maxlength=8 pattern="[a-z]{{1,8}}" required autocomplete=off></label>
<label>Action<select name=op><option value=add>Add</option><option value=remove>Remove</option></select></label>
<button type=submit>Apply</button></form></section>
<section class=card><h2>Rooms ({len(store.rooms())})</h2>{table}</section>
</main></body></html>"""
    resp = HTMLResponse(body, status, dict(HEADERS))
    resp.set_cookie(COOKIE, csrf, httponly=True, samesite="strict", path="/admin", secure=False)
    return resp


@router.get("", response_class=HTMLResponse)
@router.get("/", response_class=HTMLResponse)
def index(request: Request, ok: int = 0, msg: str = ""):
    if (d := _gate(request)) is not None:
        return d
    csrf = request.cookies.get(COOKIE) or secrets.token_urlsafe(32)
    text = {"grant": "Grants updated.", "participant": "Participants updated."}.get(msg) or ("Room added." if ok else "")
    return _page(csrf, text, True)


@router.post("/rooms")
def add(request: Request, csrf: str = Form(""), campus: str = Form(""), name: str = Form(""),
        location: str = Form(""), capacity: str = Form("")):
    if (d := _gate(request)) is not None:
        return d
    cookie = request.cookies.get(COOKIE, "")
    if not cookie or not hmac.compare_digest(cookie.encode(), csrf.encode()):
        return _page(secrets.token_urlsafe(32), "Session expired. Please retry.", status=403)
    vals = {"campus": campus, "name": name, "location": location, "capacity": capacity}
    try:
        store.add_room(campus, name, location, int(capacity.strip()))
    except ValueError:
        return _page(cookie, "Invalid input: pick a campus, fill every field, capacity must be a positive number.",
                     status=422, values=vals)
    return RedirectResponse("/admin?ok=1", 303, dict(HEADERS))



def resolve(nickname: str) -> dict:
    """Verified nickname -> {subject, nickname} via the web-app; ValueError if unknown or unavailable."""
    base = identity._env("ROOM_IDENTITY_URL").rstrip("/")
    token = identity._env("ROOM_IDENTITY_TOKEN")
    if not identity._NICK.match(nickname or "") or len(token) < 32 or not identity._secure_url(base):
        raise ValueError("lookup unavailable")
    try:
        r = identity._http().get(base + "/api/room-identity/resolve", params={"nickname": nickname},
                                 headers={"Authorization": "Bearer " + token},
                                 timeout=httpx.Timeout(4.0, connect=2.0))
        data = r.json() if r.status_code == 200 and len(r.content) <= 1024 else None
    except (httpx.HTTPError, ValueError):
        data = None
    if not isinstance(data, dict) or not isinstance(data.get("subject"), str) \
            or not store.SUBJECT.match(data["subject"]) or data.get("nickname") != nickname:
        raise ValueError("no verified student with that nickname")
    return {"subject": data["subject"], "nickname": nickname}


def _mutation(request: Request, csrf: str, fn, done: str):
    if (d := _gate(request)) is not None:
        return d
    cookie = request.cookies.get(COOKIE, "")
    if not cookie or not hmac.compare_digest(cookie.encode(), csrf.encode()):
        return _page(secrets.token_urlsafe(32), "Session expired. Please retry.", status=403)
    try:
        fn()
    except ValueError as e:
        return _page(cookie, str(e), status=422)
    return RedirectResponse("/admin?msg=" + done, 303, dict(HEADERS))


@router.post("/grants")
def grants(request: Request, csrf: str = Form(""), op: str = Form(""), room_id: str = Form(""),
           nickname: str = Form(""), subject: str = Form("")):
    def run():
        if op not in ("add", "remove") or not room_id.strip().isdigit():
            raise ValueError("Invalid input.")
        rid = int(room_id)
        if op == "add":
            who = resolve(nickname.strip())
            store.grant_add(rid, who["subject"], who["nickname"])
        elif not store.grant_remove(rid, subject):
            raise ValueError("Grant not found.")
    return _mutation(request, csrf, run, "grant")


@router.post("/participants")
def participants(request: Request, csrf: str = Form(""), op: str = Form(""), event_id: str = Form(""),
                 nickname: str = Form("")):
    def run():
        if op not in ("add", "remove") or not event_id.strip().isdigit():
            raise ValueError("Invalid input.")
        who = resolve(nickname.strip())
        eid = int(event_id)
        if op == "add":
            store.participant_add(eid, who["subject"], who["nickname"])
        elif not store.participant_remove(eid, who["subject"]):
            raise ValueError("Participant not found.")
    return _mutation(request, csrf, run, "participant")
