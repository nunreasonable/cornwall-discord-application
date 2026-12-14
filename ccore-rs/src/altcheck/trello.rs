//! A blacklist do quadro do Trello, so leitura e com cache.
//!
//! O quadro nao tem campo estruturado: cada card se chama
//! `usernameRoblox-idRoblox`, e uns poucos `usernameDiscord-idDiscord`. O
//! sufixo com 17 ou mais digitos e id do Discord (snowflake); com menos, id
//! do Roblox. Card que nao cabe nesse formato e ignorado, sem chute.
//!
//! A API REST devolve so nome, lista e link curto de cada card (uns 400 KB),
//! no lugar dos 30 MB do JSON do quadro, que e quase todo historico de acoes.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use tracing::warn;

/// Copia velha ainda serve se o Trello cair, mas nao para sempre: um card
/// tirado da lista ha horas nao pode continuar negando ninguem.
const MAX_STALE: Duration = Duration::from_secs(3600);
/// Depois de uma falha, nao tenta de novo a cada alistamento.
const RETRY_AFTER: Duration = Duration::from_secs(60);
const API: &str = "https://api.trello.com/1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CardId {
    Roblox(u64),
    Discord(u64),
}

/// Um card da blacklist.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// O nome antes do id, como esta no card.
    pub name: String,
    /// None: card so com nome (vale so para o historico de nomes).
    pub id: Option<CardId>,
    pub short_link: String,
    /// O id do card do Trello carrega a data de criacao: e a data do ban.
    pub created_unix: i64,
}

impl Entry {
    pub fn url(&self) -> String {
        format!("https://trello.com/c/{}", self.short_link)
    }

