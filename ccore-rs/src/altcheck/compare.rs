//! SUSPEITA: a bateria de comparacoes entre quem se alistou e UMA conta da
//! blacklist. Nunca nega nada; so decide se a staff e chamada.
//!
//! Regra da maioria: so marca se MAIS DA METADE das comparacoes ligadas der
//! positivo. Comparacao desligada no config (sem a chave) nao entra na conta;
//! comparacao ligada que falhou (API fora) conta como negativa. Nenhuma
//! comparacao sozinha e prova: amigo de banido, nome parecido ou conta nova
//! sao coisas que acontecem com inocente o tempo todo.

use std::collections::HashSet;

use super::trello::Entry;

/// "Conta nova": criada ha menos disso.
pub const NEW_ACCOUNT_DAYS: i64 = 180;
const MIN_SHARED_ASSETS: usize = 4;
const MIN_ASSET_JACCARD: f64 = 0.6;
/// Distancia maxima (de 64 bits) entre dois dHash de avatar.
const MAX_AVATAR_DISTANCE: u32 = 6;
/// Nome para comparacao na descricao: curto demais casa com tudo.
const MIN_MENTION_LEN: usize = 4;
const MIN_CHECKS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Amizade,
    NomeRoblox,
    NomeDiscord,
    Descricao,
    ContaNova,
    Avatar,
    RedesSociais,
    Brave,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Amizade => "Amizade no Roblox",
            Self::NomeRoblox => "Nome no Roblox",
            Self::NomeDiscord => "Nome no Discord",
            Self::Descricao => "Descrição do perfil",
            Self::ContaNova => "Conta nova depois do ban",
            Self::Avatar => "Avatar",
            Self::RedesSociais => "Redes sociais do perfil",
            Self::Brave => "Busca pelo ID (Brave)",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub kind: Kind,
    pub positive: bool,
    pub detail: String,
}

/// Quem se alistou. None em qualquer campo: nao deu para ler.
#[derive(Clone, Debug, Default)]
pub struct Subject {
    /// Atual, de exibicao e antigos.
    pub roblox_names: Vec<String>,
    /// Username, nome global e apelido.
    pub discord_names: Vec<String>,
    pub description: Option<String>,
    pub roblox_created: Option<i64>,
    pub discord_created: i64,
    /// So o cruzamento com a blacklist; o resto da lista e descartado.
    pub friends_in_blacklist: Option<HashSet<u64>>,
    pub avatar_assets: Option<HashSet<u64>>,
    pub discord_avatar: Option<u64>,
    pub social: Option<Vec<String>>,
    pub brave_ids: Option<HashSet<u64>>,
}

/// A conta da blacklist comparada.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub card: Entry,
    /// Nome do card, atual, de exibicao e antigos (Roblox).
    pub names: Vec<String>,
    /// Do momento do ban, se houver.
    pub discord_names: Vec<String>,
    pub avatar_assets: Option<HashSet<u64>>,
    pub discord_avatar: Option<u64>,
    pub social: Option<Vec<String>>,
}

/// Quais comparacoes opcionais estao ligadas (dependem de chave).
#[derive(Clone, Copy, Debug, Default)]
pub struct Enabled {
    pub friends: bool,
    pub social: bool,
    pub brave: bool,
}

// ------------------------------------------------------------------
// Nomes
// ------------------------------------------------------------------

/// Minusculas, so letras e numeros (@ e $ viram a e s antes).
fn squash(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '@' => 'a',
            '$' => 's',
            c => c,
        })
        .flat_map(char::to_lowercase)
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn deleet(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '0' => 'o',
            '1' => 'i',
            '3' => 'e',
            '4' => 'a',
            '5' => 's',
            '7' => 't',
            c => c,
        })
        .collect()
}

/// Tira digitos, separadores e "alt"/"main" do fim. O "alt" so sai depois de
/// separador, digito ou maiuscula ("Fulano_alt", "FulanoAlt"), para
/// "Cobalt" continuar inteiro.
fn strip_suffixes(name: &str) -> String {
    let mut s = name.trim();
    loop {
        let trimmed =
            s.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '_' | '.' | '-' | ' '));
        let mut next = trimmed;
        for suffix in ["alts", "alt", "main"] {
            let Some(cut) = trimmed.len().checked_sub(suffix.len()) else {
                continue;
            };
            if cut == 0 || !trimmed.is_char_boundary(cut) {
                continue;
            }
            let (rest, tail) = trimmed.split_at(cut);
            if !tail.eq_ignore_ascii_case(suffix) {
                continue;
            }
            let boundary = rest.ends_with(['_', '.', '-', ' '])
                || rest.ends_with(|c: char| c.is_ascii_digit())
                || tail.starts_with(|c: char| c.is_ascii_uppercase());
            if boundary {
                next = rest;
                break;
            }
        }
        if next.len() == s.len() {
            return next.to_owned();
        }
        s = next;
    }
}

