use std::sync::Arc;

use poise::{CreateReply, serenity_prelude as serenity};

use crate::{
    Context, Error, embeds, enlistment,
    moderation::{self, Moderation, Subject, Trigger},
};

/// Profile moderation (only users in moderation.adminUserIds).
#[poise::command(slash_command, guild_only, subcommands("checar", "status"))]
pub async fn moderacao(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

async fn send(ctx: Context<'_>, embed: serenity::CreateEmbed) -> Result<(), Error> {
    ctx.send(CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Responde (efêmero) e devolve None se a moderação está desligada ou a pessoa
/// não está na lista de IDs. Sem cargo e sem permissão do Discord: só o ID.
async fn admin(ctx: Context<'_>) -> Result<Option<&'static Arc<Moderation>>, Error> {
    ctx.defer_ephemeral().await?;
    let Some(me) = moderation::get() else {
        send(
            ctx,
            embeds::error(
                "Moderation off",
                "The `moderation` section is not enabled in config.jsonc.",
            ),
        )
        .await?;
        return Ok(None);
    };
    if !me.is_admin(ctx.author().id.get()) {
        send(
            ctx,
            embeds::error(
                "Permission denied",
                "You are not on the moderation admin list.",
            ),
        )
        .await?;
        return Ok(None);
    }
    Ok(Some(me))
}

/// Check a member profile now (no punishment, no alert).
#[poise::command(slash_command, guild_only)]
async fn checar(
    ctx: Context<'_>,
    #[description = "Member"] membro: serenity::Member,
    #[description = "ROBLOX username, to check bio and 3D avatar"] roblox: Option<String>,
) -> Result<(), Error> {
    let Some(me) = admin(ctx).await? else {
        return Ok(());
    };
    let mut subject = Subject::from_member(&membro);
    if let Some(name) = roblox.filter(|n| !n.trim().is_empty()) {
        match enlistment::roblox_lookup(&ctx.data().http, &name).await {
            Ok((id, _)) => subject.roblox = me.fetch_roblox(id).await,
            Err(cause) => return send(ctx, embeds::error("Account not found", cause)).await,
        }
    }
    let report = me
        .run_check(ctx.serenity_context(), &mut subject, true)
        .await;
    tracing::info!(
        "moderacao: {} checou {} ({})",
        ctx.author().id,
        subject.user_id,
        Trigger::Manual.label()
    );
    send(ctx, me.report_embed(&subject, &report)).await
}

/// Mode, vision service, cache and the highest-confidence items.
#[poise::command(slash_command, guild_only)]
async fn status(ctx: Context<'_>) -> Result<(), Error> {
    let Some(me) = admin(ctx).await? else {
        return Ok(());
    };
    let mut embed = serenity::CreateEmbed::new().title("Moderation: status");
    for (name, value) in me.status().await {
        embed = embed.field(name, value, true);
    }
    let top = me.top_lines();
    if !top.is_empty() {
        embed = embed.description(embeds::truncate(&top.join("\n"), 4000));
    }
    send(ctx, embed).await
}
