"""Website booking API: schedule, bookings, campuses, rooms, grants, participants. Same rules as the terminal."""
from datetime import date
from typing import Literal, Optional

from fastapi import APIRouter, Depends, HTTPException, Query
from pydantic import BaseModel, ConfigDict, Field

import admin
import sessions
import store

router = APIRouter(prefix="/site")


class BookIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    room_id: int
    start: int = Field(gt=0)
    duration: int = Field(gt=0)


class CampusIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    id: str = Field(max_length=32)
    name: str = Field(max_length=100)
    timezone: str = Field(max_length=64)


class RoomIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    campus: str = Field(max_length=32)
    name: str = Field(max_length=100)
    location: str = Field(max_length=200)
    capacity: int = Field(gt=0, le=10000)


class GrantIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    room_id: int
    nickname: str = Field(max_length=16)
    action: Literal["add", "remove"]


class ParticipantIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    event_id: int
    nickname: str = Field(max_length=16)
    action: Literal["add", "remove"]


def _bad(e: ValueError):
    return HTTPException(422, str(e))


@router.get("/schedule")
def schedule(room_id: int, day: str = Query(pattern=r"^\d{4}-\d{2}-\d{2}$"),
             user: Optional[dict] = Depends(sessions.optional_user)) -> dict:
    try:
        d = date.fromisoformat(day)
    except ValueError:
        raise HTTPException(422, "invalid day")
    r = store.site_schedule(room_id, d, user["subject"] if user else None)
    if r is None:
        raise HTTPException(404, "unknown room")
    return r


@router.post("/bookings")
def book(body: BookIn, user: dict = Depends(sessions.require_user)) -> dict:
    try:
        res = store.site_book(body.room_id, body.start, body.duration, user["subject"], user["nickname"])
    except ValueError as e:
        raise _bad(e)
    if res == "conflict":
        raise HTTPException(409, "slot is no longer available")
    if res != "approved":
        raise HTTPException(403, "booking not allowed")
    return {"ok": True}


@router.delete("/bookings/{event_id}")
def cancel(event_id: int, user: dict = Depends(sessions.require_user)) -> dict:
    if store.site_cancel(event_id, user["subject"]) != "approved":
        raise HTTPException(404, "booking not found")  # same answer for foreign, past and missing
    return {"ok": True}


@router.post("/campuses")
def campus(body: CampusIn, _: dict = Depends(sessions.require_admin)) -> dict:
    try:
        store.add_site_campus(body.id, body.name, body.timezone)
    except ValueError as e:
        raise _bad(e)
    return {"ok": True, "id": body.id}


@router.post("/rooms")
def room(body: RoomIn, _: dict = Depends(sessions.require_admin)) -> dict:
    try:
        rid = store.add_room(body.campus, body.name, body.location, body.capacity)
    except ValueError as e:
        raise _bad(e)
    return {"ok": True, "id": rid}


@router.get("/grants")
def grants(room_id: int, _: dict = Depends(sessions.require_admin)) -> dict:
    return {"grants": [g["nickname"] for g in store.grants(room_id)]}


@router.post("/grants")
def grant(body: GrantIn, _: dict = Depends(sessions.require_admin)) -> dict:
    try:
        who = admin.resolve(body.nickname.strip())
        if body.action == "add":
            store.grant_add(body.room_id, who["subject"], who["nickname"])
        elif not store.grant_remove(body.room_id, who["subject"]):
            raise ValueError("grant not found")
    except ValueError as e:
        raise _bad(e)
    return {"ok": True}


@router.post("/participants")
def participant(body: ParticipantIn, _: dict = Depends(sessions.require_admin)) -> dict:
    try:
        who = admin.resolve(body.nickname.strip())
        if body.action == "add":
            store.participant_add(body.event_id, who["subject"], who["nickname"])
        elif not store.participant_remove(body.event_id, who["subject"]):
            raise ValueError("participant not found")
    except ValueError as e:
        raise _bad(e)
    return {"ok": True}
