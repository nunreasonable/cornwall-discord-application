//! Dados publicos que a checagem consulta, so por API oficial. Cada funcao
//! devolve Err em vez de inventar: quem chama trata a falha como "nao deu
//! para conferir", nunca como prova nem como suspeita.
//!
//! Nada daqui e guardado: tudo vive na memoria durante a checagem. A lista
//! de amigos, em particular, so e usada para o cruzamento com a blacklist.

use std::collections::HashSet;

use serde::Deserialize;

/// Lista de amigos tem no maximo 1000 contas: 20 paginas de 50.
const FRIEND_PAGES: usize = 20;
/// Um avatar de 64 px tem poucos KB; passar disso e resposta errada.
const MAX_IMAGE: usize = 2 * 1024 * 1024;

/// Acessorios e roupas: o que a pessoa escolhe. Corpo, cabeca e animacao
/// ficam de fora (todo avatar padrao tem os mesmos).
const CHOSEN_ASSET_TYPES: &[u64] = &[
    2, 8, 11, 12, 18, 41, 42, 43, 44, 45, 46, 47, 64, 65, 66, 67, 68, 69, 70, 71, 72, 76, 77,
];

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
    request: reqwest::RequestBuilder,
) -> Result<T, String> {
    request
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
    let page: Page<OldName> = get_json(http.get(url)).await?;
    Ok(page.data.into_iter().map(|n| n.name).collect())
}

#[derive(Clone, Debug, Default)]
pub struct Profile {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub created_unix: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProfile {
    name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    created: String,
}

pub async fn profile(http: &reqwest::Client, roblox_id: u64) -> Result<Profile, String> {
    let raw: RawProfile =
        get_json(http.get(format!("https://users.roblox.com/v1/users/{roblox_id}"))).await?;
    Ok(Profile {
        name: raw.name,
        display_name: raw.display_name,
        description: raw.description,
        created_unix: chrono::DateTime::parse_from_rfc3339(raw.created.trim())
            .ok()
            .map(|t| t.timestamp()),
    })
}

#[derive(Deserialize)]
struct AvatarAsset {
    id: u64,
    #[serde(rename = "assetType")]
    asset_type: AssetType,
}

#[derive(Deserialize)]
struct AssetType {
    id: u64,
}

#[derive(Deserialize)]
struct Avatar {
    assets: Vec<AvatarAsset>,
}

/// Os itens escolhidos do avatar atual.
pub async fn avatar_assets(http: &reqwest::Client, roblox_id: u64) -> Result<HashSet<u64>, String> {
    let avatar: Avatar = get_json(http.get(format!(
        "https://avatar.roblox.com/v1/users/{roblox_id}/avatar"
    )))
    .await?;
    Ok(avatar
        .assets
        .into_iter()
        .filter(|a| CHOSEN_ASSET_TYPES.contains(&a.asset_type.id))
        .map(|a| a.id)
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FriendPage {
    #[serde(default)]
    page_items: Vec<FriendItem>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct FriendItem {
    id: u64,
}

/// Os ids da lista de amigos. A API so aceita o cookie de uma conta logada
/// (a do bot): sem cookie, esta comparacao fica desligada.
pub async fn friends(
    http: &reqwest::Client,
    cookie: &str,
    roblox_id: u64,
) -> Result<HashSet<u64>, String> {
    let mut ids = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..FRIEND_PAGES {
        let mut request = http
            .get(format!(
                "https://friends.roblox.com/v1/users/{roblox_id}/friends/find"
            ))
            .query(&[("limit", "50")])
            .header("Cookie", format!(".ROBLOSECURITY={cookie}"));
        if let Some(c) = &cursor {
            request = request.query(&[("cursor", c.as_str())]);
        }
        let page: FriendPage = get_json(request).await?;
        ids.extend(page.page_items.into_iter().map(|f| f.id));
        cursor = page.next_cursor.filter(|c| !c.is_empty());
        if cursor.is_none() {
            break;
        }
    }
    Ok(ids)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CloudUser {
    #[serde(default)]
    social_network_profiles: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Links publicos do perfil (Open Cloud, escopo user.social:read). So os
/// que o dono deixou visiveis para todos chegam aqui.
pub async fn social(
    http: &reqwest::Client,
    key: &str,
    roblox_id: u64,
) -> Result<Vec<String>, String> {
    let user: CloudUser = get_json(
        http.get(format!(
            "https://apis.roblox.com/cloud/v2/users/{roblox_id}"
        ))
        .header("x-api-key", key),
    )
    .await?;
    Ok(user
        .social_network_profiles
        .unwrap_or_default()
        .into_iter()
        .filter(|(field, _)| field != "visibility")
        .filter_map(|(_, value)| value.as_str().map(str::trim).map(str::to_owned))
        .filter(|v| !v.is_empty())
        .collect())
}

#[derive(Deserialize, Default)]
struct BraveResponse {
    #[serde(default)]
    web: BraveWeb,
}

#[derive(Deserialize, Default)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveResult>,
}

#[derive(Deserialize, Default)]
struct BraveResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    extra_snippets: Vec<String>,
}

/// Numeros com cara de id do Roblox (3 a 16 digitos) dentro de um texto.
pub fn id_tokens(text: &str) -> impl Iterator<Item = u64> + '_ {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|t| (3..=16).contains(&t.len()))
        .filter_map(|t| t.parse().ok())
}

/// Busca SO o id numerico da conta Roblox, entre aspas, e devolve os outros
/// ids que aparecem nos trechos dos resultados. Nenhuma pagina e aberta:
/// so o titulo, o link e o resumo que a propria API devolve.
pub async fn brave_ids(
    http: &reqwest::Client,
    key: &str,
    roblox_id: u64,
) -> Result<HashSet<u64>, String> {
    let query = format!("\"{roblox_id}\"");
    let response: BraveResponse = get_json(
        http.get("https://api.search.brave.com/res/v1/web/search")
            .query(&[("q", query.as_str()), ("count", "20")])
            .header("Accept", "application/json")
            .header("X-Subscription-Token", key),
    )
    .await?;
    let mut ids = HashSet::new();
    for r in response.web.results {
        let texts = [&r.title, &r.url, &r.description]
            .into_iter()
            .chain(r.extra_snippets.iter());
        for text in texts {
            ids.extend(id_tokens(text).filter(|&id| id != roblox_id));
        }
    }
    Ok(ids)
}

/// dHash de 64 bits: o brilho de cada pixel contra o vizinho, numa imagem
/// reduzida para 9x8. Imagem reenviada ou recomprimida da quase o mesmo hash.
pub fn dhash(image: &image::DynamicImage) -> u64 {
    let small = image
        .resize_exact(9, 8, image::imageops::FilterType::Triangle)
        .to_luma8();
    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.get_pixel(x, y)[0];
            let right = small.get_pixel(x + 1, y)[0];
            hash = (hash << 1) | u64::from(left > right);
        }
    }
    hash
}

/// O avatar do Discord, em 64 px, reduzido a um dHash. Avatar padrao (sem
/// hash) nao chega aqui.
pub async fn discord_avatar_hash(
    http: &reqwest::Client,
    user_id: u64,
    avatar: &str,
) -> Result<u64, String> {
    if !avatar
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("hash de avatar invalido".to_owned());
    }
    let url = format!("https://cdn.discordapp.com/avatars/{user_id}/{avatar}.png?size=64");
    let mut response = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(describe)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if body.len() + chunk.len() > MAX_IMAGE {
            return Err("avatar grande demais".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    let image = image::load_from_memory_with_format(&body, image::ImageFormat::Png)
        .map_err(|e| format!("avatar ilegivel: {e}"))?;
    Ok(dhash(&image))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_no_texto() {
        let found: Vec<u64> =
            id_tokens("perfil 1107970233 e 12, roblox.com/users/30772259/x").collect();
        assert_eq!(found, vec![1107970233, 30772259]);
    }

    #[test]
    fn dhash_e_estavel_e_separa_imagens() {
        let gradient =
            image::DynamicImage::ImageLuma8(image::GrayImage::from_fn(64, 64, |x, _| {
                image::Luma([u8::try_from(x * 4).unwrap_or(255)])
            }));
        let reversed =
            image::DynamicImage::ImageLuma8(image::GrayImage::from_fn(64, 64, |x, _| {
                image::Luma([u8::try_from(255 - x * 4).unwrap_or(0)])
            }));
        let a = dhash(&gradient);
        assert_eq!(a, dhash(&gradient));
        assert!((a ^ dhash(&reversed)).count_ones() > 32);
        let bigger = gradient.resize_exact(128, 128, image::imageops::FilterType::Triangle);
        assert!(
            (a ^ dhash(&bigger)).count_ones() <= 6,
            "mesma imagem em outro tamanho"
        );
    }

    #[test]
    fn so_itens_escolhidos_do_avatar() {
        let avatar: Avatar = serde_json::from_str(
            r#"{"assets":[
                {"id":1,"name":"Chapeu","assetType":{"id":8,"name":"Hat"}},
                {"id":2,"name":"Tronco","assetType":{"id":27,"name":"Torso"}},
                {"id":3,"name":"Cabelo","assetType":{"id":41,"name":"HairAccessory"}}
            ]}"#,
        )
        .unwrap();
        let kept: HashSet<u64> = avatar
            .assets
            .into_iter()
            .filter(|a| CHOSEN_ASSET_TYPES.contains(&a.asset_type.id))
            .map(|a| a.id)
            .collect();
        assert_eq!(kept, HashSet::from([1, 3]));
    }

