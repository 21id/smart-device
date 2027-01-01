import secrets
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager
import threading
import time
from dataclasses import dataclass, field
from typing import Literal, Optional

from pathlib import Path

from fastapi import Depends, FastAPI, HTTPException, Response
from fastapi.responses import FileResponse
from fastapi.staticfiles import StaticFiles
from fastapi.security import HTTPAuthorizationCredentials, HTTPBearer
from pydantic import BaseModel, ConfigDict, Field, model_validator

import admin
import camera
import floors
import identity
import retention
import sessions
import site_booking
import store

Status = Literal["pending", "approved", "denied", "expired", "conflict"]
TERMINAL = {"approved", "denied", "expired", "conflict"}
RETAIN = 120  # seconds a finished action stays queryable
MAX_PENDING = 4  # unfinished actions per device
MAX_CARD_STARTS = 5  # card/start calls per action
FACE_WAIT = 1.0  # seconds a new action may wait for the named face check
_face_checks = ThreadPoolExecutor(max_workers=4, thread_name_prefix="face-check")


class Event(BaseModel):
    id: int
    start: int
    end: int
    title: str
    owner: str
    participants: list[str]
    checked_in: bool


class Room(BaseModel):
    id: int
    name: str
    location: str
    capacity: int
    durations: list[int]
    events: list[Event]


class Schedule(BaseModel):
    now: int
    offset: int
    rooms: list[Room]


class CameraRef(BaseModel):
    model_config = ConfigDict(extra="forbid")
    id: str = Field(min_length=1, max_length=64)
    horizontal: int = Field(ge=10, le=100)
    vertical: int = Field(ge=10, le=100)


class ActionIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    room_id: int
    action: Literal["book", "checkin", "cancel", "report"]
    event_id: Optional[int] = None
    start: Optional[int] = None
    duration: Optional[int] = None
    cameras: Optional[list[CameraRef]] = Field(default=None, max_length=8)

    @model_validator(mode="after")
    def _conditional(self):
        need = {"book": {"start", "duration"}, "checkin": {"event_id"},
                "cancel": {"event_id"}, "report": {"event_id"}}[self.action]
        got = {k for k in ("event_id", "start", "duration") if getattr(self, k) is not None}
        if got != need:
            raise ValueError(f"{self.action} requires exactly {sorted(need)}")
        if (self.start is not None and self.start <= 0) or \
                (self.duration is not None and self.duration <= 0):
            raise ValueError("start and duration must be positive")
        return self


class FaceNote(BaseModel):
    code: str
    text: str


class ActionOut(BaseModel):
    id: str
    qr: str
    interval: int
    expires_in: int
    face: Optional[FaceNote] = None  # neutral: the camera cannot be used for this booking


class PollOut(BaseModel):
    status: Status


class CardStartIn(BaseModel):
    uid: str
    challenge: str


class CardStartOut(BaseModel):
    exchange: str
    command: str


class CardFinishIn(BaseModel):
    exchange: str
    response: str


@dataclass
class Pending:
    device_id: int
    action: dict
    state: object
    interval: int
    deadline: float
    status: str = "pending"
    next_poll: float = 0.0
    lock: threading.Lock = field(default_factory=threading.Lock)
    cleanup: float = 0.0
    card_starts: int = 0
    cameras: dict = field(default_factory=dict)  # camera id -> (horizontal, vertical)


@asynccontextmanager
async def lifespan(_: FastAPI):
    store.init()
    sessions.init()
    floors.init()
    retention.start()
    yield


app = FastAPI(title="Smart device API", lifespan=lifespan)
app.include_router(admin.router)
app.include_router(camera.router)
app.include_router(sessions.router)
app.include_router(floors.router)
app.include_router(site_booking.router)

STATIC = Path(__file__).parent / "static"
CSP = ("default-src 'none'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; "
       "img-src 'self' data: blob:; connect-src 'self'; font-src 'self'; manifest-src 'self'; "
       "object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'")
