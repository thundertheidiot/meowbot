#!/usr/bin/env python3
"""Invite a user to the dev test rooms as tester and give it power level 50.

Usage: dev/invite-user.py [USER_LOCALPART ...]     (default: meowtoken)
Rooms come from dev/data/room_id and dev/data/plain_room_id (see setup-users.py).
Idempotent: an already-joined or invited user is left alone. Stdlib only.
"""
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ.get("MEOW_HS_URL", "http://127.0.0.1:6167")
HERE = os.path.dirname(os.path.abspath(__file__))
ROOM_FILES = [os.path.join(HERE, "data", "room_id"), os.path.join(HERE, "data", "plain_room_id")]
SERVER_NAME = "localhost"


def call(method, path, body=None, token=None):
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


def main():
    users = sys.argv[1:] or ["meowtoken"]
    status, body = call("POST", "/_matrix/client/v3/login", {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": "tester"},
        "password": "tester",
    })
    if status != 200:
        sys.exit(f"tester login failed: {status} {body}")
    token = body["access_token"]
    for id_file in ROOM_FILES:
        room = urllib.parse.quote(open(id_file).read().strip())
        for local in users:
            mxid = f"@{local}:{SERVER_NAME}"
            status, body = call("POST", f"/_matrix/client/v3/rooms/{room}/invite", {"user_id": mxid}, token)
            print(f"{room[:20]} invite {mxid}: {status} {body if status != 200 else ''}")
            status, pl = call("GET", f"/_matrix/client/v3/rooms/{room}/state/m.room.power_levels", token=token)
            if status != 200:
                sys.exit(f"reading power levels failed: {status} {pl}")
            if pl.get("users", {}).get(mxid) != 50:
                pl.setdefault("users", {})[mxid] = 50
                status, body = call("PUT", f"/_matrix/client/v3/rooms/{room}/state/m.room.power_levels", pl, token)
                print(f"{room[:20]} power {mxid}=50: {status} {body if status != 200 else ''}")
            else:
                print(f"{room[:20]} power {mxid}=50 already set")


if __name__ == "__main__":
    main()