    #[test]
    fn links_sociais_sem_visibilidade() {
        let user: CloudUser = serde_json::from_str(
            r#"{"socialNetworkProfiles":{"youtube":"https://youtube.com/@x","twitch":"","visibility":"EVERYONE"}}"#,
        )
        .unwrap();
        let links: Vec<String> = user
            .social_network_profiles
            .unwrap_or_default()
            .into_iter()
            .filter(|(field, _)| field != "visibility")
            .filter_map(|(_, v)| v.as_str().map(str::to_owned))
            .filter(|v| !v.is_empty())
            .collect();
        assert_eq!(links, vec!["https://youtube.com/@x".to_owned()]);
    }

    /// Rede de verdade: `cargo test roblox_real -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn roblox_real() {
        let http = crate::http::client().unwrap();
        let p = profile(&http, 156).await.unwrap();
        let assets = avatar_assets(&http, 156).await.unwrap();
        let names = old_names(&http, 156).await.unwrap();
        println!(
            "perfil {} ({}), criado {:?}, {} itens, {} nomes antigos",
            p.name,
            p.display_name,
            p.created_unix,
            assets.len(),
            names.len()
        );
        assert!(!p.name.is_empty() && p.created_unix.is_some());
    }

    #[test]
    fn pagina_de_amigos() {
        let page: FriendPage = serde_json::from_str(
            r#"{"PreviousCursor":null,"PageItems":[{"id":5,"hasVerifiedBadge":false}],"NextCursor":"abc","HasMore":true}"#,
        )
        .unwrap();
        assert_eq!(page.page_items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("abc"));
    }
}
