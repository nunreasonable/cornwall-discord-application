//! O que a staff ve: negacoes e suspeitas no canal privado, em portugues, com
//! o cargo de staff marcado. O registro em data/altcheck.json guarda so isso
//! (e a evidencia que motivou) e some depois de `retentionHours`. Quem passa
//! limpo nao deixa rastro nenhum aqui.

use std::sync::{Mutex, MutexGuard, OnceLock};

use chrono::Utc;
use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::{AltCheck, evidence::Evidence};
use crate::embeds::{self, escape_markdown, truncate};

const PATH: &str = "data/altcheck.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Negado,
    Suspeita,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    Removido,
    Ignorado,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub action: Action,
    pub by: u64,
    pub at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub kind: Kind,
    pub guild_id: u64,
    pub user_id: u64,
    pub created_at: i64,
    pub expires_at: i64,
    /// 0: a mensagem nao saiu (canal ausente ou recusado).
    pub channel_id: u64,
    pub message_id: u64,
    /// As linhas mostradas para a staff.
    pub evidence: Vec<String>,
    pub decision: Option<Decision>,
    /// Um clique em andamento; nao vai para o disco.
    #[serde(skip)]
    pub busy: bool,
}

static STORE: OnceLock<Mutex<Vec<Record>>> = OnceLock::new();

fn lock() -> MutexGuard<'static, Vec<Record>> {
    STORE
        .get_or_init(|| Mutex::new(read()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn read() -> Vec<Record> {
    match std::fs::read_to_string(PATH) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            error!("{PATH} invalido ({e}); comecando vazio");
            Vec::new()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            error!("nao consegui ler {PATH}: {e}");
            Vec::new()
        }
    }
}

fn save(records: &[Record]) {
    let result = serde_json::to_string_pretty(records)
        .map_err(|e| e.to_string())
        .and_then(|text| {
            std::fs::create_dir_all("data").map_err(|e| e.to_string())?;
            let tmp = format!("{PATH}.tmp");
            crate::regiment::write_synced(&tmp, text.as_bytes())
                .and_then(|()| std::fs::rename(&tmp, PATH))
                .map_err(|e| e.to_string())
        });
    if let Err(cause) = result {
        warn!("nao consegui gravar {PATH}: {cause}");
    }
}

fn add(record: Record) {
    let mut records = lock();
    records.push(record);
    save(&records);
}

pub enum Claim {
    Missing,
    Done,
    Got(Record),
}

/// Reserva o registro para um clique. Dois cliques juntos: so um passa.
pub fn claim(id: &str) -> Claim {
    let mut records = lock();
    let Some(record) = records.iter_mut().find(|r| r.id == id) else {
        return Claim::Missing;
    };
    if record.decision.is_some() || record.busy {
        return Claim::Done;
    }
    record.busy = true;
    Claim::Got(record.clone())
}

/// Solta a reserva sem decidir (a acao falhou).
pub fn release(id: &str) {
    if let Some(record) = lock().iter_mut().find(|r| r.id == id) {
        record.busy = false;
    }
}

pub fn decide(id: &str, decision: Decision) {
    let mut records = lock();
    if let Some(record) = records.iter_mut().find(|r| r.id == id) {
        record.busy = false;
        record.decision = Some(decision);
    }
    save(&records);
}

/// Tira do disco o que passou do prazo e devolve, para a mensagem ser limpa.
pub fn take_expired(now: i64) -> Vec<Record> {
    let mut records = lock();
    let (expired, kept): (Vec<Record>, Vec<Record>) = records
        .drain(..)
        .partition(|r| r.expires_at <= now && !r.busy);
    *records = kept;
    if !expired.is_empty() {
        save(&records);
    }
    expired
}

pub fn new_id() -> String {
    format!(
        "{:016x}{:08x}",
        crate::random::below(u64::MAX),
        crate::random::below(u64::from(u32::MAX))
    )
}

pub fn enlist_channel_text(alt: &AltCheck) -> String {
    match alt.config.roblox_enlist_channel_id.filter(|&id| id != 0) {
        Some(id) => format!("no canal de alistamento <#{id}>"),
        None => "no canal de alistamento".to_owned(),
    }
}

