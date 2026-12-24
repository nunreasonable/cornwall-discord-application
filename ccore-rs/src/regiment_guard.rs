//! Quem esta na blacklist do Trello (cards `usernameRoblox-idRoblox` ou
//! `usernameDiscord-idDiscord`) ou na blacklist regimental nao fica com o
//! cargo do 12°. O bot olha quando alguem entra na lista regimental, sempre
//! que um membro com o cargo muda e numa varredura a cada 10 min, e tira o
//! cargo assim que liga a pessoa a uma conta barrada.
//!
//! O card com id do Discord bate direto. Para conta ROBLOX, o vinculo com o
//! Discord vem de:
//! - a conta verificada no alistamento (data/regiment.json);
//! - o nome no apelido ("[12°] Nome", como o Bloxlink e o alistamento
//!   deixam), confirmado pelo ID na API do ROBLOX: nome antigo da lista nao
//!   pega quem herdou o nome;
//! - o Sollarety, quando a checagem de alt esta ligada.
//!
//! A whitelist do quadro vale aqui tambem. Consulta que falha nunca tira
//! cargo: a proxima passada tenta de novo.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use poise::serenity_prelude as serenity;
use serde::Deserialize;
use serde_json::json;
use serenity::Mentionable;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::{config::Config, embeds::truncate, regiment};

/// O quadro do Trello fica 10 min em cache; olhar mais vezes nao adianta.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// Nome que ja foi consultado nao volta a API por este tempo.
const NAME_TTL: Duration = Duration::from_secs(6 * 3600);
/// O endpoint de nomes aceita ate 100 por pedido.
const NAME_BATCH: usize = 100;

/// Por que um membro perde o cargo.
struct Hit {
    list: &'static str,
    /// Para o canal de log, com markdown.
    account: String,
    /// Para o registro de auditoria do Discord, sem markdown.
    audit: String,
    how: &'static str,
    reason: Option<String>,
    card: Option<String>,
}

struct Pass {
    names: HashMap<String, u64>,
    board: Option<Arc<crate::altcheck::trello::Board>>,
    use_sollarety: bool,
}

pub struct Guard {
    roles: Vec<serenity::RoleId>,
    guilds: Vec<serenity::GuildId>,
    log_channel: Option<serenity::ChannelId>,
    sollarety_socket: Option<String>,
    http: reqwest::Client,
    /// Nome em minusculas -> id atual (None: nao existe).
    names: Mutex<HashMap<String, (Option<u64>, Instant)>>,
    /// Membros sendo tratados agora: o evento de cada cargo tirado chega
    /// enquanto o outro ainda esta saindo.
    busy: Mutex<HashSet<serenity::UserId>>,
}

static INSTANCE: OnceLock<Arc<Guard>> = OnceLock::new();
static WAKE: Notify = Notify::const_new();

/// O que o bot sabe de um membro num evento ou na lista do servidor.
pub struct Seen {
    pub guild: serenity::GuildId,
    pub user: serenity::UserId,
    pub nick: Option<String>,
    pub roles: Vec<serenity::RoleId>,
}

impl Seen {
    fn of(member: &serenity::Member) -> Self {
        Self {
            guild: member.guild_id,
            user: member.user.id,
            nick: member.nick.clone(),
            roles: member.roles.clone(),
        }
    }
}

/// Liga a vigia se `blacklistRemoveRoleIds` tiver algum cargo.
pub fn init(config: &Config, http: reqwest::Client) -> Option<&'static Arc<Guard>> {
    let roles: Vec<serenity::RoleId> = config
        .blacklist_remove_role_ids
        .iter()
        .filter(|&&id| id != 0)
        .map(|&id| serenity::RoleId::new(id))
        .collect();
    if roles.is_empty() {
        return None;
    }
    let sollarety_socket = config
        .alt_check
        .as_ref()
        .filter(|c| c.enabled)
        .map(|c| c.sollarety_socket.trim().to_owned())
        .filter(|s| !s.is_empty());
    let guard = Arc::new(Guard {
        roles,
        guilds: config
            .guild_ids
            .iter()
            .map(|&id| serenity::GuildId::new(id))
            .collect(),
        log_channel: config
            .enlist_log_channel_id
            .filter(|&id| id != 0)
            .map(serenity::ChannelId::new),
        sollarety_socket,
        http,
        names: Mutex::default(),
        busy: Mutex::default(),
    });
    INSTANCE.set(guard).ok()?;
    INSTANCE.get()
}

