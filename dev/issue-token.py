#!/usr/bin/env python3
"""Make a user with the admin room and issue it an access token (for OIDC-only servers).

Sends `!admin users create USER PASSWORD` (ignored if the user exists) and then
`!admin users issue-token USER PASSWORD` as the server admin in the unencrypted admin
room, then reads the server bot's reply. Each issue-token call makes a NEW device.

Usage: dev/issue-token.py [--user meowtoken] [--password tokenpw]
                          [--admin admin] [--admin-password admin]
                          [--out dev/data/meowtoken.token]
Prints `device=DEVICE_ID` and `token=ACCESS_TOKEN` (also writes the token to --out, mode 600).
Stdlib only. Requires dev/run-server.sh to be running.
"""
import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

BASE = os.environ.get("MEOW_HS_URL", "http://127.0.0.1:6167")
ADMIN_ROOM_ALIAS = "#admins:localhost"
SERVER_BOT = "@conduit:localhost"  # continuwuity's admin bot
POLL_SECONDS = 20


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


def login(user, password):
    status, body = call("POST", "/_matrix/client/v3/login", {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": user},
        "password": password,
    })
    if status != 200:
        sys.exit(f"login as {user} failed: {status} {body}")
    return body["access_token"]


def send_and_wait(token, room, text):
    """Send text, then return the bot's reply bodies that arrived after it (oldest first)."""
    q = urllib.parse.quote(room)
    status, body = call("PUT", f"/_matrix/client/v3/rooms/{q}/send/m.room.message/{uuid.uuid4().hex}",
                        {"msgtype": "m.text", "body": text}, token)
    if status != 200:
        sys.exit(f"sending {text!r} failed: {status} {body}")
    sent = body["event_id"]
    deadline = time.time() + POLL_SECONDS
    while time.time() < deadline:
        # newest first; everything before the sent event in this list is newer than it
        status, page = call("GET", f"/_matrix/client/v3/rooms/{q}/messages?dir=b&limit=30", token=token)
        replies = []
        for ev in page.get("chunk", []):
            if ev.get("event_id") == sent:
                break
            if ev.get("sender") == SERVER_BOT:
                replies.append(ev.get("content", {}).get("body", ""))
        if replies:
            return list(reversed(replies))
        time.sleep(0.5)
    sys.exit(f"no reply from {SERVER_BOT} to {text!r} within {POLL_SECONDS}s")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--user", default="meowtoken")
    ap.add_argument("--password", default="tokenpw")
    ap.add_argument("--admin", default="admin")
    ap.add_argument("--admin-password", default="admin")
    ap.add_argument("--out", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "meowtoken.token"))
    args = ap.parse_args()

    admin = login(args.admin, args.admin_password)
    status, body = call("GET", "/_matrix/client/v3/directory/room/" + urllib.parse.quote(ADMIN_ROOM_ALIAS))
    if status != 200:
        sys.exit(f"admin room {ADMIN_ROOM_ALIAS} not found: {status} {body}")
    room = body["room_id"]

    # create is idempotent enough: an existing user gets an error reply, which we ignore
    create = send_and_wait(admin, room, f"!admin users create {args.user} {args.password}")
    print("create:", " | ".join(create)[:200].replace("\n", " "))

    replies = send_and_wait(admin, room, f"!admin users issue-token {args.user} {args.password}")
    text = "\n".join(replies)
    m_tok = re.search(r"access token `([^`]+)`", text)
    m_dev = re.search(r"device `([^`]+)`", text)
    if not m_tok or not m_dev:
        sys.exit(f"could not parse the issue-token reply:\n{text}")
    token, device = m_tok.group(1), m_dev.group(1)

    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    fd = os.open(args.out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        f.write(token + "\n")
    print(f"user=@{args.user}:localhost")
    print(f"device={device}")
    print(f"token={token}")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
