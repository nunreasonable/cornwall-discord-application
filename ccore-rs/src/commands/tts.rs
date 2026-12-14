use poise::{CreateReply, serenity_prelude as serenity};

use crate::{Context, Error, embeds, regiment, tts};

/// Entra na sua call e lê em voz alta o chat de texto dela.
#[poise::command(slash_command, guild_only, user_cooldown = 5)]
pub async fn tts(ctx: Context<'_>) -> Result<(), Error> {
    let Some(guild) = ctx.guild_id() else {
        return Ok(());
    };
    let channel = ctx.guild().and_then(|g| {
        g.voice_states
            .get(&ctx.author().id)
            .and_then(|v| v.channel_id)
    });
    let Some(channel) = channel else {
        return send(
            ctx,
            embeds::error("Você não está numa call", "Entre numa call e use `/tts` de novo."),
        )
        .await;
    };

    ctx.defer_ephemeral().await?;
    let embed = match tts::join(ctx.serenity_context(), guild, channel).await {
        Ok(tts::Joined::Now) => embeds::success(
            "TTS ligado",
            format!(
                "Estou em <#{channel}> lendo o chat dela. Mensagem que começa com `!` não é lida. \
                 Para eu não ler as suas, use `/ignorar-tts`. Para eu sair, `/parar-tts`."
            ),
        ),
        Ok(tts::Joined::Already) => {
            embeds::success("TTS já está ligado", format!("Já estou lendo o chat de <#{channel}>."))
        }
        Err(cause) => embeds::error("Não deu para ligar o TTS", cause),
    };
    send(ctx, embed).await
}

/// Tira o bot da call do TTS.
#[poise::command(slash_command, guild_only, rename = "parar-tts")]
pub async fn parar_tts(ctx: Context<'_>) -> Result<(), Error> {
    let Some(guild) = ctx.guild_id() else {
        return Ok(());
    };
    let embed = if tts::leave(ctx.serenity_context(), guild).await {
        embeds::success("TTS desligado", "Saí da call.")
    } else {
        embeds::error("TTS já estava desligado", "Eu não estava em nenhuma call.")
    };
    send(ctx, embed).await
}

/// Liga ou desliga a leitura das suas mensagens pelo TTS.
#[poise::command(slash_command, rename = "ignorar-tts", user_cooldown = 3)]
pub async fn ignorar_tts(ctx: Context<'_>) -> Result<(), Error> {
    let embed = match regiment::toggle_tts_ignored(ctx.author().id.get()) {
        Ok(true) => embeds::success(
            "O TTS vai ignorar você",
            "Não leio mais as suas mensagens. Use `/ignorar-tts` de novo para voltar.",
        ),
        Ok(false) => embeds::success(
            "O TTS volta a ler você",
            "Leio as suas mensagens de novo. Use `/ignorar-tts` para parar.",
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
