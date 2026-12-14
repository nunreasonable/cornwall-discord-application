use std::sync::Arc;

use poise::{CreateReply, serenity_prelude as serenity};

use crate::{
    Context, Error, embeds, enlistment,
    moderation::{self, Moderation, Subject, Trigger},
};

/// Moderação de perfil (só quem está em moderation.adminUserIds).
#[poise::command(slash_command, guild_only, subcommands("regra", "checar", "status"))]
pub async fn moderacao(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Regras que vão no prompt do modelo.
#[poise::command(
    slash_command,
    guild_only,
    subcommands("regra_adicionar", "regra_remover", "regra_lista")
)]
async fn regra(_ctx: Context<'_>) -> Result<(), Error> {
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
                "Moderação desligada",
                "A seção `moderation` não está ligada no config.jsonc.",
            ),
        )
        .await?;
        return Ok(None);
    };
    if !me.is_admin(ctx.author().id.get()) {
        send(
            ctx,
            embeds::error(
                "Permissão negada",
                "Você não está na lista de admins da moderação.",
            ),
        )
        .await?;
        return Ok(None);
    }
    Ok(Some(me))
}

/// Adiciona uma regra.
#[poise::command(slash_command, guild_only, rename = "adicionar")]
async fn regra_adicionar(
    ctx: Context<'_>,
    #[description = "A regra, em uma frase"] texto: String,
) -> Result<(), Error> {
    if admin(ctx).await?.is_none() {
        return Ok(());
    }
    let embed = match moderation::rule_add(&texto) {
        Ok(total) => embeds::success("Regra adicionada", format!("Agora são {total} regras.")),
        Err(cause) => embeds::error("Não deu para salvar", cause),
    };
    send(ctx, embed).await
}

/// Remove uma regra pelo número da lista.
#[poise::command(slash_command, guild_only, rename = "remover")]
async fn regra_remover(
    ctx: Context<'_>,
    #[description = "Número da regra em /moderacao regra lista"] numero: u32,
) -> Result<(), Error> {
    if admin(ctx).await?.is_none() {
        return Ok(());
    }
    let embed = match moderation::rule_remove(numero as usize) {
        Ok(rule) => embeds::success(
            "Regra removida",
            embeds::truncate(&embeds::escape_markdown(&rule), 500),
        ),
        Err(cause) => embeds::error("Não deu para remover", cause),
    };
    send(ctx, embed).await
}

/// Lista as regras.
#[poise::command(slash_command, guild_only, rename = "lista")]
async fn regra_lista(ctx: Context<'_>) -> Result<(), Error> {
    if admin(ctx).await?.is_none() {
        return Ok(());
    }
    let rules = moderation::rules_list();
    let text = if rules.is_empty() {
        "Nenhuma regra.".to_owned()
    } else {
        rules
            .iter()
            .enumerate()
            .map(|(i, r)| format!("{}. {}", i + 1, embeds::escape_markdown(r)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    send(
        ctx,
        serenity::CreateEmbed::new()
            .title("Regras de moderação")
            .description(embeds::truncate(&text, 4000)),
    )
    .await
}

/// Checa o perfil de um membro agora (sem punir nem alertar).
#[poise::command(slash_command, guild_only)]
async fn checar(
    ctx: Context<'_>,
    #[description = "Membro"] membro: serenity::Member,
    #[description = "Username do ROBLOX, para checar bio e avatar 3D"] roblox: Option<String>,
) -> Result<(), Error> {
    let Some(me) = admin(ctx).await? else {
        return Ok(());
    };
    let mut subject = Subject::from_member(&membro);
    if let Some(name) = roblox.filter(|n| !n.trim().is_empty()) {
        match enlistment::roblox_lookup(&ctx.data().http, &name).await {
            Ok((id, _)) => subject.roblox = me.fetch_roblox(id).await,
            Err(cause) => return send(ctx, embeds::error("Conta não encontrada", cause)).await,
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

/// Estado do serviço de visão, do cache e da varredura.
#[poise::command(slash_command, guild_only)]
async fn status(ctx: Context<'_>) -> Result<(), Error> {
    let Some(me) = admin(ctx).await? else {
        return Ok(());
    };
    let mut embed = serenity::CreateEmbed::new().title("Moderação: status");
    for (name, value) in me.status().await {
        embed = embed.field(name, value, true);
    }
    send(ctx, embed).await
}
