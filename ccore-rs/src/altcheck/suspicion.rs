//! SUSPEITA em segundo plano: roda DEPOIS do alistamento, que nunca espera
//! por isto. Acha as contas da blacklist que tem algum ponto de contato com
//! quem se alistou, roda a bateria de `compare` em cada uma e so chama a
//! staff se alguma der maioria. Nada aqui nega ou remove: quem decide e a
//! staff, pelo botao.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use poise::serenity_prelude as serenity;
use tracing::warn;

use super::{
    AltCheck,
    compare::{self, Candidate, Check, Enabled, Subject},
    review, snapshot, sources,
    trello::{Board, CardId, Entry},
};

/// Teto da checagem inteira; passou disso, desiste calada.
const JOB_LIMIT: Duration = Duration::from_secs(180);
const MAX_AVATAR_DISTANCE: u32 = 6;

/// Dispara a checagem e volta na hora.
pub fn spawn_after_enlist(
    ctx: serenity::Context,
    guild_id: serenity::GuildId,
    member: serenity::Member,
    roblox_id: u64,
) {
    let Some(alt) = super::get() else {
        return;
    };
    if !alt.cfg.suspicion || alt.cfg.review_channel_id == 0 {
        return;
    }
    let alt = Arc::clone(alt);
    tokio::spawn(async move {
        let run = run(&alt, &ctx, guild_id, &member, roblox_id);
        if tokio::time::timeout(JOB_LIMIT, run).await.is_err() {
            warn!("checagem de alt: suspeita passou de {JOB_LIMIT:?}; abandonada");
        }
    });
}

async fn run(
    alt: &AltCheck,
    ctx: &serenity::Context,
    guild_id: serenity::GuildId,
    member: &serenity::Member,
    roblox_id: u64,
) {
    let board = match alt.trello.board().await {
        Ok(board) => board,
        Err(_) => return,
    };
    // Conta que os devs liberaram depois de um alerta no jogo: nunca suspeita.
    if board.whitelisted(roblox_id) {
        return;
    }
    // O nome digitado E uma conta da lista. Se houvesse vinculo provando, a
    // prova ja teria negado; sem vinculo, a staff confere.
    if let Some(card) = board.by_roblox(roblox_id) {
        review::suspect_typed(ctx, alt, guild_id, member, card, roblox_id).await;
        return;
    }

    let enabled = Enabled {
        friends: alt.secrets.roblox_cookie.is_some(),
        social: alt.secrets.open_cloud_key.is_some(),
        brave: alt.secrets.brave_key.is_some(),
    };
    let subject = gather_subject(alt, &board, member, roblox_id, enabled).await;
    let picked = pick_candidates(&board, &subject, alt.cfg.max_candidates.clamp(1, 20));

    let now = Utc::now().timestamp();
    let mut flagged: Vec<(Entry, Vec<Check>)> = Vec::new();
    for entry in picked {
        let candidate = gather_candidate(alt, &entry, enabled).await;
        let checks = compare::evaluate(&subject, &candidate, enabled, now);
        if compare::flagged(&checks) {
            flagged.push((entry, checks));
        }
    }
    if !flagged.is_empty() {
        review::suspect(ctx, alt, guild_id, member, roblox_id, flagged).await;
    }
}

fn ok<T>(what: &str, result: Result<T, String>) -> Option<T> {
    result
        .inspect_err(|cause| warn!("checagem de alt: {what} indisponivel: {cause}"))
        .ok()
}

async fn gather_subject(
    alt: &AltCheck,
    board: &Board,
    member: &serenity::Member,
    roblox_id: u64,
    enabled: Enabled,
) -> Subject {
    let http = &alt.http;
    let friends = async {
        match &alt.secrets.roblox_cookie {
            Some(cookie) if enabled.friends => {
                ok("amigos", sources::friends(http, cookie, roblox_id).await)
            }
            _ => None,
        }
    };
    let social = async {
        match &alt.secrets.open_cloud_key {
            Some(key) if enabled.social => {
                ok("redes sociais", sources::social(http, key, roblox_id).await)
            }
            _ => None,
        }
    };
    let brave = async {
        match &alt.secrets.brave_key {
            Some(key) if enabled.brave => {
                ok("Brave", sources::brave_ids(http, key, roblox_id).await)
            }
            _ => None,
        }
    };
    let discord_avatar = async {
        let hash = member.user.avatar.as_ref()?.to_string();
        ok(
            "avatar do Discord",
            sources::discord_avatar_hash(http, member.user.id.get(), &hash).await,
        )
    };
    let (profile, old, friends, assets, social, brave, discord_avatar) = tokio::join!(
        sources::profile(http, roblox_id),
        sources::old_names(http, roblox_id),
        friends,
        sources::avatar_assets(http, roblox_id),
        social,
        brave,
        discord_avatar,
    );
    let profile = ok("perfil Roblox", profile);

    let mut roblox_names = Vec::new();
    if let Some(p) = &profile {
        roblox_names.push(p.name.clone());
        roblox_names.push(p.display_name.clone());
    }
    roblox_names.extend(ok("historico de nomes", old).unwrap_or_default());
    roblox_names.retain(|n| !n.trim().is_empty());

    let mut discord_names = vec![member.user.name.clone()];
    discord_names.extend(member.user.global_name.clone());
    if let Some(nick) = &member.nick {
        discord_names.push(crate::enlistment::without_prefix(nick).unwrap_or_else(|| nick.clone()));
    }
    discord_names.retain(|n| !n.trim().is_empty());

    // Da lista de amigos so fica quem esta na blacklist.
    let friends_in_blacklist = friends.map(|ids| {
        ids.into_iter()
            .filter(|id| board.by_roblox(*id).is_some())
            .collect::<HashSet<u64>>()
    });

    Subject {
        roblox_names,
        discord_names,
        description: profile.as_ref().map(|p| p.description.clone()),
        roblox_created: profile.as_ref().and_then(|p| p.created_unix),
        discord_created: member.user.created_at().unix_timestamp(),
        friends_in_blacklist,
        avatar_assets: ok("avatar Roblox", assets),
        discord_avatar,
        social,
        brave_ids: brave,
    }
}