/// DM em portugues, como o resto do alistamento. Quem pediu para nao receber
/// DM do bot nao recebe.
pub async fn dm(ctx: &serenity::Context, user_id: serenity::UserId, text: &str) -> bool {
    if crate::regiment::dm_opted_out(user_id.get()) {
        return false;
    }
    let sent = async {
        let channel = user_id.create_dm_channel(ctx).await?;
        channel
            .id
            .send_message(
                ctx,
                serenity::CreateMessage::new()
                    .content(text)
                    .allowed_mentions(serenity::CreateAllowedMentions::new()),
            )
            .await
    }
    .await;
    sent.is_ok()
}

fn staff_ping(alt: &AltCheck) -> (String, serenity::CreateAllowedMentions) {
    match alt.cfg.staff_role_id {
        0 => (String::new(), serenity::CreateAllowedMentions::new()),
        role => (
            format!("<@&{role}>"),
            serenity::CreateAllowedMentions::new().roles(vec![serenity::RoleId::new(role)]),
        ),
    }
}

/// Publica no canal da staff e devolve (canal, mensagem); (0, 0) se nao deu.
pub async fn publish(
    ctx: &serenity::Context,
    alt: &AltCheck,
    embed: serenity::CreateEmbed,
    components: Vec<serenity::CreateActionRow>,
) -> (u64, u64) {
    let channel = alt.cfg.review_channel_id;
    if channel == 0 {
        return (0, 0);
    }
    let (content, mentions) = staff_ping(alt);
    let message = serenity::CreateMessage::new()
        .content(content)
        .embed(embed)
        .components(components)
        .allowed_mentions(mentions);
    match serenity::ChannelId::new(channel)
        .send_message(ctx, message)
        .await
    {
        Ok(sent) => (channel, sent.id.get()),
        Err(cause) => {
            warn!("checagem de alt: mensagem para a staff nao saiu: {cause}");
            (0, 0)
        }
    }
}

pub fn who(member: &serenity::Member) -> String {
    format!(
        "<@{0}> (`{1}`, `{0}`)",
        member.user.id,
        escape_markdown(&member.user.name)
    )
}

fn card_link(card: &super::trello::Entry) -> String {
    let name = if card.name.is_empty() {
        "card".to_owned()
    } else {
        escape_markdown(&truncate(&card.name, 60))
    };
    format!("[{name}]({})", card.url())
}

/// Nega com prova: registra, avisa a staff e manda DM. O texto para a pessoa
/// nao diz qual card nem qual regra.
pub async fn deny(
    ctx: &serenity::Context,
    alt: &AltCheck,
    guild_id: serenity::GuildId,
    member: &serenity::Member,
    evidence: &Evidence,
) {
    let now = Utc::now().timestamp();
    let expires_at = now + alt.retention_secs();
    let lines = vec![
        format!("Regra: {}", evidence.rule.label()),
        format!("Valor que bateu: `{}`", escape_markdown(&evidence.matched)),
        format!("Card: {}", card_link(&evidence.card)),
    ];
    let embed = serenity::CreateEmbed::new()
        .title("Checagem de alt: alistamento negado")
        .description(format!(
            "{} tentou se alistar e foi barrado por prova direta. O alistamento não aconteceu.",
            who(member)
        ))
        .colour(embeds::ERROR_COLOUR)
        .field("Evidência", lines.join("\n"), false)
        .field("Apagado", format!("<t:{expires_at}:R>"), true)
        .timestamp(serenity::Timestamp::now());
    let (channel_id, message_id) = publish(ctx, alt, embed, vec![]).await;

    let id = new_id();
    add(Record {
        id: id.clone(),
        kind: Kind::Negado,
        guild_id: guild_id.get(),
        user_id: member.user.id.get(),
        created_at: now,
        expires_at,
        channel_id,
        message_id,
        evidence: lines,
        decision: None,
        busy: false,
    });
    info!(
        "checagem de alt: alistamento negado ({}), registro {id}",
        evidence.rule.label()
    );

    dm(ctx, member.user.id, &alt.denied_text()).await;
}

// ------------------------------------------------------------------
// Suspeita: proposta de remocao com botoes
// ------------------------------------------------------------------

