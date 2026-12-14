//! PROVA de que quem se alista e dono de uma conta da blacklist.
//!
//! So tres regras, todas deterministicas:
//! 1. O id do Discord de quem se alista esta num card.
//! 2. Uma conta Roblox PROVADA (Sollarety ou Bloxlink) esta num card, pelo id.
//! 3. Um nome antigo dessa conta provada, lido pelo historico publico do
//!    proprio id, e o nome de um card que nao tem id.
//!
//! Nada mais nega. Amizade, grupo, servidor em comum, nome ou avatar
//! parecido, data de criacao: nada disso entra aqui. Nome antigo que bate
//! com um card de OUTRO id tambem nao e prova (o nome pode ter trocado de
//! dono); isso so vira suspeita, revisada por uma pessoa.

use super::{
    links::{Proven, Source},
    trello::{Board, Entry},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    DiscordId,
    RobloxId(Source),
    OldName(Source),
}

impl Rule {
    /// Para a mensagem da staff.
    pub fn label(self) -> String {
        match self {
            Self::DiscordId => "ID do Discord na blacklist".to_owned(),
            Self::RobloxId(s) => format!("Conta Roblox vinculada ({}) na blacklist", s.label()),
            Self::OldName(s) => format!(
                "Nome antigo da conta Roblox vinculada ({}) na blacklist",
                s.label()
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Evidence {
    pub rule: Rule,
    pub card: Entry,
    /// O valor que bateu (id ou nome), para a staff conferir.
    pub matched: String,
}

/// Uma conta provada e os nomes antigos dela. Historico que nao carregou e
/// lista vazia: so desliga a regra 3 para essa conta.
#[derive(Clone, Debug)]
pub struct Account {
    pub proven: Proven,
    pub old_names: Vec<String>,
}

pub fn ownership_evidence(
    board: &Board,
    discord_id: u64,
    accounts: &[Account],
) -> Option<Evidence> {
    if let Some(card) = board.by_discord(discord_id) {
        return Some(Evidence {
            rule: Rule::DiscordId,
            card: card.clone(),
            matched: discord_id.to_string(),
        });
    }
    for account in accounts {
        if let Some(card) = board.by_roblox(account.proven.roblox_id) {
            return Some(Evidence {
                rule: Rule::RobloxId(account.proven.source),
                card: card.clone(),
                matched: account.proven.roblox_id.to_string(),
            });
        }
    }
    for account in accounts {
        for name in &account.old_names {
            if let Some(card) = board.by_name(name).find(|c| c.id.is_none()) {
                return Some(Evidence {
                    rule: Rule::OldName(account.proven.source),
                    card: card.clone(),
                    matched: name.clone(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::altcheck::trello::CardId;

    fn entry(name: &str, id: Option<CardId>) -> Entry {
        Entry {
            name: name.into(),
            id,
            short_link: "x".into(),
            created_unix: 0,
        }
    }

    fn board() -> Board {
        Board::build(
            vec![
                entry("banido", Some(CardId::Roblox(100))),
                entry(
                    "discordbanido",
                    Some(CardId::Discord(900_000_000_000_000_001)),
                ),
                entry("SoNomeAntigo", None),
                entry("nomecomid", Some(CardId::Roblox(300))),
            ],
            HashSet::new(),
        )
    }

    fn account(roblox_id: u64, source: Source, old: &[&str]) -> Account {
        Account {
            proven: Proven { roblox_id, source },
            old_names: old.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn discord_id_na_lista_e_prova() {
        let e = ownership_evidence(&board(), 900_000_000_000_000_001, &[]).unwrap();
        assert_eq!(e.rule, Rule::DiscordId);
    }

    #[test]
    fn roblox_provado_na_lista_e_prova() {
        let e = ownership_evidence(&board(), 1, &[account(100, Source::Bloxlink, &[])]).unwrap();
        assert_eq!(e.rule, Rule::RobloxId(Source::Bloxlink));
        assert_eq!(e.card.name, "banido");
    }

    #[test]
    fn nome_antigo_em_card_sem_id_e_prova() {
        let accounts = [account(555, Source::Sollarety, &["sonomeantigo"])];
        let e = ownership_evidence(&board(), 1, &accounts).unwrap();
        assert_eq!(e.rule, Rule::OldName(Source::Sollarety));
    }

    #[test]
    fn nome_antigo_em_card_de_outro_id_nao_e_prova() {
        let accounts = [account(555, Source::Sollarety, &["nomecomid"])];
        assert_eq!(ownership_evidence(&board(), 1, &accounts), None);
    }

    #[test]
    fn conta_limpa_passa() {
        let accounts = [account(555, Source::Sollarety, &["outro_nome"])];
        assert_eq!(ownership_evidence(&board(), 1, &accounts), None);
    }

    /// Amigo de banido, mesmo grupo, nome parecido: nada disso chega nesta
    /// funcao, e um nome parecido no historico tambem nao nega.
    #[test]
    fn nome_parecido_nao_e_prova() {
        let accounts = [account(
            555,
            Source::Bloxlink,
            &["banido2", "banido_alt", "Banido "],
        )];
        assert_eq!(ownership_evidence(&board(), 1, &accounts), None);
    }

    /// O id digitado no formulario nunca vira `Account`: sem vinculo, sem prova.
    #[test]
    fn sem_conta_provada_so_o_discord_conta() {
        assert_eq!(ownership_evidence(&board(), 1, &[]), None);
    }

    #[test]
    fn quadro_vazio_aprova() {
        let empty = Board::build(vec![], HashSet::new());
        assert_eq!(
            ownership_evidence(&empty, 1, &[account(100, Source::Sollarety, &["banido"])]),
            None
        );
    }
}
