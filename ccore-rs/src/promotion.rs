//! Promocoes lidas do canal de promocoes. Uma mensagem tem secoes assim:
//!
//! ```text
//! Corporal:
//! @fulano @ciclano
//! Serjeant: @beltrano
//! ```
//!
//! O titulo da secao e o nome de um cargo de patente; as linhas logo abaixo
//! (ou o resto da linha do titulo) tem SO mencoes. Mencao no meio de texto
//! nao vale e fecha a secao. O parse e exato, sem IA: um cargo dado por
//! engano e pior que um que ficou para a staff dar na mao.
//!
//! Quem ja tem a patente, ou uma acima, e ignorado. Quem tem uma abaixo
//! ganha a nova e perde as patentes de baixo.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tracing::{error, warn};

// ------------------------------------------------------------------
// Parse
// ------------------------------------------------------------------

/// Minusculas, hifen vira espaco, espacos colapsados, "sergeant" = "serjeant".
pub fn normalize_rank(name: &str) -> String {
    let lower = name.to_lowercase().replace(['-', '_'], " ");
    let joined = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.replace("sergeant", "serjeant")
}

/// Tira emoji customizado (`<:nome:id>`, `<a:nome:id>`), que tem ':' dentro.
fn strip_custom_emoji(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let is_emoji = tail.starts_with("<:") || tail.starts_with("<a:");
        match (is_emoji, tail.find('>')) {
            (true, Some(end)) => rest = &tail[end + 1..],
            _ => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Os ids de `<@id>`/`<@!id>` e o texto que sobra sem eles.
fn split_mentions(text: &str) -> (Vec<u64>, String) {
    let mut ids = Vec::new();
    let mut rest = String::new();
    let mut s = text;
    while let Some(start) = s.find("<@") {
        rest.push_str(&s[..start]);
        let tail = &s[start + 2..];
        let digits_from = usize::from(tail.starts_with('!'));
        let body = &tail[digits_from..];
        let end = body.find('>');
        let parsed = end
            .filter(|&e| e > 0 && body[..e].chars().all(|c| c.is_ascii_digit()))
            .and_then(|e| body[..e].parse::<u64>().ok().map(|id| (id, e)));
        match parsed {
            Some((id, e)) => {
                ids.push(id);
                s = &body[e + 1..];
            }
            None => {
                rest.push_str("<@");
                s = tail;
            }
        }
    }
    rest.push_str(s);
    (ids, rest)
}

/// A linha so tem mencoes (e separadores)?
fn only_mentions(text: &str) -> Option<Vec<u64>> {
    let (ids, rest) = split_mentions(text);
    let leftover_ok = rest
        .split(|c: char| c.is_whitespace() || ",;.|&/•-+*_~>".contains(c))
        .filter(|w| !w.is_empty())
        .all(|w| matches!(w.to_lowercase().as_str(), "e" | "and"));
    (!ids.is_empty() && leftover_ok).then_some(ids)
}

/// Texto de enfeite em volta do titulo: markdown, marcador de lista, emoji.
fn header_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '-' || *c == '\'')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn match_rank(header: &str, ranks: &HashMap<String, u64>) -> Option<u64> {
    let key = normalize_rank(&header_text(header));
    if key.is_empty() {
        return None;
    }
    ranks.get(&key).copied().or_else(|| {
        // Plural: "Corporals:".
        key.strip_suffix('s').and_then(|k| ranks.get(k).copied())
    })
}

enum Line {
    Header { rank: u64, users: Vec<u64> },
    Mentions(Vec<u64>),
    Blank,
    Text,
}

fn classify(raw: &str, ranks: &HashMap<String, u64>) -> Line {
    let line = strip_custom_emoji(raw);
    if line.trim().is_empty() {
        return Line::Blank;
    }
    if let Some((head, tail)) = line.split_once(':')
        && let Some(rank) = match_rank(head, ranks)
    {
        // "**Corporal:**": o fecho do negrito fica depois dos dois-pontos.
        if tail
            .trim_matches(|c: char| c.is_whitespace() || "*_~`|".contains(c))
            .is_empty()
        {
            return Line::Header {
                rank,
                users: Vec::new(),
            };
        }
        if let Some(users) = only_mentions(tail) {
            return Line::Header { rank, users };
        }
        return Line::Text;
    }
    match only_mentions(&line) {
        Some(users) => Line::Mentions(users),
        None => Line::Text,
    }
}

/// (patente, usuario) na ordem em que aparecem. `ranks`: (cargo, nome).
pub fn parse(content: &str, ranks: &[(u64, String)]) -> Vec<(u64, u64)> {
    let by_name: HashMap<String, u64> = ranks
        .iter()
        .map(|(id, name)| (normalize_rank(name), *id))
        .collect();
    let mut found = Vec::new();
    let mut current: Option<u64> = None;
    for raw in content.lines() {
        match classify(raw, &by_name) {
            Line::Header { rank, users } => {
                current = Some(rank);
                found.extend(users.into_iter().map(|u| (rank, u)));
            }
            Line::Mentions(users) => {
                if let Some(rank) = current {
                    found.extend(users.into_iter().map(|u| (rank, u)));
                }
            }
            Line::Blank => {}
            Line::Text => current = None,
        }
    }
    found
}

// ------------------------------------------------------------------
// Decisao
// ------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Ja tem essa patente.
    Same,
    /// Tem uma patente acima (ou de oficial).
    Above(u64),
    /// Ganha `rank` e perde `remove` (as patentes de baixo que tinha).
    Promote { from: Option<u64>, remove: Vec<u64> },
}

