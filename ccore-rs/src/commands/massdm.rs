use std::{
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use poise::{CreateReply, serenity_prelude as serenity};
use tracing::warn;

use crate::{
    Context, Error,
    dm::{self, Recipients},
    embeds::{self, truncate},
    reply, staff,
};

/// Envios por comando ao mesmo tempo. Todos passam pelo mesmo limitador de
/// 3 s por DM; sem teto, as filas se empilhavam por horas sem como parar.
const MAX_CONCURRENT: usize = 2;
static ACTIVE: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_CONCURRENT));

/// De quanto em quanto tempo o embed de andamento e atualizado.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);

const FALLBACK_GAME_LINK: &str = "https://example.com";
/// Teto do Discord para o valor de um field.
const MAX_FIELD: usize = 1024;

/// Envia uma DM para um usuário ou para todos os membros de um cargo (sem código/link).
#[poise::command(slash_command)]
pub async fn dmreminder(
    ctx: Context<'_>,
    #[description = "Cargo para enviar a mensagem (opcional)"] role: Option<serenity::Role>,
    #[description = "Usuário para enviar a mensagem (opcional)"] user: Option<serenity::User>,
    #[description = "Mensagem personalizada a ser enviada"] message: Option<String>,
) -> Result<(), Error> {
    let status = Status::start(ctx).await?;
    let Some(recipients) = prepare(ctx, &status, role.as_ref(), user.as_ref()).await? else {
        return Ok(());
    };

    // Texto no content para links terem preview; o embed so leva o titulo
    // para nao repetir o texto. O que a staff digitou vai sem mexer; so as
    // partes fixas mudam de idioma.
    let body = message.unwrap_or_default();
    let name = recipients.name.clone();
    let build = move |pt: bool| {
        let content = if body.trim().is_empty() {
            dm::bilingual("(no message provided)", "(nenhuma mensagem fornecida)", pt)
        } else {
            truncate(&body, 2000)
        };
        let title = dm::bilingual_inline(
            &format!("Message for {name}"),
            &format!("Mensagem para {name}"),
            pt,
        );
        let embed = serenity::CreateEmbed::new()
            .title(title)
            .colour(serenity::Colour::BLURPLE)
            .timestamp(serenity::Timestamp::now());
        serenity::CreateMessage::new().content(content).embed(embed)
    };
    finish(ctx, &status, &recipients, build).await
}

/// Envia uma DM para um usuário ou para todos os membros de um cargo.
#[poise::command(slash_command)]
pub async fn dmdeployment(
    ctx: Context<'_>,
    #[description = "Cargo para enviar a mensagem (opcional)"] role: Option<serenity::Role>,
    #[description = "Usuário para enviar a mensagem (opcional)"] user: Option<serenity::User>,
    #[description = "Código a ser incluído na mensagem (pode ser um código do jogo)"] code: Option<
        String,
    >,
    #[description = "Mensagem personalizada a ser enviada (pode conter instruções)"]
    message: Option<String>,
) -> Result<(), Error> {
    let status = Status::start(ctx).await?;
    let Some(recipients) = prepare(ctx, &status, role.as_ref(), user.as_ref()).await? else {
        return Ok(());
    };

    // Link so no content, para o Discord mostrar o preview.
    let link = ctx
        .data()
        .config
        .default_game_link
        .as_deref()
        .filter(|link| !link.trim().is_empty())
        .unwrap_or(FALLBACK_GAME_LINK);

    let (name, code, body) = (
        recipients.name.clone(),
        code.unwrap_or_default(),
        message.unwrap_or_default(),
    );
    let link = link.to_owned();
    let build = move |pt: bool| {
        serenity::CreateMessage::new()
            .content(&link)
            .embed(deployment_dm(&name, &code, &body, pt))
    };
    finish(ctx, &status, &recipients, build).await
}

