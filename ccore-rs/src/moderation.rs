//! Moderacao de perfil em background. Texto (nome, apelido, bio do ROBLOX) e
//! checado sem IA; imagens (avatar, banner, avatar 3D do ROBLOX) vao a um
//! llama-server de visao local (ccore-vision), uma por vez. O veredito fica em
//! cache por hash da imagem em data/moderation.json; as regras, em
//! data/moderacao.md. Sem o servico no ar, so o texto roda.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use base64::Engine;
use chrono::{DateTime, Utc};
use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Semaphore;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;

use crate::{
    blacklist::{contains_term, normalize},
    config::ModerationConfig,
    embeds::{self, escape_markdown, truncate},
};

const STORE_PATH: &str = "data/moderation.json";
const RULES_PATH: &str = "data/moderacao.md";
const MAX_EXAMPLES: usize = 20;
const MAX_VERDICTS: usize = 5000;
const MAX_ALERTS: usize = 300;
const MAX_IMAGE: usize = 4 * 1024 * 1024;
/// Quantas imagens podem esperar o modelo; passou disso, a checagem desiste.
const MAX_QUEUE: usize = 64;
const MAX_RULES_CHARS: usize = 6000;
const MAX_RULE_CHARS: usize = 300;
const MODEL_TIMEOUT: Duration = Duration::from_secs(180);
const HEALTH_TTL: Duration = Duration::from_secs(60);
const GATE_LIMIT: Duration = Duration::from_secs(120);
const SWEEP_PAUSE: Duration = Duration::from_millis(300);

const DEFAULT_RULES: &str = "\
# Regras de moderação de perfil

## Sugestivo (a staff avalia)
- Pessoa em roupa de banho ou lingerie, pose provocante ou foco no corpo.
- Insinuação sexual por texto ou desenho, sem nudez.

## Explícito (ação automática se o modelo tiver certeza)
- Nudez, genitais ou mamilos à mostra, de pessoa real ou desenho.
- Ato sexual, ou imagem pornográfica.
- Gore, corpo mutilado ou violência extrema real.

## Ódio (ação automática se o modelo tiver certeza)
- Símbolos de ódio (suástica, símbolos de grupos supremacistas).
- Imagem ou texto que ataca pessoas por raça, religião, gênero ou orientação.

## Permitido
- Uniforme militar, armas de jogo e cenas de guerra de jogo ou de história.
- Anime ou desenho com personagem vestido.
- Avatar de Roblox comum, mesmo com roupas de catálogo.
- Foto de rosto, animal, meme, logo ou paisagem.
";

// ------------------------------------------------------------------
// Veredito
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Ok,
    Sugestivo,
    Explicito,
    Odio,
    /// O modelo respondeu lixo ou faltou campo: a staff decide.
    Indeterminado,
}

impl Category {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Sugestivo => "sugestivo",
            Self::Explicito => "explícito",
            Self::Odio => "ódio",
            Self::Indeterminado => "indeterminado",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub category: Category,
    pub reason: String,
    pub confidence: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Nothing,
    Alert,
    Auto,
}

/// Ok nao faz nada; so explicito e odio com confianca de `min` para cima agem
/// sozinhos. Indeterminado nunca age sozinho.
pub fn decide(verdict: &Verdict, min: f64) -> Action {
    match verdict.category {
        Category::Ok => Action::Nothing,
        Category::Sugestivo | Category::Indeterminado => Action::Alert,
        Category::Explicito | Category::Odio => {
            if verdict.confidence >= min {
                Action::Auto
            } else {
                Action::Alert
            }
        }
    }
}

fn unclear(reason: &str) -> Verdict {
    Verdict {
        category: Category::Indeterminado,
        reason: reason.to_owned(),
        confidence: 0.0,
    }
}

/// Tira os blocos <think>...</think>. Sem o "<think>" de abertura (alguns
/// templates o engolem), vale o que vem depois do ultimo "</think>"; bloco
/// aberto e nunca fechado leva o resto do texto junto.
fn strip_think(text: &str) -> String {
    let mut out = text.to_owned();
    if !out.contains("<think>")
        && let Some(i) = out.rfind("</think>")
    {
        out = out[i + "</think>".len()..].to_owned();
    }
    while let Some(start) = out.find("<think>") {
        match out[start..].find("</think>") {
            Some(len) => out.replace_range(start..start + len + "</think>".len(), ""),
            None => out.truncate(start),
        }
    }
    out
}

/// Aceita cerca ```json, texto em volta e campos faltando. O que nao der para
/// ler vira Indeterminado.
pub fn parse_verdict(raw: &str) -> Verdict {
    let text = strip_think(raw);
    for (i, _) in text.match_indices('{') {
        let mut values =
            serde_json::Deserializer::from_str(&text[i..]).into_iter::<serde_json::Value>();
        if let Some(Ok(serde_json::Value::Object(map))) = values.next() {
            return verdict_from(&map);
        }
    }
    unclear("resposta do modelo sem JSON")
}

fn verdict_from(map: &serde_json::Map<String, serde_json::Value>) -> Verdict {
    let category = match map.get("categoria").and_then(|v| v.as_str()) {
        Some(text) => match normalize(text).trim() {
            "ok" => Category::Ok,
            "sugestivo" => Category::Sugestivo,
            "explicito" => Category::Explicito,
            "odio" => Category::Odio,
            _ => Category::Indeterminado,
        },
        None => Category::Indeterminado,
    };
    let reason = map
        .get("motivo")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_owned();
    let confidence = match map.get("confianca") {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|c| c.is_finite())
    .map_or(0.0, |c| if c > 1.0 && c <= 100.0 { c / 100.0 } else { c })
    .clamp(0.0, 1.0);
    Verdict {
        category,
        reason: if reason.is_empty() && category == Category::Indeterminado {
            "campo categoria ausente ou inválido".to_owned()
        } else {
            reason
        },
        confidence,
    }
}

// ------------------------------------------------------------------
// Texto: ofensa grave (n-word) sem IA
// ------------------------------------------------------------------

/// Letras que o olho le como outra: cirilico e grego parecidos com latino.
const HOMOGLYPHS: &[(char, char)] = &[
    ('а', 'a'),
    ('е', 'e'),
    ('о', 'o'),
    ('і', 'i'),
    ('ї', 'i'),
    ('с', 'c'),
    ('р', 'p'),
    ('п', 'n'),
    ('ı', 'i'),
    ('ɡ', 'g'),
    ('ι', 'i'),
    ('ο', 'o'),
    ('α', 'a'),
    ('ε', 'e'),
    ('η', 'n'),
    ('ν', 'v'),
];

/// Normaliza e troca homoglifos. `level` 1 troca digitos por letra (leet);
/// 2 troca tambem simbolos e "l" por "i". Tres passadas porque "n!gger" pede
/// o 2, mas "nigger!" no 2 viraria "niggeri".
fn fold(text: &str, level: u8) -> String {
    let clean: String = text
        .nfkc()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !embeds::has_hidden_chars(c.encode_utf8(&mut [0u8; 4])))
        .collect();
    normalize(&clean)
        .chars()
        .map(|c| {
            if let Some(&(_, to)) = HOMOGLYPHS.iter().find(|(from, _)| *from == c) {
                return to;
            }
            match (level, c) {
                (1.., '0') => 'o',
                (1.., '1') => 'i',
                (1.., '3') => 'e',
                (1.., '4') => 'a',
                (1.., '5') => 's',
                (1.., '7') => 't',
                (1.., '9') => 'g',
                (2.., '@') => 'a',
                (2.., '$') => 's',
                (2.., '!' | '|' | '¡' | 'l') => 'i',
                _ => c,
            }
        })
        .collect()
}

