use poise::serenity_prelude as serenity;
use tracing::warn;

use crate::{Data, Error};

/// O Serenity ja roda cada evento numa task propria: o trabalho com REST aqui
/// nao segura o gateway, entao a fila que o bot em C# precisava sobra.
pub async fn handle(
    ctx: &serenity::Context,
    event: &serenity::FullEvent,
    data: &Data,
) -> Result<(), Error> {
    if let serenity::FullEvent::VoiceStateUpdate { new, .. } = event {
        if let Some(guild) = new.guild_id {
            crate::tts::on_voice_update(ctx, guild).await;
        }
        return Ok(());
    }
    match event {
        serenity::FullEvent::GuildMemberAddition { new_member } => {
            crate::moderation::on_member_add(ctx, new_member);
            return Ok(());
        }
        serenity::FullEvent::GuildMemberUpdate { event, .. } => {
            crate::moderation::on_member_update(ctx, event);
            crate::regiment_guard::on_member_update(ctx, event);
            return Ok(());
        }
        serenity::FullEvent::GuildBanAddition {
            guild_id,
            banned_user,
        } => {
            if let Some(alt) = crate::altcheck::get() {
                crate::altcheck::snapshot::on_ban(alt, *guild_id, banned_user).await;
            }
            return Ok(());
        }
        serenity::FullEvent::InteractionCreate {
            interaction: serenity::Interaction::Component(press),
        } if press.data.custom_id.starts_with("mod:") => {
            crate::moderation::on_component(ctx, press).await;
            return Ok(());
        }
        serenity::FullEvent::InteractionCreate {
            interaction: serenity::Interaction::Component(press),
        } if press.data.custom_id.starts_with("alt:") => {
            crate::altcheck::review::on_component(ctx, press).await;
            return Ok(());
        }
        _ => {}
    }
    let serenity::FullEvent::Message { new_message: msg } = event else {
        return Ok(());
    };
    if msg.author.bot || msg.author.system {
        return Ok(());
    }

    if let Some(store) = &data.messages {
        store.store(msg);
    }

    if msg
        .content
        .trim()
        .eq_ignore_ascii_case("oi voce quer ir pra LLL")
        && let Err(cause) = msg.reply(ctx, "sai maluco todo dia isso si fude").await
    {
        warn!("falha ao responder mensagem: {cause}");
    }

    if let Some(blacklist) = &data.blacklist {
        blacklist.handle(ctx, msg).await;
    }

    crate::verify_gate::on_message(ctx, msg, &data.config).await;

    crate::tts::on_message(ctx, msg, &data.config.prefix).await;

    // Conversa so com `llm.chat` ligado; os comandos de IA nao passam por aqui.
    if let Some(llm) = data.llm.as_ref().filter(|l| l.chat_enabled()) {
        #[cfg(ccore_local)]
        if crate::local::on_message(ctx, msg, llm).await {
            return Ok(());
        }
        // Comando ("-ia off" em reply, por exemplo) nao vira conversa.
        let is_command = msg.content.trim_start().starts_with(&data.config.prefix);
        if !is_command && llm.wants(ctx, msg) {
            llm.answer(ctx, msg, data.blacklist.as_ref()).await;
        }
    }

    Ok(())
}
