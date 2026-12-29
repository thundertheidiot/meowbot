# meowbot

![vibecoded](https://codeberg.org/ethical-foss/ai-free-foss-alternatives/media/branch/main/badges/vibecoded.svg)

this is vibecoded shit idk how it works, this is only public for my nixos setup

matrix bot made with the matrix rust sdk integrating with my local services
e2ee
msc4391 command autocompletion
token login for oicd only homeservers
streams navidrome into element call (e2ee too), see src/plugins/music

## Matrix messages and polls from Albedo

Invite the bot to a private room and configure `[plugins.notify]` as in
[meowbot.example.toml](meowbot.example.toml). `mention` controls pings, **not**
who can reply. Set `reply_user` to one allowed Matrix user ID for two-way
messaging; omit it for one-way notifications. For NixOS, pass the token file
through `services.meowbot.credentials` and set `token_file` to its path under
`/run/credentials/meowbot.service/`.

In Albedo's `/mcp`, add `meow` as an HTTP server at `http://<listen>/mcp`
with `Authorization: Bearer <token>`. Use loopback or a private VPN, not the
public internet. Each source needs its own secret (`openssl rand -hex 32`).
The token authenticates a whole harness on one machine; the harness supplies
its session ID. Don't share a token or reuse a source name across trust boundaries.
The optional per-source `session_url` needs a web client that can open a session
by URL. Leave it unset for Albedo builds without that feature; replies work
independently of links.

Agents use MCP Events (2026-07-28), not channels. **Subscribe before sending**:
the initial cursor starts at the latest reply. Subscribing again is safe.

```python
await mcp.events.subscribe("meow", "reply", {})
await mcp.meow.notify(message="All tests passed. Anything else to check?")
# Or, for a choice:
await mcp.meow.ask(question="How should I handle the extra fix?",
                    options=["Separate commit", "Leave it alone"])
```

The tools return immediately. End the turn if waiting for an answer. Albedo
polls in the background and wakes the originating session, even when idle.
This doesn't mirror Albedo's built-in `ask()` or grant tool permissions.
A useful standing instruction is: *When I'm away, subscribe to meow's reply
event before sending, use meow/ask for decisions and meow/notify for updates.*

- Use Matrix **Reply** on a notification, or write in a thread on it. Ordinary
  room messages are ignored.
  You can reply more than once. Written replies are limited to 12,000 bytes.
- `ask` posts a ping and a single-choice poll (2–20 distinct options). The
  first valid vote or written reply to either event closes it; written replies
  after that still arrive. Pass
  `allow_text=False` for votes only. The `reply` event includes `message_id`,
  `poll_id`, `sender`, `text`, and `choice` (one-based, null for text).
- The bot keeps the last 256 replies and up to 256 active routes in
  `notify-replies.json` in its data directory (private but **not encrypted**).
  Changing `room` or `reply_user` starts fresh. Saved routes and queued answers
  survive restarts, but the bot skips initial sync: messages sent while the
  bot itself is offline may be missed. Unsubscribe when done using the ID from
  `await mcp.events.subscriptions()` and `await mcp.events.unsubscribe(id)`.