SECURITY = {
    "Content-Security-Policy": CSP,
    "X-Content-Type-Options": "nosniff",
    "X-Frame-Options": "DENY",
    "Referrer-Policy": "no-referrer",
    "Strict-Transport-Security": "max-age=31536000; includeSubDomains",
    "Permissions-Policy": "camera=(), microphone=(), geolocation=()",
    "Cross-Origin-Opener-Policy": "same-origin",
}


@app.middleware("http")
async def _headers(request, call_next):
    response = await call_next(request)
    path = request.url.path
    if path.startswith(("/v1/camera/", "/site/")) or path in ("/", "/manage"):
        response.headers["Cache-Control"] = "no-store"
    if not path.startswith("/admin"):  # the legacy admin page renders inline styles
        for k, v in SECURITY.items():
            response.headers.setdefault(k, v)
    return response


@app.get("/healthz", include_in_schema=False)
def healthz() -> dict:
    return {"ok": True}


@app.get("/", include_in_schema=False)
@app.get("/manage", include_in_schema=False)
def index() -> FileResponse:
    return FileResponse(STATIC / "index.html", media_type="text/html")


app.mount("/static", StaticFiles(directory=STATIC), name="static")
bearer = HTTPBearer(auto_error=False)
_actions: dict[str, Pending] = {}
_guard = threading.Lock()
_reserved: dict[int, int] = {}  # begin() calls in flight per device


def device_id(cred: Optional[HTTPAuthorizationCredentials] = Depends(bearer)) -> int:
    did = store.device(cred.credentials) if cred else None
    if did is None:
        raise HTTPException(401, "invalid token", headers={"WWW-Authenticate": "Bearer"})
    return did


def _sweep(now: float) -> None:
    for p in list(_actions.values()):  # abandoned pending entries
        if p.status == "pending" and now >= p.deadline and p.lock.acquire(blocking=False):
            try:
                _expire(p, now)
            finally:
                p.lock.release()
    for k in [k for k, p in _actions.items() if p.cleanup and p.cleanup < now]:
        del _actions[k]


def _get(aid: str, did: int) -> Pending:
    with _guard:
        _sweep(time.monotonic())
        p = _actions.get(aid)
    if p is None or p.device_id != did:
        raise HTTPException(404, "unknown action")
    return p


def _finish(p: Pending, status: str, now: float) -> str:
    p.status = status
    p.cleanup = now + RETAIN
    return status


def _resolve(p: Pending, result: tuple, now: float) -> str:
    status, subject, display = result
    if status == "approved":
        try:
            status = store.apply(p.device_id, p.action, subject, display)
        except Exception:
            # never retry a mutation that may have partially run
            _finish(p, "conflict", now)
            raise
        if status not in TERMINAL:
            status = "conflict"
    if status in TERMINAL:
        return _finish(p, status, now)
    return "pending"


def _expire(p: Pending, now: float) -> bool:
    if p.status == "pending" and now >= p.deadline:
        identity.cancel(p.state)
        _finish(p, "expired", now)
    return p.status != "pending"


def _camera_active(cid: str, room_id: int) -> list:
    now = time.monotonic()
    with _guard:
        items = list(_actions.values())
    return [p for p in items if p.status == "pending" and now < p.deadline and cid in p.cameras
            and p.action.get("action") == "checkin" and p.action.get("room_id") == room_id]


def _camera_params(pending: list, cid: str):
    return pending[0].cameras[cid] if pending else None


def _camera_complete(pending: list, subject: str, nickname: str) -> bool:
    """Check in only the pending action this subject owns; others stay pending."""
    ok = False
    for p in pending:
        with p.lock:
            now = time.monotonic()
            if _expire(p, now) or p.status != "pending":
                continue
            try:
                result = store.apply(p.device_id, p.action, subject, nickname)
            except Exception:
                _finish(p, "conflict", now)
                continue
            if result == "approved":
                _finish(p, "approved", now)
                ok = True
    return ok


camera.configure(_camera_active, _camera_complete, _camera_params)


@app.get("/v1/schedule", response_model=Schedule)
def schedule(did: int = Depends(device_id)) -> dict:
    return store.schedule(did)


