//! Dados publicos de uma conta ROBLOX para o /checar-contas, so leitura: perfil,
//! nomes antigos, grupos, presenca, avatar e o que liga a conta ao jogo NW
//! (grupo 12425385, as facções dos dois lados e as badges do jogo). O ROBLOX
//! chama os lados de "allies" e "enemies" do grupo; aqui sao so a Coligação e
//! o lado Imperial da época, sem juízo de valor.
//! Cada consulta que falha vira None e o embed mostra "Indisponível".

use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;

/// O grupo do jogo Napoleonic Wars.
pub const NW_GROUP_ID: u64 = 12_425_385;

#[derive(Clone)]
pub struct Group {
    pub id: u64,
    pub name: String,
}

/// O que vale para todas as contas de um mesmo comando.
pub struct NwContext {
    /// Facções da Coligação.
    pub allies: Option<Vec<Group>>,
    /// Facções do lado Imperial.
    pub enemies: Option<Vec<Group>>,
    /// Badges do jogo NW: (id, nome).
    pub badges: Option<Vec<(u64, String)>>,
}

pub struct Membership {
    pub group: Group,
    pub members: u64,
    pub role: String,
    pub rank: u8,
}

pub struct Details {
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub banned: Option<bool>,
    pub verified: Option<bool>,
    pub followers: Option<u64>,
    pub followings: Option<u64>,
    pub old_names: Option<Vec<String>>,
    pub groups: Option<Vec<Membership>>,
    /// 0 offline, 1 online, 2 em jogo, 3 no Studio, 4 invisivel.
    pub presence: Option<(u8, String)>,
    pub headshot: Option<String>,
    /// Nomes das badges do NW que a conta tem.
    pub nw_badges: Option<Vec<String>>,
}

async fn get<T: DeserializeOwned>(http: &Client, url: &str) -> Option<T> {
    let response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    response.json().await.ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Related {
    related_groups: Vec<RelatedGroup>,
}

#[derive(Deserialize)]
struct RelatedGroup {
    id: u64,
    name: String,
}

async fn related(http: &Client, kind: &str) -> Option<Vec<Group>> {
    let url = format!(
        "https://groups.roblox.com/v1/groups/{NW_GROUP_ID}/relationships/{kind}?model.startRowIndex=0&model.maxRows=100"
    );
    let page: Related = get(http, &url).await?;
    Some(
        page.related_groups
            .into_iter()
            .map(|g| Group { id: g.id, name: g.name.trim().to_owned() })
            .collect(),
    )
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct Game {
    id: u64,
}

#[derive(Deserialize)]
struct Badge {
    id: u64,
    name: String,
}

async fn nw_badges(http: &Client) -> Option<Vec<(u64, String)>> {
    let games: Page<Game> = get(
        http,
        &format!("https://games.roblox.com/v2/groups/{NW_GROUP_ID}/games?accessFilter=Public&limit=50&sortOrder=Asc"),
    )
    .await?;
    let mut badges = Vec::new();
    for game in games.data {
        let page: Page<Badge> = get(
            http,
            &format!("https://badges.roblox.com/v1/universes/{}/badges?limit=100&sortOrder=Asc", game.id),
        )
        .await?;
        badges.extend(page.data.into_iter().map(|b| (b.id, b.name)));
    }
    Some(badges)
}

pub async fn nw_context(http: &Client) -> NwContext {
    let (allies, enemies, badges) =
        tokio::join!(related(http, "allies"), related(http, "enemies"), nw_badges(http));
    NwContext { allies, enemies, badges }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserInfo {
    display_name: String,
    description: String,
    is_banned: bool,
    has_verified_badge: bool,
}

#[derive(Deserialize)]
struct Count {
    count: u64,
}

#[derive(Deserialize)]
struct OldName {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserGroup {
    group: GroupInfo,
    role: Role,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupInfo {
    id: u64,
    name: String,
    member_count: u64,
}

#[derive(Deserialize)]
struct Role {
    name: String,
    rank: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Presences {
    user_presences: Vec<Presence>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Presence {
    user_presence_type: u8,
    last_location: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thumb {
    image_url: Option<String>,
}

async fn presence(http: &Client, id: u64) -> Option<(u8, String)> {
    let response = http
        .post("https://presence.roblox.com/v1/presence/users")
        .json(&json!({ "userIds": [id] }))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let p: Presences = response.json().await.ok()?;
    let p = p.user_presences.into_iter().next()?;
    Some((p.user_presence_type, p.last_location.unwrap_or_default()))
}

/// O endpoint com a data exige login desde 2026; este so diz se tem ou nao.
/// Inventario privado vira None.
async fn owned(http: &Client, id: u64, badges: &[(u64, String)]) -> Option<Vec<String>> {
    let mut got = Vec::new();
    for (badge, name) in badges {
        let url = format!("https://inventory.roblox.com/v1/users/{id}/items/Badge/{badge}/is-owned");
        if get::<bool>(http, &url).await? {
            got.push(name.clone());
        }
    }
    Some(got)
}

pub async fn details(http: &Client, id: u64, nw: &NwContext) -> Details {
    let urls = [
        format!("https://users.roblox.com/v1/users/{id}"),
        format!("https://friends.roblox.com/v1/users/{id}/followers/count"),
        format!("https://friends.roblox.com/v1/users/{id}/followings/count"),
        format!("https://users.roblox.com/v1/users/{id}/username-history?limit=25&sortOrder=Desc"),
        format!("https://groups.roblox.com/v1/users/{id}/groups/roles"),
        format!("https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={id}&size=150x150&format=Png&isCircular=false"),
    ];
    let info = get::<UserInfo>(http, &urls[0]);
    let followers = get::<Count>(http, &urls[1]);
    let followings = get::<Count>(http, &urls[2]);
    let old_names = get::<Page<OldName>>(http, &urls[3]);
    let groups = get::<Page<UserGroup>>(http, &urls[4]);
    let headshot = get::<Page<Thumb>>(http, &urls[5]);
    let nw_badges = async {
        match &nw.badges {
            Some(badges) => owned(http, id, badges).await,
            None => None,
        }
    };

    let (info, followers, followings, old_names, groups, presence, headshot, nw_badges) = tokio::join!(
        info,
        followers,
        followings,
        old_names,
        groups,
        presence(http, id),
        headshot,
        nw_badges
    );

    Details {
        display_name: info.as_ref().map(|i| i.display_name.clone()),
        description: info.as_ref().map(|i| i.description.trim().to_owned()),
        banned: info.as_ref().map(|i| i.is_banned),
        verified: info.as_ref().map(|i| i.has_verified_badge),
        followers: followers.map(|c| c.count),
        followings: followings.map(|c| c.count),
        old_names: old_names.map(|p| p.data.into_iter().map(|n| n.name).collect()),
        groups: groups.map(|p| {
            p.data
                .into_iter()
                .map(|g| Membership {
                    group: Group { id: g.group.id, name: g.group.name.trim().to_owned() },
                    members: g.group.member_count,
                    role: g.role.name.trim().to_owned(),
                    rank: g.role.rank,
                })
                .collect()
        }),
        presence,
        headshot: headshot.and_then(|p| p.data.into_iter().next()?.image_url),
        nw_badges,
    }
}

pub fn presence_label(kind: u8) -> &'static str {
    match kind {
        1 => "Online",
        2 => "Em jogo",
        3 => "No Studio",
        4 => "Invisível",
        _ => "Offline",
    }
}
