use poise::{CreateReply, serenity_prelude as serenity};
use serenity::Mentionable;

use crate::{
    Context, Error, embeds,
    enlistment::{self, LogDetails},
    regiment, staff,
};

/// Alista um usuário (verificação ROBLOX automática + cargos + nickname + log).
#[poise::command(slash_command)]
pub async fn enlistuser(
    ctx: Context<'_>,
    #[description = "Usuário a ser alistado"] user: serenity::User,
    #[description = "Username do ROBLOX do usuário"] roblox_username: String,
    #[description = "Adicionar cargo social?"] socialrole: Option<bool>,
    #[description = "Quem recrutou o usuário (opcional)"] recrutador: Option<serenity::User>,
) -> Result<(), Error> {
    ctx.defer().await?;

    let config = &ctx.data().config;
    let social_role = socialrole.unwrap_or(false);

    let Some(guild_id) = ctx.guild_id() else {
        return fail(
            ctx,
            "Comando inválido",
            "Este comando só pode ser executado em um servidor (guild).",
        )
        .await;
    };

    if let Some(denied) = staff::require_enlist_role(ctx).await {
        ctx.send(CreateReply::default().embed(denied)).await?;
        return Ok(());
    }

    if recrutador.as_ref().is_some_and(|r| r.id == user.id) {
        return fail(
            ctx,
            "Recrutador inválido",
            "O recrutador não pode ser o próprio usuário alistado. Escolha quem recrutou ou deixe vazio.",
        )
        .await;
    }

    let Ok(target) = guild_id.member(ctx, user.id).await else {
        return fail(
            ctx,
            "Usuário não encontrado",
            "O usuário fornecido não é membro deste servidor.",
        )
        .await;
    };

    let roblox_name = roblox_username.trim();
    let check = match enlistment::verify_roblox(&ctx.data().http, roblox_name).await {
        Ok(check) => check,
        Err(cause) => return fail(ctx, "Erro ao consultar ROBLOX", cause).await,
    };

    // Vale ate para quem alista na mao: a blacklist vem antes de tudo.
    if let Some(entry) = regiment::blocked(check.user_id) {
        ctx.send(CreateReply::default().embed(enlistment::blacklisted_embed(&entry, true)))
            .await?;
        return Ok(());
    }

    if !check.is_likely_main() {
        ctx.send(CreateReply::default().embed(check.alt_embed()))
            .await?;
        return Ok(());
    }

    // A staff alistando nao dispensa a checagem de alt do Discord.
    let discord = enlistment::DiscordCheck::of(&target);
    if !discord.is_ok() {
        ctx.send(CreateReply::default().embed(discord.denied_embed()))
            .await?;
        return Ok(());
    }

    let sctx = ctx.serenity_context();
    if let Some(denied) = crate::moderation::enlist_gate(sctx, &target, check.user_id).await {
        ctx.send(CreateReply::default().embed(denied)).await?;
        return Ok(());
    }

    let applied = enlistment::apply(
        sctx,
        guild_id,
        &target,
        config,
        social_role,
        Some(ctx.channel_id()),
    )
    .await;
    crate::regiment::remember_enlisted(target.user.id.get(), check.user_id);

    let recruiter = recrutador
        .map(|r| format!("{} ({})", r.mention(), r.name))
        .unwrap_or_default();

    let log = enlistment::log_embed(
        sctx,
        &target,
        &check,
        &discord,
        &applied,
        LogDetails {
            executor: ctx.author().mention().to_string(),
            roblox_name,
            social_role,
            title: "12° Regiment - Recruit Log",
            description: "Registro de alistamento realizado com sucesso.",
            extra_fields: vec![("Quem recrutou?", recruiter)],
        },
    );

    let announce_warnings = enlistment::announce(sctx, guild_id, config, log, &target).await;

    // Quem alista precisa ver o que faltou mesmo tendo dado certo no geral.
    for warning in applied.warnings.iter().chain(&announce_warnings) {
        let notice = serenity::CreateMessage::new()
            .content(format!("⚠️ **Aviso**: {warning}"))
            .allowed_mentions(serenity::CreateAllowedMentions::new());
        ctx.channel_id().send_message(ctx, notice).await?;
    }

    let description = "Bem vindo ao 12°!";

    let bot_avatar = sctx.cache.current_user().face();
    let embed = serenity::CreateEmbed::new()
        .title("12° - Usuário alistado com sucesso")
        .description(description)
        .colour(serenity::Colour::DARK_GREEN)
        .thumbnail(target.face())
        .footer(
            serenity::CreateEmbedFooter::new("Confirmação de alistamento ROBLOX")
                .icon_url(bot_avatar),
        )
        .timestamp(serenity::Timestamp::now());

    ctx.send(CreateReply::default().embed(embed)).await?;
    Ok(())
}

async fn fail(ctx: Context<'_>, title: &str, text: impl Into<String>) -> Result<(), Error> {
    ctx.send(CreateReply::default().embed(embeds::error(title, text)))
        .await?;
    Ok(())
}