fn dedup_chars(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

/// "nigger", "nigga" e variantes (niggas, niggaz, nigguh, niggers...), com
/// letras repetidas. De fora, de proposito: "niger" (o pais e o rio), "niggle",
/// "niggardly" e "snigger" (palavras comuns). So a forma com `gg` aceita o
/// sufixo "er"; com um `g` so entram "niga/nigas/nigaz/nigah/niguh".
fn is_slur_word(word: &str) -> bool {
    let Some(after_n) = word.strip_prefix('n') else {
        return false;
    };
    let rest = after_n.trim_start_matches('i');
    if rest.len() == after_n.len() {
        return false;
    }
    let tail = rest.trim_start_matches('g');
    let g_count = rest.len() - tail.len();
    let tail = dedup_chars(tail);
    match g_count {
        0 => false,
        1 => matches!(tail.as_str(), "a" | "as" | "az" | "ah" | "uh"),
        _ => matches!(
            tail.as_str(),
            "" | "a" | "as" | "az" | "ah" | "ahs" | "uh" | "uhs" | "er" | "ers" | "ar" | "ars"
        ),
    }
}

/// "n i g g e r": letras soltas, uma por "palavra", que juntas formam a palavra.
fn spaced_slur(tokens: &[&str]) -> bool {
    let mut run: Vec<char> = Vec::new();
    for token in tokens.iter().copied().chain(std::iter::once("")) {
        if token.chars().count() == 1 {
            run.extend(token.chars());
            continue;
        }
        let found = (0..run.len()).any(|i| {
            (i + 4..=run.len().min(i + 8))
                .any(|j| is_slur_word(&run[i..j].iter().collect::<String>()))
        });
        if found {
            return true;
        }
        run.clear();
    }
    false
}

pub fn has_slur(text: &str) -> bool {
    (0..=2).any(|level| {
        let folded = fold(text, level);
        let tokens: Vec<&str> = folded
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        tokens.iter().any(|t| is_slur_word(t)) || spaced_slur(&tokens)
    })
}

/// A n-word (fixa no codigo) ou algum termo extra do config.
pub fn grave_hit(text: &str, extra: &[String]) -> bool {
    if has_slur(text) {
        return true;
    }
    let plain = normalize(text);
    extra
        .iter()
        .map(|t| normalize(t.trim()))
        .filter(|t| !t.is_empty())
        .any(|t| contains_term(&plain, &t))
}

// ------------------------------------------------------------------
// Chaves do cache
// ------------------------------------------------------------------

fn fnv(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// `kind` separa os usos: o mesmo hash num avatar e num banner sao coisas
/// diferentes. Para o ROBLOX, `id` e a URL do thumbnail (traz o hash da imagem).
pub fn image_key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// Texto grave e por pessoa e por campo; o hash evita guardar o texto.
pub fn text_key(user_id: u64, source: &str, text: &str) -> String {
    format!("texto:{user_id}:{source}:{:016x}", fnv(&normalize(text)))
}

/// Permissao so por ID. Lista vazia (ou ID 0) nega.
pub fn is_admin(list: &[u64], user_id: u64) -> bool {
    user_id != 0 && list.contains(&user_id)
}

// ------------------------------------------------------------------
// Arquivo de estado
// ------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    category: Category,
    reason: String,
    confidence: f64,
    /// A staff ja foi avisada: nao repete o alerta a cada evento.
    alerted: bool,
    at: DateTime<Utc>,
}

impl Entry {
    fn new(verdict: &Verdict) -> Self {
        Self {
            category: verdict.category,
            reason: verdict.reason.clone(),
            confidence: verdict.confidence,
            alerted: false,
            at: Utc::now(),
        }
    }

    fn verdict(&self) -> Verdict {
        Verdict {
            category: self.category,
            reason: self.reason.clone(),
            confidence: self.confidence,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Example {
    category: Category,
    reason: String,
    false_positive: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlertRec {
    id: String,
    guild_id: u64,
    user_id: u64,
    keys: Vec<String>,
    /// O alerta veio com timeout aplicado (o botao Desfazer vale).
    auto: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Store {
    verdicts: BTreeMap<String, Entry>,
    examples: Vec<Example>,
    alerts: Vec<AlertRec>,
}

impl Store {
    fn put(&mut self, key: &str, verdict: &Verdict) {
        self.verdicts.insert(key.to_owned(), Entry::new(verdict));
        if self.verdicts.len() > MAX_VERDICTS
            && let Some(oldest) = self
                .verdicts
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(k, _)| k.clone())
        {
            self.verdicts.remove(&oldest);
        }
    }

    fn mark_alerted(&mut self, items: &[(String, Verdict)]) {
        for (key, verdict) in items {
            self.verdicts
                .entry(key.clone())
                .or_insert_with(|| Entry::new(verdict))
                .alerted = true;
        }
    }

    fn add_example(&mut self, example: Example) {
        self.examples.push(example);
        if self.examples.len() > MAX_EXAMPLES {
            self.examples.remove(0);
        }
    }

    fn add_alert(&mut self, rec: AlertRec) {
        self.alerts.push(rec);
        if self.alerts.len() > MAX_ALERTS {
            self.alerts.remove(0);
        }
    }

    fn alert(&self, id: &str) -> Option<AlertRec> {
        self.alerts.iter().find(|a| a.id == id).cloned()
    }

    fn first_entry(&self, rec: &AlertRec) -> Option<&Entry> {
        rec.keys.iter().find_map(|k| self.verdicts.get(k))
    }

    /// Guarda o caso como exemplo para o prompt.
    fn confirm(&mut self, id: &str) -> Option<AlertRec> {
        let rec = self.alert(id)?;
        if let Some(entry) = self.first_entry(&rec).cloned() {
            self.add_example(Example {
                category: entry.category,
                reason: entry.reason,
                false_positive: false,
            });
        }
        Some(rec)
    }

    /// As chaves do alerta passam a valer como ok, e o caso vira exemplo.
    fn false_positive(&mut self, id: &str) -> Option<AlertRec> {
        let rec = self.alert(id)?;
        if let Some(entry) = self.first_entry(&rec).cloned() {
            self.add_example(Example {
                category: entry.category,
                reason: entry.reason,
                false_positive: true,
            });
        }
        for key in &rec.keys {
            if let Some(entry) = self.verdicts.get_mut(key) {
                entry.category = Category::Ok;
                entry.confidence = 1.0;
                entry.alerted = true;
            }
        }
        Some(rec)
    }
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

fn lock() -> MutexGuard<'static, Store> {
    STORE
        .get_or_init(|| Mutex::new(read_store_file()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn read_store_file() -> Store {
    let text = match std::fs::read_to_string(STORE_PATH) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Store::default(),
        Err(e) => {
            warn!("nao consegui ler {STORE_PATH}: {e}");
            return Store::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        // Guarda o arquivo ruim antes que a proxima gravacao passe por cima.
        let copy = format!("{STORE_PATH}.bad-{}", Utc::now().format("%Y%m%d-%H%M%S"));
        let _ = std::fs::copy(STORE_PATH, &copy);
        warn!("{STORE_PATH} invalido ({e}); copia em {copy}, comecando vazio");
        Store::default()
    })
}

/// Grava em arquivo temporario 0600 com fsync e troca por rename.
fn write_atomic(path: &str, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = format!("{path}.tmp");
    crate::regiment::write_synced(&tmp, data).and_then(|()| std::fs::rename(&tmp, path))
}

fn save(store: &Store) {
    match serde_json::to_string_pretty(store) {
        Ok(text) => {
            if let Err(e) = write_atomic(STORE_PATH, text.as_bytes()) {
                warn!("nao consegui gravar {STORE_PATH}: {e}");
            }
        }
        Err(e) => warn!("nao consegui serializar {STORE_PATH}: {e}"),
    }
}

/// Muda o estado e grava.
fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut store = lock();
    let result = f(&mut store);
    save(&store);
    result
}

fn read_only<R>(f: impl FnOnce(&Store) -> R) -> R {
    f(&lock())
}

// ------------------------------------------------------------------
// Regras (data/moderacao.md)
// ------------------------------------------------------------------

static RULES_LOCK: Mutex<()> = Mutex::new(());

fn rules_guard() -> MutexGuard<'static, ()> {
    RULES_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Le o arquivo; sem ele, cria com o conjunto inicial.
fn load_rules() -> String {
    match std::fs::read_to_string(RULES_PATH) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(e) = write_atomic(RULES_PATH, DEFAULT_RULES.as_bytes()) {
                warn!("nao consegui criar {RULES_PATH}: {e}");
            }
            DEFAULT_RULES.to_owned()
        }
        Err(e) => {
            warn!("nao consegui ler {RULES_PATH}: {e}");
            DEFAULT_RULES.to_owned()
        }
    }
}

fn bullets(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|l| l.trim_start().strip_prefix("- "))
        .collect()
}

fn add_bullet(text: &str, rule: &str) -> String {
    let mut out = text.trim_end().to_owned();
    out.push_str("\n- ");
    out.push_str(rule);
    out.push('\n');
    out
}

/// Tira a n-esima regra (1 em diante). Devolve o texto novo e a regra tirada.
fn remove_bullet(text: &str, n: usize) -> Option<(String, String)> {
    let mut seen = 0;
    let mut removed = None;
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        if let Some(rule) = line.trim_start().strip_prefix("- ") {
            seen += 1;
            if seen == n {
                removed = Some(rule.to_owned());
                continue;
            }
        }
        kept.push(line);
    }
    removed.map(|r| (kept.join("\n") + "\n", r))
}

pub fn rules_list() -> Vec<String> {
    let _guard = rules_guard();
    bullets(&load_rules())
        .into_iter()
        .map(str::to_owned)
        .collect()
}

pub fn rule_add(rule: &str) -> Result<usize, String> {
    let rule = rule.split_whitespace().collect::<Vec<_>>().join(" ");
    if rule.is_empty() {
        return Err("A regra está vazia.".to_owned());
    }
    if rule.chars().count() > MAX_RULE_CHARS {
        return Err(format!("A regra passa de {MAX_RULE_CHARS} caracteres."));
    }
    let _guard = rules_guard();
    let text = add_bullet(&load_rules(), &rule);
    write_atomic(RULES_PATH, text.as_bytes()).map_err(|e| format!("Não consegui gravar: {e}"))?;
    Ok(bullets(&text).len())
}

pub fn rule_remove(n: usize) -> Result<String, String> {
    let _guard = rules_guard();
    let Some((text, removed)) = remove_bullet(&load_rules(), n) else {
        return Err("Não existe regra com esse número.".to_owned());
    };
    write_atomic(RULES_PATH, text.as_bytes()).map_err(|e| format!("Não consegui gravar: {e}"))?;
    Ok(removed)
}

// ------------------------------------------------------------------
// Quem esta sendo checado
// ------------------------------------------------------------------

#[derive(Clone)]
pub struct RobloxProfile {
    pub id: u64,
    pub name: String,
    pub display_name: String,
    pub bio: String,
}

#[derive(Clone)]
pub struct Subject {
    pub guild_id: serenity::GuildId,
    pub user_id: serenity::UserId,
    pub bot: bool,
    pub username: String,
    pub global_name: Option<String>,
    pub nick: Option<String>,
    pub roles: Vec<serenity::RoleId>,
    pub avatar: Option<String>,
    pub guild_avatar: Option<String>,
    pub banner: Option<String>,
    pub roblox: Option<RobloxProfile>,
}

impl Subject {
    pub fn from_member(member: &serenity::Member) -> Self {
        Self {
            guild_id: member.guild_id,
            user_id: member.user.id,
            bot: member.user.bot,
            username: member.user.name.clone(),
            global_name: member.user.global_name.clone(),
            nick: member.nick.clone(),
            roles: member.roles.clone(),
            avatar: member.user.avatar.as_ref().map(ToString::to_string),
            guild_avatar: member.avatar.as_ref().map(ToString::to_string),
            banner: member.user.banner.as_ref().map(ToString::to_string),
            roblox: None,
        }
    }

    fn from_update(event: &serenity::GuildMemberUpdateEvent) -> Self {
        Self {
            guild_id: event.guild_id,
            user_id: event.user.id,
            bot: event.user.bot,
            username: event.user.name.clone(),
            global_name: event.user.global_name.clone(),
            nick: event.nick.clone(),
            roles: event.roles.clone(),
            avatar: event.user.avatar.as_ref().map(ToString::to_string),
            guild_avatar: event.avatar.as_ref().map(ToString::to_string),
            banner: event.user.banner.as_ref().map(ToString::to_string),
            roblox: None,
        }
    }

    fn texts(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![("Nome de usuário", self.username.clone())];
        let mut add = |label: &'static str, text: Option<&String>| {
            if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                out.push((label, text.clone()));
            }
        };
        add("Nome de exibição", self.global_name.as_ref());
        add("Apelido", self.nick.as_ref());
        if let Some(r) = &self.roblox {
            add("Nome no Roblox", Some(&r.name));
            add("Nome de exibição no Roblox", Some(&r.display_name));
            add("Bio do Roblox", Some(&r.bio));
        }
        out
    }

    /// (rotulo, chave do cache, URL) das imagens do Discord.
    fn discord_images(&self) -> Vec<(&'static str, String, String)> {
        let uid = self.user_id.get();
        let mut out = Vec::new();
        if let Some(hash) = &self.avatar {
            out.push((
                "Avatar do Discord",
                image_key("avatar", hash),
                format!("https://cdn.discordapp.com/avatars/{uid}/{hash}.png?size=256"),
            ));
        }
        if let Some(hash) = &self.guild_avatar {
            out.push((
                "Avatar do servidor",
                image_key("avatar-servidor", hash),
                format!(
                    "https://cdn.discordapp.com/guilds/{}/users/{uid}/avatars/{hash}.png?size=256",
                    self.guild_id.get()
                ),
            ));
        }
        if let Some(hash) = &self.banner {
            out.push((
                "Banner do Discord",
                image_key("banner", hash),
                format!("https://cdn.discordapp.com/banners/{uid}/{hash}.png?size=512"),
            ));
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Entrada,
    Atualizacao,
    Varredura,
    Alistamento,
    Manual,
}

impl Trigger {
    pub fn label(self) -> &'static str {
        match self {
            Self::Entrada => "entrou no servidor",
            Self::Atualizacao => "mudou o perfil",
            Self::Varredura => "varredura diária",
            Self::Alistamento => "tentou se alistar",
            Self::Manual => "checagem manual",
        }
    }
}

#[derive(Clone)]
pub struct Finding {
    pub source: &'static str,
    pub key: String,
    pub verdict: Verdict,
    /// Texto grave: acao automatica sem olhar a confianca.
    pub grave: bool,
    pub url: Option<String>,
    /// A staff ja foi avisada deste achado.
    pub seen: bool,
}

#[derive(Default)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub checked: usize,
    pub vision: bool,
}