/// Embed da DM de deployment. Os campos sao cortados em 1024: texto maior faz
/// o Discord recusar TODAS as DMs do envio. `pt` junta o portugues nas partes
/// fixas (titulo, nomes dos campos e textos de "vazio"); o que a staff digitou
/// fica como veio.
pub fn deployment_dm(target: &str, code: &str, body: &str, pt: bool) -> serenity::CreateEmbed {
    let or = |text: &str, en: &str, pt_text: &str| {
        if text.trim().is_empty() {
            truncate(&dm::bilingual(en, pt_text, pt), MAX_FIELD)
        } else {
            truncate(text, MAX_FIELD)
        }
    };

    serenity::CreateEmbed::new()
        .title(dm::bilingual_inline(
            &format!("Message for {target}"),
            &format!("Mensagem para {target}"),
            pt,
        ))
        .colour(serenity::Colour::BLURPLE)
        .field(
            dm::bilingual_inline("Code", "Código", pt),
            or(code, "(none)", "(nenhum)"),
            true,
        )
        .field(
            dm::bilingual_inline("Message", "Mensagem", pt),
            or(body, "(no extra message)", "(nenhuma mensagem extra)"),
            false,
        )
}

/// Checa servidor e cargo e resolve quem recebe. None quando ja respondeu com
/// o motivo da recusa.
async fn prepare(
    ctx: Context<'_>,
    status: &Status<'_>,
    role: Option<&serenity::Role>,
    user: Option<&serenity::User>,
) -> Result<Option<Recipients>, Error> {
    let Some(guild_id) = ctx.guild_id() else {
        status
            .show(embeds::error(
                "Erro",
                "Este comando só pode ser usado em servidores (guilds).",
            ))
            .await?;
        return Ok(None);
    };

    if let Some(denied) = staff::require_enlist_role(ctx).await {
        status.show(denied).await?;
        return Ok(None);
    }

    match dm::resolve(ctx.serenity_context(), guild_id, role, user).await {
        Ok(recipients) => Ok(Some(recipients)),
        Err(cause) => {
            status
                .show(embeds::error("Envio não realizado", cause))
                .await?;
            Ok(None)
        }
    }
}

/// Manda as DMs com o embed de andamento sendo trocado a cada poucos
/// segundos, e no fim troca pelo relatorio.
async fn finish(
    ctx: Context<'_>,
    status: &Status<'_>,
    recipients: &Recipients,
    build: impl Fn(bool) -> serenity::CreateMessage,
) -> Result<(), Error> {
    let Ok(_slot) = ACTIVE.try_acquire() else {
        return status
            .show(embeds::error(
                "Envio não iniciado",
                format!("Já há {MAX_CONCURRENT} envios de DM em andamento. Espere um terminar."),
            ))
            .await;
    };
    let total = recipients.members.len();
    let started = Instant::now();
    let (sent, failed) = (AtomicUsize::new(0), AtomicUsize::new(0));
    // Pelo comando nao ha cancelamento; so o job do dashboard tem.
    let never = AtomicBool::new(false);
    status
        .show(dm::progress_embed(&recipients.name, total, 0, 0))
        .await?;

    let send = dm::send_tracked(
        ctx.serenity_context(),
        &ctx.data().dm_limiter,
        &recipients.members,
        &ctx.data().config.dm_portuguese_role_ids,
        build,
        &never,
        |s, f| {
            sent.store(s, Ordering::Relaxed);
            failed.store(f, Ordering::Relaxed);
        },
    );
    // O andamento roda junto e e largado quando o envio termina.
    let ticker = async {
        loop {
            tokio::time::sleep(PROGRESS_EVERY).await;
            let embed = dm::progress_embed(
                &recipients.name,
                total,
                sent.load(Ordering::Relaxed),
                failed.load(Ordering::Relaxed),
            );
            if let Err(cause) = status.show(embed).await {
                warn!("dm: nao atualizei o andamento: {cause}");
            }
        }
    };
    let result = tokio::select! {
        result = send => result,
        () = ticker => unreachable!("o andamento nao termina sozinho"),
    };

    status
        .show(dm::report_embed(
            &recipients.name,
            &result,
            started.elapsed(),
        ))
        .await
}

