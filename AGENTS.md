# Notes for working on meowbot

## Don't await matrix-sdk in the bot crate

Everything under `src/` goes through `mx` (`crates/matrix/src/mx.rs`) for
anything async on a matrix-sdk `Client` or `Room`: `mx::send(&ctx.room, content).await`,
not `ctx.room.send(content).await`. If `mx` lacks what you need, add a function
there that takes what it needs by reference, clones it and returns a `BoxFuture`,
like the ones around it.

Calling it directly works, but it brings the slow builds back:

- Rust compiles a library's async functions in the crate that awaits them, so
  one direct await recompiles much of matrix-sdk on every change to a plugin.
- `Client` and `Room` are so big that proving them `Send` takes rustc about six
  seconds, again for each `#[async_trait]` method that holds one across an
  await. Keep them behind `Erased`, as `Bot` and `Ctx` do.

Methods that aren't async (`room.room_id()`, `room.state()`, `client.get_room()`)
are fine to call directly. `examples/` is exempt.
