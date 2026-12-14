//! Foto do momento do ban: nome e avatar do Discord de quem foi banido do
//! servidor E esta na blacklist (pelo id do Discord ou por uma conta Roblox
//! vinculada). Serve so para a comparacao de nome e avatar de alistamentos
//! futuros. Quem nao esta na blacklist nao e fotografado, e a foto some
//! quando o card sai do quadro.

use std::sync::{Mutex, MutexGuard, OnceLock};

use chrono::Utc;
use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::{
    AltCheck, links, sources,
    trello::{Board, CardId},
};

const PATH: &str = "data/altcheck-bans.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// "roblox:123" ou "discord:456": o card que a foto representa.
    pub card: String,
    pub discord_id: u64,
    pub names: Vec<String>,
    pub avatar_hash: Option<u64>,
    pub at: i64,
}

pub fn card_key(id: CardId) -> String {
    match id {
        CardId::Roblox(id) => format!("roblox:{id}"),
        CardId::Discord(id) => format!("discord:{id}"),
    }
}

fn card_exists(board: &Board, key: &str) -> bool {
    let parse = |prefix: &str| key.strip_prefix(prefix).and_then(|v| v.parse::<u64>().ok());
    match (parse("roblox:"), parse("discord:")) {
        (Some(id), _) => board.by_roblox(id).is_some(),
        (_, Some(id)) => board.by_discord(id).is_some(),
        _ => false,
    }
}

static STORE: OnceLock<Mutex<Vec<Snapshot>>> = OnceLock::new();

fn lock() -> MutexGuard<'static, Vec<Snapshot>> {
    STORE
        .get_or_init(|| Mutex::new(read()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn read() -> Vec<Snapshot> {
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

fn save(list: &[Snapshot]) {
    let result = serde_json::to_string_pretty(list)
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

/// Fotos de um card.
pub fn for_card(key: &str) -> Vec<Snapshot> {
    lock().iter().filter(|s| s.card == key).cloned().collect()
}

pub fn all() -> Vec<Snapshot> {
    lock().clone()
}

/// Apaga as fotos de cards que nao estao mais no quadro.
pub fn prune(board: &Board) {
    let mut list = lock();
    let before = list.len();
    list.retain(|s| card_exists(board, &s.card));
    if list.len() != before {
        save(&list);
    }
}

fn store(snapshot: Snapshot) {
    let mut list = lock();
    list.retain(|s| s.discord_id != snapshot.discord_id);
    list.push(snapshot);
    save(&list);
}

/// Evento de ban. So guarda se a pessoa estiver na blacklist.
pub async fn on_ban(alt: &AltCheck, guild_id: serenity::GuildId, user: &serenity::User) {
    if !alt.config.guild_ids.is_empty() && !alt.config.guild_ids.contains(&guild_id.get()) {
        return;
    }
    let Ok(board) = alt.trello.board().await else {
        return;
    };
    let card = match board.by_discord(user.id.get()) {
        Some(_) => Some(CardId::Discord(user.id.get())),
        None => {
            let (proven, _) = links::proven(
                &alt.http,
                &alt.cfg.sollarety_socket,
                alt.secrets.bloxlink_key.as_deref(),
                guild_id.get(),
                user.id.get(),
            )
            .await;
            proven
                .iter()
                .find(|p| board.by_roblox(p.roblox_id).is_some())
                .map(|p| CardId::Roblox(p.roblox_id))
        }
    };
    let Some(card) = card else {
        return;
    };

    let avatar_hash = match &user.avatar {
        Some(hash) => sources::discord_avatar_hash(&alt.http, user.id.get(), &hash.to_string())
            .await
            .inspect_err(|cause| warn!("checagem de alt: avatar do ban ilegivel: {cause}"))
            .ok(),
        None => None,
    };
    let mut names = vec![user.name.clone()];
    names.extend(user.global_name.clone());
    store(Snapshot {
        card: card_key(card),
        discord_id: user.id.get(),
        names,
        avatar_hash,
        at: Utc::now().timestamp(),
    });
    info!("checagem de alt: foto do ban guardada para um card da blacklist");
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::altcheck::trello::Entry;

    #[test]
    fn chave_do_card_e_poda() {
        let board = Board::build(
            vec![Entry {
                name: "x".into(),
                id: Some(CardId::Roblox(100)),
                short_link: "s".into(),
                created_unix: 0,
            }],
            HashSet::new(),
        );
        assert_eq!(card_key(CardId::Roblox(100)), "roblox:100");
        assert!(card_exists(&board, "roblox:100"));
        assert!(!card_exists(&board, "roblox:101"));
        assert!(!card_exists(&board, "discord:100"));
        assert!(!card_exists(&board, "lixo"));
    }
}