    pub fn roblox_id(&self) -> Option<u64> {
        match self.id {
            Some(CardId::Roblox(id)) => Some(id),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct Board {
    entries: Vec<Entry>,
    by_roblox: HashMap<u64, usize>,
    by_discord: HashMap<u64, usize>,
    by_name: HashMap<String, Vec<usize>>,
    whitelist: HashSet<u64>,
}

impl Board {
    pub fn build(entries: Vec<Entry>, whitelist: HashSet<u64>) -> Self {
        let mut board = Self {
            whitelist,
            ..Self::default()
        };
        for entry in entries {
            let i = board.entries.len();
            match entry.id {
                Some(CardId::Roblox(id)) => {
                    board.by_roblox.entry(id).or_insert(i);
                }
                Some(CardId::Discord(id)) => {
                    board.by_discord.entry(id).or_insert(i);
                }
                None => {}
            }
            if !entry.name.is_empty() {
                board
                    .by_name
                    .entry(entry.name.to_lowercase())
                    .or_default()
                    .push(i);
            }
            board.entries.push(entry);
        }
        board
    }

    pub fn by_roblox(&self, id: u64) -> Option<&Entry> {
        self.by_roblox.get(&id).map(|&i| &self.entries[i])
    }

    pub fn by_discord(&self, id: u64) -> Option<&Entry> {
        self.by_discord.get(&id).map(|&i| &self.entries[i])
    }

    /// Cards cujo nome e exatamente este (sem diferenciar maiusculas).
    pub fn by_name(&self, name: &str) -> impl Iterator<Item = &Entry> {
        self.by_name
            .get(&name.trim().to_lowercase())
            .into_iter()
            .flatten()
            .map(|&i| &self.entries[i])
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn whitelisted(&self, roblox_id: u64) -> bool {
        self.whitelist.contains(&roblox_id)
    }
}

/// Username do Roblox: 3 a 20 caracteres, letras, numeros e um _.
fn plausible_roblox_name(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn classify(digits: &str) -> Option<CardId> {
    let id: u64 = digits.parse().ok().filter(|&id| id > 0)?;
    match digits.len() {
        1..=16 => Some(CardId::Roblox(id)),
        17..=20 => Some(CardId::Discord(id)),
        _ => None,
    }
}

/// `nome-123`, `nome - 123`, `nome-https://www.roblox.com/users/123/profile`.
/// None: o card nao serve para nada (sem id e sem nome de Roblox valido).
pub fn parse_card_name(raw: &str) -> Option<(String, Option<CardId>)> {
    let name = raw.trim();
    let lower = name.to_ascii_lowercase();

    const PROFILE: &str = "roblox.com/users/";
    if let Some(at) = lower.find(PROFILE) {
        let digits: String = name[at + PROFILE.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let id = classify(&digits).filter(|id| matches!(id, CardId::Roblox(_)))?;
        let prefix = name[..at].rsplit_once('-').map_or("", |(p, _)| p).trim();
        return Some((prefix.to_owned(), Some(id)));
    }

    let digits_at = name
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i);
    if let Some(at) = digits_at
        && let Some(prefix) = name[..at].trim_end().strip_suffix('-')
    {
        let id = classify(&name[at..])?;
        return Some((prefix.trim().to_owned(), Some(id)));
    }

    plausible_roblox_name(name).then(|| (name.to_owned(), None))
}

/// Os 8 primeiros hexa do id de um objeto do Trello sao o segundo da criacao.
pub fn created_unix(card_id: &str) -> i64 {
    card_id
        .get(..8)
        .and_then(|hex| i64::from_str_radix(hex, 16).ok())
        .unwrap_or(0)
}

#[derive(Deserialize)]
pub struct RawList {
    pub id: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawCard {
    pub id: String,
    pub name: String,
    pub id_list: String,
    #[serde(default)]
    pub short_link: String,
}

fn list_ids(lists: &[RawList], wanted: &[String]) -> HashSet<String> {
    lists
        .iter()
        .filter(|l| {
            wanted
                .iter()
                .any(|w| w.trim().eq_ignore_ascii_case(l.name.trim()))
        })
        .map(|l| l.id.clone())
        .collect()
}

/// Monta o quadro. Err quando nenhuma lista de blacklist existe: nome de
/// lista errado no config nao pode aprovar todo mundo calado.
pub fn board_from(
    lists: &[RawList],
    cards: &[RawCard],
    blacklist: &[String],
    whitelist: &[String],
) -> Result<Board, String> {
    let black = list_ids(lists, blacklist);
    if black.is_empty() {
        return Err(format!(
            "nenhuma lista chamada {blacklist:?} no quadro do Trello"
        ));
    }
    let white = list_ids(lists, whitelist);

    let mut entries = Vec::new();
    let mut allowed = HashSet::new();
    for card in cards {
        let Some((name, id)) = parse_card_name(&card.name) else {
            continue;
        };
        if black.contains(&card.id_list) {
            entries.push(Entry {
                name,
                id,
                short_link: card.short_link.clone(),
                created_unix: created_unix(&card.id),
            });
        } else if white.contains(&card.id_list)
            && let Some(CardId::Roblox(roblox)) = id
        {
            allowed.insert(roblox);
        }
    }
    Ok(Board::build(entries, allowed))
}

struct Cached {
    at: Instant,
    board: Arc<Board>,
}

#[derive(Default)]
struct State {
    cached: Option<Cached>,
    failed_at: Option<Instant>,
}

pub struct Trello {
    http: reqwest::Client,
    board_id: String,
    auth: Option<(String, String)>,
    ttl: Duration,
    blacklist: Vec<String>,
    whitelist: Vec<String>,
    state: tokio::sync::Mutex<State>,
}

impl Trello {
    pub fn new(
        http: reqwest::Client,
        board_id: String,
        auth: Option<(String, String)>,
        ttl: Duration,
        blacklist: Vec<String>,
        whitelist: Vec<String>,
    ) -> Self {
        Self {
            http,
            board_id,
            auth,
            ttl,
            blacklist,
            whitelist,
            state: tokio::sync::Mutex::default(),
        }
    }

    /// O quadro do cache, ou baixado de novo. Err: sem quadro confiavel, e
    /// quem chama nao nega ninguem por isso.
    pub async fn board(&self) -> Result<Arc<Board>, String> {
        // O lock atravessa o download de proposito: dez alistamentos juntos
        // fazem uma consulta so.
        let mut state = self.state.lock().await;
        let fresh = |c: &Cached, max: Duration| c.at.elapsed() < max;
        if let Some(c) = &state.cached
            && fresh(c, self.ttl)
        {
            return Ok(c.board.clone());
        }
        let backing_off = state.failed_at.is_some_and(|t| t.elapsed() < RETRY_AFTER);
        let result = if backing_off {
            Err("ultima consulta ao Trello falhou ha pouco".to_owned())
        } else {
            self.fetch().await
        };
        match result {
            Ok(board) => {
                let board = Arc::new(board);
                state.cached = Some(Cached {
                    at: Instant::now(),
                    board: board.clone(),
                });
                state.failed_at = None;
                Ok(board)
            }
            Err(cause) => {
                if !backing_off {
                    state.failed_at = Some(Instant::now());
                    warn!("checagem de alt: Trello indisponivel: {cause}");
                }
                match &state.cached {
                    Some(c) if fresh(c, MAX_STALE) => Ok(c.board.clone()),
                    _ => Err(cause),
                }
            }
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, String> {
        let mut request = self
            .http
            .get(format!("{API}/boards/{}/{path}", self.board_id))
            .query(query);
        if let Some((key, token)) = &self.auth {
            request = request.query(&[("key", key.as_str()), ("token", token.as_str())]);
        }
        // without_url: a key e o token vao na URL e a mensagem vai para o log.
        request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.without_url().to_string())?
            .json()
            .await
            .map_err(|e| e.without_url().to_string())
    }

    async fn fetch(&self) -> Result<Board, String> {
        let lists: Vec<RawList> = self
            .get("lists", &[("fields", "name"), ("filter", "open")])
            .await?;
        let cards: Vec<RawCard> = self
            .get("cards/open", &[("fields", "name,idList,shortLink")])
            .await?;
        board_from(&lists, &cards, &self.blacklist, &self.whitelist)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(name: &str) -> Option<(String, Option<CardId>)> {
        parse_card_name(name)
    }

    #[test]
    fn formato_normal_e_variacoes() {
        assert_eq!(
            parsed("ndm4k-11079702337"),
            Some(("ndm4k".into(), Some(CardId::Roblox(11079702337))))
        );
        assert_eq!(
            parsed("LordAlanis - 4358005936"),
            Some(("LordAlanis".into(), Some(CardId::Roblox(4358005936))))
        );
        assert_eq!(
            parsed("battlefield- 3015958156"),
            Some(("battlefield".into(), Some(CardId::Roblox(3015958156))))
        );
        assert_eq!(
            parsed("Nylsk-https://www.roblox.com/users/30772259/profile"),
            Some(("Nylsk".into(), Some(CardId::Roblox(30772259))))
        );
    }

    #[test]
    fn sufixo_longo_e_discord() {
        assert_eq!(
            parsed("x_polish.nationalist_x-1194911558485147719"),
            Some((
                "x_polish.nationalist_x".into(),
                Some(CardId::Discord(1194911558485147719))
            ))
        );
        assert_eq!(
            parsed("fulano-1234567890123456"),
            Some(("fulano".into(), Some(CardId::Roblox(1234567890123456))))
        );
    }

    #[test]
    fn card_sem_id_vira_so_nome_ou_e_ignorado() {
        assert_eq!(parsed("Fulano_123"), Some(("Fulano_123".into(), None)));
        assert_eq!(parsed("Theyre bot"), None);
        assert_eq!(parsed("ab"), None);
        assert_eq!(parsed("fulano-0"), None);
        assert_eq!(parsed("fulano-123456789012345678901"), None);
        assert_eq!(parsed(""), None);
    }

    #[test]
    fn data_do_card_vem_do_id() {
        assert_eq!(created_unix("622c75721c62b6286bf8bce2"), 0x622c7572);
        assert_eq!(created_unix("xyz"), 0);
    }

    fn list(id: &str, name: &str) -> RawList {
        RawList {
            id: id.into(),
            name: name.into(),
        }
    }

    fn card(list: &str, name: &str) -> RawCard {
        RawCard {
            id: "622c75721c62b6286bf8bce2".into(),
            name: name.into(),
            id_list: list.into(),
            short_link: "abc".into(),
        }
    }

    #[test]
    fn so_as_listas_de_blacklist_entram() {
        let lists = [
            list("b1", "Blacklist"),
            list("b2", "blacklist"),
            list("w", "Whitelist"),
            list("g", "Group Blacklist"),
            list("s", "Staff Blacklist"),
        ];
        let cards = [
            card("b1", "fulano-100"),
            card("b2", "ciclano-200"),
            card("g", "grupo-300"),
            card("s", "staff-400"),
            card("w", "liberado-500"),
            card("b1", "lixo sem formato"),
        ];
        let names = ["Blacklist".to_owned()];
        let board = board_from(&lists, &cards, &names, &["Whitelist".to_owned()]).unwrap();
        assert!(board.by_roblox(100).is_some());
        assert!(board.by_roblox(200).is_some());
        assert!(board.by_roblox(300).is_none());
        assert!(board.by_roblox(400).is_none());
        assert!(board.by_roblox(500).is_none());
        assert!(board.whitelisted(500));
        assert_eq!(board.entries().len(), 2);
        assert_eq!(board.by_name("FULANO").count(), 1);
    }

    /// Rede de verdade: `cargo test quadro_real -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn quadro_real() {
        let trello = Trello::new(
            crate::http::client().unwrap(),
            std::env::var("CCORE_TRELLO_BOARD").unwrap_or_else(|_| "TRbeLpgE".into()),
            None,
            Duration::from_secs(60),
            vec!["Blacklist".into()],
            vec!["Whitelist".into()],
        );
        let board = trello.board().await.unwrap();
        let count = |f: fn(&Entry) -> bool| board.entries().iter().filter(|e| f(e)).count();
        let roblox = count(|e| matches!(e.id, Some(CardId::Roblox(_))));
        let discord = count(|e| matches!(e.id, Some(CardId::Discord(_))));
        let only_name = count(|e| e.id.is_none());
        println!(
            "cards: {} (roblox {roblox}, discord {discord}, so nome {only_name}), whitelist {}",
            board.entries().len(),
            board.whitelist.len()
        );
        assert!(roblox > 1000);
    }

    #[test]
    fn lista_inexistente_e_erro() {
        let lists = [list("x", "Info")];
        assert!(board_from(&lists, &[], &["Blacklist".to_owned()], &[]).is_err());
    }
}