/// A escada de patentes.
pub struct Ladder<'a> {
    /// Da mais baixa para a mais alta; so estas o bot aplica.
    pub ranks: &'a [u64],
    /// (cargo, patente): cargo manual que vale o mesmo que a patente
    /// (Kingsman, Fusilier... = Private). Nunca aplicado; sai na promocao.
    pub equivalents: &'a [(u64, u64)],
    /// Acima de todas (oficiais): quem tem e ignorado.
    pub senior: &'a [u64],
}

impl Ladder<'_> {
    fn level(&self, role: u64) -> Option<usize> {
        let rank = self
            .equivalents
            .iter()
            .find(|&&(alias, _)| alias == role)
            .map_or(role, |&(_, rank)| rank);
        self.ranks.iter().position(|&r| r == rank)
    }
}

pub fn decide(roles: &[u64], rank: u64, ladder: &Ladder) -> Decision {
    if let Some(&s) = roles.iter().find(|r| ladder.senior.contains(r)) {
        return Decision::Above(s);
    }
    let target = ladder.level(rank).unwrap_or(0);
    let held: Vec<(usize, u64)> = roles
        .iter()
        .filter_map(|&r| ladder.level(r).map(|i| (i, r)))
        .collect();
    if held.iter().any(|&(i, _)| i == target) && held.iter().all(|&(i, _)| i <= target) {
        return Decision::Same;
    }
    if let Some(&(_, above)) = held.iter().filter(|&&(i, _)| i > target).max() {
        return Decision::Above(above);
    }
    Decision::Promote {
        from: held.iter().max().map(|&(_, r)| r),
        remove: held.into_iter().map(|(_, r)| r).collect(),
    }
}

/// Varias secoes com a mesma pessoa: vale a patente mais alta.
pub fn highest_per_user(found: &[(u64, u64)], ladder: &[u64]) -> Vec<(u64, u64)> {
    let pos = |rank: u64| ladder.iter().position(|&r| r == rank).unwrap_or(0);
    let mut best: Vec<(u64, u64)> = Vec::new();
    for &(rank, user) in found {
        match best.iter_mut().find(|(_, u)| *u == user) {
            Some(entry) if pos(rank) > pos(entry.0) => entry.0 = rank,
            Some(_) => {}
            None => best.push((rank, user)),
        }
    }
    best
}

// ------------------------------------------------------------------
// Ultima mensagem lida
// ------------------------------------------------------------------

const PATH: &str = "data/promotions.json";

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Checkpoint {
    /// canal -> ultima mensagem processada.
    last_read: HashMap<u64, u64>,
}

fn read() -> Checkpoint {
    match std::fs::read_to_string(PATH) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            error!("{PATH} invalido ({e}); lendo como se fosse a primeira vez");
            Checkpoint::default()
        }),
        Err(_) => Checkpoint::default(),
    }
}

pub fn last_read(channel: u64) -> Option<u64> {
    read().last_read.get(&channel).copied()
}

