//! O grupo British Army no ROBLOX, so leitura: a patente de uma conta no grupo
//! (API publica do ROBLOX) e os totais que o portal do exercito publica sem
//! login. Nada aqui escreve em lugar nenhum nem le dado de outro regimento.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use reqwest::Client;
use serde::Deserialize;

/// O grupo do exercito; o portal (`/api/group-statistics`) aponta o mesmo.
pub const GROUP_ID: u64 = 4_000_196;
pub const PORTAL: &str = "https://britisharmynwroblox.onrender.com";
const STATS_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupRank {
    pub rank: u8,
    pub name: String,
}

#[derive(Deserialize)]
struct UserGroups {
    data: Vec<UserGroup>,
}

#[derive(Deserialize)]
struct UserGroup {
    group: GroupRef,
    role: RoleRef,
}

#[derive(Deserialize)]
struct GroupRef {
    id: u64,
}

#[derive(Deserialize)]
struct RoleRef {
    name: String,
    rank: u8,
}

/// A patente da conta no grupo; Ok(None) quando ela nao esta no grupo. O Err
/// e a frase pronta para o usuario.
pub async fn rank_of(http: &Client, user_id: u64) -> Result<Option<GroupRank>, String> {
    let url = format!("https://groups.roblox.com/v2/users/{user_id}/groups/roles");
    let groups: UserGroups = http
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| "Não consegui consultar os grupos da conta no ROBLOX.".to_owned())?
        .json()
        .await
        .map_err(|_| "O ROBLOX respondeu os grupos num formato inesperado.".to_owned())?;
    Ok(groups
        .data
        .into_iter()
        .find(|g| g.group.id == GROUP_ID)
        .map(|g| GroupRank {
            rank: g.role.rank,
            name: g.role.name.trim().to_owned(),
        }))
}

/// "Lance-Serjeant", "Lance Serjeant" e "Quartermaster-Serjeant" contra
/// "Quarter-Master Serjeant": so letras, minusculas. O grupo escreve
/// Fusilier com um I maiusculo no lugar do l.
pub fn same_rank(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let plain: String = s
            .chars()
            .filter(char::is_ascii_alphabetic)
            .collect::<String>()
            .to_lowercase();
        if plain == "fusiiier" {
            "fusilier".to_owned()
        } else {
            plain
        }
    };
    norm(a) == norm(b)
}

#[derive(Deserialize)]
struct Lookup {
    data: Vec<LookupUser>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookupUser {
    id: u64,
    name: String,
    requested_username: String,
}

/// Ids de varios usernames, de 100 em 100 (o limite da API). A chave e o
/// nome como foi pedido, em minusculas.
pub async fn ids_of(
    http: &Client,
    names: &[String],
) -> Result<std::collections::HashMap<String, (u64, String)>, String> {
    let mut found = std::collections::HashMap::new();
    for chunk in names.chunks(100) {
        let lookup: Lookup = http
            .post("https://users.roblox.com/v1/usernames/users")
            .json(&serde_json::json!({ "usernames": chunk, "excludeBannedUsers": false }))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| "Não consegui buscar as contas no ROBLOX.".to_owned())?
            .json()
            .await
            .map_err(|_| "O ROBLOX respondeu as contas num formato inesperado.".to_owned())?;
        for u in lookup.data {
            found.insert(u.requested_username.to_lowercase(), (u.id, u.name));
        }
    }
    Ok(found)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub members: u64,
    pub officers: u64,
    pub updated_at: String,
    #[serde(default)]
    pub stale: bool,
}

static STATS: Mutex<Option<(Instant, Stats)>> = Mutex::new(None);

/// Os totais publicos do portal, guardados por 5 minutos.
pub async fn stats(http: &Client) -> Result<Stats, String> {
    if let Some((at, s)) = STATS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && at.elapsed() < STATS_TTL
    {
        return Ok(s.clone());
    }
    let s: Stats = http
        .get(format!("{PORTAL}/api/group-statistics"))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| "O portal do exército não respondeu agora.".to_owned())?
        .json()
        .await
        .map_err(|_| "O portal do exército respondeu num formato inesperado.".to_owned())?;
    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), s.clone()));
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::same_rank;

    #[test]
    fn patentes_batem_com_grafias_diferentes() {
        assert!(same_rank("Lance Serjeant", "Lance-Serjeant"));
        assert!(same_rank(
            "Quartermaster-Serjeant",
            "Quarter-Master Serjeant"
        ));
        assert!(same_rank("Lieutenant", "Lieutenant "));
        assert!(same_rank("Fusilier", "FusiIier"));
        assert!(!same_rank("Private", "Corporal"));
    }
}