pub fn full(name: &str) -> String {
    deleet(&squash(name))
}

pub fn base(name: &str) -> String {
    deleet(&squash(&strip_suffixes(name)))
}

/// Igual depois de normalizar (3+ letras), ou mesma raiz depois de tirar
/// sufixo de alt (5+ letras, para "Lucas" nao casar com metade do jogo).
pub fn names_match(a: &str, b: &str) -> bool {
    let (fa, fb) = (full(a), full(b));
    if fa.len() >= 3 && fa == fb {
        return true;
    }
    let (ba, bb) = (base(a), base(b));
    ba.len() >= 5 && ba == bb
}

fn first_name_match<'a>(ours: &'a [String], theirs: &'a [String]) -> Option<(&'a str, &'a str)> {
    ours.iter().find_map(|a| {
        theirs
            .iter()
            .find(|b| names_match(a, b))
            .map(|b| (a.as_str(), b.as_str()))
    })
}

// ------------------------------------------------------------------
// Outros
// ------------------------------------------------------------------

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub fn normalize_url(url: &str) -> String {
    let lower = url.trim().to_lowercase();
    let no_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let no_www = no_scheme.strip_prefix("www.").unwrap_or(no_scheme);
    let no_query = no_www.split(['?', '#']).next().unwrap_or("");
    no_query.trim_end_matches('/').to_owned()
}

fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

fn days(secs: i64) -> i64 {
    secs / 86_400
}

// ------------------------------------------------------------------
// A bateria
// ------------------------------------------------------------------

fn unavailable(kind: Kind) -> Check {
    Check {
        kind,
        positive: false,
        detail: "não deu para conferir".to_owned(),
    }
}

fn check(kind: Kind, positive: bool, detail: impl Into<String>) -> Check {
    Check {
        kind,
        positive,
        detail: detail.into(),
    }
}

pub fn evaluate(s: &Subject, c: &Candidate, enabled: Enabled, now: i64) -> Vec<Check> {
    let mut out = Vec::new();
    let card_id = c.card.roblox_id();

    if enabled.friends {
        out.push(match (&s.friends_in_blacklist, card_id) {
            (None, _) => unavailable(Kind::Amizade),
            (Some(friends), Some(id)) if friends.contains(&id) => {
                check(Kind::Amizade, true, "a conta banida está entre os amigos")
            }
            (Some(_), _) => check(Kind::Amizade, false, "não são amigos"),
        });
    }

    out.push(match first_name_match(&s.roblox_names, &c.names) {
        Some((a, b)) => check(Kind::NomeRoblox, true, format!("`{a}` ≈ `{b}`")),
        None => check(Kind::NomeRoblox, false, "sem nome parecido"),
    });

    let theirs: Vec<String> = c.names.iter().chain(&c.discord_names).cloned().collect();
    out.push(match first_name_match(&s.discord_names, &theirs) {
        Some((a, b)) => check(Kind::NomeDiscord, true, format!("`{a}` ≈ `{b}`")),
        None => check(Kind::NomeDiscord, false, "sem nome parecido"),
    });

    out.push(match &s.description {
        None => unavailable(Kind::Descricao),
        Some(text) => {
            let found = words(text);
            let by_name = c
                .names
                .iter()
                .filter(|n| n.len() >= MIN_MENTION_LEN)
                .find(|n| found.contains(&n.to_lowercase()));
            let by_id = card_id.filter(|id| found.contains(&id.to_string()));
            match (by_name, by_id) {
                (Some(name), _) => check(Kind::Descricao, true, format!("cita `{name}`")),
                (None, Some(id)) => check(Kind::Descricao, true, format!("cita o ID `{id}`")),
                (None, None) => check(Kind::Descricao, false, "não cita a conta"),
            }
        }
    });

    let banned = c.card.created_unix;
    let new_after_ban =
        |created: i64| banned > 0 && created > banned && days(now - created) < NEW_ACCOUNT_DAYS;
    let roblox_new = s.roblox_created.is_some_and(new_after_ban);
    let discord_new = new_after_ban(s.discord_created);
    out.push(match (roblox_new, discord_new) {
        (true, _) => check(
            Kind::ContaNova,
            true,
            format!(
                "Roblox criado {} dias depois do ban",
                days(s.roblox_created.unwrap_or(banned) - banned)
            ),
        ),
        (false, true) => check(
            Kind::ContaNova,
            true,
            format!(
                "Discord criado {} dias depois do ban",
                days(s.discord_created - banned)
            ),
        ),
        _ => check(Kind::ContaNova, false, "nenhuma conta nova depois do ban"),
    });

    let shared_assets = match (&s.avatar_assets, &c.avatar_assets) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => {
            let shared = a.intersection(b).count();
            let union = a.union(b).count();
            #[allow(clippy::cast_precision_loss)]
            let jaccard = shared as f64 / union as f64;
            Some((
                shared,
                shared >= MIN_SHARED_ASSETS && jaccard >= MIN_ASSET_JACCARD,
            ))
        }
        _ => None,
    };
    let same_discord_avatar = match (s.discord_avatar, c.discord_avatar) {
        (Some(a), Some(b)) => Some(hamming(a, b) <= MAX_AVATAR_DISTANCE),
        _ => None,
    };
    out.push(match (shared_assets, same_discord_avatar) {
        (_, Some(true)) => check(
            Kind::Avatar,
            true,
            "avatar do Discord igual ao do momento do ban",
        ),
        (Some((n, true)), _) => check(
            Kind::Avatar,
            true,
            format!("{n} itens do avatar Roblox em comum"),
        ),
        (None, None) => unavailable(Kind::Avatar),
        _ => check(Kind::Avatar, false, "avatares diferentes"),
    });

    if enabled.social {
        out.push(match (&s.social, &c.social) {
            (Some(a), Some(b)) => {
                let theirs: HashSet<String> = b.iter().map(|u| normalize_url(u)).collect();
                match a
                    .iter()
                    .map(|u| normalize_url(u))
                    .find(|u| !u.is_empty() && theirs.contains(u))
                {
                    Some(url) => check(Kind::RedesSociais, true, format!("mesmo link: {url}")),
                    None => check(Kind::RedesSociais, false, "nenhum link em comum"),
                }
            }
            _ => unavailable(Kind::RedesSociais),
        });
    }

    if enabled.brave {
        out.push(match (&s.brave_ids, card_id) {
            (None, _) => unavailable(Kind::Brave),
            (Some(ids), Some(id)) if ids.contains(&id) => {
                check(Kind::Brave, true, "uma página cita os dois IDs")
            }
            (Some(_), _) => check(Kind::Brave, false, "nenhuma página cita os dois"),
        });
    }

    out
}

