//! De onde vem um Roblox ID PROVADO para um id do Discord.
//!
//! - Sollarety: a pessoa fez o OAuth do proprio Roblox no /verify. O ccore
//!   pergunta pelo socket local (robloxVerify.linkSocket do Sollarety).
//! - Bloxlink: a API do servidor, para quem verificou por la.
//!
//! O id que a pessoa DIGITA no /alistar-se nao entra aqui: digitar nao prova
//! posse.

use std::time::Duration;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

const SOCKET_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Sollarety,
    Bloxlink,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sollarety => "Sollarety",
            Self::Bloxlink => "Bloxlink",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proven {
    pub roblox_id: u64,
    pub source: Source,
}

/// A resposta de uma linha do Sollarety: id, "-" sem vinculo, "?" invalido.
fn parse_sollarety(reply: &str) -> Result<Option<u64>, String> {
    match reply.trim() {
        "-" => Ok(None),
        "?" => Err("o Sollarety recusou o pedido".to_owned()),
        other => other
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .map(Some)
            .ok_or_else(|| "resposta inesperada do Sollarety".to_owned()),
    }
}

pub async fn sollarety(socket: &str, discord_id: u64) -> Result<Option<u64>, String> {
    let ask = async {
        let mut stream = UnixStream::connect(socket).await?;
        stream
            .write_all(format!("{discord_id}\n").as_bytes())
            .await?;
        let mut reply = String::new();
        stream.take(64).read_to_string(&mut reply).await?;
        Ok::<_, std::io::Error>(reply)
    };
    let reply = tokio::time::timeout(SOCKET_LIMIT, ask)
        .await
        .map_err(|_| "o Sollarety nao respondeu a tempo".to_owned())?
        .map_err(|e| format!("socket do Sollarety: {e}"))?;
    parse_sollarety(&reply)
}

/// O Bloxlink devolve o id como texto ou numero, conforme a versao.
fn parse_bloxlink(status: u16, body: &serde_json::Value) -> Result<Option<u64>, String> {
    if status == 404 {
        return Ok(None);
    }
    let error = body.get("error").and_then(|e| e.as_str());
    if let Some(error) = error {
        if error.to_ascii_lowercase().contains("not found") {
            return Ok(None);
        }
        return Err(format!("Bloxlink ({status}): {error}"));
    }
    if !(200..300).contains(&status) {
        return Err(format!("Bloxlink respondeu {status}"));
    }
    let id = match body.get("robloxID") {
        Some(serde_json::Value::String(s)) => s.parse::<u64>().ok(),
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        _ => None,
    };
    match id.filter(|&id| id > 0) {
        Some(id) => Ok(Some(id)),
        None => Err("resposta do Bloxlink sem robloxID".to_owned()),
    }
}

pub async fn bloxlink(
    http: &reqwest::Client,
    key: &str,
    guild_id: u64,
    discord_id: u64,
) -> Result<Option<u64>, String> {
    let response = http
        .get(format!(
            "https://api.blox.link/v4/public/guilds/{guild_id}/discord-to-roblox/{discord_id}"
        ))
        .header("Authorization", key)
        .send()
        .await
        .map_err(|e| format!("Bloxlink: {}", e.without_url()))?;
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    parse_bloxlink(status, &body)
}

/// Todas as contas provadas, das duas fontes, sem repetir id. A segunda
/// lista diz quais fontes falharam: a falha nunca vira negacao.
pub async fn proven(
    http: &reqwest::Client,
    socket: &str,
    bloxlink_key: Option<&str>,
    guild_id: u64,
    discord_id: u64,
) -> (Vec<Proven>, Vec<String>) {
    let from_sollarety = async {
        if socket.trim().is_empty() {
            return None;
        }
        Some(sollarety(socket.trim(), discord_id).await)
    };
    let from_bloxlink = async {
        let key = bloxlink_key?;
        Some(bloxlink(http, key, guild_id, discord_id).await)
    };
    let (s, b) = tokio::join!(from_sollarety, from_bloxlink);

    let mut found = Vec::new();
    let mut failed = Vec::new();
    for (source, result) in [(Source::Sollarety, s), (Source::Bloxlink, b)] {
        match result {
            None | Some(Ok(None)) => {}
            Some(Ok(Some(roblox_id))) => {
                if !found.iter().any(|p: &Proven| p.roblox_id == roblox_id) {
                    found.push(Proven { roblox_id, source });
                }
            }
            Some(Err(cause)) => failed.push(format!("{}: {cause}", source.label())),
        }
    }
    (found, failed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn resposta_do_sollarety() {
        assert_eq!(parse_sollarety("1107970233\n"), Ok(Some(1107970233)));
        assert_eq!(parse_sollarety("-\n"), Ok(None));
        assert!(parse_sollarety("?\n").is_err());
        assert!(parse_sollarety("").is_err());
        assert!(parse_sollarety("0").is_err());
    }

    #[test]
    fn resposta_do_bloxlink() {
        assert_eq!(
            parse_bloxlink(200, &json!({"robloxID": "123", "resolved": {}})),
            Ok(Some(123))
        );
        assert_eq!(
            parse_bloxlink(200, &json!({"robloxID": 456})),
            Ok(Some(456))
        );
        assert_eq!(
            parse_bloxlink(404, &json!({"error": "User not found"})),
            Ok(None)
        );
        assert_eq!(
            parse_bloxlink(400, &json!({"error": "User not found"})),
            Ok(None)
        );
        assert!(parse_bloxlink(401, &json!({"error": "Invalid API Key"})).is_err());
        assert!(parse_bloxlink(429, &json!({})).is_err());
        assert!(parse_bloxlink(200, &json!({})).is_err());
    }

    #[tokio::test]
    async fn sem_fonte_configurada_nao_ha_conta_nem_falha() {
        let http = reqwest::Client::new();
        let (found, failed) = proven(&http, "", None, 1, 2).await;
        assert!(found.is_empty());
        assert!(failed.is_empty());
    }

    #[tokio::test]
    async fn socket_ausente_e_falha_nao_negacao() {
        let http = reqwest::Client::new();
        let (found, failed) = proven(&http, "/caminho/que/nao/existe.sock", None, 1, 2).await;
        assert!(found.is_empty());
        assert_eq!(failed.len(), 1);
    }
}
