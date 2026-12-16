"""Door camera endpoint: POST /v1/camera/frame.

A camera authenticates with its own bearer (settings "cameras"); its room and door come from
settings, never from the request alone. The JPEG is forwarded in memory to the web-app room
identity service and is never stored or logged. Identity only yields a subject: the decision is
taken here by store.camera_apply (and, for a terminal check-in, store.apply) on the stable
subject. Anything unexpected fails closed (no unlock).
"""
import asyncio
import logging
import re
import threading
import time
from collections import OrderedDict
from typing import Callable, Literal, Optional

from fastapi import APIRouter, Depends, Header, HTTPException, Request, Response
from fastapi.security import HTTPAuthorizationCredentials, HTTPBearer
from pydantic import BaseModel

import identity
import store

log = logging.getLogger(__name__)

MAX_FRAME = 128 * 1024
NONCE = re.compile(r"^[0-9a-f]{16,64}$")
MIN_INTERVAL = 0.4  # seconds between frames per camera
UNLOCK_COOLDOWN = 5.0  # no new decision after an unlock
DENY_COOLDOWN = 3.0  # no new decision after a denial
NONCE_TTL = 300.0
NONCE_KEEP = 512
DEADLINE = 7.0  # whole identity round-trip; slower means fail closed
MAX_INFLIGHT = 4

clock = time.monotonic  # overridable in tests
router = APIRouter()
bearer = HTTPBearer(auto_error=False)


class CameraOut(BaseModel):
    status: Literal["idle", "left", "right", "approved", "denied"]
    unlock: bool
    nonce: str


class _Camera:
    def __init__(self):
        self.lock = threading.Lock()  # one frame at a time
        self.last = 0.0
        self.blocked_until = 0.0
        self.denied_until = 0.0  # applies to auto only; an explicit button press is never muted
        self.nonces: OrderedDict[str, float] = OrderedDict()


_cameras: dict[str, _Camera] = {}
_registry = threading.Lock()
_slots = threading.BoundedSemaphore(MAX_INFLIGHT)

# Companion hooks, installed by main (which owns pending actions).
_active: Callable[[str, int], list] = lambda cid, room: []
_complete: Callable[[list, str, str], bool] = lambda pending, subject, nickname: False
_params: Callable[[list, str], Optional[tuple]] = lambda pending, cid: None


def configure(active, complete, params):
    global _active, _complete, _params
    _active, _complete, _params = active, complete, params


def camera_id(cred: Optional[HTTPAuthorizationCredentials] = Depends(bearer)) -> str:
    cid = store.camera(cred.credentials) if cred else None
    if cid is None:
        raise HTTPException(401, "invalid token", headers={"WWW-Authenticate": "Bearer"})
    return cid


def _loopback(request: Request) -> bool:
    host = request.client.host if request.client else ""
    return host in ("127.0.0.1", "::1", "localhost")


def _state(cid: str) -> _Camera:
    with _registry:
        return _cameras.setdefault(cid, _Camera())


def _fresh(cam: _Camera, nonce: str, now: float) -> bool:
    while cam.nonces and next(iter(cam.nonces.values())) < now:
        cam.nonces.popitem(last=False)
    if nonce in cam.nonces:
        return False
    cam.nonces[nonce] = now + NONCE_TTL
    while len(cam.nonces) > NONCE_KEEP:
        cam.nonces.popitem(last=False)
    return True


async def _body(request: Request) -> bytes:
    declared = request.headers.get("content-length", "")
    if declared and (not declared.isdigit() or int(declared) > MAX_FRAME):
        raise HTTPException(413, "frame too large")
    data = bytearray()
    async for chunk in request.stream():
        data += chunk
        if len(data) > MAX_FRAME:
            raise HTTPException(413, "frame too large")
    if len(data) < 4 or data[:2] != b"\xff\xd8":
        raise HTTPException(415, "image/jpeg required")
    return bytes(data)


class _Gate:
    """Timeout/commit handshake: after a timeout no side effect may start; once one has, it is awaited."""

    def __init__(self):
        self.lock = threading.Lock()
        self.cancelled = False
        self.committing = False

    def commit(self):
        with self.lock:
            if self.cancelled:
                raise HTTPException(504, "identity timeout")
            self.committing = True

    def cancel(self) -> bool:
        """True when cancelled before any mutation began."""
        with self.lock:
            if self.committing:
                return False
            self.cancelled = True
            return True


