//! Dados publicos que a checagem consulta, so por API oficial. Cada funcao
//! devolve Err em vez de inventar: quem chama trata a falha como "nao deu
//! para conferir", nunca como prova nem como suspeita.

use serde::Deserialize;

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct OldName {
    name: String,
}

fn describe(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

async fn get_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    http.get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(describe)?
        .json()
        .await
        .map_err(describe)
}

/// Nomes antigos de uma conta Roblox, pelo id (o historico e do id, nao do
/// nome). O atual nao vem aqui.
pub async fn old_names(http: &reqwest::Client, roblox_id: u64) -> Result<Vec<String>, String> {
    let url = format!(
        "https://users.roblox.com/v1/users/{roblox_id}/username-history?limit=100&sortOrder=Desc"
    );
    let page: Page<OldName> = get_json(http, &url).await?;
    Ok(page.data.into_iter().map(|n| n.name).collect())
}