pub fn set_last_read(channel: u64, message: u64) {
    let mut cp = read();
    cp.last_read.insert(channel, message);
    let result = serde_json::to_string_pretty(&cp)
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

#[cfg(test)]
mod tests {
    use super::*;

    const RECRUIT: u64 = 1;
    const PRIVATE: u64 = 2;
    const LCPL: u64 = 3;
    const CPL: u64 = 4;
    const SJT: u64 = 5;
    const ENSIGN: u64 = 9;
    const LADDER: &[u64] = &[RECRUIT, PRIVATE, LCPL, CPL, SJT];
    const SENIOR: &[u64] = &[ENSIGN];
    const KINGSMAN: u64 = 20;
    const EQUIV: &[(u64, u64)] = &[(KINGSMAN, PRIVATE)];
    const L: Ladder = Ladder {
        ranks: LADDER,
        equivalents: EQUIV,
        senior: SENIOR,
    };

    fn ranks() -> Vec<(u64, String)> {
        vec![
            (RECRUIT, "Recruit".into()),
            (PRIVATE, "Private".into()),
            (LCPL, "Lance Corporal".into()),
            (CPL, "Corporal".into()),
            (SJT, "Serjeant".into()),
        ]
    }

    #[test]
    fn formato_basico() {
        let msg = "Corporal:\n<@10>\n<@11> <@!12>\n\nSerjeant: <@13>";
        assert_eq!(
            parse(msg, &ranks()),
            vec![(CPL, 10), (CPL, 11), (CPL, 12), (SJT, 13)]
        );
    }

    #[test]
    fn enfeites_no_titulo() {
        let msg =
            "**Lance Corporal:**\n- <@10>, <@11> e <@12>\n> ## <:estrela:123> Sergeant:\n<@13>";
        assert_eq!(
            parse(msg, &ranks()),
            vec![(LCPL, 10), (LCPL, 11), (LCPL, 12), (SJT, 13)]
        );
        assert_eq!(parse("Corporals:\n<@10>", &ranks()), vec![(CPL, 10)]);
        assert_eq!(parse("LANCE-CORPORAL:\n<@10>", &ranks()), vec![(LCPL, 10)]);
    }

    #[test]
    fn mencao_no_meio_do_texto_nao_vale() {
        assert!(parse("Parabens <@10> pela promocao a Corporal!", &ranks()).is_empty());
        assert!(parse("Corporal: <@10> por bom servico", &ranks()).is_empty());
        assert!(parse("<@10> agora e Corporal:", &ranks()).is_empty());
        // Texto fecha a secao: a mencao de baixo nao e do Corporal.
        let msg = "Corporal:\n<@10>\nObrigado a todos, em especial:\n<@11>";
        assert_eq!(parse(msg, &ranks()), vec![(CPL, 10)]);
    }

    #[test]
    fn titulo_que_nao_e_patente_nao_abre_secao() {
        assert!(parse("Channel Admin:\n<@10>", &ranks()).is_empty());
        assert!(parse("Promovidos:\n<@10>", &ranks()).is_empty());
        assert!(parse("Corporal (interino):\n<@10>", &ranks()).is_empty());
    }

    #[test]
    fn mencao_de_cargo_nao_e_pessoa() {
        assert!(parse("Corporal:\n<@&10>", &ranks()).is_empty());
    }

    #[test]
    fn decisoes() {
        assert_eq!(decide(&[CPL], CPL, &L), Decision::Same);
        assert_eq!(decide(&[SJT], CPL, &L), Decision::Above(SJT));
        assert_eq!(decide(&[ENSIGN], CPL, &L), Decision::Above(ENSIGN));
        assert_eq!(
            decide(&[PRIVATE, 77], CPL, &L),
            Decision::Promote {
                from: Some(PRIVATE),
                remove: vec![PRIVATE]
            }
        );
        assert_eq!(
            decide(&[77], CPL, &L),
            Decision::Promote {
                from: None,
                remove: vec![]
            }
        );
        // Duas patentes de baixo (sobra de antes): as duas saem.
        assert_eq!(
            decide(&[RECRUIT, LCPL], CPL, &L),
            Decision::Promote {
                from: Some(LCPL),
                remove: vec![RECRUIT, LCPL]
            }
        );
        // Ja tem a patente (mesmo com uma de baixo esquecida): nao mexe.
        assert_eq!(decide(&[PRIVATE, CPL], CPL, &L), Decision::Same);
    }

    #[test]
    fn equivalente_de_private() {
        // Kingsman listado como Private: ja tem, e o Kingsman fica.
        assert_eq!(decide(&[KINGSMAN], PRIVATE, &L), Decision::Same);
        // Listado como Recruit: tem patente acima.
        assert_eq!(decide(&[KINGSMAN], RECRUIT, &L), Decision::Above(KINGSMAN));
        // Promovido a Corporal: o Kingsman sai junto.
        assert_eq!(
            decide(&[KINGSMAN, 77], CPL, &L),
            Decision::Promote {
                from: Some(KINGSMAN),
                remove: vec![KINGSMAN]
            }
        );
        // Titulo "Kingsman:" nao abre secao: ele nao esta entre as patentes.
        assert!(parse("Kingsman:\n<@10>", &ranks()).is_empty());
    }

    #[test]
    fn mesma_pessoa_em_duas_secoes_fica_com_a_maior() {
        let found = vec![(CPL, 10), (SJT, 10), (LCPL, 10), (CPL, 11)];
        assert_eq!(highest_per_user(&found, LADDER), vec![(SJT, 10), (CPL, 11)]);
    }

    #[test]
    fn normaliza_nomes() {
        assert_eq!(normalize_rank("Lance-Serjeant"), "lance serjeant");
        assert_eq!(normalize_rank("  Lance   Sergeant "), "lance serjeant");
    }
}
