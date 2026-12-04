#!/usr/bin/env python3
"""Send an m.room.message as @tester:localhost and print replies from @meowbot:localhost.

Usage: dev/send-as-tester.py ROOM_ID TEXT [--json EXTRA_JSON]
EXTRA_JSON is merged into the event content (e.g. an org.matrix.msc4391.command block).
Stdlib only. The room must be unencrypted (use dev/data/plain_room_id).
"""
import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

BASE = os.environ.get("MEOW_HS_URL", "http://127.0.0.1:6167")
HERE = os.path.dirname(os.path.abspath(__file__))
TOKEN_FILE = os.path.join(HERE, "data", "tester_token")
BOT = "@meowbot:localhost"
POLL_SECONDS = 30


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


def login():
    status, body = call("POST", "/_matrix/client/v3/login", {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": "tester"},
        "password": "tester",
    })
    if status != 200:
        sys.exit(f"tester login failed: {status} {body}")
    os.makedirs(os.path.dirname(TOKEN_FILE), exist_ok=True)
    with open(TOKEN_FILE, "w") as f:
        f.write(body["access_token"] + "\n")
    return body["access_token"]


def tester_token():
    if os.path.exists(TOKEN_FILE):
        token = open(TOKEN_FILE).read().strip()
        status, _ = call("GET", "/_matrix/client/v3/account/whoami", token=token)
        if status == 200:
            return token
    return login()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("room_id")
    ap.add_argument("text")
    ap.add_argument("--json", dest="extra", default=None, help="JSON object merged into content")
    args = ap.parse_args()

    content = {"msgtype": "m.text", "body": args.text}
    if args.extra:
        try:
            extra = json.loads(args.extra)
        except ValueError as e:
            sys.exit(f"--json is not valid JSON: {e}")
        if not isinstance(extra, dict):
            sys.exit("--json must be a JSON object")
        content.update(extra)

    token = tester_token()
    room = urllib.parse.quote(args.room_id)
    txn = uuid.uuid4().hex
    status, body = call("PUT", f"/_matrix/client/v3/rooms/{room}/send/m.room.message/{txn}", content, token)
    if status != 200:
        sys.exit(f"send failed: {status} {body}")
    sent_id = body["event_id"]
    print(f"sent {sent_id}")

    seen = set()
    deadline = time.time() + POLL_SECONDS
    while True:
        status, page = call("GET", f"/_matrix/client/v3/rooms/{room}/messages?dir=b&limit=50", token=token)
        if status != 200:
            sys.exit(f"messages failed: {status} {page}")
        new = []
        for ev in page.get("chunk", []):
            if ev["event_id"] == sent_id:
                break  # everything before this in dir=b order is newer than our send
            new.append(ev)
        for ev in reversed(new):  # print oldest first
            if ev["sender"] == BOT and ev["event_id"] not in seen:
                seen.add(ev["event_id"])
                print(json.dumps({k: ev.get(k) for k in ("event_id", "type", "origin_server_ts", "content")},
                                 ensure_ascii=False))
        if time.time() >= deadline:
            break
        time.sleep(2)
    if not seen:
        print(f"no replies from {BOT} within {POLL_SECONDS}s")


if __name__ == "__main__":
    main()