const WARN_COLOUR: u32 = 0x00F0_A030;

fn buttons(id: &str) -> Vec<serenity::CreateActionRow> {
    vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(format!("alt:rm:{id}"))
            .label("Remover")
            .style(serenity::ButtonStyle::Danger),
        serenity::CreateButton::new(format!("alt:ign:{id}"))
            .label("Ignorar")
            .style(serenity::ButtonStyle::Secondary),
    ])]
}

fn roblox_link(roblox_id: u64) -> String {
    format!("[`{roblox_id}`](https://www.roblox.com/users/{roblox_id}/profile)")
}

async fn propose(
    ctx: &serenity::Context,
    alt: &AltCheck,
    guild_id: serenity::GuildId,
    member: &serenity::Member,
    embed: serenity::CreateEmbed,
    lines: Vec<String>,
) {
    let now = Utc::now().timestamp();
    let expires_at = now + alt.retention_secs();
    let id = new_id();
    let embed = embed
        .colour(WARN_COLOUR)
        .field(
            "Decisão",
            format!(
                "Só a staff decide. Sem decisão, a proposta expira <t:{expires_at}:R> e nada é removido."
            ),
            false,
        )
        .timestamp(serenity::Timestamp::now());
    let (channel_id, message_id) = publish(ctx, alt, embed, buttons(&id)).await;
    if channel_id == 0 {
        return;
    }
    add(Record {
        id: id.clone(),
        kind: Kind::Suspeita,
        guild_id: guild_id.get(),
        user_id: member.user.id.get(),
        created_at: now,
        expires_at,
        channel_id,
        message_id,
        evidence: lines,
        decision: None,
        busy: false,
    });
    info!("checagem de alt: suspeita enviada para a staff, registro {id}");
}

/// O nome digitado no /alistar-se e de uma conta da blacklist, mas nenhum
/// vinculo prova que a conta e de quem digitou: a staff confere.
pub async fn suspect_typed(
    ctx: &serenity::Context,
    alt: &AltCheck,
    guild_id: serenity::GuildId,
    member: &serenity::Member,
    card: &super::trello::Entry,
    roblox_id: u64,
) {
    let lines = vec![
        format!("Conta Roblox digitada: {}", roblox_link(roblox_id)),
        format!("Card: {}", card_link(card)),
    ];
    let embed = serenity::CreateEmbed::new()
        .title("Checagem de alt: conta da blacklist sem vínculo")
        .description(format!(
            "{} se alistou com uma conta Roblox que está na blacklist. Nenhum vínculo \
             (Sollarety ou Bloxlink) prova que a conta é dessa pessoa, então o \
             alistamento passou e a staff confere.",
            who(member)
        ))
        .field("Evidência", lines.join("\n"), false);
    propose(ctx, alt, guild_id, member, embed, lines).await;
}

fn check_line(c: &super::compare::Check) -> String {
    let mark = if c.positive { "✅" } else { "▫️" };
    format!("{mark} {}: {}", c.kind.label(), escape_markdown(&c.detail))
}

/// Uma ou mais contas da blacklist deram maioria na bateria.
pub async fn suspect(
    ctx: &serenity::Context,
    alt: &AltCheck,
    guild_id: serenity::GuildId,
    member: &serenity::Member,
    roblox_id: u64,
    flagged: Vec<(super::trello::Entry, Vec<super::compare::Check>)>,
) {
    let mut embed = serenity::CreateEmbed::new()
        .title("Checagem de alt: possível alt de conta banida")
        .description(format!(
            "{} já foi alistado. A comparação com a blacklist deu maioria de \
             sinais positivos; nenhum deles sozinho é prova.\nConta Roblox: {}",
            who(member),
            roblox_link(roblox_id)
        ));
    let mut lines = Vec::new();
    for (card, checks) in flagged.iter().take(3) {
        let positives = super::compare::positives(checks);
        let body: Vec<String> = checks.iter().map(check_line).collect();
        let title = truncate(
            &format!("{} ({positives} de {})", card.name, checks.len()),
            250,
        );
        let value = truncate(
            &format!("Card: {}\n{}", card_link(card), body.join("\n")),
            1000,
        );
        lines.push(format!("{title}: {}", card.url()));
        embed = embed.field(title, value, false);
    }
    propose(ctx, alt, guild_id, member, embed, lines).await;
}