/// A mensagem do comando, editada do "preparando" ate o relatorio.
///
/// O token da interacao vive 15 minutos e 500 DMs levam ~35: depois do
/// primeiro envio a mensagem e editada pelo canal, que nao expira. O token so
/// entra quando o bot nao pode editar ali, e o reply::safe quando nem ele vale.
struct Status<'a> {
    ctx: Context<'a>,
    handle: poise::ReplyHandle<'a>,
    message: Option<(serenity::ChannelId, serenity::MessageId)>,
}

impl<'a> Status<'a> {
    async fn start(ctx: Context<'a>) -> Result<Self, Error> {
        let preparing = serenity::CreateEmbed::new()
            .title("Preparando o envio…")
            .description("Conferindo permissão e listando os destinatários.")
            .colour(serenity::Colour::BLURPLE);
        let handle = ctx
            .send(
                CreateReply::default()
                    .embed(preparing)
                    .allowed_mentions(serenity::CreateAllowedMentions::new()),
            )
            .await?;
        let message = handle.message().await.ok().map(|m| (m.channel_id, m.id));
        Ok(Self {
            ctx,
            handle,
            message,
        })
    }

    async fn show(&self, embed: serenity::CreateEmbed) -> Result<(), Error> {
        if let Some((channel, id)) = self.message {
            let edit = serenity::EditMessage::new().embed(embed.clone());
            match channel.edit_message(self.ctx, id, edit).await {
                Ok(_) => return Ok(()),
                Err(cause) => warn!("dm: nao editei pelo canal, tentando pelo token: {cause}"),
            }
        }
        let edit = CreateReply::default().embed(embed.clone());
        if self.handle.edit(self.ctx, edit).await.is_ok() {
            return Ok(());
        }
        reply::safe(self.ctx, embed).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(embed: serenity::CreateEmbed) -> serde_json::Value {
        serde_json::to_value(embed).unwrap()
    }

    #[test]
    fn deployment_em_ingles() {
        let v = fields(deployment_dm("Squad", "", "", false));
        assert_eq!(v["title"], "Message for Squad");
        assert_eq!(v["fields"][0]["name"], "Code");
        assert_eq!(v["fields"][0]["value"], "(none)");
        assert_eq!(v["fields"][1]["name"], "Message");
        assert_eq!(v["fields"][1]["value"], "(no extra message)");
    }

    #[test]
    fn deployment_com_portugues() {
        let v = fields(deployment_dm("Squad", "", "", true));
        assert_eq!(v["title"], "Message for Squad / 🇧🇷 Mensagem para Squad");
        assert_eq!(v["fields"][0]["name"], "Code / 🇧🇷 Código");
        assert_eq!(v["fields"][0]["value"], "(none)\n\n🇧🇷 (nenhum)");
        assert_eq!(
            v["fields"][1]["value"],
            "(no extra message)\n\n🇧🇷 (nenhuma mensagem extra)"
        );
    }

    #[test]
    fn texto_da_staff_passa_sem_mexer() {
        for pt in [false, true] {
            let v = fields(deployment_dm("x", "ABC-123", "entrem agora", pt));
            assert_eq!(v["fields"][0]["value"], "ABC-123");
            assert_eq!(v["fields"][1]["value"], "entrem agora");
        }
    }

    #[test]
    fn campos_continuam_no_teto_com_portugues() {
        let long = "x".repeat(5000);
        for pt in [false, true] {
            let v = fields(deployment_dm("x", &long, &long, pt));
            for i in 0..2 {
                let value = v["fields"][i]["value"].as_str().unwrap();
                assert!(value.chars().count() <= MAX_FIELD);
            }
        }
        // Texto vazio com portugues tambem cabe.
        let v = fields(deployment_dm("x", "", "", true));
        assert!(v["fields"][1]["value"].as_str().unwrap().chars().count() <= MAX_FIELD);
    }
}