def _decide(gate, cid, room_id, mode, horizontal, vertical, door_ok, jpeg):
    """Blocking: identity round-trip and authorization. Runs in a worker thread."""
    try:
        roster = store.camera_roster(room_id)
        # Re-check the access list per frame: a revoked binding stops companion check-in.
        pending = [p for p in _active(cid, room_id) if store.camera_allowed(p.device_id, cid, room_id)]
        override = _params(pending, cid)
        if override:
            horizontal, vertical = override
        if not roster:
            return "denied" if mode == "button" else "idle", False
        try:
            seen = identity.room_frame(jpeg, cid, horizontal, vertical,
                                       "button" if (mode == "button" or pending) else "auto", roster)
        except identity.RoomUnavailable:
            raise HTTPException(503, "identity unavailable") from None
        if seen["status"] != "approved":
            return seen["status"], False
        subject, nickname = seen["subject"], seen["nickname"]
        if nickname not in roster:
            return "denied", False
        gate.commit()
        done = bool(pending) and _complete(pending, subject, nickname)
        allowed = done or store.camera_apply(room_id, subject, nickname, mode == "button")
        return ("approved", door_ok) if allowed else ("denied", False)
    except HTTPException:
        raise
    except Exception:
        log.warning("camera decision failed")  # no payload, headers or identities
        raise HTTPException(503, "decision unavailable") from None
    finally:
        _slots.release()


@router.post(
    "/v1/camera/frame",
    response_model=CameraOut,
    tags=["camera"],
    summary="Submit one JPEG frame for door/check-in identification",
    openapi_extra={"requestBody": {"required": True, "content": {"image/jpeg": {
        "schema": {"type": "string", "format": "binary", "maxLength": MAX_FRAME}}}}},
)
async def frame(
    request: Request,
    response: Response,
    cid: str = Depends(camera_id),
    x_room_id: int = Header(description="Numeric room id; must match the room bound to the camera"),
    x_door_id: str = Header("", max_length=64, description="Door id; empty disables unlock"),
    x_mode: Literal["auto", "button"] = Header(description="auto = entry only; button = explicit check-in"),
    x_horizontal: int = Header(60, ge=10, le=100, description="Full/centre percentage"),
    x_vertical: int = Header(60, ge=10, le=100, description="Full/centre percentage"),
    x_nonce: str = Header(description="Fresh random hex per frame (16-64 chars)"),
) -> CameraOut:
    response.headers["Cache-Control"] = "no-store"
    if request.url.scheme != "https" and not _loopback(request):
        raise HTTPException(400, "https required")
    if request.headers.get("content-type", "").split(";")[0].strip().lower() != "image/jpeg":
        raise HTTPException(415, "image/jpeg required")
    info = store.camera_info(cid)
    if info is None or info["room_id"] != x_room_id or info["door_id"] != x_door_id:
        raise HTTPException(403, "camera is not bound to this room or door")
    if not NONCE.match(x_nonce):
        raise HTTPException(422, "invalid nonce")
    cam = _state(cid)
    if not cam.lock.acquire(blocking=False):
        raise HTTPException(429, "busy", headers={"Retry-After": "1"})
    try:
        now = clock()
        with _registry:
            fresh = _fresh(cam, x_nonce, now)
            too_fast = now - cam.last < MIN_INTERVAL
            cam.last = now
        if not fresh:
            raise HTTPException(409, "nonce reused")
        if too_fast:
            raise HTTPException(429, "too fast", headers={"Retry-After": "1"})
        if now < cam.blocked_until or (x_mode == "auto" and now < cam.denied_until):
            return CameraOut(status="idle", unlock=False, nonce=x_nonce)
        jpeg = await _body(request)
        if not _slots.acquire(blocking=False):
            raise HTTPException(503, "busy", headers={"Retry-After": "1"})
        gate = _Gate()
        task = asyncio.create_task(asyncio.to_thread(
            _decide, gate, cid, info["room_id"], x_mode, x_horizontal, x_vertical,
            bool(info["door_id"]), jpeg))
        try:
            status, unlock = await asyncio.wait_for(asyncio.shield(task), DEADLINE)
        except asyncio.TimeoutError:
            if gate.cancel():
                task.add_done_callback(lambda t: t.exception())  # retrieve, never log
                raise HTTPException(504, "identity timeout") from None
            status, unlock = await task  # mutation already begun: report its committed outcome
        done = clock()
        if unlock:
            cam.blocked_until = done + UNLOCK_COOLDOWN
        elif status == "denied":
            cam.denied_until = done + DENY_COOLDOWN
        return CameraOut(status=status, unlock=unlock, nonce=x_nonce)
    finally:
        cam.lock.release()