#[derive(Default)]
struct AutoOutcome {
    timed_out: bool,
    nick_reset: bool,
    dm_sent: bool,
    skipped: Option<String>,
}

// ------------------------------------------------------------------
// O servico
// ------------------------------------------------------------------

pub struct Moderation {
    cfg: ModerationConfig,
    guilds: Vec<u64>,
    /// Fala com o llama-server no loopback (o `http::client` recusa loopback).
    model: reqwest::Client,
    /// Downloads de CDN e APIs do ROBLOX, com a protecao contra IP interno.
    cdn: reqwest::Client,
    /// No maximo uma chamada ao modelo por vez.
    gate: Semaphore,
    waiting: AtomicUsize,
    health: Mutex<Option<(Instant, bool)>>,
    busy: Mutex<HashSet<u64>>,
    last_sweep: Mutex<Option<DateTime<Utc>>>,
}

static INSTANCE: OnceLock<Arc<Moderation>> = OnceLock::new();

pub fn get() -> Option<&'static Arc<Moderation>> {
    INSTANCE.get()
}

/// None quando a secao falta ou esta desligada.
pub fn init(
    cfg: Option<&ModerationConfig>,
    guilds: &[u64],
    cdn: reqwest::Client,
) -> Option<&'static Arc<Moderation>> {
    let cfg = cfg.filter(|c| c.enabled)?;
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(key) = cfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        && let Ok(mut value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
    {
        value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    let model = reqwest::Client::builder()
        .timeout(MODEL_TIMEOUT)
        .default_headers(headers)
        .build()
        .unwrap_or_default();
    if cfg.admin_user_ids.is_empty() {
        warn!("moderation.adminUserIds vazio: ninguem pode usar o /moderacao nem os botoes");
    }
    let me = Arc::new(Moderation {
        cfg: cfg.clone(),
        guilds: guilds.to_vec(),
        model,
        cdn,
        gate: Semaphore::new(1),
        waiting: AtomicUsize::new(0),
        health: Mutex::new(None),
        busy: Mutex::new(HashSet::new()),
        last_sweep: Mutex::new(None),
    });
    let _ = INSTANCE.set(me);
    INSTANCE.get()
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: Option<String>,
}

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn build_prompt(rules: &str, examples: &[Example]) -> String {
    let mut text = format!(
        "Você modera imagens de perfil de um servidor de Discord de uma comunidade de Roblox. \
         Classifique a imagem em UMA categoria: ok, sugestivo, explicito ou odio. Responda SOMENTE \
         com JSON em uma linha, sem texto fora dele: \
         {{\"categoria\":\"ok|sugestivo|explicito|odio\",\"motivo\":\"frase curta\",\"confianca\":0.0}}. \
         confianca vai de 0 a 1. Na dúvida entre ok e sugestivo, escolha sugestivo; só use explicito \
         ou odio quando estiver claro.\n\nRegras:\n{}",
        truncate(rules, MAX_RULES_CHARS)
    );
    if !examples.is_empty() {
        text.push_str("\n\nCasos já revisados pela staff:\n");
        for ex in examples {
            let line = truncate(&ex.reason.replace('\n', " "), 120);
            if ex.false_positive {
                text.push_str(&format!(
                    "- era ok (a IA tinha dito {}): {line}\n",
                    ex.category.label()
                ));
            } else {
                text.push_str(&format!("- confirmado {}: {line}\n", ex.category.label()));
            }
        }
    }
    text
}

impl Moderation {
    pub fn is_admin(&self, user_id: u64) -> bool {
        is_admin(&self.cfg.admin_user_ids, user_id)
    }

    fn watches(&self, guild: serenity::GuildId) -> bool {
        self.guilds.is_empty() || self.guilds.contains(&guild.get())
    }

    /// O servico de visao responde? Resultado vale por um minuto. Fora do ar, so
    /// o texto roda (um aviso no log na virada).
    async fn vision_up(&self) -> bool {
        if let Some((at, up)) = *lock_mutex(&self.health)
            && at.elapsed() < HEALTH_TTL
        {
            return up;
        }
        let base = self.cfg.endpoint.trim_end_matches('/');
        let up = self
            .model
            .get(format!("{base}/health"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        let before = lock_mutex(&self.health)
            .replace((Instant::now(), up))
            .map(|(_, up)| up);
        if before != Some(up) {
            if up {
                info!("moderacao: servico de visao no ar");
            } else {
                warn!(
                    "moderacao: servico de visao fora do ar em {base}; so o filtro de texto roda"
                );
            }
        }
        up
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") {
            return Err("URL de imagem sem https".to_owned());
        }
        let mut response = self
            .cdn
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.without_url().to_string())?;
        if response
            .content_length()
            .is_some_and(|l| l as usize > MAX_IMAGE)
        {
            return Err("imagem grande demais".to_owned());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            if body.len() + chunk.len() > MAX_IMAGE {
                return Err("imagem grande demais".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn ask_model(
        &self,
        rules: &str,
        examples: &[Example],
        label: &str,
        png: &[u8],
    ) -> Result<Verdict, String> {
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_QUEUE {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err("fila do modelo cheia".to_owned());
        }
        let permit = self.gate.acquire().await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        let _permit = permit.map_err(|e| e.to_string())?;

        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        );
        let body = json!({
            "messages": [
                { "role": "system", "content": build_prompt(rules, examples) },
                { "role": "user", "content": [
                    { "type": "text", "text": format!("Imagem: {label}. Classifique.") },
                    { "type": "image_url", "image_url": { "url": data_url } },
                ] },
            ],
            "temperature": 0,
            "max_tokens": 200,
            "stream": false,
        });
        let base = self.cfg.endpoint.trim_end_matches('/');
        let response = self
            .model
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.without_url().to_string())?;
        let completion: Completion = response
            .json()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let text = completion
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .unwrap_or_default();
        Ok(parse_verdict(&text))
    }

    async fn classify(
        &self,
        rules: &str,
        examples: &[Example],
        label: &str,
        url: &str,
    ) -> Result<Verdict, String> {
        let png = self.download(url).await?;
        self.ask_model(rules, examples, label, &png).await
    }

    pub async fn fetch_roblox(&self, id: u64) -> Option<RobloxProfile> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct User {
            name: String,
            #[serde(default)]
            display_name: String,
            #[serde(default)]
            description: Option<String>,
        }
        let user: User = self
            .cdn
            .get(format!("https://users.roblox.com/v1/users/{id}"))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        Some(RobloxProfile {
            id,
            name: user.name,
            display_name: user.display_name,
            bio: user.description.unwrap_or_default(),
        })
    }

    async fn roblox_thumb(&self, id: u64) -> Option<String> {
        #[derive(Deserialize)]
        struct Page {
            data: Vec<Thumb>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Thumb {
            image_url: Option<String>,
        }
        let url = format!(
            "https://thumbnails.roblox.com/v1/users/avatar?userIds={id}&size=420x420&format=Png&isCircular=false"
        );
        let page: Page = self
            .cdn
            .get(url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        page.data.into_iter().next()?.image_url
    }

    /// Texto primeiro, depois as imagens (so com o servico de visao no ar).
    async fn inspect(&self, s: &Subject) -> Report {
        let mut report = Report::default();
        for (source, text) in s.texts() {
            if !grave_hit(&text, &self.cfg.grave_terms) {
                continue;
            }
            let key = text_key(s.user_id.get(), source, &text);
            let cached = read_only(|st| st.verdicts.get(&key).cloned());
            if cached.as_ref().is_some_and(|e| e.category == Category::Ok) {
                continue;
            }
            report.findings.push(Finding {
                source,
                key,
                verdict: Verdict {
                    category: Category::Explicito,
                    reason: "ofensa grave no texto".to_owned(),
                    confidence: 1.0,
                },
                grave: true,
                url: None,
                seen: cached.is_some_and(|e| e.alerted),
            });
        }

        if !self.vision_up().await {
            return report;
        }
        report.vision = true;
        let mut images = s.discord_images();
        if let Some(r) = &s.roblox
            && let Some(url) = self.roblox_thumb(r.id).await
        {
            images.push(("Avatar 3D do Roblox", image_key("roblox", &url), url));
        }
        let rules = load_rules();
        let examples = read_only(|st| st.examples.clone());
        for (source, key, url) in images {
            report.checked += 1;
            let (verdict, seen) = match read_only(|st| st.verdicts.get(&key).cloned()) {
                Some(entry) => (entry.verdict(), entry.alerted),
                None => match self.classify(&rules, &examples, source, &url).await {
                    Ok(verdict) => {
                        with_store(|st| st.put(&key, &verdict));
                        (verdict, false)
                    }
                    Err(cause) => {
                        warn!(
                            "moderacao: {source} de {} nao foi checado: {cause}",
                            s.user_id
                        );
                        continue;
                    }
                },
            };
            if verdict.category == Category::Ok {
                continue;
            }
            report.findings.push(Finding {
                source,
                key,
                verdict,
                grave: false,
                url: Some(url),
                seen,
            });
        }
        report
    }

    /// O banner so vem de um GET do usuario; se nao vier, e ignorado.
    pub async fn run_check(
        &self,
        ctx: &serenity::Context,
        s: &mut Subject,
        banner: bool,
    ) -> Report {
        if banner
            && s.banner.is_none()
            && self.vision_up().await
            && let Ok(user) = ctx.http.get_user(s.user_id).await
        {
            s.banner = user.banner.as_ref().map(ToString::to_string);
        }
        self.inspect(s).await
    }

    pub async fn process(&self, ctx: &serenity::Context, mut s: Subject, trigger: Trigger) {
        if s.bot || !self.watches(s.guild_id) {
            return;
        }
        if !lock_mutex(&self.busy).insert(s.user_id.get()) {
            return;
        }
        self.process_inner(ctx, &mut s, trigger).await;
        lock_mutex(&self.busy).remove(&s.user_id.get());
    }

    async fn process_inner(&self, ctx: &serenity::Context, s: &mut Subject, trigger: Trigger) {
        let report = self
            .run_check(ctx, s, trigger != Trigger::Atualizacao)
            .await;
        let fresh: Vec<Finding> = report
            .findings
            .into_iter()
            .filter(|f| !f.seen && f.verdict.category != Category::Ok)
            .collect();
        if fresh.is_empty() {
            return;
        }
        let min = self.cfg.auto_min_confidence;
        let auto = fresh
            .iter()
            .any(|f| f.grave || decide(&f.verdict, min) == Action::Auto);
        let outcome = if auto {
            Some(self.auto_action(ctx, s, &fresh).await)
        } else {
            None
        };
        self.alert(ctx, s, trigger, &fresh, outcome.as_ref()).await;
    }

    async fn auto_action(
        &self,
        ctx: &serenity::Context,
        s: &Subject,
        fresh: &[Finding],
    ) -> AutoOutcome {
        let mut out = AutoOutcome::default();
        if self.is_admin(s.user_id.get()) {
            out.skipped = Some("é admin da moderação".to_owned());
            return out;
        }
        if let Some(why) = hierarchy_block(ctx, s) {
            out.skipped = Some(why.to_owned());
            return out;
        }

        let hours = self.cfg.auto_timeout_hours.clamp(1, 672);
        let until =
            serenity::Timestamp::from_unix_timestamp(Utc::now().timestamp() + hours as i64 * 3600);
        let Ok(until) = until else {
            out.skipped = Some("horário de timeout inválido".to_owned());
            return out;
        };
        let nick_grave = fresh.iter().any(|f| f.grave && f.source == "Apelido");
        let mut edit = serenity::EditMember::new()
            .disable_communication_until_datetime(until)
            .audit_log_reason("moderacao automatica de perfil");
        if nick_grave {
            edit = edit.nickname("");
        }
        match s.guild_id.edit_member(ctx, s.user_id, edit).await {
            Ok(_) => {
                out.timed_out = true;
                out.nick_reset = nick_grave;
            }
            Err(cause) => {
                warn!("moderacao: nao consegui agir em {}: {cause}", s.user_id);
                out.skipped = Some("o Discord recusou a ação".to_owned());
                return out;
            }
        }

        let text = format!(
            "Seu perfil no servidor foi sinalizado pela moderação automática ({}). \
             Você ficou em silêncio por {hours} h{}. Troque o que for preciso; \
             a staff pode revisar se foi engano.",
            reason_summary(fresh),
            if nick_grave {
                " e seu apelido foi removido"
            } else {
                ""
            },
        );
        let sent = async {
            let dm = s.user_id.create_dm_channel(ctx).await?;
            dm.id
                .send_message(
                    ctx,
                    serenity::CreateMessage::new()
                        .content(text)
                        .allowed_mentions(serenity::CreateAllowedMentions::new()),
                )
                .await
        }
        .await;
        out.dm_sent = sent.is_ok();
        out
    }

    async fn alert(
        &self,
        ctx: &serenity::Context,
        s: &Subject,
        trigger: Trigger,
        fresh: &[Finding],
        outcome: Option<&AutoOutcome>,
    ) {
        // Marca antes de enviar: canal quebrado nao pode repetir a cada evento.
        let items: Vec<(String, Verdict)> = fresh
            .iter()
            .map(|f| (f.key.clone(), f.verdict.clone()))
            .collect();
        let auto = outcome.is_some_and(|o| o.timed_out);
        let keys: Vec<String> = items.iter().map(|(k, _)| k.clone()).collect();
        let id = format!(
            "{:016x}",
            fnv(&format!(
                "{}|{}|{}",
                s.user_id,
                keys.join("|"),
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ))
        );
        with_store(|st| {
            st.mark_alerted(&items);
            st.add_alert(AlertRec {
                id: id.clone(),
                guild_id: s.guild_id.get(),
                user_id: s.user_id.get(),
                keys,
                auto,
            });
        });

        if self.cfg.alert_channel_id == 0 {
            return;
        }
        let mut embed = serenity::CreateEmbed::new()
            .title(if outcome.is_some() {
                "Moderação: ação automática"
            } else {
                "Moderação: perfil para revisar"
            })
            .description(format!(
                "<@{}> (`{}`, `{}`) {}.",
                s.user_id,
                escape_markdown(&s.username),
                s.user_id,
                trigger.label()
            ))
            .colour(if outcome.is_some() {
                embeds::ERROR_COLOUR
            } else {
                serenity::Colour::ORANGE
            });
        for f in fresh.iter().take(8) {
            let mut value = format!(
                "{} ({:.0}%): {}",
                f.verdict.category.label(),
                f.verdict.confidence * 100.0,
                escape_markdown(&truncate(&f.verdict.reason, 200))
            );
            if let Some(url) = &f.url {
                value.push_str(&format!("\n||{url}||"));
            }
            embed = embed.field(f.source, truncate(&value, 1000), false);
        }
        if let Some(o) = outcome {
            let mut lines = Vec::new();
            if o.timed_out {
                lines.push(format!(
                    "Silêncio de {} h aplicado.",
                    self.cfg.auto_timeout_hours.clamp(1, 672)
                ));
            }
            if o.nick_reset {
                lines.push("Apelido removido.".to_owned());
            }
            if o.timed_out {
                lines.push(
                    if o.dm_sent {
                        "DM enviada."
                    } else {
                        "DM não enviada."
                    }
                    .to_owned(),
                );
            }
            if let Some(why) = &o.skipped {
                lines.push(format!("Ação não aplicada: {why}."));
            }
            embed = embed.field("Ação", lines.join("\n"), false);
        }

        let message = serenity::CreateMessage::new()
            .embed(embed)
            .components(buttons(s.user_id.get(), &id, auto, true))
            .allowed_mentions(serenity::CreateAllowedMentions::new());
        if let Err(cause) = serenity::ChannelId::new(self.cfg.alert_channel_id)
            .send_message(ctx, message)
            .await
        {
            warn!("moderacao: alerta nao enviado: {cause}");
        }
    }

    /// Embed da checagem manual (/moderacao checar).
    pub fn report_embed(&self, s: &Subject, report: &Report) -> serenity::CreateEmbed {
        let mut embed = serenity::CreateEmbed::new()
            .title("Moderação: checagem")
            .colour(if report.findings.is_empty() {
                serenity::Colour::DARK_GREEN
            } else {
                serenity::Colour::ORANGE
            })
            .description(format!(
                "<@{}>: {} imagem(ns) checada(s); {}.",
                s.user_id,
                report.checked,
                if report.vision {
                    "serviço de visão no ar"
                } else {
                    "serviço de visão fora do ar, só o texto foi checado"
                }
            ));
        if report.findings.is_empty() {
            return embed.field("Resultado", "Nada de errado.", false);
        }
        for f in report.findings.iter().take(8) {
            let mut value = format!(
                "{} ({:.0}%): {}",
                f.verdict.category.label(),
                f.verdict.confidence * 100.0,
                escape_markdown(&truncate(&f.verdict.reason, 200))
            );
            if let Some(url) = &f.url {
                value.push_str(&format!("\n||{url}||"));
            }
            embed = embed.field(f.source, truncate(&value, 1000), false);
        }
        embed
    }

    pub async fn status(&self) -> Vec<(&'static str, String)> {
        let (verdicts, examples) = read_only(|st| (st.verdicts.len(), st.examples.len()));
        let last = lock_mutex(&self.last_sweep).map_or_else(
            || "ainda não rodou".to_owned(),
            |t| format!("<t:{}:R>", t.timestamp()),
        );
        vec![
            (
                "Serviço de visão",
                if self.vision_up().await {
                    "no ar"
                } else {
                    "fora do ar"
                }
                .to_owned(),
            ),
            ("Veredictos em cache", verdicts.to_string()),
            ("Exemplos no prompt", format!("{examples}/{MAX_EXAMPLES}")),
            ("Regras", rules_list().len().to_string()),
            (
                "Fila do modelo",
                self.waiting.load(Ordering::SeqCst).to_string(),
            ),
            ("Última varredura", last),
            ("Varredura a cada", format!("{} h", self.cfg.sweep_hours)),
            (
                "Canal de alertas",
                if self.cfg.alert_channel_id == 0 {
                    "não definido"
                } else {
                    "definido"
                }
                .to_owned(),
            ),
            (
                "Admins da moderação",
                self.cfg.admin_user_ids.len().to_string(),
            ),
        ]
    }

    /// Varredura lenta: um membro por vez, direto do REST. Quem ja esta no
    /// cache nao volta para o modelo.
    pub fn spawn_sweep(self: &Arc<Self>, ctx: serenity::Context) {
        if self.cfg.sweep_hours == 0 {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(300)).await;
            let mut tick = tokio::time::interval(Duration::from_secs(me.cfg.sweep_hours * 3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                me.sweep(&ctx).await;
            }
        });
    }

    async fn sweep(&self, ctx: &serenity::Context) {
        for &guild in &self.guilds {
            let guild = serenity::GuildId::new(guild);
            let mut after: Option<serenity::UserId> = None;
            loop {
                let page = match guild.members(ctx, Some(1000), after).await {
                    Ok(page) => page,
                    Err(cause) => {
                        warn!("moderacao: varredura nao leu os membros de {guild}: {cause}");
                        break;
                    }
                };
                let Some(last) = page.last().map(|m| m.user.id) else {
                    break;
                };
                for member in &page {
                    self.process(ctx, Subject::from_member(member), Trigger::Varredura)
                        .await;
                    tokio::time::sleep(SWEEP_PAUSE).await;
                }
                if page.len() < 1000 {
                    break;
                }
                after = Some(last);
            }
        }
        *lock_mutex(&self.last_sweep) = Some(Utc::now());
        info!("moderacao: varredura concluida");
    }
}

fn reason_summary(fresh: &[Finding]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for f in fresh {
        let part = if f.grave {
            "ofensa grave no nome, apelido ou bio"
        } else {
            match f.verdict.category {
                Category::Explicito => "imagem de perfil explícita",
                Category::Odio => "imagem de perfil com conteúdo de ódio",
                _ => "perfil inadequado",
            }
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    parts.join(", ")
}

/// Por que o bot nao pode agir nessa pessoa, ou None se pode.
fn hierarchy_block(ctx: &serenity::Context, s: &Subject) -> Option<&'static str> {
    let Some(guild) = ctx.cache.guild(s.guild_id) else {
        return Some("sem dados do servidor no cache");
    };
    if guild.owner_id == s.user_id {
        return Some("é o dono do servidor");
    }
    let top = |roles: &[serenity::RoleId]| {
        roles
            .iter()
            .filter_map(|r| guild.roles.get(r))
            .map(|r| r.position)
            .max()
            .unwrap_or(0)
    };
    let me = ctx.cache.current_user().id;
    let Some(bot) = guild.members.get(&me) else {
        return Some("bot fora do cache do servidor");
    };
    (top(&s.roles) >= top(&bot.roles)).then_some("cargo igual ou acima do bot")
}

fn buttons(
    user_id: u64,
    alert_id: &str,
    auto: bool,
    confirm: bool,
) -> Vec<serenity::CreateActionRow> {
    let id = |act: &str| format!("mod:{act}:{user_id}:{alert_id}");
    let mut row = Vec::new();
    if confirm {
        row.push(
            serenity::CreateButton::new(id("conf"))
                .label("Confirmar")
                .style(serenity::ButtonStyle::Success),
        );
    }
    row.push(
        serenity::CreateButton::new(id("fp"))
            .label("Falso positivo")
            .style(serenity::ButtonStyle::Secondary),
    );
    if auto {
        row.push(
            serenity::CreateButton::new(id("undo"))
                .label("Desfazer")
                .style(serenity::ButtonStyle::Danger),
        );
    }
    vec![serenity::CreateActionRow::Buttons(row)]
}

// ------------------------------------------------------------------
// Gatilhos
// ------------------------------------------------------------------

/// Roda em background: o handler do evento nunca espera o modelo.
fn spawn_process(ctx: &serenity::Context, subject: Subject, trigger: Trigger) {
    let Some(me) = get() else {
        return;
    };
    let me = Arc::clone(me);
    let ctx = ctx.clone();
    tokio::spawn(async move {
        me.process(&ctx, subject, trigger).await;
    });
}

pub fn on_member_add(ctx: &serenity::Context, member: &serenity::Member) {
    spawn_process(ctx, Subject::from_member(member), Trigger::Entrada);
}

pub fn on_member_update(ctx: &serenity::Context, event: &serenity::GuildMemberUpdateEvent) {
    spawn_process(ctx, Subject::from_update(event), Trigger::Atualizacao);
}

/// Portao do alistamento: Some(embed de recusa) quando o perfil nao e `ok`.
/// Servico de visao fora do ar nao barra ninguem; so o texto vale.
pub async fn enlist_gate(
    ctx: &serenity::Context,
    member: &serenity::Member,
    roblox_id: u64,
) -> Option<serenity::CreateEmbed> {
    let me = get()?;
    let run = async {
        let mut subject = Subject::from_member(member);
        subject.roblox = me.fetch_roblox(roblox_id).await;
        let report = me.run_check(ctx, &mut subject, true).await;
        (subject, report)
    };
    let Ok((subject, report)) = tokio::time::timeout(GATE_LIMIT, run).await else {
        warn!("moderacao: checagem do alistamento passou de {GATE_LIMIT:?}; liberada");
        return None;
    };
    let bad: Vec<Finding> = report
        .findings
        .into_iter()
        .filter(|f| f.verdict.category != Category::Ok)
        .collect();
    if bad.is_empty() {
        return None;
    }
    let fresh: Vec<Finding> = bad.iter().filter(|f| !f.seen).cloned().collect();
    if !fresh.is_empty() {
        me.alert(ctx, &subject, Trigger::Alistamento, &fresh, None)
            .await;
    }
    Some(embeds::error(
        "Alistamento negado - Perfil recusado",
        "O perfil (nome, avatar ou conta ROBLOX) não passou na moderação automática. \
         A staff foi avisada. Troque o que for preciso e tente de novo.",
    ))
}

/// Botoes do alerta (custom_id `mod:<acao>:<usuario>:<alerta>`). So admins.
pub async fn on_component(ctx: &serenity::Context, press: &serenity::ComponentInteraction) {
    let Some(me) = get() else {
        return;
    };
    let mut parts = press.data.custom_id.splitn(4, ':');
    let (Some("mod"), Some(act), Some(_), Some(alert_id)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return;
    };

    if !me.is_admin(press.user.id.get()) {
        let _ = press
            .create_response(
                ctx,
                serenity::CreateInteractionResponse::Message(
                    serenity::CreateInteractionResponseMessage::new()
                        .content("Você não está na lista de admins da moderação.")
                        .ephemeral(true),
                ),
            )
            .await;
        return;
    }

    let rec = match act {
        "conf" => with_store(|st| st.confirm(alert_id)),
        "fp" => with_store(|st| st.false_positive(alert_id)),
        "undo" => read_only(|st| st.alert(alert_id)),
        _ => return,
    };
    let Some(rec) = rec else {
        let _ = press
            .create_response(
                ctx,
                serenity::CreateInteractionResponse::Message(
                    serenity::CreateInteractionResponseMessage::new()
                        .content("Esse alerta não está mais no registro.")
                        .ephemeral(true),
                ),
            )
            .await;
        return;
    };

    // Falso positivo e Desfazer tiram o silencio que o bot pôs.
    let lifted = if rec.auto && act != "conf" {
        serenity::GuildId::new(rec.guild_id)
            .edit_member(
                ctx,
                serenity::UserId::new(rec.user_id),
                serenity::EditMember::new()
                    .enable_communication()
                    .audit_log_reason("moderacao: acao desfeita pela staff"),
            )
            .await
            .map_err(|e| warn!("moderacao: nao tirei o silencio de {}: {e}", rec.user_id))
            .is_ok()
    } else {
        false
    };

    let note = match act {
        "conf" => format!("Confirmado por {}", press.user.name),
        "fp" => format!("Falso positivo, marcado por {}", press.user.name),
        _ => format!("Desfeito por {}", press.user.name),
    };
    let note = if lifted {
        format!("{note} (silêncio removido)")
    } else {
        note
    };
    let mut message = serenity::CreateInteractionResponseMessage::new()
        .allowed_mentions(serenity::CreateAllowedMentions::new());
    if let Some(old) = press.message.embeds.first() {
        message = message.embed(
            serenity::CreateEmbed::from(old.clone()).footer(serenity::CreateEmbedFooter::new(note)),
        );
    }
    // Depois de Confirmar ainda cabem Falso positivo e Desfazer; o resto encerra.
    message = if act == "conf" {
        message.components(buttons(rec.user_id, alert_id, rec.auto, false))
    } else {
        message.components(vec![])
    };
    if let Err(cause) = press
        .create_response(
            ctx,
            serenity::CreateInteractionResponse::UpdateMessage(message),
        )
        .await
    {
        warn!("moderacao: nao atualizei o alerta: {cause}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(category: Category, confidence: f64) -> Verdict {
        Verdict {
            category,
            reason: String::new(),
            confidence,
        }
    }

    #[test]
    fn parse_json_valido() {
        let v = parse_verdict(r#"{"categoria":"explicito","motivo":"nudez","confianca":0.93}"#);
        assert_eq!(v.category, Category::Explicito);
        assert_eq!(v.reason, "nudez");
        assert!((v.confidence - 0.93).abs() < 1e-9);
    }

    #[test]
    fn parse_com_think_e_cerca() {
        let raw = "<think>hmm {\"categoria\":\"odio\"} talvez</think>\n```json\n{\"categoria\":\"ok\",\"motivo\":\"foto\",\"confianca\":0.9}\n```";
        let v = parse_verdict(raw);
        assert_eq!(v.category, Category::Ok);
        assert_eq!(v.reason, "foto");
    }

    #[test]
    fn parse_think_sem_abertura_e_texto_em_volta() {
        let v = parse_verdict(
            "pensando...</think>Resposta: {\"categoria\":\"sugestivo\",\"confianca\":0.6} fim",
        );
        assert_eq!(v.category, Category::Sugestivo);
        assert!((v.confidence - 0.6).abs() < 1e-9);
    }

    #[test]
    fn parse_aceita_acento_caixa_e_porcentagem() {
        let v = parse_verdict(r#"{"categoria":"Explícito","confianca":"90"}"#);
        assert_eq!(v.category, Category::Explicito);
        assert!((v.confidence - 0.9).abs() < 1e-9);
        assert_eq!(
            parse_verdict(r#"{"categoria":"ÓDIO"}"#).category,
            Category::Odio
        );
    }

    #[test]
    fn parse_lixo_e_indeterminado() {
        for raw in ["", "nao sei", "{quebrado", "<think>so pensei", "[1,2]"] {
            assert_eq!(
                parse_verdict(raw).category,
                Category::Indeterminado,
                "{raw}"
            );
        }
    }

    #[test]
    fn parse_campos_faltando() {
        let sem_categoria = parse_verdict(r#"{"motivo":"x","confianca":0.99}"#);
        assert_eq!(sem_categoria.category, Category::Indeterminado);
        let categoria_invalida = parse_verdict(r#"{"categoria":"talvez","confianca":0.99}"#);
        assert_eq!(categoria_invalida.category, Category::Indeterminado);
        let sem_confianca = parse_verdict(r#"{"categoria":"explicito"}"#);
        assert_eq!(sem_confianca.category, Category::Explicito);
        assert_eq!(sem_confianca.confidence, 0.0);
        // Sem confianca, nunca age sozinho.
        assert_eq!(decide(&sem_confianca, 0.85), Action::Alert);
    }

    #[test]
    fn decisao_por_categoria_e_confianca() {
        let min = 0.85;
        assert_eq!(decide(&verdict(Category::Ok, 1.0), min), Action::Nothing);
        assert_eq!(
            decide(&verdict(Category::Sugestivo, 1.0), min),
            Action::Alert
        );
        assert_eq!(
            decide(&verdict(Category::Explicito, 0.84), min),
            Action::Alert
        );
        assert_eq!(
            decide(&verdict(Category::Explicito, 0.85), min),
            Action::Auto
        );
        assert_eq!(decide(&verdict(Category::Odio, 0.5), min), Action::Alert);
        assert_eq!(decide(&verdict(Category::Odio, 0.99), min), Action::Auto);
        assert_eq!(
            decide(&verdict(Category::Indeterminado, 1.0), min),
            Action::Alert
        );
    }

    #[test]
    fn acha_a_n_word_disfarcada() {
        for text in [
            "nigger",
            "NIGGA",
            "niggas",
            "n1gg3r",
            "n!gg@",
            "nіgger",
            "ＮＩＧＧＥＲ",
            "n i g g e r",
            "n.i.g.g.a",
            "n-i-g-g-3-r",
            "ni\u{200b}gger",
            "niiiggger",
            "xX_nigga_Xx",
            "oi nigger!",
            "niga",
            "NiGgUh",
        ] {
            assert!(has_slur(text), "{text:?} deveria casar");
        }
    }

    #[test]
    fn nao_casa_palavra_comum() {
        for text in [
            "snigger",
            "niggle",
            "niggardly",
            "Niger",
            "Nigeria",
            "nigel",
            "night",
            "signal",
            "negro",
            "big ger",
            "a big e r",
            "ningen",
            "tigger",
            "Nigel and Niger visited Nigeria",
            "n i g e r",
            "",
        ] {
            assert!(!has_slur(text), "{text:?} nao deveria casar");
        }
    }

    #[test]
    fn termos_extras_usam_fronteira_de_palavra() {
        let extra = vec!["fascista".to_owned()];
        assert!(grave_hit("Fascista!", &extra));
        assert!(!grave_hit("antifascista", &extra));
        assert!(!grave_hit("normal", &extra));
    }

    #[test]
    fn permissao_so_por_id() {
        assert!(!is_admin(&[], 123));
        assert!(!is_admin(&[1, 2], 3));
        assert!(is_admin(&[1, 2], 2));
        assert!(!is_admin(&[0], 0));
    }

    #[test]
    fn chave_de_cache() {
        assert_eq!(image_key("avatar", "abc"), "avatar:abc");
        assert_ne!(image_key("avatar", "abc"), image_key("banner", "abc"));
        let a = text_key(1, "Apelido", "Nigger");
        assert_eq!(a, text_key(1, "Apelido", "NIGGER"));
        assert_ne!(a, text_key(2, "Apelido", "Nigger"));
        assert_ne!(a, text_key(1, "Bio do Roblox", "Nigger"));
        assert!(!a.contains("igger"));
    }

    fn subject() -> Subject {
        Subject {
            guild_id: serenity::GuildId::new(7),
            user_id: serenity::UserId::new(42),
            bot: false,
            username: "ana".to_owned(),
            global_name: None,
            nick: None,
            roles: vec![],
            avatar: Some("a_111".to_owned()),
            guild_avatar: Some("222".to_owned()),
            banner: Some("333".to_owned()),
            roblox: None,
        }
    }

    #[test]
    fn imagens_do_discord_viram_chaves_e_urls_png() {
        let images = subject().discord_images();
        let keys: Vec<&str> = images.iter().map(|(_, k, _)| k.as_str()).collect();
        assert_eq!(keys, ["avatar:a_111", "avatar-servidor:222", "banner:333"]);
        assert!(images[0].2.ends_with("/avatars/42/a_111.png?size=256"));
        assert!(images[1].2.contains("/guilds/7/users/42/avatars/222.png"));
        assert!(
            images
                .iter()
                .all(|(_, _, u)| u.starts_with("https://cdn.discordapp.com/"))
        );
    }

    #[test]
    fn cache_de_falso_positivo_e_exemplos() {
        let mut st = Store::default();
        let explicit = Verdict {
            category: Category::Explicito,
            reason: "nudez".to_owned(),
            confidence: 0.9,
        };
        st.put("avatar:x", &explicit);
        st.mark_alerted(&[("avatar:x".to_owned(), explicit.clone())]);
        st.add_alert(AlertRec {
            id: "id1".to_owned(),
            guild_id: 7,
            user_id: 42,
            keys: vec!["avatar:x".to_owned()],
            auto: true,
        });
        assert!(st.verdicts["avatar:x"].alerted);
        let rec = st.false_positive("id1").unwrap();
        assert!(rec.auto);
        assert_eq!(st.verdicts["avatar:x"].category, Category::Ok);
        assert!(st.examples[0].false_positive);
        assert!(st.false_positive("nao-existe").is_none());
    }

    #[test]
    fn exemplos_tem_teto() {
        let mut st = Store::default();
        for i in 0..MAX_EXAMPLES + 5 {
            st.add_example(Example {
                category: Category::Sugestivo,
                reason: i.to_string(),
                false_positive: false,
            });
        }
        assert_eq!(st.examples.len(), MAX_EXAMPLES);
        assert_eq!(st.examples[0].reason, "5");
    }

    #[test]
    fn regras_adicionar_e_remover() {
        let text = add_bullet(DEFAULT_RULES, "nada de gore");
        let list = bullets(&text);
        assert_eq!(*list.last().unwrap(), "nada de gore");
        let n = list.len();
        let (novo, tirada) = remove_bullet(&text, n).unwrap();
        assert_eq!(tirada, "nada de gore");
        assert_eq!(bullets(&novo).len(), n - 1);
        assert!(remove_bullet(&text, n + 1).is_none());
        assert!(remove_bullet(&text, 0).is_none());
    }

    #[test]
    fn prompt_leva_regras_e_exemplos() {
        let prompt = build_prompt(
            "- uniforme é permitido",
            &[Example {
                category: Category::Sugestivo,
                reason: "praia".to_owned(),
                false_positive: true,
            }],
        );
        assert!(prompt.contains("uniforme é permitido"));
        assert!(prompt.contains("era ok"));
        assert!(prompt.contains("SOMENTE"));
    }
}
