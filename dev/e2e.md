# End to end checks

Runs meowbot against the local continuwuity server (see `dev/README.md`) using
`examples/tester.rs` as a second, plain matrix-sdk client (`@tester:localhost`).

## Setup

    ./dev/reset.sh                                  # server stopped; wipes dev/data
    ./dev/run-server.sh                             # terminal 1, leave running
    python3 dev/setup-users.py                      # terminal 2, creates users and rooms
    nix develop -c cargo build --example tester
    nix develop -c cargo run -- dev/meowbot.toml    # terminal 3, bot; wait for "ready"

The tester keeps its session in `dev/data/tester-session.json` and its store in
`dev/data/tester-store`, so it reuses one device across runs.

## Tester commands

    T=target/debug/examples/tester
    $T state ROOM_ID                                # command_description state events
    $T send ROOM_ID "text" [extra_json]             # send, then print bot replies for 30s

`extra_json` is merged into the event content. It works in encrypted rooms.
Each `send` takes about 30 seconds because it waits for replies.

Room ids: `dev/data/room_id` (encrypted), `dev/data/plain_room_id` (plain).

## Checks

1. Auto join: invites sent before the bot existed. Expect `joined room=...` for
   both rooms after `ready`.
2. `state ROOM_ID`: one event per command (help, ping, echo, and yt when metube
   is enabled), with state keys that are base64 of sha256(command + mxid).
3. Plain room:
   - `!ping` -> `pong`
   - `/echo hello world` -> `hello world`
   - `!help` -> command list
   - `!nope` -> no reply
   - `!echo` -> `missing text` plus usage
4. Encrypted room: `!ping` -> `pong`, so the bot decrypts and replies encrypted.
5. Structured invocation (`org.matrix.msc4391.command` block):
   - body `/echo hi`, `m.mentions` naming the bot -> reply `structured hi`
   - same block, `m.mentions` naming another user -> no reply
6. Restart: log `restoring session` with the same device id, no new login. The
   files `dev/data/bot/store-passphrase` and `dev/data/bot/recovery-key` must
   exist with mode 600.

## Commands run

    $T send $PLAIN '!ping'
    $T send $PLAIN '/echo hello world'
    $T send $PLAIN '!help'
    $T send $PLAIN '!nope'
    $T send $PLAIN '!echo'
    $T send $ENC '!ping'
    $T send $PLAIN '/echo hi' '{"org.matrix.msc4391.command":{"command":"echo","arguments":{"text":"structured hi"}},"m.mentions":{"user_ids":["@meowbot:localhost"]}}'
    $T send $PLAIN '/echo hi' '{"org.matrix.msc4391.command":{"command":"echo","arguments":{"text":"should not reply"}},"m.mentions":{"user_ids":["@admin:localhost"]}}'

## Known noise

- On startup the log shows `ERROR matrix_sdk::http_client ... 404 Data not found` /
  `Key backup does not exist`. These are the SDK probing for key backup on a new
  account. They do not stop the bot.
- A fresh login logs `Our own device might have been deleted` (WARN). It is
  harmless on a new device.
- If the server goes away the bot's sync returns an error and the bot exits
  (no reconnect yet).

## Resilience (sync retry)

With the bot running, stop the server. The bot logs
`sync failed, retrying in 2s`, then 4s, 8s, 16s, and keeps running. Restart the
server, then send `!ping`. The bot should log exactly one `command` line for it,
and no replays of older commands. Check with:

    grep -c 'meowbot::bot: command' <bot log>

## MeTube (`!yt`)

Start MeTube per `dev/README.md` (MeTube section), then the bot. The bot config
already points `[services.metube]` at http://127.0.0.1:8081.

    $T send $ENC '!yt https://www.youtube.com/watch?v=jNQXAC9IVRw' '' 300
    $T send $ENC '/yt https://www.youtube.com/watch?v=jNQXAC9IVRw' '{"org.matrix.msc4391.command":{"command":"yt","arguments":{"url":"https://www.youtube.com/watch?v=jNQXAC9IVRw","format":"opus"}},"m.mentions":{"user_ids":["@meowbot:localhost"]}}' 120
    $T send $ENC '!yt notaurl' '' 30

The optional 4th argument of `send` is the listen window in seconds (default 30).
Downloads take a while, so use a window of several minutes for `!yt`.

Expected: `queued **mp3** download of ...`, then `✅ downloaded **Title**`.
The file lands in `/tmp/metube-audio` (`.mp3` for the first, `.opus` for the
structured one). `!yt notaurl` answers "`notaurl` is not a URL".

## Token login

For servers that only allow OIDC logins. The bot gets an access token made by the
server admin, instead of a password. Config: `dev/meowbot-token.toml` (user
`meowtoken`, `access_token_file = "dev/data/meowtoken.token"`, data dir
`dev/data/bot-token`).

    python3 dev/issue-token.py          # as admin: `!admin users create` + `!admin users issue-token`
                                        # writes dev/data/meowtoken.token (mode 600), prints device=...
    python3 dev/invite-user.py meowtoken   # invite to both rooms as tester, power level 50
    nix develop -c cargo run -- dev/meowbot-token.toml

Expected log on a fresh data dir:

    using the configured access token user=@meowtoken:localhost device=XUESmG3EqP
    enabling recovery and key backup / saved the generated recovery key
    cross-signing ready
    ready user=@meowtoken:localhost commands=4
    published command descriptions ... changed=4

Restart: `restoring session user=@meowtoken:localhost device=XUESmG3EqP`, then
`recovery enabled, all secrets available locally`. The device id is unchanged.

Bad token on a fresh data dir: `Error: the homeserver rejected the access token
(401 Unauthorized): {"errcode":"M_UNKNOWN_TOKEN",...}`, exit 1, no panic.

Keys: `POST /_matrix/client/v3/keys/query` for `@meowtoken:localhost` returns the
device `XUESmG3EqP` plus a master key and a self-signing key.

The encrypted round trip works: `MEOWBOT_USER=@meowtoken:localhost` makes
`examples/tester.rs` print replies from the token bot (it defaults to
`@meowbot:localhost`):

    MEOWBOT_USER=@meowtoken:localhost nix develop -c cargo run -q --example tester -- send "$(cat dev/data/room_id)" '!ping'
    # reply ... from @meowtoken:localhost: pong