async fn remove_enlistment(
    ctx: &serenity::Context,
    alt: &AltCheck,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
) -> Result<(), String> {
    let member = guild_id
        .member(ctx, user_id)
        .await
        .map_err(|e| format!("membro não encontrado ({e})"))?;
    let enlist: Vec<u64> = alt
        .config
        .enlist_target_role_ids
        .iter()
        .copied()
        .chain(alt.config.enlist_social_role_id)
        .filter(|&id| id != 0)
        .collect();
    let roles: Vec<serenity::RoleId> = member
        .roles
        .iter()
        .copied()
        .filter(|r| !enlist.contains(&r.get()))
        .collect();
    let mut edit = serenity::EditMember::new()
        .audit_log_reason("checagem de alt: alistamento desfeito pela staff");
    if roles.len() != member.roles.len() {
        edit = edit.roles(roles);
    }
    if let Some(nick) = member
        .nick
        .as_deref()
        .and_then(crate::enlistment::without_prefix)
    {
        // Apelido vazio volta ao nome da conta.
        edit = edit.nickname(nick);
    }
    guild_id
        .edit_member(ctx, user_id, edit)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn reply_ephemeral(
    ctx: &serenity::Context,
    press: &serenity::ComponentInteraction,
    text: &str,
) {
    let _ = press
        .create_response(
            ctx,
            serenity::CreateInteractionResponse::Message(
                serenity::CreateInteractionResponseMessage::new()
                    .content(text)
                    .ephemeral(true),
            ),
        )
        .await;
}

fn is_staff(alt: &AltCheck, press: &serenity::ComponentInteraction) -> bool {
    let role = alt.cfg.staff_role_id;
    role != 0
        && press
            .member
            .as_ref()
            .is_some_and(|m| m.roles.contains(&serenity::RoleId::new(role)))
}

/// Botoes `alt:rm:<id>` e `alt:ign:<id>`. So quem tem o cargo de staff.
pub async fn on_component(ctx: &serenity::Context, press: &serenity::ComponentInteraction) {
    let Some(alt) = super::get() else {
        return;
    };
    let mut parts = press.data.custom_id.splitn(3, ':');
    let (Some("alt"), Some(act @ ("rm" | "ign")), Some(id)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    if !is_staff(alt, press) {
        reply_ephemeral(ctx, press, "Só a staff pode decidir isso.").await;
        return;
    }
    let record = match claim(id) {
        Claim::Missing => {
            reply_ephemeral(ctx, press, "Esse registro já foi apagado.").await;
            return;
        }
        Claim::Done => {
            reply_ephemeral(ctx, press, "Já decidido.").await;
            return;
        }
        Claim::Got(record) => record,
    };
    // Tirar cargo pode passar dos 3 s da interacao.
    if press.defer(ctx).await.is_err() {
        release(id);
        return;
    }

    let guild_id = serenity::GuildId::new(record.guild_id);
    let user_id = serenity::UserId::new(record.user_id);
    let (action, note) = if act == "rm" {
        match remove_enlistment(ctx, alt, guild_id, user_id).await {
            Ok(()) => {
                let text = format!(
                    "O seu alistamento no 12° foi desfeito pela staff. Se achar que é engano, \
                     fale com a staff {}.",
                    enlist_channel_text(alt)
                );
                let dm_note = if dm(ctx, user_id, &text).await {
                    ""
                } else {
                    " (DM não entregue)"
                };
                (
                    Action::Removido,
                    format!("Alistamento removido por <@{}>{dm_note}", press.user.id),
                )
            }
            Err(cause) => {
                release(id);
                warn!("checagem de alt: remocao falhou: {cause}");
                let _ = press
                    .create_followup(
                        ctx,
                        serenity::CreateInteractionResponseFollowup::new()
                            .content(format!("Não consegui remover: {cause}"))
                            .ephemeral(true),
                    )
                    .await;
                return;
            }
        }
    } else {
        (
            Action::Ignorado,
            format!("Ignorado por <@{}>", press.user.id),
        )
    };
    decide(
        id,
        Decision {
            action,
            by: press.user.id.get(),
            at: Utc::now().timestamp(),
        },
    );
    info!("checagem de alt: registro {id} decidido ({action:?})");

    let mut edit = serenity::EditInteractionResponse::new()
        .components(vec![])
        .allowed_mentions(serenity::CreateAllowedMentions::new());
    if let Some(old) = press.message.embeds.first() {
        edit = edit.embed(serenity::CreateEmbed::from(old.clone()).field("Resolução", note, false));
    }
    if let Err(cause) = press.edit_response(ctx, edit).await {
        warn!("checagem de alt: nao atualizei a proposta: {cause}");
    }
}

// ------------------------------------------------------------------
// Limpeza
// ------------------------------------------------------------------

/// O que fica na mensagem depois do prazo: nada de evidencia nem de quem.
fn expired_embed(record: &Record) -> serenity::CreateEmbed {
    let what = match record.kind {
        Kind::Negado => "Alistamento negado pela checagem de alt.",
        Kind::Suspeita => "Suspeita de alt.",
    };
    let outcome = match (&record.kind, &record.decision) {
        (Kind::Negado, _) => String::new(),
        (_, None) => " A proposta expirou sem decisão; nada foi removido.".to_owned(),
        (_, Some(d)) => match d.action {
            Action::Removido => format!(" Removido por <@{}>.", d.by),
            Action::Ignorado => format!(" Ignorado por <@{}>.", d.by),
        },
    };
    serenity::CreateEmbed::new()
        .title("Checagem de alt: registro apagado")
        .description(format!(
            "{what}{outcome}\nOs dados foram apagados depois do prazo de retenção."
        ))
        .colour(0x0055_5555)
}

async fn clean(ctx: &serenity::Context, record: &Record) {
    if record.channel_id == 0 || record.message_id == 0 {
        return;
    }
    let edit = serenity::EditMessage::new()
        .content("")
        .embed(expired_embed(record))
        .components(vec![])
        .allowed_mentions(serenity::CreateAllowedMentions::new());
    let result = serenity::ChannelId::new(record.channel_id)
        .edit_message(ctx, serenity::MessageId::new(record.message_id), edit)
        .await;
    if let Err(cause) = result {
        // Mensagem apagada a mao: o registro sai do mesmo jeito.
        warn!(
            "checagem de alt: nao limpei a mensagem {}: {cause}",
            record.id
        );
    }
}

/// A cada 5 min: registros vencidos saem do disco e da mensagem; fotos de
/// ban de quem saiu da blacklist somem.
pub fn spawn_sweep(ctx: serenity::Context) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            for record in take_expired(Utc::now().timestamp()) {
                clean(&ctx, &record).await;
            }
            if let Some(alt) = super::get()
                && let Ok(board) = alt.trello.board().await
            {
                super::snapshot::prune(&board);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mensagem_vencida_nao_mostra_evidencia() {
        let mut r = record("a", 0);
        r.evidence = vec!["Card: segredo".into()];
        r.user_id = 777;
        let text = format!("{:?}", expired_embed(&r));
        assert!(!text.contains("segredo") && !text.contains("777"));
        assert!(text.contains("expirou sem decisão"));
    }

    #[test]
    fn botoes_levam_o_id() {
        let rows = buttons("abc");
        let text = format!("{rows:?}");
        assert!(text.contains("alt:rm:abc") && text.contains("alt:ign:abc"));
    }

    fn record(id: &str, expires_at: i64) -> Record {
        Record {
            id: id.into(),
            kind: Kind::Suspeita,
            guild_id: 1,
            user_id: 2,
            created_at: 0,
            expires_at,
            channel_id: 0,
            message_id: 0,
            evidence: vec![],
            decision: None,
            busy: false,
        }
    }

    #[test]
    fn registro_nao_grava_a_reserva() {
        let mut r = record("a", 10);
        r.busy = true;
        let text = serde_json::to_string(&r).unwrap();
        assert!(!text.contains("busy"));
        let back: Record = serde_json::from_str(&text).unwrap();
        assert!(!back.busy);
    }

    #[test]
    fn ids_sao_unicos() {
        assert_ne!(new_id(), new_id());
        assert_eq!(new_id().len(), 24);
    }
}
