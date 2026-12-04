# Local test homeserver (continuwuity)

Dev-only Matrix homeserver for meowbot tests. All state lives under `dev/data/` (git-ignored).

## Start

    ./dev/run-server.sh          # foreground; Ctrl-C to stop

Listens on http://127.0.0.1:6167, server_name `localhost`, federation off,
registration enabled with token `meowtest`. Output is also appended to `dev/data/server.log`.

## Create users and rooms

With the server running, in another shell:

    python3 dev/setup-users.py

Idempotent. Creates users `admin`/`admin` (first, server admin), `tester`/`tester`,
`meowbot`/`meowbot`. A fresh database prints a one-time bootstrap token in the
server banner; the script reads it from `dev/data/server.log` automatically.
Override with `MEOW_BOOTSTRAP_TOKEN=...` if needed.

It also creates two rooms as `tester`, both with `@meowbot:localhost` invited and
power levels tester=100, meowbot=50:
- "meowbot test": encrypted, id in `dev/data/room_id`
- "meowbot plain": unencrypted, id in `dev/data/plain_room_id`

## Send messages as tester

Plain room only (the encrypted room can't be written over plain HTTP):

    python3 dev/send-as-tester.py "$(cat dev/data/plain_room_id)" "!ping"
    python3 dev/send-as-tester.py ROOM_ID "text" --json '{"org.matrix.msc4391.command": {...}}'

Logs in as tester (token cached in `dev/data/tester_token`), sends, then polls up to
30s and prints any `@meowbot:localhost` events that arrived after the send.

## Reset

    ./dev/reset.sh               # server must be stopped; deletes dev/data

## MeTube (`!yt`)

The `yt` plugin sends links to a MeTube instance. For a local one, run MeTube
(2026.11.24) on 127.0.0.1:8081, the same version as the public instance:

    nix build --impure --no-link --print-out-paths --expr \
      '(import <nixpkgs> {}).callPackage /home/thunder/Documents/src/nixdots/pkgs/metube.nix {}'
    # then run <store path>/bin/metube with
    DOWNLOAD_DIR=/tmp/metube-dl AUDIO_DOWNLOAD_DIR=/tmp/metube-audio \
      STATE_DIR=/tmp/metube-state HOST=127.0.0.1 PORT=8081 <store path>/bin/metube

Check it with `dev/metube/try-add.sh`, which queues one URL and prints the history.
Live integration test (ignored by default, downloads a short video):

    METUBE_URL=http://127.0.0.1:8081 nix develop -c cargo test live_add -- --ignored --nocapture

`dev/meowbot.toml` already has `[services.metube]` pointing there.
