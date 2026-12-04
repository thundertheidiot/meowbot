#!/usr/bin/env python3
"""Register local test users on the dev homeserver and create an encrypted test room.

Stdlib only. Requires the server from dev/run-server.sh to be running.
"""
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ.get("MEOW_HS_URL", "http://127.0.0.1:6167")
TOKEN = os.environ.get("MEOW_REG_TOKEN", "meowtest")
SERVER_NAME = "localhost"
USERS = [
    ("admin", "admin"),  # first registered user becomes server admin
    ("tester", "tester"),
    ("meowbot", "meowbot"),
]
ROOM_NAME = "meowbot test"
PLAIN_ROOM_NAME = "meowbot plain"
HERE = os.path.dirname(os.path.abspath(__file__))
ROOM_ID_FILE = os.path.join(HERE, "data", "room_id")
PLAIN_ROOM_ID_FILE = os.path.join(HERE, "data", "plain_room_id")


def request(method, path, body=None, token=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method)
    req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", "Bearer " + token)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw or b"{}")
        except ValueError:
            return e.code, {"raw": raw.decode(errors="replace")}


# On a fresh database the server prints a one-time bootstrap token that is the
# only valid token until the first account exists. Pass it as MEOW_BOOTSTRAP_TOKEN.
LOG_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "server.log")


def bootstrap_token():
    """MEOW_BOOTSTRAP_TOKEN wins; otherwise scrape the last banner token from dev/data/server.log."""
    env = os.environ.get("MEOW_BOOTSTRAP_TOKEN", "")
    if env:
        return env
    try:
        text = open(LOG_FILE, errors="replace").read()
    except OSError:
        return ""
    text = re.sub(r"\x1b\[[0-9;]*m", "", text)
    found = re.findall(r"registration token\s+([A-Za-z0-9]{12,})", text)
    return found[-1] if found else ""


def wait_for_bootstrap_token(seconds=15):
    """The banner is printed just after the listener opens, so poll the log briefly."""
    deadline = time.time() + seconds
    while True:
        token = bootstrap_token()
        if token or time.time() >= deadline:
            return token
        time.sleep(0.5)


def register(username, password):
    path = "/_matrix/client/v3/register"
    status, body = request("POST", path, {"username": username, "password": password})
    for token in [TOKEN, bootstrap_token() or None]:
        if status != 401 or "session" not in body:
            break
        if token is None:
            token = wait_for_bootstrap_token()
            if not token:
                break
        status, body = request("POST", path, {
            "username": username,
            "password": password,
            "auth": {"type": "m.login.registration_token", "token": token, "session": body["session"]},
        })
        if body.get("errcode") != "M_FORBIDDEN":
            break
    if status == 200:
        return "registered", body
    if body.get("errcode") == "M_USER_IN_USE":
        return "exists", body
    return "error", {"status": status, **body}


def login(username, password):
    status, body = request("POST", "/_matrix/client/v3/login", {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": username},
        "password": password,
    })
    if status != 200:
        raise SystemExit(f"login failed for {username}: {status} {body}")
    return body["access_token"], body["user_id"]


# Room version 12 gives the creator (tester) implicit infinite power, and the spec
# forbids listing the creator in `users`, so only the bot needs an entry here.
POWER_LEVELS = {
    "users": {f"@meowbot:{SERVER_NAME}": 50},
}


def create_room(token, name, encrypted):
    initial_state = []
    if encrypted:
        initial_state.append({
            "type": "m.room.encryption",
            "state_key": "",
            "content": {"algorithm": "m.megolm.v1.aes-sha2"},
        })
    status, body = request("POST", "/_matrix/client/v3/createRoom", {
        "name": name,
        "preset": "private_chat",
        "invite": [f"@meowbot:{SERVER_NAME}"],
        "initial_state": initial_state,
        "power_level_content_override": POWER_LEVELS,
    }, token=token)
    if status != 200:
        raise SystemExit(f"createRoom {name!r} failed: {status} {body}")
    room_id = body["room_id"]
    return room_id


def ensure_room(token, name, encrypted, id_file):
    """Create the room once; later runs reuse the id recorded in id_file."""
    if os.path.exists(id_file) and open(id_file).read().strip():
        room_id = open(id_file).read().strip()
        print(f"{name!r} already recorded: {room_id}")
        return room_id
    room_id = create_room(token, name, encrypted)
    os.makedirs(os.path.dirname(id_file), exist_ok=True)
    with open(id_file, "w") as f:
        f.write(room_id + "\n")
    print(f"created {'encrypted' if encrypted else 'plain'} room {name!r}: {room_id}")
    return room_id


def main():
    try:
        request("GET", "/_matrix/client/versions")
    except OSError as e:
        sys.exit(f"homeserver not reachable at {BASE}: {e}\nstart it with ./dev/run-server.sh")

    for username, password in USERS:
        result, body = register(username, password)
        if result == "error":
            sys.exit(f"register {username} failed: {body}")
        print(f"{username}: {result}")

    results = {}
    for username, password in USERS:
        token, user_id = login(username, password)
        results[username] = (token, user_id)
        print(f"login ok: {user_id}")

    tester_token, _ = results["tester"]
    ensure_room(tester_token, ROOM_NAME, True, ROOM_ID_FILE)
    ensure_room(tester_token, PLAIN_ROOM_NAME, False, PLAIN_ROOM_ID_FILE)
    print(f"ROOM_ID={open(ROOM_ID_FILE).read().strip()}")
    print(f"PLAIN_ROOM_ID={open(PLAIN_ROOM_ID_FILE).read().strip()}")


if __name__ == "__main__":
    main()