/// Uma conta entrou na blacklist: varre agora em vez de esperar a vez.
pub fn wake() {
    WAKE.notify_one();
}

/// Do evento de membro atualizado: so olha quem esta com algum dos cargos.
pub fn on_member_update(ctx: &serenity::Context, event: &serenity::GuildMemberUpdateEvent) {
    let Some(guard) = INSTANCE.get() else {
        return;
    };
    let seen = Seen {
        guild: event.guild_id,
        user: event.user.id,
        nick: event.nick.clone(),
        roles: event.roles.clone(),
    };
    if !guard.holds_role(&seen) {
        return;
    }
    let guard = guard.clone();
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let mut pass = guard.pass(seen.nick.as_deref().and_then(nick_name)).await;
        guard.check(&ctx, &seen, &mut pass).await;
    });
}

/// Tira de um apelido o nome que parece de conta ROBLOX: pula as tags do
/// comeco ("[12°] ", "(CPT) ") e pega o trecho de letras, digitos e _.
pub(crate) fn nick_name(nick: &str) -> Option<String> {
    let mut rest = nick.trim();
    while let Some(open) = rest.chars().next() {
        let close = match open {
            '[' => ']',
            '(' => ')',
            '{' => '}',
            _ => break,
        };
        let Some(end) = rest.find(close) else {
            break;
        };
        rest = rest[end + close.len_utf8()..].trim_start();
    }
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (3..=20).contains(&name.len()).then_some(name)
}

#[derive(Deserialize)]
struct Lookup {
    data: Vec<LookupUser>,
}

#[derive(Deserialize)]
struct LookupUser {
    id: u64,
    name: String,
    #[serde(rename = "requestedUsername", default)]
    requested: String,
}

impl Guard {
    fn holds_role(&self, seen: &Seen) -> bool {
        self.guilds.contains(&seen.guild) && seen.roles.iter().any(|r| self.roles.contains(r))
    }

    /// Id atual de cada nome, do cache ou da API em lotes. Nome que a API nao
    /// conseguiu responder fica de fora (nao vira "nao existe").
    async fn resolve(&self, names: impl IntoIterator<Item = String>) -> HashMap<String, u64> {
        let now = Instant::now();
        let mut found = HashMap::new();
        let mut ask: Vec<String> = Vec::new();
        {
            let cache = self.names.lock().unwrap_or_else(|e| e.into_inner());
            for name in names {
                let key = name.to_lowercase();
                match cache.get(&key) {
                    Some((Some(id), at)) if now.duration_since(*at) < NAME_TTL => {
                        found.insert(key, *id);
                    }
                    Some((None, at)) if now.duration_since(*at) < NAME_TTL => {}
                    _ if !ask.contains(&key) => ask.push(key),
                    _ => {}
                }
            }
        }

        for batch in ask.chunks(NAME_BATCH) {
            let reply = self
                .http
                .post("https://users.roblox.com/v1/usernames/users")
                .json(&json!({ "usernames": batch, "excludeBannedUsers": false }))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            let lookup: Lookup = match reply {
                Ok(reply) => match reply.json().await {
                    Ok(lookup) => lookup,
                    Err(cause) => {
                        warn!("vigia da blacklist: resposta ruim do ROBLOX: {cause}");
                        continue;
                    }
                },
                Err(cause) => {
                    warn!(
                        "vigia da blacklist: ROBLOX nao respondeu os nomes: {}",
                        cause.without_url()
                    );
                    continue;
                }
            };

            let mut cache = self.names.lock().unwrap_or_else(|e| e.into_inner());
            let mut answered: HashSet<String> = HashSet::new();
            for user in lookup.data {
                let key = if user.requested.is_empty() {
                    user.name.to_lowercase()
                } else {
                    user.requested.to_lowercase()
                };
                cache.insert(key.clone(), (Some(user.id), now));
                found.insert(key.clone(), user.id);
                answered.insert(key);
            }
            // Pedido respondido sem o nome: a conta nao existe.
            for key in batch.iter().filter(|k| !answered.contains(*k)) {
                cache.insert(key.clone(), (None, now));
            }
        }
        found
    }