fn entry_key(entry: &Entry) -> String {
    match entry.id {
        Some(id) => snapshot::card_key(id),
        None => format!("nome:{}", entry.name.to_lowercase()),
    }
}

/// As contas da blacklist com algum ponto de contato, as com mais pontos
/// primeiro. Ponto de contato so escolhe quem comparar; nao pesa no placar.
pub fn pick_candidates(board: &Board, s: &Subject, max: usize) -> Vec<Entry> {
    let mut hits: HashMap<String, (usize, Entry)> = HashMap::new();
    let mut hit = |entry: &Entry| {
        hits.entry(entry_key(entry))
            .or_insert_with(|| (0, entry.clone()))
            .0 += 1;
    };

    for id in s.friends_in_blacklist.iter().flatten() {
        if let Some(e) = board.by_roblox(*id) {
            hit(e);
        }
    }
    for id in s.brave_ids.iter().flatten() {
        if let Some(e) = board.by_roblox(*id) {
            hit(e);
        }
    }
    if let Some(text) = &s.description {
        for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if word.len() >= 4 {
                for e in board.by_name(word) {
                    hit(e);
                }
            }
            if let Ok(id) = word.parse::<u64>()
                && let Some(e) = board.by_roblox(id)
            {
                hit(e);
            }
        }
    }
    let ours: Vec<&String> = s.roblox_names.iter().chain(&s.discord_names).collect();
    for e in board.entries() {
        if !e.name.is_empty() && ours.iter().any(|n| compare::names_match(n, &e.name)) {
            hit(e);
        }
    }
    if let Some(avatar) = s.discord_avatar {
        for snap in snapshot::all() {
            let same_avatar = snap
                .avatar_hash
                .is_some_and(|h| (h ^ avatar).count_ones() <= MAX_AVATAR_DISTANCE);
            let same_name = snap.names.iter().any(|theirs| {
                s.discord_names
                    .iter()
                    .any(|n| compare::names_match(n, theirs))
            });
            if same_avatar || same_name {
                let found = board
                    .entries()
                    .iter()
                    .find(|e| e.id.is_some_and(|id| snapshot::card_key(id) == snap.card));
                if let Some(e) = found {
                    hit(e);
                }
            }
        }
    }

    let mut ranked: Vec<(usize, Entry)> = hits.into_values().collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    ranked.into_iter().take(max).map(|(_, e)| e).collect()
}

async fn gather_candidate(alt: &AltCheck, entry: &Entry, enabled: Enabled) -> Candidate {
    let snaps = entry
        .id
        .map(snapshot::card_key)
        .map(|k| snapshot::for_card(&k))
        .unwrap_or_default();
    let mut candidate = Candidate {
        card: entry.clone(),
        names: vec![entry.name.clone()],
        discord_names: snaps.iter().flat_map(|s| s.names.clone()).collect(),
        avatar_assets: None,
        discord_avatar: snaps.iter().find_map(|s| s.avatar_hash),
        social: None,
    };
    let Some(CardId::Roblox(id)) = entry.id else {
        return candidate;
    };
    let http = &alt.http;
    let social = async {
        match &alt.secrets.open_cloud_key {
            Some(key) if enabled.social => ok(
                "redes sociais (lista)",
                sources::social(http, key, id).await,
            ),
            _ => None,
        }
    };
    let (profile, old, assets, social) = tokio::join!(
        sources::profile(http, id),
        sources::old_names(http, id),
        sources::avatar_assets(http, id),
        social,
    );
    if let Ok(p) = profile {
        candidate.names.push(p.name);
        candidate.names.push(p.display_name);
    }
    candidate.names.extend(old.unwrap_or_default());
    candidate.names.retain(|n| !n.trim().is_empty());
    candidate.names.dedup();
    candidate.avatar_assets = assets.ok();
    candidate.social = social;
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, id: u64) -> Entry {
        Entry {
            name: name.into(),
            id: Some(CardId::Roblox(id)),
            short_link: "x".into(),
            created_unix: 0,
        }
    }

    fn board() -> Board {
        Board::build(
            vec![
                entry("Fulano", 100),
                entry("Ciclano", 200),
                entry("Beltrano", 300),
                entry("Lucas", 400),
            ],
            HashSet::new(),
        )
    }

    #[test]
    fn candidatos_por_contato_com_mais_pontos_primeiro() {
        let s = Subject {
            roblox_names: vec!["Fulano_alt".into()],
            description: Some("amigo do Ciclano".into()),
            friends_in_blacklist: Some(HashSet::from([100])),
            ..Subject::default()
        };
        let picked = pick_candidates(&board(), &s, 5);
        let names: Vec<&str> = picked.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Fulano", "Ciclano"]);
    }

    #[test]
    fn sem_contato_nao_ha_candidato() {
        let s = Subject {
            roblox_names: vec!["Inocente".into()],
            discord_names: vec!["inocente".into()],
            description: Some("oi".into()),
            ..Subject::default()
        };
        assert!(pick_candidates(&board(), &s, 5).is_empty());
    }

    #[test]
    fn respeita_o_teto() {
        let s = Subject {
            friends_in_blacklist: Some(HashSet::from([100, 200, 300, 400])),
            ..Subject::default()
        };
        assert_eq!(pick_candidates(&board(), &s, 2).len(), 2);
    }
}
