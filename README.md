# meowbot

A pluggable Matrix bot in Rust (matrix-sdk 0.20).

- **End to end encryption.** On first start the bot logs in with its password,
  generates a random passphrase for its encrypted SQLite store (the Olm device
  keys live there), bootstraps cross-signing and turns on key backup and
  recovery. The recovery key is written next to the store. Later starts
  restore the same session and device. Everything is in `data_dir`:

  | file | what |
  |---|---|
  | `session.json` | access token and device id |
  | `store/` | encrypted state and crypto store |
  | `store-passphrase` | generated, unlocks `store/` |
  | `recovery-key` | generated, restores secrets and backups if the store is lost |

- **MSC4391 command autocompletion.** Each command is published as an
  `org.matrix.msc4391.command_description` state event in every joined room.
  The state key is `base64(sha256(command + mxid))`. Changed descriptions are
  updated, and descriptions for removed commands are blanked. Clients that
  support it (e.g. Sable) autocomplete the commands and send a structured
  `org.matrix.msc4391.command` block, which the bot prefers over the text
  body. Structured commands that mention a different bot are ignored. The bot
  needs permission to send state events (usually power level 50) to publish
  them; without it, it logs a warning and plain text commands still work.
- **Text commands.** Commands also work as plain `!cmd args` or `/cmd args`.
  Arguments can be positional, quoted, `--flag`, `--key=value`, a trailing
  "rest of line" parameter, or arrays.
- **Local services.** `[services.<name>]` tables declare HTTP services, with
  optional headers, secret files or basic auth. Plugins get a ready
  `reqwest` client for each one.
- **Polls as a selection interface.** `bot.polls().ask(...)` posts an
  MSC3381 poll and resolves to the first valid answer (optionally only the
  asker's), ending the poll; unanswered polls can expire.
- **Plugins:** `help`, `ping`/`echo`, `poll` (a demo poll), `metube`
  (`!yt <url>` queues an audio download on MeTube) `radarr`
  (`!movie <title>`) and `sonarr` (`!series [--anime] <title>`), which search,
  post the results as a poll and add the pick, then let you pick the release
  (and season) to grab from an interactive search, and `prowlarr` (`!grab <query>`),
  which searches the indexers and sends the picked release to the download
  client. The *arr plugins share `src/plugins/arr.rs`. `qbittorrent` announces
  finished torrents in chosen rooms, lists active ones with `!downloads`, and
  adds torrents with `!torrent <magnet>` or a .torrent uploaded with `!torrent`
  as its caption, replying when that one finishes.
- **Commands in file captions.** A file whose caption (MSC2530) is a command
  runs it, and the plugin gets the file (`ctx.file`).

## Running

```sh
nix develop            # rust toolchain, continuwuity for local testing
cargo run -- meowbot.toml
```

Copy `meowbot.example.toml` to start. The first start needs either a
password (`password`, `password_file`, `$MEOWBOT_PASSWORD`) or an access token
(`access_token`, `access_token_file`, `$MEOWBOT_ACCESS_TOKEN`). After that the
saved session is reused.

### OIDC-only homeservers

When continuwuity delegates login to an OIDC provider, password login is off,
so give the bot a token instead. In the admin room:

```
!admin users create meowbot
!admin users issue-token meowbot <password printed by the previous command>
```

`issue-token` creates a new device and prints its access token. Put the token
in `access_token_file`. On first start the bot asks the server which user and
device the token belongs to, uploads keys for that device and bootstraps
cross-signing (the server allows the first upload without a password,
MSC3967). It then sets up recovery as usual. Use a fresh token for a fresh
`data_dir`: another store can't reuse a device whose keys are already
uploaded. The bot account has to be a local account with a password,
because `issue-token` doesn't work for accounts imported from the identity
provider.

To test locally against a throwaway continuwuity, see `dev/README.md` (server,
users, rooms, MeTube) and `dev/e2e.md` (the end to end checks, including
`examples/tester.rs`, an encrypting test client).

### NixOS

```nix
inputs.meowbot.url = "git+file:///home/thunder/Documents/src/meowbot";
# ...
imports = [ inputs.meowbot.nixosModules.default ];
services.meowbot = {
  enable = true;
  accessTokenFile = config.sops.secrets.meowbot_token.path;  # or passwordFile
  settings = {
    matrix = { homeserver = "https://meowcloud.net"; user = "meowbot"; };
    bot = { allowed_users = [ ":meowcloud.net" ]; admins = [ "@thunder:meowcloud.net" ]; };
    services.metube.url = "https://metube.nya.meowcloud.net";
    plugins.metube.audio_format = "mp3";
  };
};
```

State lives in `/var/lib/meowbot` (systemd `StateDirectory`, `DynamicUser`).
If impermanence is in use, persist that directory, or the bot loses its keys.

## Writing a plugin

1. Create `src/plugins/<name>.rs`:

```rust
use std::sync::Arc;
use anyhow::Result;
use async_trait::async_trait;
use crate::{command::{CommandSpec, Invocation, Param}, plugin::{Ctx, Plugin, Setup}};

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct Config { greeting: String }      // from [plugins.hello]

pub struct Hello(Config);

pub fn load(setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    // return Ok(None) to stay off, e.g. when a needed service is missing:
    // let Some(svc) = setup.services.get("thing") else { return Ok(None) };
    Ok(Some(Arc::new(Hello(setup.parse()?))))
}

#[async_trait]
impl Plugin for Hello {
    fn name(&self) -> &'static str { "hello" }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![CommandSpec::new("hello", "Greet someone")
            .param(Param::user("who", "Who to greet"))
            .param(Param::boolean("loud", "Shout it"))]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let mut text = format!("{} {}", self.0.greeting, inv.args.str("who").unwrap());
        if inv.args.bool("loud") { text = text.to_uppercase(); }
        ctx.reply(text).await?;
        Ok(())
    }
}
```

2. Add `pub mod hello;` and `("hello", hello::load)` to `src/plugins/mod.rs`.

The command spec is used for parsing, for `!help`, for usage errors and for
the MSC4391 description, so a new command shows up in client autocompletion
without further work. Other hooks: `on_message` (every non-command message)
and `start` (spawn background tasks with the `Bot` handle). `Ctx` has
`reply`, `notice`, `react`, `redact`, `services()`, `is_admin()` and the raw
`room`/`bot` for anything else. A returned `Err` is replied to the sender.
`CommandSpec::admin_only()` restricts a command to `bot.admins`.

Set `enabled = false` in a plugin's table, or list it in
`bot.disabled_plugins`, to turn it off.

## License

AGPL-3.0-or-later, see [LICENSE](LICENSE).