    /// Uma passada: os nomes do apelido ja resolvidos e o quadro do Trello
    /// baixado uma vez so.
    async fn pass(&self, nicks: impl IntoIterator<Item = String>) -> Pass {
        let board = match crate::altcheck::get() {
            Some(alt) => match alt.trello.board().await {
                Ok(board) => Some(board),
                Err(cause) => {
                    warn!("vigia da blacklist: sem o quadro do Trello nesta passada: {cause}");
                    None
                }
            },
            None => None,
        };
        Pass {
            names: self.resolve(nicks).await,
            board,
            use_sollarety: self.sollarety_socket.is_some(),
        }
    }

    /// A conta ROBLOX bate com alguma das listas?
    fn hit_roblox(pass: &Pass, roblox_id: u64, how: &'static str) -> Option<Hit> {
        if let Some(entry) = regiment::blocked(roblox_id) {
            return Some(Hit {
                list: "blacklist regimental",
                account: format!(
                    "conta ROBLOX **{}** (`{}`)",
                    entry.username, entry.roblox_id
                ),
                audit: format!("ROBLOX {} ({})", entry.username, entry.roblox_id),
                how,
                reason: entry.reason,
                card: None,
            });
        }
        let board = pass.board.as_ref()?;
        if board.whitelisted(roblox_id) {
            return None;
        }
        board.by_roblox(roblox_id).map(|card| Hit {
            list: "blacklist do Trello",
            account: format!("conta ROBLOX **{}** (`{roblox_id}`)", card.name),
            audit: format!("ROBLOX {} ({roblox_id})", card.name),
            how,
            reason: None,
            card: Some(card.url()),
        })
    }

    /// O que liga o membro a uma conta barrada, do vinculo mais firme ao mais
    /// fraco.
    async fn find(&self, seen: &Seen, pass: &mut Pass) -> Option<Hit> {
        // O card com o id do Discord nao depende de vinculo nenhum.
        if let Some(card) = pass
            .board
            .as_ref()
            .and_then(|b| b.by_discord(seen.user.get()))
        {
            return Some(Hit {
                list: "blacklist do Trello",
                account: format!("conta do Discord **{}** (`{}`)", card.name, seen.user),
                audit: format!("Discord {} ({})", card.name, seen.user),
                how: "ID do Discord no card",
                reason: None,
                card: Some(card.url()),
            });
        }
        if let Some(hit) = regiment::enlisted_roblox(seen.user.get())
            .and_then(|id| Self::hit_roblox(pass, id, "conta verificada no alistamento"))
        {
            return Some(hit);
        }
        if let Some(hit) = seen
            .nick
            .as_deref()
            .and_then(nick_name)
            .and_then(|name| pass.names.get(&name.to_lowercase()).copied())
            .and_then(|id| Self::hit_roblox(pass, id, "nome no apelido"))
        {
            return Some(hit);
        }
        if pass.use_sollarety
            && let Some(socket) = &self.sollarety_socket
        {
            match crate::altcheck::links::sollarety(socket, seen.user.get()).await {
                Ok(Some(id)) => return Self::hit_roblox(pass, id, "vínculo do Sollarety"),
                Ok(None) => {}
                Err(cause) => {
                    // Fora do ar uma vez, fora do ar o resto da passada.
                    warn!("vigia da blacklist: Sollarety indisponivel: {cause}");
                    pass.use_sollarety = false;
                }
            }
        }
        None
    }

    async fn check(&self, ctx: &serenity::Context, seen: &Seen, pass: &mut Pass) {
        let Some(hit) = self.find(seen, pass).await else {
            return;
        };
        let busy = || self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if !busy().insert(seen.user) {
            return;
        }
        self.strip(ctx, seen, &hit).await;
        busy().remove(&seen.user);
    }

