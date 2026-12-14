//! Checagem de alt do /alistar-se contra a blacklist do quadro do Trello.
//!
//! - `secrets`: chaves de API, do ambiente ou do envFile
//! - `trello`: o quadro, so leitura e com cache
//! - `links`: Roblox ID provado pelo Sollarety ou pelo Bloxlink
//! - `evidence`: a PROVA que nega o alistamento (pura)
//! - `compare`: a bateria de SUSPEITA, pela maioria (pura)
//! - `sources`: dados publicos consultados, so por API oficial
//! - `review`: registro de 4 h e as mensagens da staff
//! - `snapshot`: nome e avatar do momento do ban de quem esta na lista
//! - `suspicion`: a checagem em segundo plano depois do alistamento
//!
//! Falha de qualquer consulta (Trello, Roblox, Sollarety, Bloxlink) nunca
//! nega: falso positivo e pior que falso negativo.

pub mod compare;
pub mod evidence;
pub mod links;
pub mod review;
pub mod secrets;
pub mod snapshot;
pub mod sources;
pub mod suspicion;
pub mod trello;

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use poise::serenity_prelude as serenity;
use tracing::{info, warn};

use crate::{
    config::{AltCheckConfig, Config},
    embeds,
};
use evidence::{Account, Evidence, ownership_evidence};
use secrets::Secrets;
use trello::Trello;

/// A prova roda dentro do alistamento: passou disso, libera.
const GATE_LIMIT: Duration = Duration::from_secs(15);

pub struct AltCheck {
    pub cfg: AltCheckConfig,
    pub config: Arc<Config>,
    pub secrets: Secrets,
    pub http: reqwest::Client,
    pub trello: Trello,
}

static INSTANCE: OnceLock<Arc<AltCheck>> = OnceLock::new();

pub fn get() -> Option<&'static Arc<AltCheck>> {
    INSTANCE.get()
}

/// Liga a checagem se a secao `altCheck` existir, estiver ligada e o quadro
/// estiver definido. Senao o alistamento segue como antes.
pub fn init(config: Arc<Config>, http: reqwest::Client) -> Option<&'static Arc<AltCheck>> {
    let cfg = config.alt_check.clone().filter(|c| c.enabled)?;
    let secrets = Secrets::load(&cfg.env_file);
    let Some(board_id) = secrets.trello_board.clone() else {
        warn!("checagem de alt: CCORE_TRELLO_BOARD ausente ou invalido; desligada");
        return None;
    };
    info!("checagem de alt ligada: {secrets:?}");
    let trello = Trello::new(
        http.clone(),
        board_id,
        secrets.trello_auth.clone(),
        secrets.trello_ttl,
        cfg.blacklist_lists.clone(),
        cfg.whitelist_lists.clone(),
    );
    let alt = Arc::new(AltCheck {
        cfg,
        config,
        secrets,
        http,
        trello,
    });
    INSTANCE.set(alt).ok()?;
    INSTANCE.get()
}

impl AltCheck {
    pub fn retention_secs(&self) -> i64 {
        i64::try_from(self.cfg.retention_hours.clamp(1, 24 * 30) * 3600).unwrap_or(4 * 3600)
    }

    pub fn denied_text(&self) -> String {
        format!(
            "Não foi possível concluir o seu alistamento no 12°. Se achar que é engano, \
             fale com a staff {}.",
            review::enlist_channel_text(self)
        )
    }

    /// Embed para a pessoa: neutro, sem card nem regra.
    pub fn denied_embed(&self) -> serenity::CreateEmbed {
        embeds::error("Alistamento negado", self.denied_text())
    }

    /// Procura PROVA. None: sem prova ou sem como conferir.
    async fn find_evidence(&self, guild_id: u64, discord_id: u64) -> Option<Evidence> {
        let board = match self.trello.board().await {
            Ok(board) => board,
            Err(cause) => {
                warn!("checagem de alt: sem quadro, alistamento liberado: {cause}");
                return None;
            }
        };
        // O id do Discord nao depende de rede nenhuma: vem primeiro.
        if let Some(found) = ownership_evidence(&board, discord_id, &[]) {
            return Some(found);
        }

        let (proven, failed) = links::proven(
            &self.http,
            &self.cfg.sollarety_socket,
            self.secrets.bloxlink_key.as_deref(),
            guild_id,
            discord_id,
        )
        .await;
        for cause in failed {
            warn!("checagem de alt: fonte de vinculo falhou: {cause}");
        }

        let mut accounts = Vec::with_capacity(proven.len());
        for p in proven {
            let old_names = match sources::old_names(&self.http, p.roblox_id).await {
                Ok(names) => names,
                Err(cause) => {
                    warn!("checagem de alt: historico de nomes indisponivel: {cause}");
                    Vec::new()
                }
            };
            accounts.push(Account {
                proven: p,
                old_names,
            });
        }
        ownership_evidence(&board, discord_id, &accounts)
    }

    /// Roda no /alistar-se, depois da consulta ao Roblox. Some(embed): negado.
    pub async fn proof_gate(
        &self,
        ctx: &serenity::Context,
        guild_id: serenity::GuildId,
        member: &serenity::Member,
    ) -> Option<serenity::CreateEmbed> {
        let found = tokio::time::timeout(
            GATE_LIMIT,
            self.find_evidence(guild_id.get(), member.user.id.get()),
        )
        .await;
        match found {
            Err(_) => {
                warn!("checagem de alt: prova passou de {GATE_LIMIT:?}; alistamento liberado");
                None
            }
            Ok(None) => None,
            Ok(Some(evidence)) => {
                review::deny(ctx, self, guild_id, member, &evidence).await;
                Some(self.denied_embed())
            }
        }
    }
}
