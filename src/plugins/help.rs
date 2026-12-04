//! `!help [command]`: lists commands from every loaded plugin.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    command::{CommandSpec, Invocation, Param},
    markdown::code,
    plugin::{Ctx, Plugin, Setup},
};

pub struct Help;

pub fn load(_setup: &Setup) -> Result<Option<Arc<dyn Plugin>>> {
    Ok(Some(Arc::new(Help)))
}

#[async_trait]
impl Plugin for Help {
    fn name(&self) -> &'static str {
        "help"
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![
            CommandSpec::new("help", "List commands, or describe one")
                .tail(Param::string("command", "Command to describe").optional()),
        ]
    }

    async fn on_command(&self, ctx: &Ctx, inv: &Invocation) -> Result<()> {
        let bot = &ctx.bot;
        let prefix = bot.prefix();
        let admin = ctx.is_admin();
        if let Some(name) = inv.args.str("command") {
            let name = name.trim_start_matches(prefix);
            let Some(spec) = bot.commands().get(name) else {
                ctx.reply(format!("no command {}", code(name))).await?;
                return Ok(());
            };
            let aliases = if spec.aliases.is_empty() {
                String::new()
            } else {
                format!("\n\naliases: {}", spec.aliases.join(", "))
            };
            let params: String = spec
                .params
                .iter()
                .map(|p| {
                    let opt = if p.optional { " (optional)" } else { "" };
                    format!("\n- `{}`{opt}: {}", p.key, p.description)
                })
                .collect();
            let usage = spec.usage(prefix);
            ctx.reply(format!(
                "`{usage}`\n\n{}{aliases}{params}",
                spec.description
            ))
            .await?;
            return Ok(());
        }
        let list: String = bot
            .commands()
            .specs()
            .iter()
            .filter(|spec| admin || !spec.admin_only)
            .map(|spec| format!("\n- `{}`: {}", spec.usage(prefix), spec.description))
            .collect();
        ctx.reply(format!("**commands**\n{list}")).await?;
        Ok(())
    }
}
