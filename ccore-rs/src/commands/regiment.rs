use chrono::Utc;
use poise::{CreateReply, serenity_prelude as serenity};

use crate::{
    Context, Error,
    embeds::{self, truncate},
    enlistment, regiment, staff,
};

/// Teto de linhas do /blacklist lista num embed só.
const LIST_MAX: usize = 40;

/// Blacklist regimental: contas ROBLOX que não podem se alistar.
#[poise::command(
    slash_command,
    guild_only,
    subcommands("adicionar", "remover", "lista")
)]
pub async fn blacklist(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Barra uma conta ROBLOX de se alistar, mesmo por /enlistuser ou pelo painel.
#[poise::command(slash_command, guild_only)]
async fn adicionar(
    ctx: Context<'_>,
    #[description = "Username do ROBLOX"] roblox_username: String,
    #[description = "Motivo (só a staff vê)"] motivo: Option<String>,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    if let Some(denied) = staff::require_enlist_role(ctx).await {
        return send(ctx, denied).await;
    }

    let (roblox_id, username) =
        match enlistment::roblox_lookup(&ctx.data().http, &roblox_username).await {
            Ok(found) => found,
            Err(cause) => return send(ctx, embeds::error("Conta não encontrada", cause)).await,
        };

    let reason = motivo
        .map(|m| truncate(m.trim(), 500))
        .filter(|m| !m.is_empty());
    let entry = regiment::Blocked {
        roblox_id,
        username: username.clone(),
        reason,
        added_by: ctx.author().id.get(),
        added_at: Utc::now(),
    };

    let saved = regiment::block(entry);
    if saved.is_ok() {
        crate::regiment_guard::wake();
        tracing::info!(
            "blacklist regimental: {} adicionou {username} ({roblox_id})",
            ctx.author().id
        );
    }
    let embed = match saved {
        Ok(true) => embeds::success(
            "Conta adicionada à blacklist",
            format!(
                "**{username}** (`{roblox_id}`) não pode mais se alistar no regimento. Quem estiver com o cargo do 12° e for ligado a essa conta perde o cargo em instantes, com aviso no canal de log."
            ),
        ),
        Ok(false) => embeds::success(
            "Conta já estava na blacklist",
            format!("**{username}** (`{roblox_id}`) já estava barrada; o motivo foi atualizado."),
        ),
        Err(cause) => embeds::error("Não deu para salvar", cause),
    };
    send(ctx, embed).await
}

/// Libera uma conta ROBLOX da blacklist regimental.
#[poise::command(slash_command, guild_only)]
async fn remover(
    ctx: Context<'_>,
    #[description = "Username do ROBLOX (o guardado na lista também serve)"]
    roblox_username: String,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    if let Some(denied) = staff::require_enlist_role(ctx).await {
        return send(ctx, denied).await;
    }

    // O nome pode ter mudado no ROBLOX desde que entrou na lista: tenta o id
    // atual e, se a consulta falhar, so o nome guardado.
    let id = enlistment::roblox_lookup(&ctx.data().http, &roblox_username)
        .await
        .ok()
        .map(|(id, _)| id);

    let embed = match regiment::unblock(id, &roblox_username) {
        Ok(Some(removed)) => {
            tracing::info!(
                "blacklist regimental: {} removeu {} ({})",
                ctx.author().id,
                removed.username,
                removed.roblox_id
            );
            embeds::success(
                "Conta removida da blacklist",
                format!(
                    "**{}** (`{}`) pode se alistar de novo.",
                    removed.username, removed.roblox_id
                ),
            )
        }
        Ok(None) => embeds::error(
            "Conta não está na blacklist",
            format!(
                "Nenhuma conta da blacklist corresponde a **{}**.",
                roblox_username.trim()
            ),
        ),
        Err(cause) => embeds::error("Não deu para salvar", cause),
    };
    send(ctx, embed).await
}

/// Mostra as contas na blacklist regimental.
#[poise::command(slash_command, guild_only)]
async fn lista(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    if let Some(denied) = staff::require_enlist_role(ctx).await {
        return send(ctx, denied).await;
    }

    let list = regiment::blocked_list();
    if list.is_empty() {
        return send(
            ctx,
            embeds::success("Blacklist regimental", "Nenhuma conta na blacklist."),
        )
        .await;
    }

    let mut lines: Vec<String> = list
        .iter()
        .rev()
        .take(LIST_MAX)
        .map(|b| {
            let reason = b
                .reason
                .as_deref()
                .map(|r| format!(": {}", truncate(r, 80)))
                .unwrap_or_default();
            format!(
                "**{}** (`{}`), por <@{}> em <t:{}:d>{reason}",
                b.username,
                b.roblox_id,
                b.added_by,
                b.added_at.timestamp()
            )
        })
        .collect();
    if list.len() > LIST_MAX {
        lines.push(format!("…e mais {} conta(s).", list.len() - LIST_MAX));
    }

    let embed = serenity::CreateEmbed::new()
        .title(format!("Blacklist regimental ({})", list.len()))
        .colour(serenity::Colour::DARK_RED)
        .description(truncate(&lines.join("\n"), 4000));
    send(ctx, embed).await
}

/// Para de receber as DMs do bot (avisos, deployments e lembretes).
#[poise::command(slash_command, rename = "nao-receber-dm", user_cooldown = 3)]
pub async fn nao_receber_dm(ctx: Context<'_>) -> Result<(), Error> {
    let embed = match regiment::set_dm_opt_out(ctx.author().id.get(), true) {
        Ok(_) => embeds::success(
            "Pronto, sem DMs",
            "Você não vai mais receber as DMs que a staff manda pelo bot (avisos, deployments e lembretes). Avisos de punição continuam chegando. Para voltar a receber, use `/receber-dm`.",
        ),
        Err(cause) => embeds::error("Não deu para salvar", cause),
    };
    send(ctx, embed).await
}

/// Volta a receber as DMs do bot.
#[poise::command(slash_command, rename = "receber-dm", user_cooldown = 3)]
pub async fn receber_dm(ctx: Context<'_>) -> Result<(), Error> {
    let embed = match regiment::set_dm_opt_out(ctx.author().id.get(), false) {
        Ok(_) => embeds::success(
            "DMs de volta",
            "Você voltou a receber as DMs do bot. Para parar, use `/nao-receber-dm`.",
        ),
        Err(cause) => embeds::error("Não deu para salvar", cause),
    };
    send(ctx, embed).await
}

async fn send(ctx: Context<'_>, embed: serenity::CreateEmbed) -> Result<(), Error> {
    ctx.send(CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}
