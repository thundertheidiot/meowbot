//! The smallest possible plugin: `!ping` answers `pong`.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    command::{CommandSpec, Invocation, Param},
    plugin::{Ctx, Plugin, Setup},
};

pub struct Ping;

pub fn load(_setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    Ok(Some(Arc::new(Ping)))
}

#[async_trait]
impl Plugin for Ping {
    fn name(&self) -> &'static str {
        "ping"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![
            CommandSpec::new("ping", "Check that the bot is alive"),
            CommandSpec::new("echo", "Repeat a message back")
                .tail(Param::string("text", "What to repeat")),
        ]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        match inv.command.as_str() {
            "ping" => ctx.reply("pong").await?,
            "echo" => ctx.reply(inv.args.str("text").unwrap_or_default()).await?,
            _ => unreachable!(),
        };
        Ok(())
    }
}
