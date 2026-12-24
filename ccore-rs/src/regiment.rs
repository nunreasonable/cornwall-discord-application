//! Listas do regimento em data/regiment.json: contas ROBLOX que nao podem se
//! alistar, a conta ROBLOX com que cada um se alistou, quem pediu para nao
//! receber DM do bot e quem o TTS nao le. Arquivo pequeno, lido uma
//! vez e gravado inteiro a cada mudanca.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Mutex, MutexGuard, OnceLock},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

const PATH: &str = "data/regiment.json";

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct File {
    roblox_blacklist: Vec<Blocked>,
    /// Discord -> ROBLOX de quem passou pelo alistamento. E o vinculo mais
    /// firme que o bot tem: o apelido a pessoa troca quando quer.
    enlisted: BTreeMap<u64, u64>,
    dm_opt_out: Vec<u64>,
    tts_ignored: Vec<u64>,
}

/// Uma conta barrada. Vale o id: o username do ROBLOX pode mudar.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Blocked {
    pub roblox_id: u64,
    pub username: String,
    pub reason: Option<String>,
    pub added_by: u64,
    pub added_at: DateTime<Utc>,
}

static STATE: OnceLock<Mutex<File>> = OnceLock::new();

fn lock() -> MutexGuard<'static, File> {
    STATE
        .get_or_init(|| Mutex::new(read()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn read() -> File {
    let text = match std::fs::read_to_string(PATH) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return File::default(),
        Err(e) => {
            error!("nao consegui ler {PATH}: {e}");
            return File::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        // Guarda o arquivo ruim antes que a proxima gravacao passe por cima.
        let copy = format!("{PATH}.bad-{}", Utc::now().format("%Y%m%d-%H%M%S"));
        let _ = std::fs::copy(PATH, &copy);
        error!("{PATH} invalido ({e}); copia em {copy}, comecando vazio");
        File::default()
    })
}

/// Cria o arquivo ja com 0600 e so o devolve depois do fsync: uma queda entre
/// o write e o rename nao pode deixar a lista vazia nem legivel por outros.
pub(crate) fn write_synced(path: &str, data: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn save(file: &File) -> Result<(), String> {
    let text = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    if let Some(dir) = Path::new(PATH).parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = format!("{PATH}.tmp");
    write_synced(&tmp, text.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, PATH))
        .map_err(|e| {
            warn!("nao consegui gravar {PATH}: {e}");
            format!("Não consegui gravar a lista: {e}")
        })
}

// ------------------------------------------------------------------
// Blacklist de alistamento
// ------------------------------------------------------------------

pub fn blocked(roblox_id: u64) -> Option<Blocked> {
    lock()
        .roblox_blacklist
        .iter()
        .find(|b| b.roblox_id == roblox_id)
        .cloned()
}

pub fn blocked_list() -> Vec<Blocked> {
    lock().roblox_blacklist.clone()
}

/// Ok(false) quando a conta ja estava na lista (o motivo e atualizado).
pub fn block(entry: Blocked) -> Result<bool, String> {
    let mut file = lock();
    let added = match file
        .roblox_blacklist
        .iter_mut()
        .find(|b| b.roblox_id == entry.roblox_id)
    {
        Some(old) => {
            *old = entry;
            false
        }
        None => {
            file.roblox_blacklist.push(entry);
            true
        }
    };
    save(&file)?;
    Ok(added)
}

/// Tira pelo id ou pelo username guardado (sem diferenciar maiusculas).
pub fn unblock(roblox_id: Option<u64>, username: &str) -> Result<Option<Blocked>, String> {
    let mut file = lock();
    let Some(i) = file.roblox_blacklist.iter().position(|b| {
        Some(b.roblox_id) == roblox_id || b.username.eq_ignore_ascii_case(username.trim())
    }) else {
        return Ok(None);
    };
    let removed = file.roblox_blacklist.remove(i);
    save(&file)?;
    Ok(Some(removed))
}

// ------------------------------------------------------------------
// Conta com que cada um se alistou
// ------------------------------------------------------------------

/// Guarda a conta verificada no alistamento. Falha de gravacao so vira log:
/// o alistamento ja aconteceu.
pub fn remember_enlisted(discord_id: u64, roblox_id: u64) {
    let mut file = lock();
    if file.enlisted.insert(discord_id, roblox_id) != Some(roblox_id) {
        let _ = save(&file);
    }
}

pub fn enlisted_roblox(discord_id: u64) -> Option<u64> {
    lock().enlisted.get(&discord_id).copied()
}

// ------------------------------------------------------------------
// Quem nao quer DM
// ------------------------------------------------------------------

pub fn dm_opted_out(user_id: u64) -> bool {
    lock().dm_opt_out.contains(&user_id)
}

/// Ok(false) quando ja estava como pedido.
pub fn set_dm_opt_out(user_id: u64, opted_out: bool) -> Result<bool, String> {
    let mut file = lock();
    let present = file.dm_opt_out.contains(&user_id);
    if present == opted_out {
        return Ok(false);
    }
    if opted_out {
        file.dm_opt_out.push(user_id);
    } else {
        file.dm_opt_out.retain(|&id| id != user_id);
    }
    save(&file)?;
    Ok(true)
}

// ------------------------------------------------------------------
// Quem o TTS nao le
// ------------------------------------------------------------------

pub fn tts_ignored(user_id: u64) -> bool {
    lock().tts_ignored.contains(&user_id)
}

/// Troca o estado e devolve o novo: true quando o TTS passa a ignorar.
pub fn toggle_tts_ignored(user_id: u64) -> Result<bool, String> {
    let mut file = lock();
    let ignored = !file.tts_ignored.contains(&user_id);
    if ignored {
        file.tts_ignored.push(user_id);
    } else {
        file.tts_ignored.retain(|&id| id != user_id);
    }
    save(&file)?;
    Ok(ignored)
}