    async fn strip(&self, ctx: &serenity::Context, seen: &Seen, hit: &Hit) {
        let reason = format!("{} na {}", hit.audit, hit.list);
        let mut removed = Vec::new();
        let mut failed = Vec::new();
        for &role in self.roles.iter().filter(|r| seen.roles.contains(r)) {
            match ctx
                .http
                .remove_member_role(seen.guild, seen.user, role, Some(&reason))
                .await
            {
                Ok(()) => removed.push(role),
                Err(cause) => failed.push(format!("{}: {cause}", role.mention())),
            }
        }
        if removed.is_empty() && failed.is_empty() {
            return;
        }
        info!(
            "vigia da blacklist: {} perdeu {} cargo(s); {reason}, por {}",
            seen.user,
            removed.len(),
            hit.how
        );
        for cause in &failed {
            warn!(
                "vigia da blacklist: nao tirei o cargo de {}: {cause}",
                seen.user
            );
        }

        let Some(channel) = self.log_channel else {
            return;
        };
        let roles = |list: &[serenity::RoleId]| {
            list.iter()
                .map(|r| r.mention().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut embed = serenity::CreateEmbed::new()
            .title(if failed.is_empty() {
                format!("Cargo do 12° removido - {}", hit.list)
            } else {
                format!("{} - cargo do 12° não saiu", hit.list)
            })
            .colour(serenity::Colour::DARK_RED)
            .description(format!(
                "{} está ligado à {}, que está na {}.",
                seen.user.mention(),
                hit.account,
                hit.list
            ))
            .field("Como foi ligado", hit.how, true)
            .timestamp(serenity::Timestamp::now());
        if !removed.is_empty() {
            embed = embed.field("Cargos removidos", roles(&removed), true);
        }
        if let Some(card) = &hit.card {
            embed = embed.field("Card", card, false);
        }
        if !failed.is_empty() {
            embed = embed.field("Falhou", truncate(&failed.join("\n"), 1024), false);
        }
        if let Some(why) = &hit.reason {
            embed = embed.field("Motivo da blacklist", truncate(why, 1000), false);
        }
        let message = serenity::CreateMessage::new()
            .embed(embed)
            .allowed_mentions(serenity::CreateAllowedMentions::new());
        if let Err(cause) = channel.send_message(ctx, message).await {
            warn!("vigia da blacklist: nao avisei no canal de log: {cause}");
        }
    }

    /// Todos os membros com o cargo, em cada servidor.
    async fn sweep(&self, ctx: &serenity::Context) {
        for &guild in &self.guilds {
            let mut holders = Vec::new();
            let mut after: Option<serenity::UserId> = None;
            loop {
                let page = match guild.members(ctx, Some(1000), after).await {
                    Ok(page) => page,
                    Err(cause) => {
                        warn!("vigia da blacklist: nao li os membros de {guild}: {cause}");
                        break;
                    }
                };
                let Some(last) = page.last().map(|m| m.user.id) else {
                    break;
                };
                holders.extend(
                    page.iter()
                        .map(Seen::of)
                        .filter(|seen| self.holds_role(seen)),
                );
                if page.len() < 1000 {
                    break;
                }
                after = Some(last);
            }
            if holders.is_empty() {
                continue;
            }

            let mut pass = self
                .pass(
                    holders
                        .iter()
                        .filter_map(|s| s.nick.as_deref().and_then(nick_name)),
                )
                .await;
            for seen in &holders {
                self.check(ctx, seen, &mut pass).await;
            }
        }
    }

    pub fn spawn_sweep(self: &Arc<Self>, ctx: serenity::Context) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    () = WAKE.notified() => {}
                }
                me.sweep(&ctx).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nome_do_apelido() {
        assert_eq!(nick_name("[12°] Fulano_123").as_deref(), Some("Fulano_123"));
        assert_eq!(
            nick_name("[12º] [CPT] Beltrano").as_deref(),
            Some("Beltrano")
        );
        assert_eq!(
            nick_name("[88th] WernerWolf, OH").as_deref(),
            Some("WernerWolf")
        );
        assert_eq!(nick_name("(N°12) abc").as_deref(), Some("abc"));
        assert_eq!(nick_name("Unc.").as_deref(), Some("Unc"));
        assert_eq!(nick_name("[12°] ab"), None);
        assert_eq!(nick_name("[12°] ãéí"), None);
        assert_eq!(nick_name("[12°"), None);
        assert_eq!(nick_name(""), None);
    }
}