pub fn positives(checks: &[Check]) -> usize {
    checks.iter().filter(|c| c.positive).count()
}

/// Mais da metade das comparacoes ligadas, com um minimo de comparacoes.
pub fn flagged(checks: &[Check]) -> bool {
    checks.len() >= MIN_CHECKS && positives(checks) * 2 > checks.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::altcheck::trello::CardId;

    const DAY: i64 = 86_400;
    const NOW: i64 = 1_800_000_000;
    const BAN: i64 = NOW - 60 * DAY;

    fn candidate() -> Candidate {
        Candidate {
            card: Entry {
                name: "Fulano".into(),
                id: Some(CardId::Roblox(100)),
                short_link: "x".into(),
                created_unix: BAN,
            },
            names: vec!["Fulano".into()],
            discord_names: vec![],
            avatar_assets: None,
            discord_avatar: None,
            social: None,
        }
    }

    fn clean() -> Subject {
        Subject {
            roblox_names: vec!["Inocente".into()],
            discord_names: vec!["inocente".into()],
            description: Some("oi, jogo de tudo".into()),
            roblox_created: Some(NOW - 900 * DAY),
            discord_created: NOW - 900 * DAY,
            friends_in_blacklist: Some(HashSet::new()),
            avatar_assets: Some(HashSet::from([1, 2, 3])),
            discord_avatar: None,
            social: Some(vec![]),
            brave_ids: Some(HashSet::new()),
        }
    }

    const ALL: Enabled = Enabled {
        friends: true,
        social: true,
        brave: true,
    };

    #[test]
    fn nomes() {
        assert!(names_match("Fulano_alt2", "fulano"));
        assert!(names_match("FulanoAlt", "Fulano"));
        assert!(names_match("f0ul4n0", "foulano"));
        assert!(names_match("Fulano.Main", "FULANO"));
        assert!(!names_match("Cobalt", "Cob"));
        assert!(!names_match("ab", "ab"), "curto demais");
        assert!(names_match("abc", "ABC"));
        assert!(!names_match("Fulano", "Ciclano"));
        assert_eq!(base("Cobalt"), "cobalt");
    }

    #[test]
    fn links_normalizados() {
        assert_eq!(
            normalize_url("https://www.YouTube.com/@Fulano/?x=1"),
            "youtube.com/@fulano"
        );
        assert_eq!(
            normalize_url("http://twitch.tv/fulano#a"),
            "twitch.tv/fulano"
        );
    }

    #[test]
    fn conta_limpa_nao_marca() {
        let checks = evaluate(&clean(), &candidate(), ALL, NOW);
        assert_eq!(checks.len(), 8);
        assert_eq!(positives(&checks), 0);
        assert!(!flagged(&checks));
    }

    /// Amigo da conta banida, e mais nada: acontece com inocente.
    #[test]
    fn so_amizade_nao_marca() {
        let mut s = clean();
        s.friends_in_blacklist = Some(HashSet::from([100]));
        let checks = evaluate(&s, &candidate(), ALL, NOW);
        assert_eq!(positives(&checks), 1);
        assert!(!flagged(&checks));
    }

    /// Mesmo "grupo" de sinais fracos: nome parecido + conta nova = 2 de 8.
    #[test]
    fn nome_parecido_e_conta_nova_nao_marcam() {
        let mut s = clean();
        s.roblox_names = vec!["Fulano2".into()];
        s.roblox_created = Some(BAN + DAY);
        let checks = evaluate(&s, &candidate(), ALL, NOW);
        assert_eq!(positives(&checks), 2);
        assert!(!flagged(&checks));
    }

    #[test]
    fn maioria_marca() {
        let mut s = clean();
        s.friends_in_blacklist = Some(HashSet::from([100]));
        s.roblox_names = vec!["Fulano_alt".into()];
        s.discord_names = vec!["fulano".into()];
        s.description = Some("conta nova, a antiga era Fulano".into());
        s.roblox_created = Some(BAN + DAY);
        let checks = evaluate(&s, &candidate(), ALL, NOW);
        assert_eq!(positives(&checks), 5);
        assert!(flagged(&checks), "5 de 8");
    }

    #[test]
    fn metade_exata_nao_marca() {
        let mut s = clean();
        s.friends_in_blacklist = Some(HashSet::from([100]));
        s.roblox_names = vec!["Fulano_alt".into()];
        s.discord_names = vec!["fulano".into()];
        s.description = Some("a antiga era Fulano".into());
        let checks = evaluate(&s, &candidate(), ALL, NOW);
        assert_eq!(positives(&checks), 4);
        assert!(!flagged(&checks), "4 de 8 e metade, nao maioria");
    }

    /// API fora conta como negativa; comparacao sem chave nem entra.
    #[test]
    fn falha_conta_negativa_e_desligada_nao_entra() {
        let mut s = clean();
        s.friends_in_blacklist = None;
        s.description = None;
        let checks = evaluate(&s, &candidate(), ALL, NOW);
        assert_eq!(checks.len(), 8);
        assert!(
            checks
                .iter()
                .any(|c| c.kind == Kind::Amizade && !c.positive)
        );

        let only_free = evaluate(&clean(), &candidate(), Enabled::default(), NOW);
        assert_eq!(only_free.len(), 5);
        assert!(!only_free.iter().any(|c| c.kind == Kind::Amizade));
    }

    #[test]
    fn descricao_por_nome_ou_id_inteiro() {
        let mut s = clean();
        s.description = Some("main: 100".into());
        let c = evaluate(&s, &candidate(), Enabled::default(), NOW);
        assert!(c.iter().any(|c| c.kind == Kind::Descricao && c.positive));

        s.description = Some("FulanoDaSilva e 1000".into());
        let c = evaluate(&s, &candidate(), Enabled::default(), NOW);
        assert!(c.iter().any(|c| c.kind == Kind::Descricao && !c.positive));
    }

    #[test]
    fn conta_velha_ou_criada_antes_do_ban_nao_e_nova() {
        let mut s = clean();
        s.roblox_created = Some(BAN - DAY);
        s.discord_created = BAN - DAY;
        let c = evaluate(&s, &candidate(), Enabled::default(), NOW);
        assert!(c.iter().any(|c| c.kind == Kind::ContaNova && !c.positive));
    }

    #[test]
    fn avatar_por_itens_ou_imagem() {
        let mut s = clean();
        let mut c = candidate();
        s.avatar_assets = Some(HashSet::from([1, 2, 3, 4, 5]));
        c.avatar_assets = Some(HashSet::from([1, 2, 3, 4, 6, 7]));
        let checks = evaluate(&s, &c, Enabled::default(), NOW);
        assert!(
            checks.iter().any(|c| c.kind == Kind::Avatar && !c.positive),
            "4/7 < 0.6"
        );

        c.avatar_assets = Some(HashSet::from([1, 2, 3, 4, 5]));
        let checks = evaluate(&s, &c, Enabled::default(), NOW);
        assert!(checks.iter().any(|c| c.kind == Kind::Avatar && c.positive));

        s.avatar_assets = None;
        c.avatar_assets = None;
        s.discord_avatar = Some(0b1011);
        c.discord_avatar = Some(0b1001);
        let checks = evaluate(&s, &c, Enabled::default(), NOW);
        assert!(checks.iter().any(|c| c.kind == Kind::Avatar && c.positive));
    }

    #[test]
    fn poucas_comparacoes_nunca_marcam() {
        let checks = vec![
            check(Kind::Avatar, true, ""),
            check(Kind::NomeRoblox, true, ""),
        ];
        assert!(!flagged(&checks));
    }
}
