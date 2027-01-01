"""smoke.py is the local backend CI renders the QR page from: start it and use it."""

import os
import socket
import threading
import time

import httpx
import pytest
import uvicorn

import main
import smoke


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def backend(monkeypatch):
    environment = dict(os.environ)
    monkeypatch.setattr(smoke, "API_PORT", free_port())
    monkeypatch.setattr(smoke, "ISSUER_PORT", free_port())
    monkeypatch.setattr(smoke.sys, "argv", ["smoke.py"])
    monkeypatch.setattr(smoke.Issuer, "codes", {})
    monkeypatch.setattr(smoke.Issuer, "auto", None)
    servers = []

    def run(app, **options):
        servers.append(uvicorn.Server(uvicorn.Config(app, **options)))
        servers[0].run()

    monkeypatch.setattr(uvicorn, "run", run)
    main._actions.clear()
    thread = threading.Thread(target=smoke.main, daemon=True)
    thread.start()
    deadline = time.monotonic() + 10
    while not (servers and servers[0].started):
        assert thread.is_alive() and time.monotonic() < deadline, "smoke backend did not start"
        time.sleep(0.02)
    with httpx.Client(base_url=f"http://127.0.0.1:{smoke.API_PORT}", trust_env=False) as client:
        yield client
    servers[0].should_exit = True
    thread.join(10)
    main._actions.clear()
    os.environ.clear()
    os.environ.update(environment)


def auth(device: int) -> dict:
    return {"Authorization": f"Bearer {smoke.TOKENS[device]}"}


def checkin(backend) -> tuple[str, str]:
    room = backend.get("/v1/schedule", headers=auth(1)).json()["rooms"][0]
    action = backend.post("/v1/actions", headers=auth(1), json={
        "action": "checkin", "room_id": room["id"], "event_id": room["events"][0]["id"]})
    assert action.status_code == 200, action.text
    return action.json()["id"], action.json()["qr"]


def poll(backend, action: str) -> str:
    time.sleep(1.05)  # the fake issuer asks for one second between polls
    return backend.post(f"/v1/actions/{action}/poll", headers=auth(1)).json()["status"]


def test_seeded_rooms_are_scoped_to_each_device(backend):
    assert backend.get("/healthz").json() == {"ok": True}
    assert backend.get("/v1/schedule").status_code == 401
    names = {d: [r["name"] for r in backend.get("/v1/schedule", headers=auth(d)).json()["rooms"]]
             for d in (1, 2, 3)}
    assert names == {1: ["Aurora", "Borealis"], 2: ["Cosmos"], 3: ["Aurora"]}


def test_owner_checks_in_by_approving_the_qr(backend):
    action, qr = checkin(backend)
    assert poll(backend, action) == "pending"
    assert httpx.get(qr, trust_env=False).json()["state"] == "approved"
    assert poll(backend, action) == "approved"


@pytest.mark.parametrize(("change", "status"), [
    (lambda qr: qr.replace("/approve", "/deny"), "denied"),
    (lambda qr: qr + "&user=bob", "denied"),  # not a participant
])
def test_a_refusal_or_another_student_does_not_check_in(backend, change, status):
    action, qr = checkin(backend)
    httpx.get(change(qr), trust_env=False).raise_for_status()
    assert poll(backend, action) == status
    event = backend.get("/v1/schedule", headers=auth(1)).json()["rooms"][0]["events"][0]
    assert not event.get("checked_in")


def test_fake_issuer_rejects_unknown_codes(backend):
    issuer = f"http://127.0.0.1:{smoke.ISSUER_PORT}"
    with httpx.Client(base_url=issuer, trust_env=False) as client:
        assert client.get("/approve?code=nope").status_code == 404
        assert client.get("/userinfo").status_code == 401
        assert client.post("/oauth2/token", data={"device_code": "nope"}).json() == {
            "error": "invalid_grant"}
        assert client.get("/other").status_code == client.post("/other").status_code == 404
