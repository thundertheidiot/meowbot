//! `!help [command]`: lists commands from every loaded plugin.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    command::{CommandSpec, Invocation, Param},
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
                ctx.reply(format!("no command `{name}`")).await?;
                return Ok(());
            };
            let mut out = format!("`{}`\n\n{}", spec.usage(prefix), spec.description);
            if !spec.aliases.is_empty() {
                out.push_str(&format!("\n\naliases: {}", spec.aliases.join(", ")));
            }
            for p in &spec.params {
                let opt = if p.optional { " (optional)" } else { "" };
                out.push_str(&format!("\n- `{}`{opt}: {}", p.key, p.description));
            }
            ctx.reply(out).await?;
            return Ok(());
        }
        let mut out = String::from("**commands**\n");
        for spec in bot.commands().specs() {
            if spec.admin_only && !admin {
                continue;
            }
            out.push_str(&format!(
                "\n- `{}`: {}",
                spec.usage(prefix),
                spec.description
            ));
        }
        ctx.reply(out).await?;
        Ok(())
    }
}