def _face_note(did: int, action: ActionIn) -> Optional[FaceNote]:
    """Neutral hint for a booking with one student; the QR never waits for it longer than FACE_WAIT."""
    names = [name for room in store.schedule(did)["rooms"] if room["id"] == action.room_id
             for e in room["events"] if e["id"] == action.event_id for name in e["participants"]]
    if len(names) != 1 or not store.NICK.match(names[0].lower()):
        return None
    check = _face_checks.submit(identity.face_access, names[0].lower())
    try:
        return None if check.result(FACE_WAIT)["ok"] else FaceNote(**identity.FACE_PUBLIC)
    except TimeoutError:
        check.cancel()
        return None


@app.post("/v1/actions", response_model=ActionOut)
def create_action(body: ActionIn, did: int = Depends(device_id)) -> ActionOut:
    cams = {}
    if body.cameras:
        if body.action != "checkin":
            raise HTTPException(422, "cameras are only for checkin")
        for c in body.cameras:
            if c.id in cams or not store.camera_allowed(did, c.id, body.room_id):
                raise HTTPException(403, "camera not allowed")
            cams[c.id] = (c.horizontal, c.vertical)
    with _guard:
        _sweep(time.monotonic())
        live = sum(1 for p in _actions.values()
                   if p.device_id == did and p.status == "pending")
        if live + _reserved.get(did, 0) >= MAX_PENDING:
            raise HTTPException(429, "too many pending actions")
        _reserved[did] = _reserved.get(did, 0) + 1
    try:
        state, qr, interval, expires_in = identity.begin()
        aid = secrets.token_urlsafe(16)
        now = time.monotonic()
        p = Pending(did, body.model_dump(exclude_none=True, exclude={"cameras"}), state, interval,
                    now + expires_in, next_poll=now + interval, cameras=cams)
        with _guard:
            _actions[aid] = p
    finally:
        with _guard:
            _reserved[did] -= 1
            if not _reserved[did]:
                del _reserved[did]
    return ActionOut(id=aid, qr=qr, interval=interval, expires_in=expires_in,
                     face=_face_note(did, body) if cams else None)


@app.post("/v1/actions/{aid}/poll", response_model=PollOut)
def poll(aid: str, did: int = Depends(device_id)) -> PollOut:
    p = _get(aid, did)
    with p.lock:
        now = time.monotonic()
        if _expire(p, now) or p.status != "pending":
            return PollOut(status=p.status)
        if now < p.next_poll:
            p.interval += 1
            p.next_poll = now + p.interval
            raise HTTPException(429, "slow down",
                                headers={"Retry-After": str(p.interval)})
        p.next_poll = now + p.interval
        try:
            result = identity.poll(p.state)
        except identity.SlowDown:
            p.interval += 5
            p.next_poll = now + p.interval
            raise HTTPException(429, "slow down",
                                headers={"Retry-After": str(p.interval)})
        return PollOut(status=_resolve(p, result, time.monotonic()))


@app.post("/v1/actions/{aid}/card/start", response_model=CardStartOut)
def card_start(aid: str, body: CardStartIn, did: int = Depends(device_id)) -> dict:
    p = _get(aid, did)
    with p.lock:
        if _expire(p, time.monotonic()) or p.status != "pending":
            raise HTTPException(409, "action is " + p.status)
        if p.card_starts >= MAX_CARD_STARTS:
            raise HTTPException(429, "too many card starts")
        p.card_starts += 1
        return identity.start(p.state, body.uid, body.challenge)


@app.post("/v1/actions/{aid}/card/finish", response_model=PollOut)
def card_finish(aid: str, body: CardFinishIn, did: int = Depends(device_id)) -> PollOut:
    p = _get(aid, did)
    with p.lock:
        if _expire(p, time.monotonic()) or p.status != "pending":
            return PollOut(status=p.status)
        result = identity.finish(p.state, body.exchange, body.response)
        return PollOut(status=_resolve(p, result, time.monotonic()))


@app.delete("/v1/actions/{aid}", status_code=204)
def cancel(aid: str, did: int = Depends(device_id)) -> Response:
    p = _get(aid, did)
    with p.lock:
        if p.status == "pending":
            identity.cancel(p.state)
            _finish(p, "denied", time.monotonic())
    with _guard:
        _actions.pop(aid, None)
    return Response(status_code=204)
