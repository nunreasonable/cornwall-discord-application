//! Chaves e ajustes da checagem de alt que nao vao para o config.jsonc.
//!
//! Vem do ambiente ou de um arquivo KEY=VALOR (o `envFile`, 0600), e o
//! ambiente ganha. O arquivo existe porque o ambiente do servico e do init
//! (root); o arquivo fica com o usuario do bot. Nada disso vai para log: o
//! Debug so diz quais chaves existem.

use std::{collections::HashMap, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

use tracing::warn;

const BOARD: &str = "CCORE_TRELLO_BOARD";
const TRELLO_KEY: &str = "CCORE_TRELLO_KEY";
const TRELLO_TOKEN: &str = "CCORE_TRELLO_TOKEN";
const TRELLO_TTL: &str = "CCORE_TRELLO_TTL_MIN";
const BLOXLINK: &str = "CCORE_BLOXLINK_KEY";
const OPEN_CLOUD: &str = "CCORE_ROBLOX_OPENCLOUD_KEY";
const ROBLOX_COOKIE: &str = "CCORE_ROBLOX_COOKIE";
const BRAVE: &str = "CCORE_BRAVE_KEY";

const DEFAULT_TTL_MIN: u64 = 10;

#[derive(Clone, Default)]
pub struct Secrets {
    /// Id curto do quadro (o pedaco depois de /b/ no link).
    pub trello_board: Option<String>,
    /// Key + token do Trello. Opcional: o quadro publico responde sem.
    pub trello_auth: Option<(String, String)>,
    pub trello_ttl: Duration,
    pub bloxlink_key: Option<String>,
    pub open_cloud_key: Option<String>,
    /// Cookie da conta do bot no Roblox. A lista de amigos so aceita cookie.
    pub roblox_cookie: Option<String>,
    pub brave_key: Option<String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |v: bool| if v { "<definida>" } else { "<ausente>" };
        f.debug_struct("Secrets")
            // O id do quadro tambem fica fora: o log vai pro Discord.
            .field("trello_board", &set(self.trello_board.is_some()))
            .field("trello_auth", &set(self.trello_auth.is_some()))
            .field("trello_ttl", &self.trello_ttl)
            .field("bloxlink_key", &set(self.bloxlink_key.is_some()))
            .field("open_cloud_key", &set(self.open_cloud_key.is_some()))
            .field("roblox_cookie", &set(self.roblox_cookie.is_some()))
            .field("brave_key", &set(self.brave_key.is_some()))
            .finish()
    }
}

impl Secrets {
    pub fn load(env_file: &str) -> Self {
        let file = read_env_file(env_file);
        Self::from_lookup(|name| std::env::var(name).ok().or_else(|| file.get(name).cloned()))
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let get = |name: &str| {
            get(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let trello_ttl = get(TRELLO_TTL)
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&m| m > 0)
            .unwrap_or(DEFAULT_TTL_MIN);
        Self {
            trello_board: get(BOARD).filter(|b| valid_board_id(b)),
            trello_auth: get(TRELLO_KEY).zip(get(TRELLO_TOKEN)),
            trello_ttl: Duration::from_secs(trello_ttl * 60),
            bloxlink_key: get(BLOXLINK),
            open_cloud_key: get(OPEN_CLOUD),
            roblox_cookie: get(ROBLOX_COOKIE),
            brave_key: get(BRAVE),
        }
    }
}

/// O id vai no caminho da URL: so letras e numeros.
pub fn valid_board_id(id: &str) -> bool {
    (6..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric())
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(rest),
        None => PathBuf::from(path),
    }
}

fn read_env_file(path: &str) -> HashMap<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return HashMap::new();
    }
    let path = expand_home(path);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            warn!("checagem de alt: nao li {}: {e}", path.display());
            return HashMap::new();
        }
    };
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.permissions().mode() & 0o077 != 0
    {
        warn!(
            "checagem de alt: {} pode ser lido por outros usuarios; rode chmod 600 nele",
            path.display()
        );
    }
    parse_env(&text)
}

/// KEY=VALOR por linha. Aceita `export`, aspas em volta e comentario com #.
fn parse_env(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some((key.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_arquivo_env() {
        let map = parse_env(
            "# comentario\n\
             CCORE_TRELLO_BOARD=TRbeLpgE\n\
             export CCORE_BRAVE_KEY=\"abc\"\n\
             CCORE_BLOXLINK_KEY='x=y'\n\
             linha sem igual\n",
        );
        assert_eq!(map["CCORE_TRELLO_BOARD"], "TRbeLpgE");
        assert_eq!(map["CCORE_BRAVE_KEY"], "abc");
        assert_eq!(map["CCORE_BLOXLINK_KEY"], "x=y");
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn valores_padrao_e_validacao() {
        let s = Secrets::from_lookup(|name| match name {
            BOARD => Some("../etc".to_owned()),
            TRELLO_KEY => Some("k".to_owned()),
            TRELLO_TTL => Some("0".to_owned()),
            OPEN_CLOUD => Some("   ".to_owned()),
            _ => None,
        });
        assert_eq!(s.trello_board, None, "id com barra nao entra na URL");
        assert!(s.trello_auth.is_none(), "key sem token nao vale");
        assert_eq!(s.trello_ttl, Duration::from_secs(DEFAULT_TTL_MIN * 60));
        assert!(s.open_cloud_key.is_none());
    }

    #[test]
    fn debug_nao_mostra_segredo() {
        let s = Secrets::from_lookup(|name| match name {
            BRAVE => Some("segredo-brave".to_owned()),
            BOARD => Some("QuadroX1".to_owned()),
            _ => None,
        });
        let shown = format!("{s:?}");
        assert!(!shown.contains("segredo-brave"));
        assert!(!shown.contains("QuadroX1"), "nem o id do quadro");
        assert!(shown.contains("<definida>"));
    }
}
