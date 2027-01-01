"""An identity service that fails, stalls or lies never approves anyone."""

import httpx
import pytest
from fastapi import HTTPException

import identity

SUB = "a" * 24
TOKEN = "t" * 40


@pytest.fixture
def upstream(monkeypatch):
    """Set `upstream.reply` to a function of the request; it may raise a transport error."""
    for name, value in {
        "ID_ISSUER": "https://id.test", "ID_CLIENT_ID": "c", "ID_AUTH_API": "https://id.test/auth",
        "TERMINAL_API_TOKEN": TOKEN, "HARDWARE_PORTAL_TOKEN": TOKEN,
        "HARDWARE_READER_TOKEN": TOKEN, "ROOM_IDENTITY_URL": "https://room.test",
        "ROOM_IDENTITY_TOKEN": TOKEN,
    }.items():
        monkeypatch.setenv(name, value)
    box = type("Upstream", (), {})()
    box.reply = lambda request: httpx.Response(200, json={})
    monkeypatch.setattr(identity, "_client", httpx.Client(
        transport=httpx.MockTransport(lambda request: box.reply(request))))
    return box


def timeout(request):
    raise httpx.ReadTimeout("slow", request=request)


def terminal_state():
    return identity.State("", "b" * 43, None, 0, terminal="p" * 43)


@pytest.mark.parametrize("reply", [
    timeout,
    lambda r: httpx.Response(500, json={}),
    lambda r: httpx.Response(200, text="not json"),
    lambda r: httpx.Response(200, json={"qr": "x", "poll": "p" * 43, "interval": True, "expires_in": 60}),
    lambda r: httpx.Response(200, json={"qr": "x", "poll": "short", "interval": 1, "expires_in": 60}),
])
def test_a_broken_terminal_issue_is_a_gateway_error(upstream, reply):
    upstream.reply = reply
    with pytest.raises(HTTPException) as error:
        identity.begin()
    assert error.value.status_code == 502


@pytest.mark.parametrize(("reply", "status"), [
    (timeout, "pending"),
    (lambda r: httpx.Response(503, json={}), "pending"),
    (lambda r: httpx.Response(200, json={"status": "expired"}), "expired"),
    (lambda r: httpx.Response(200, json={"status": "denied"}), "denied"),
    (lambda r: httpx.Response(200, json={"status": "approved", "subject": "me"}), "denied"),
    (lambda r: httpx.Response(200, json={"status": "surprise"}), "denied"),
    (lambda r: httpx.Response(403, json={"status": "approved", "subject": SUB}), "denied"),
])
def test_terminal_poll_approves_only_a_well_formed_approval(upstream, reply, status):
    upstream.reply = reply
    assert identity.poll(terminal_state()) == (status, None, None)


@pytest.mark.parametrize("reply", [timeout, lambda r: httpx.Response(200, text="<html>")])
def test_card_start_without_an_answer_is_a_gateway_error(upstream, reply):
    upstream.reply = reply
    state = identity.State("d", "b" * 43, "C" * 43, 0)
    with pytest.raises(HTTPException) as error:
        identity.start(state, "04" + "0" * 12, "AF" + "0" * 16)
    assert error.value.status_code == 502
    assert state.exchange is None


@pytest.mark.parametrize(("poll", "consume", "status"), [
    ({"status": "expired"}, {}, "expired"),
    ({"status": "waiting"}, {}, "pending"),
    ({"status": "approved", "proof": "no"}, {}, "pending"),
    ({"status": "approved", "proof": "P" * 43}, {"subject": SUB, "method": "password"}, "denied"),
    ({"status": "approved", "proof": "P" * 43}, {"subject": "x", "method": "id_card"}, "denied"),
])
def test_card_finish_approves_only_a_consumed_card_proof(upstream, poll, consume, status):
    answers = {"finish": {"ok": True}, "poll": poll, "consume": consume}
    upstream.reply = lambda r: httpx.Response(200, json=answers[r.url.path.rsplit("/", 1)[-1]])
    state = identity.State("d", "b" * 43, "C" * 43, 0, exchange="E" * 43)
    response = "00" + "A" * 16
    assert identity.finish(state, "E" * 43, response) == (status, None, None)
    assert state.exchange is None, "an exchange is single use"


def test_cancel_denies_even_when_upstream_is_down(upstream):
    upstream.reply = timeout
    state = identity.State("d", "b" * 43, "C" * 43, 0, terminal="p" * 43)
    identity.cancel(state)
    assert identity.poll(state) == ("denied", None, None)


@pytest.mark.parametrize("reply", [
    timeout,
    lambda r: httpx.Response(200, json=["list"]),
    lambda r: httpx.Response(200, text="x" * 2000),
    lambda r: httpx.Response(403, json={"code": "secret_reason"}),
    lambda r: httpx.Response(200, json={"subject": SUB, "nickname": "other"}),
])
def test_face_check_that_cannot_be_trusted_is_unavailable(upstream, reply):
    upstream.reply = reply
    assert identity.face_access("ada") == {
        "ok": False, "code": "unavailable", "text": identity.FACE_FAILED}


@pytest.mark.parametrize("reply", [
    timeout,
    lambda r: httpx.Response(500, json={}),
    lambda r: httpx.Response(200, json={"status": "maybe"}),
    lambda r: httpx.Response(200, json={"status": "approved", "subject": "x", "nickname": "ada"}),
])
def test_room_frame_that_cannot_be_trusted_is_unavailable(upstream, reply):
    upstream.reply = reply
    with pytest.raises(identity.RoomUnavailable):
        identity.room_frame(b"jpeg", "cam-1", 0, 0, "single", [])
