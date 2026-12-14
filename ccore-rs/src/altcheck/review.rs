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
    let (expired, kept): (Vec<Record>, Vec<Record>) =
        records.drain(..).partition(|r| r.expires_at <= now && !r.busy);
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
    match serenity::ChannelId::new(channel).send_message(ctx, message).await {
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

#[cfg(test)]
mod tests {
    use super::*;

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
