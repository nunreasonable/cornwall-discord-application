//! Moderacao de perfil em background. Texto (nome, apelido, bio do ROBLOX) e
//! checado sem IA; imagens (avatar, banner, avatar 3D do ROBLOX) vao a um
//! servico classificador local (ccore-vision), uma por vez: POST /classificar
//! devolve ok ou explicito. So conteudo explicito conta; sugestivo e ok. O
//! veredito fica em cache por hash da imagem em data/moderation-v2.json. Sem o
//! servico no ar, so o texto roda.
//!
//! Segunda passada: depois de um `ok`, POST /analisar (Qwen) le o texto da
//! imagem e aponta simbolo de odio. Texto grave vira proposta de punicao;
//! simbolo so vira aviso. Com o servico em CPU (503) a passada fica pendente
//! no cache e volta na varredura, no proximo evento ou quando o servico
//! volta para a GPU.
//!
//! O modo (observar, alertar) manda no que vai ao Discord; ver `split`. O bot
//! nunca pune sozinho: punicao so sai de uma proposta aprovada por um admin.

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use base64::Engine;
use chrono::{DateTime, Utc};
use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};
use unicode_normalization::UnicodeNormalization;

use crate::{
    blacklist::{contains_term, normalize},
    config::{Mode, ModerationConfig},
    dm,
    embeds::{self, escape_markdown, truncate},
};

// O v2 existe para nunca ler os veredictos errados do modelo antigo.
const STORE_PATH: &str = "data/moderation-v2.json";
const MAX_VERDICTS: usize = 5000;
const MAX_ALERTS: usize = 300;
const MAX_IMAGE: usize = 4 * 1024 * 1024;
/// Quantas imagens podem esperar o servico; passou disso, a checagem desiste.
const MAX_QUEUE: usize = 64;
const MODEL_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_TTL: Duration = Duration::from_secs(60);
const GATE_LIMIT: Duration = Duration::from_secs(120);
const SWEEP_PAUSE: Duration = Duration::from_millis(300);
/// Quantos itens o /moderacao status lista.
const TOP_CACHED: usize = 10;
/// Depois de um 503 (servico em CPU) a segunda passada espera um pouco.
const CPU_BACKOFF: Duration = Duration::from_secs(120);
/// Quantas passadas pendentes o recuperador faz de uma vez.
const CATCH_UP_MAX: usize = 500;
/// Tamanho maximo do texto de imagem no embed.
const SPOILER_MAX: usize = 300;

// ------------------------------------------------------------------
// Veredito
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Ok,
    Explicito,
}

impl Category {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Explicito => "explicit",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub category: Category,
    pub reason: String,
    /// Probabilidade de ser explicito, de 0 a 1.
    pub confidence: f64,
}

/// O que um achado pede ao Discord. Nenhum caso pune na hora.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Nothing,
    /// Aviso simples para a staff.
    Alert,
    /// Proposta de punicao: so vale depois do "Aplicar punicao" de um admin.
    Proposal,
}

/// Observar nunca pede nada. Alertar avisa; texto grave e imagem com confianca
/// de `min` para cima viram proposta de punicao.
pub fn decide(mode: Mode, verdict: &Verdict, grave: bool, min: f64) -> Action {
    if verdict.category == Category::Ok {
        return Action::Nothing;
    }
    match mode {
        Mode::Observar => Action::Nothing,
        Mode::Alertar if grave || verdict.confidence >= min => Action::Proposal,
        Mode::Alertar => Action::Alert,
    }
}

/// Como `decide`, mas simbolo de odio na imagem nunca passa de aviso.
pub fn decide_finding(mode: Mode, f: &Finding, min: f64) -> Action {
    match (&f.second, mode) {
        (Some(Second::Symbol(_)), Mode::Observar) => Action::Nothing,
        (Some(Second::Symbol(_)), Mode::Alertar) => Action::Alert,
        _ => decide(mode, &f.verdict, f.grave, min),
    }
}

/// Divide os achados novos em (propostas de punicao, avisos simples).
pub fn split(mode: Mode, fresh: &[Finding], min: f64) -> (Vec<Finding>, Vec<Finding>) {
    let mut proposals = Vec::new();
    let mut alerts = Vec::new();
    for f in fresh {
        match decide_finding(mode, f, min) {
            Action::Nothing => {}
            Action::Alert => alerts.push(f.clone()),
            Action::Proposal => proposals.push(f.clone()),
        }
    }
    (proposals, alerts)
}

/// O alistamento so recusa fora do modo observar.
pub fn gate_refuses(mode: Mode, has_findings: bool) -> bool {
    has_findings && mode != Mode::Observar
}

/// A resposta do /analisar.
#[derive(Deserialize)]
struct Analysis {
    #[serde(default)]
    texto: String,
    #[serde(default)]
    simbolo: bool,
    #[serde(default)]
    qual: String,
}

/// O que o servico respondeu na segunda passada.
#[derive(Debug, PartialEq)]
enum SecondReply {
    Done(SecondPass),
    /// 503: o servico esta em CPU; tentar mais tarde, sem cache.
    Busy,
    /// 404: o servico nao tem a segunda passada; tratar como desligada.
    Absent,
}

/// Le o status e o corpo do /analisar. Qualquer outro status e erro.
fn parse_second(status: u16, raw: &str, extra: &[String]) -> Result<SecondReply, String> {
    match status {
        200 => {
            let a: Analysis = serde_json::from_str(raw)
                .map_err(|e| format!("resposta do servico invalida: {e}"))?;
            Ok(SecondReply::Done(SecondPass::from_analysis(a, extra)))
        }
        503 => Ok(SecondReply::Busy),
        404 => Ok(SecondReply::Absent),
        other => Err(format!("segunda passada devolveu status {other}")),
    }
}

/// O servico saiu do modo CPU (hora de recuperar as passadas pendentes).
fn device_left_cpu(before: &str, now: &str) -> bool {
    before == "cpu" && !now.is_empty() && now != "cpu"
}

#[derive(Deserialize)]
struct Classification {
    categoria: String,
    confianca: f64,
    #[serde(default)]
    limiar: f64,
}

/// Le a resposta do /classificar. Categoria desconhecida e erro: nao entra no cache.
fn parse_classification(raw: &str) -> Result<Verdict, String> {
    let c: Classification =
        serde_json::from_str(raw).map_err(|e| format!("resposta do servico invalida: {e}"))?;
    let category = match normalize(&c.categoria).trim() {
        "ok" => Category::Ok,
        "explicito" => Category::Explicito,
        other => return Err(format!("categoria desconhecida: {}", truncate(other, 40))),
    };
    if !c.confianca.is_finite() {
        return Err("confianca invalida".to_owned());
    }
    Ok(Verdict {
        category,
        reason: format!(
            "classifier, threshold {:.2}%",
            c.limiar.clamp(0.0, 1.0) * 100.0
        ),
        confidence: c.confianca.clamp(0.0, 1.0),
    })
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

/// Resultado da segunda passada de uma imagem, guardado no cache para nao repetir.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SecondPass {
    /// O texto lido, so quando bateu no filtro grave (senao fica vazio).
    text: String,
    text_hit: bool,
    symbol: bool,
    /// Nome do simbolo.
    which: String,
    /// A staff ja foi avisada do texto / do simbolo.
    text_seen: bool,
    symbol_seen: bool,
    /// Falso positivo no texto: nao volta a pedir nada.
    text_cleared: bool,
    /// Decisao da staff sobre o simbolo: Some(true) confirmou, Some(false) falso positivo.
    symbol_review: Option<bool>,
}

impl SecondPass {
    fn from_analysis(a: Analysis, extra: &[String]) -> Self {
        let text_hit = grave_hit(&a.texto, extra);
        Self {
            text: if text_hit {
                truncate(&a.texto, 1000)
            } else {
                String::new()
            },
            text_hit,
            symbol: a.simbolo,
            which: if a.simbolo {
                truncate(a.qual.trim(), 100)
            } else {
                String::new()
            },
            ..Self::default()
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    category: Category,
    reason: String,
    confidence: f64,
    /// A staff ja foi avisada: nao repete o alerta a cada evento.
    alerted: bool,
    at: DateTime<Utc>,
    /// Onde a imagem esta, para o /moderacao status.
    #[serde(default)]
    url: Option<String>,
    /// Segunda passada (Qwen); None ate o servico responder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segunda: Option<SecondPass>,
}

impl Entry {
    fn new(verdict: &Verdict, url: Option<&str>) -> Self {
        Self {
            category: verdict.category,
            reason: verdict.reason.clone(),
            confidence: verdict.confidence,
            alerted: false,
            at: Utc::now(),
            url: url.map(str::to_owned),
            segunda: None,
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

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AlertRec {
    id: String,
    guild_id: u64,
    user_id: u64,
    keys: Vec<String>,
    /// A punicao foi aplicada por um admin (o botao Desfazer vale).
    #[serde(alias = "auto")]
    applied: bool,
    /// E uma proposta de punicao (botoes Aplicar, Falso positivo, Ignorar).
    proposal: bool,
    /// Um admin ja decidiu; evita clique duplo.
    resolved: bool,
    /// Tem texto grave (para a DM).
    grave: bool,
    /// Tem imagem explicita (para a DM).
    image: bool,
    /// O apelido tem o termo grave: a punicao zera o apelido.
    nick_grave: bool,
    /// Aviso de simbolo de odio na imagem (so aviso, nunca proposta).
    symbol: bool,
    /// Texto grave lido numa imagem (para a DM).
    image_text: bool,
}

enum Claim {
    Missing,
    Done,
    Got(AlertRec),
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Store {
    verdicts: BTreeMap<String, Entry>,
    alerts: Vec<AlertRec>,
}

impl Store {
    fn put(&mut self, key: &str, verdict: &Verdict, url: &str) {
        self.verdicts
            .insert(key.to_owned(), Entry::new(verdict, Some(url)));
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
                .or_insert_with(|| Entry::new(verdict, None))
                .alerted = true;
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

    fn alert_mut(&mut self, id: &str) -> Option<&mut AlertRec> {
        self.alerts.iter_mut().find(|a| a.id == id)
    }

    /// Pega a proposta para decidir. So o primeiro clique leva.
    fn claim(&mut self, id: &str) -> Claim {
        match self.alert_mut(id) {
            None => Claim::Missing,
            Some(rec) if rec.resolved => Claim::Done,
            Some(rec) => {
                rec.resolved = true;
                Claim::Got(rec.clone())
            }
        }
    }

    /// A punicao nao saiu: a proposta volta a ficar aberta.
    fn release(&mut self, id: &str) {
        if let Some(rec) = self.alert_mut(id) {
            rec.resolved = false;
        }
    }

    fn mark_applied(&mut self, id: &str) {
        if let Some(rec) = self.alert_mut(id) {
            rec.applied = true;
        }
    }

    /// As chaves do alerta passam a valer como ok. A confianca fica como o
    /// classificador deu, para a lista do status mostrar o que errou.
    fn false_positive(&mut self, id: &str) -> Option<AlertRec> {
        let rec = self.alert(id)?;
        for key in &rec.keys {
            if let Some(entry) = self.verdicts.get_mut(key) {
                entry.category = Category::Ok;
                entry.alerted = true;
                if let Some(seg) = entry.segunda.as_mut() {
                    if rec.symbol {
                        seg.symbol_review = Some(false);
                    }
                    if rec.image_text {
                        seg.text_cleared = true;
                    }
                }
            }
        }
        Some(rec)
    }

    /// Confirmar: o aviso segue valendo; num aviso de simbolo guarda a decisao.
    fn confirm(&mut self, id: &str) -> Option<AlertRec> {
        let rec = self.alert(id)?;
        if rec.symbol {
            for key in &rec.keys {
                if let Some(seg) = self.verdicts.get_mut(key).and_then(|e| e.segunda.as_mut()) {
                    seg.symbol_review = Some(true);
                }
            }
        }
        Some(rec)
    }

    /// Guarda a segunda passada, uma vez so por imagem.
    fn set_second(&mut self, key: &str, seg: &SecondPass) {
        if let Some(entry) = self.verdicts.get_mut(key)
            && entry.segunda.is_none()
        {
            entry.segunda = Some(seg.clone());
        }
    }

    /// A staff foi avisada do achado da segunda passada: nao repete.
    fn mark_second(&mut self, key: &str, kind: &Second) {
        if let Some(seg) = self.verdicts.get_mut(key).and_then(|e| e.segunda.as_mut()) {
            match kind {
                Second::Text(_) => seg.text_seen = true,
                Second::Symbol(_) => seg.symbol_seen = true,
            }
        }
    }

    /// (chave, URL) dos `ok` ainda sem segunda passada.
    fn pending_second(&self, n: usize) -> Vec<(String, String)> {
        self.verdicts
            .iter()
            .filter(|(_, e)| e.category == Category::Ok && e.segunda.is_none())
            .filter_map(|(k, e)| Some((k.clone(), e.url.clone()?)))
            .take(n)
            .collect()
    }

    /// (feitas, pendentes, simbolos, textos graves).
    fn second_counts(&self) -> (usize, usize, usize, usize) {
        let mut counts = (0, 0, 0, 0);
        for e in self.verdicts.values() {
            match &e.segunda {
                Some(seg) => {
                    counts.0 += 1;
                    counts.2 += usize::from(seg.symbol);
                    counts.3 += usize::from(seg.text_hit);
                }
                None if e.category == Category::Ok && e.url.is_some() => counts.1 += 1,
                None => {}
            }
        }
        counts
    }

    /// (ok, explicitos) entre os veredictos guardados.
    fn counts(&self) -> (usize, usize) {
        let explicit = self
            .verdicts
            .values()
            .filter(|e| e.category == Category::Explicito)
            .count();
        (self.verdicts.len() - explicit, explicit)
    }

    /// Imagens do cache com maior confianca primeiro.
    fn top(&self, n: usize) -> Vec<(&String, &Entry)> {
        let mut items: Vec<_> = self
            .verdicts
            .iter()
            .filter(|(_, e)| e.url.is_some())
            .collect();
        items.sort_by(|a, b| b.1.confidence.total_cmp(&a.1.confidence));
        items.truncate(n);
        items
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
            avatar: event.user.avatar.as_ref().map(ToString::to_string),
            guild_avatar: event.avatar.as_ref().map(ToString::to_string),
            banner: event.user.banner.as_ref().map(ToString::to_string),
            roblox: None,
        }
    }

    /// (chave estavel do cache, rotulo para a staff, texto).
    fn texts(&self) -> Vec<(&'static str, &'static str, String)> {
        let mut out = vec![("Nome de usuário", "Username", self.username.clone())];
        let mut add = |key: &'static str, label: &'static str, text: Option<&String>| {
            if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                out.push((key, label, text.clone()));
            }
        };
        add(
            "Nome de exibição",
            "Display name",
            self.global_name.as_ref(),
        );
        add("Apelido", "Nickname", self.nick.as_ref());
        if let Some(r) = &self.roblox {
            add("Nome no Roblox", "Roblox name", Some(&r.name));
            add(
                "Nome de exibição no Roblox",
                "Roblox display name",
                Some(&r.display_name),
            );
            add("Bio do Roblox", "Roblox bio", Some(&r.bio));
        }
        out
    }

    /// (rotulo, chave do cache, URL) das imagens do Discord.
    fn discord_images(&self) -> Vec<(&'static str, String, String)> {
        let images = [
            ("Discord avatar", "avatar", &self.avatar),
            ("Server avatar", "avatar-servidor", &self.guild_avatar),
            ("Discord banner", "banner", &self.banner),
        ];
        let mut out = Vec::new();
        for (label, kind, hash) in images {
            let Some(hash) = hash else { continue };
            let key = image_key(kind, hash);
            if let Some(url) = url_for_key(&key, self.guild_id.get(), self.user_id.get()) {
                out.push((label, key, url));
            }
        }
        out
    }
}

/// A URL da imagem a partir da chave do cache. None para chave de texto.
pub fn url_for_key(key: &str, guild_id: u64, user_id: u64) -> Option<String> {
    let (kind, id) = key.split_once(':')?;
    match kind {
        "avatar" => Some(format!(
            "https://cdn.discordapp.com/avatars/{user_id}/{id}.png?size=256"
        )),
        "avatar-servidor" => Some(format!(
            "https://cdn.discordapp.com/guilds/{guild_id}/users/{user_id}/avatars/{id}.png?size=256"
        )),
        "banner" => Some(format!(
            "https://cdn.discordapp.com/banners/{user_id}/{id}.png?size=512"
        )),
        "roblox" => id.starts_with("https://").then(|| id.to_owned()),
        _ => None,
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
            Self::Entrada => "joined the server",
            Self::Atualizacao => "changed their profile",
            Self::Varredura => "daily sweep",
            Self::Alistamento => "tried to enlist",
            Self::Manual => "manual check",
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
    /// Veio da segunda passada (texto ou simbolo na imagem).
    pub second: Option<Second>,
}

/// O que a segunda passada achou, com o dado para o embed.
#[derive(Clone, Debug, PartialEq)]
pub enum Second {
    /// Texto grave lido na imagem.
    Text(String),
    /// Possivel simbolo de odio, com o nome.
    Symbol(String),
}

impl Finding {
    /// Simbolo so avisa; o resto pode recusar o alistamento.
    pub fn blocks(&self) -> bool {
        !matches!(self.second, Some(Second::Symbol(_)))
    }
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
    /// Cargos que recebem a DM tambem em portugues.
    pt_roles: Vec<u64>,
    /// Fala com o servico de visao no loopback (o `http::client` recusa loopback).
    model: reqwest::Client,
    /// Downloads de CDN e APIs do ROBLOX, com a protecao contra IP interno.
    cdn: reqwest::Client,
    /// No maximo uma chamada ao servico por vez.
    gate: Semaphore,
    waiting: AtomicUsize,
    health: Mutex<Option<(Instant, bool)>>,
    busy: Mutex<HashSet<u64>>,
    last_sweep: Mutex<Option<DateTime<Utc>>>,
    /// Ultimo `device` que o /health informou ("cpu", "gpu"...).
    device: Mutex<String>,
    /// O /health diz que o Qwen esta carregado (true ate dizerem o contrario).
    second_ready: AtomicBool,
    /// O /analisar deu 404: segunda passada desligada.
    second_off: AtomicBool,
    /// O /analisar deu 503 ha pouco: nao insiste ate esse instante.
    second_busy: Mutex<Option<Instant>>,
    /// Ja tem um recuperador de passadas pendentes rodando.
    catching: AtomicBool,
}

static INSTANCE: OnceLock<Arc<Moderation>> = OnceLock::new();

pub fn get() -> Option<&'static Arc<Moderation>> {
    INSTANCE.get()
}

/// None quando a secao falta ou esta desligada.
pub fn init(
    cfg: Option<&ModerationConfig>,
    guilds: &[u64],
    pt_roles: &[u64],
    cdn: reqwest::Client,
) -> Option<&'static Arc<Moderation>> {
    let cfg = cfg.filter(|c| c.enabled)?;
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(key) =
        crate::config::resolve_api_key(cfg.api_key.as_deref(), cfg.api_key_file.as_deref())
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
    info!("moderacao: modo {}", cfg.mode.label());
    let me = Arc::new(Moderation {
        cfg: cfg.clone(),
        guilds: guilds.to_vec(),
        pt_roles: pt_roles.to_vec(),
        model,
        cdn,
        gate: Semaphore::new(1),
        waiting: AtomicUsize::new(0),
        health: Mutex::new(None),
        busy: Mutex::new(HashSet::new()),
        last_sweep: Mutex::new(None),
        device: Mutex::new(String::new()),
        second_ready: AtomicBool::new(true),
        second_off: AtomicBool::new(false),
        second_busy: Mutex::new(None),
        catching: AtomicBool::new(false),
    });
    let _ = INSTANCE.set(me);
    INSTANCE.get()
}

#[derive(Default, Deserialize)]
struct Health {
    #[serde(default)]
    device: String,
    #[serde(default)]
    qwen: Option<bool>,
}

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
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
        let response = self
            .model
            .get(format!("{base}/health"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok()
            .filter(|r| r.status().is_success());
        let up = response.is_some();
        let health = match response {
            Some(r) => r.json::<Health>().await.unwrap_or_default(),
            None => Health::default(),
        };
        let device = health.device.clone();
        if up {
            self.second_ready
                .store(health.qwen.unwrap_or(true), Ordering::SeqCst);
            if health.qwen == Some(true) {
                self.second_off.store(false, Ordering::SeqCst);
            }
            let before = std::mem::replace(&mut *lock_mutex(&self.device), device.clone());
            if device_left_cpu(&before, &device)
                && let Some(me) = get()
            {
                info!("moderacao: servico saiu do modo CPU; recuperando segundas passadas");
                *lock_mutex(&self.second_busy) = None;
                tokio::spawn(Arc::clone(me).catch_up());
            }
        }
        let before = lock_mutex(&self.health)
            .replace((Instant::now(), up))
            .map(|(_, up)| up);
        if before != Some(up) {
            if up {
                info!("moderacao: servico de visao no ar (device: {device})");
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

    /// Entra na fila do servico (uma chamada por vez, para o modelo e o Qwen).
    async fn permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, String> {
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_QUEUE {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err("fila do servico cheia".to_owned());
        }
        let permit = self.gate.acquire().await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        permit.map_err(|e| e.to_string())
    }

    /// Segunda passada de uma imagem. Ok(None): ficou pendente (servico em
    /// CPU, sem Qwen ou desligada); nada vai para o cache.
    async fn second_pass(&self, url: &str) -> Result<Option<SecondPass>, String> {
        if self.second_off.load(Ordering::SeqCst) || !self.second_ready.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if lock_mutex(&self.second_busy).is_some_and(|until| Instant::now() < until) {
            return Ok(None);
        }
        let png = self.download(url).await?;
        let _permit = self.permit().await?;
        let body = json!({
            "imagem": base64::engine::general_purpose::STANDARD.encode(&png),
        });
        let base = self.cfg.endpoint.trim_end_matches('/');
        let response = self
            .model
            .post(format!("{base}/analisar"))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| e.without_url().to_string())?;
        match parse_second(status, &text, &self.cfg.grave_terms)? {
            SecondReply::Done(seg) => Ok(Some(seg)),
            SecondReply::Busy => {
                debug!("moderacao: servico em CPU; segunda passada fica pendente");
                *lock_mutex(&self.second_busy) = Some(Instant::now() + CPU_BACKOFF);
                Ok(None)
            }
            SecondReply::Absent => {
                if !self.second_off.swap(true, Ordering::SeqCst) {
                    info!("moderacao: servico sem segunda passada (404); desligada");
                }
                Ok(None)
            }
        }
    }

    /// Faz (ou le do cache) a segunda passada de uma imagem `ok` e devolve os achados.
    async fn second_findings(&self, source: &'static str, key: &str, url: &str) -> Vec<Finding> {
        let cached = read_only(|st| st.verdicts.get(key).and_then(|e| e.segunda.clone()));
        let seg = match cached {
            Some(seg) => seg,
            None => match self.second_pass(url).await {
                Ok(Some(seg)) => {
                    info!(
                        "moderacao: segunda passada de {key}: texto grave {}, simbolo {}",
                        seg.text_hit,
                        if seg.symbol {
                            seg.which.as_str()
                        } else {
                            "nao"
                        }
                    );
                    with_store(|st| st.set_second(key, &seg));
                    seg
                }
                Ok(None) => return Vec::new(),
                Err(cause) if cause.contains("404") => return Vec::new(),
                Err(cause) => {
                    warn!("moderacao: segunda passada de {key} falhou: {cause}");
                    return Vec::new();
                }
            },
        };
        second_to_findings(source, key, url, &seg)
    }

    /// Preenche so o cache das passadas pendentes; os avisos saem na proxima
    /// varredura ou evento (o cache nao guarda de quem e a imagem).
    async fn catch_up(self: Arc<Self>) {
        if self.catching.swap(true, Ordering::SeqCst) {
            return;
        }
        let pending = read_only(|st| st.pending_second(CATCH_UP_MAX));
        let mut done = 0;
        for (key, url) in &pending {
            match self.second_pass(url).await {
                Ok(Some(seg)) => {
                    with_store(|st| st.set_second(key, &seg));
                    done += 1;
                }
                Ok(None) => break,
                Err(cause) => debug!("moderacao: recuperar {key}: {cause}"),
            }
            tokio::time::sleep(SWEEP_PAUSE).await;
        }
        self.catching.store(false, Ordering::SeqCst);
        info!(
            "moderacao: {done} de {} segundas passadas pendentes recuperadas",
            pending.len()
        );
    }

    async fn classify(&self, url: &str) -> Result<Verdict, String> {
        let png = self.download(url).await?;
        let _permit = self.permit().await?;

        let body = json!({
            "imagem": base64::engine::general_purpose::STANDARD.encode(&png),
        });
        let base = self.cfg.endpoint.trim_end_matches('/');
        let text = self
            .model
            .post(format!("{base}/classificar"))
            .json(&body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.without_url().to_string())?
            .text()
            .await
            .map_err(|e| e.without_url().to_string())?;
        parse_classification(&text)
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
        for (key_id, source, text) in s.texts() {
            if !grave_hit(&text, &self.cfg.grave_terms) {
                continue;
            }
            let key = text_key(s.user_id.get(), key_id, &text);
            let cached = read_only(|st| st.verdicts.get(&key).cloned());
            if cached.as_ref().is_some_and(|e| e.category == Category::Ok) {
                continue;
            }
            report.findings.push(Finding {
                source,
                key,
                verdict: Verdict {
                    category: Category::Explicito,
                    reason: "serious offensive language in text".to_owned(),
                    confidence: 1.0,
                },
                grave: true,
                url: None,
                seen: cached.is_some_and(|e| e.alerted),
                second: None,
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
            images.push(("Roblox 3D avatar", image_key("roblox", &url), url));
        }
        for (source, key, url) in images {
            report.checked += 1;
            let (verdict, seen) = match read_only(|st| st.verdicts.get(&key).cloned()) {
                Some(entry) => (entry.verdict(), entry.alerted),
                None => match self.classify(&url).await {
                    Ok(verdict) => {
                        with_store(|st| st.put(&key, &verdict, &url));
                        (verdict, false)
                    }
                    // 404: a pessoa trocou a imagem antes do download; a nova
                    // chega por outro evento. Nao e erro.
                    Err(cause) if cause.contains("404") => {
                        debug!("moderacao: {source} de {} ja trocado (404)", s.user_id);
                        continue;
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
                let found = self.second_findings(source, &key, &url).await;
                report.findings.extend(found);
                continue;
            }
            report.findings.push(Finding {
                source,
                key,
                verdict,
                grave: false,
                url: Some(url),
                seen,
                second: None,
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
        self.notify(ctx, s, trigger, &fresh).await;
    }

    /// Manda as propostas e os avisos; no modo observar so escreve no log.
    async fn notify(
        &self,
        ctx: &serenity::Context,
        s: &Subject,
        trigger: Trigger,
        fresh: &[Finding],
    ) {
        let (proposals, alerts) = split(self.cfg.mode, fresh, self.cfg.auto_min_confidence);
        if proposals.is_empty() && alerts.is_empty() {
            log_observed(s.user_id.get(), fresh);
            return;
        }
        if !proposals.is_empty() {
            self.alert(ctx, s, trigger, &proposals, true).await;
        }
        // Simbolo vai num aviso so dele: os botoes guardam o feedback do simbolo.
        let (symbols, alerts): (Vec<Finding>, Vec<Finding>) = alerts
            .into_iter()
            .partition(|f| matches!(f.second, Some(Second::Symbol(_))));
        if !alerts.is_empty() {
            self.alert(ctx, s, trigger, &alerts, false).await;
        }
        if !symbols.is_empty() {
            self.alert(ctx, s, trigger, &symbols, false).await;
        }
    }

    /// A punicao de uma proposta aprovada: timeout, apelido e DM.
    async fn apply_punishment(&self, ctx: &serenity::Context, rec: &AlertRec) -> AutoOutcome {
        let mut out = AutoOutcome::default();
        let guild_id = serenity::GuildId::new(rec.guild_id);
        let user_id = serenity::UserId::new(rec.user_id);
        if self.is_admin(rec.user_id) {
            out.skipped = Some("is a moderation admin".to_owned());
            return out;
        }
        let Ok(member) = guild_id.member(ctx, user_id).await else {
            out.skipped = Some("the user is no longer in the server".to_owned());
            return out;
        };
        if let Some(why) = hierarchy_block(ctx, guild_id, user_id, &member.roles) {
            out.skipped = Some(why.to_owned());
            return out;
        }

        let hours = self.cfg.auto_timeout_hours.clamp(1, 672);
        let until =
            serenity::Timestamp::from_unix_timestamp(Utc::now().timestamp() + hours as i64 * 3600);
        let Ok(until) = until else {
            out.skipped = Some("invalid timeout time".to_owned());
            return out;
        };
        let nick_grave = rec.nick_grave;
        let mut edit = serenity::EditMember::new()
            .disable_communication_until_datetime(until)
            .audit_log_reason("moderacao de perfil: punicao aprovada pela staff");
        if nick_grave {
            edit = edit.nickname("");
        }
        match guild_id.edit_member(ctx, user_id, edit).await {
            Ok(_) => {
                out.timed_out = true;
                out.nick_reset = nick_grave;
            }
            Err(cause) => {
                warn!("moderacao: nao consegui agir em {}: {cause}", rec.user_id);
                out.skipped = Some("Discord refused the action".to_owned());
                return out;
            }
        }

        let en = format!(
            "Your profile in the server was flagged by automatic moderation ({}). \
             You were timed out for {hours} h{}. Change what is needed; \
             staff can review it if this was a mistake.",
            reason_summary(rec, false),
            if nick_grave {
                " and your nickname was removed"
            } else {
                ""
            },
        );
        let pt = format!(
            "Seu perfil no servidor foi sinalizado pela moderação automática ({}). \
             Você ficou em silêncio por {hours} h{}. Troque o que for preciso; \
             a staff pode revisar se foi engano.",
            reason_summary(rec, true),
            if nick_grave {
                " e seu apelido foi removido"
            } else {
                ""
            },
        );
        let text = dm::bilingual(
            &en,
            &pt,
            dm::wants_portuguese(&member.roles, &self.pt_roles),
        );
        let sent = async {
            let dm = user_id.create_dm_channel(ctx).await?;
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
        proposal: bool,
    ) {
        // Marca antes de enviar: canal quebrado nao pode repetir a cada evento.
        let items: Vec<(String, Verdict)> = fresh
            .iter()
            .filter(|f| f.second.is_none())
            .map(|f| (f.key.clone(), f.verdict.clone()))
            .collect();
        let keys: Vec<String> = fresh.iter().map(|f| f.key.clone()).collect();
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
            for f in fresh {
                if let Some(kind) = &f.second {
                    st.mark_second(&f.key, kind);
                }
            }
            st.add_alert(AlertRec {
                id: id.clone(),
                guild_id: s.guild_id.get(),
                user_id: s.user_id.get(),
                keys,
                proposal,
                grave: fresh.iter().any(|f| f.grave && f.second.is_none()),
                image: fresh.iter().any(|f| !f.grave && f.second.is_none()),
                nick_grave: nick_grave(fresh),
                symbol: fresh
                    .iter()
                    .any(|f| matches!(f.second, Some(Second::Symbol(_)))),
                image_text: fresh
                    .iter()
                    .any(|f| matches!(f.second, Some(Second::Text(_)))),
                ..AlertRec::default()
            });
        });

        let channel = if proposal && self.cfg.punish_review_channel_id != 0 {
            self.cfg.punish_review_channel_id
        } else {
            self.cfg.alert_channel_id
        };
        if channel == 0 {
            return;
        }
        let mut embed = serenity::CreateEmbed::new()
            .title(if proposal {
                "Moderation: punishment proposal"
            } else {
                "Moderation: profile to review"
            })
            .description(format!(
                "<@{}> (`{}`, `{}`) {}.",
                s.user_id,
                escape_markdown(&s.username),
                s.user_id,
                trigger.label()
            ))
            .colour(if proposal {
                embeds::ERROR_COLOUR
            } else {
                serenity::Colour::ORANGE
            });
        for f in fresh.iter().take(8) {
            embed = embed.field(f.source, finding_value(f), false);
        }
        if proposal {
            let mut lines = vec![format!(
                "{} h timeout",
                self.cfg.auto_timeout_hours.clamp(1, 672)
            )];
            if nick_grave(fresh) {
                lines.push("Nickname removed".to_owned());
            }
            lines.push("DM to the user".to_owned());
            embed = embed.field("If approved", lines.join("\n"), false);
        }

        let message = serenity::CreateMessage::new()
            .embed(embed)
            .components(if proposal {
                proposal_buttons(s.user_id.get(), &id, false)
            } else {
                buttons(s.user_id.get(), &id, true)
            })
            .allowed_mentions(serenity::CreateAllowedMentions::new());
        if let Err(cause) = serenity::ChannelId::new(channel)
            .send_message(ctx, message)
            .await
        {
            warn!("moderacao: alerta nao enviado: {cause}");
        }
    }

    /// Guarda as imagens do alerta em `feedbackDir/<label>/`, para treinar o
    /// classificador. O alerta so tem as chaves: a imagem vem do CDN de novo.
    async fn save_feedback(&self, rec: &AlertRec, label: &str) {
        for key in &rec.keys {
            let Some(url) = url_for_key(key, rec.guild_id, rec.user_id) else {
                continue;
            };
            let saved = match self.download(&url).await {
                Ok(bytes) => write_feedback(&self.cfg.feedback_dir, label, key, &bytes),
                Err(cause) => Err(cause),
            };
            match saved {
                Ok(()) => info!("moderacao: feedback {label} gravado ({key})"),
                Err(cause) => warn!("moderacao: feedback de {key} nao gravado: {cause}"),
            }
        }
    }

    /// Embed da checagem manual (/moderacao checar).
    pub fn report_embed(&self, s: &Subject, report: &Report) -> serenity::CreateEmbed {
        let mut embed = serenity::CreateEmbed::new()
            .title("Moderation: check")
            .colour(if report.findings.is_empty() {
                serenity::Colour::DARK_GREEN
            } else {
                serenity::Colour::ORANGE
            })
            .description(format!(
                "<@{}>: {} image(s) checked; {}.",
                s.user_id,
                report.checked,
                if report.vision {
                    "vision service up"
                } else {
                    "vision service down, only text was checked"
                }
            ));
        if report.findings.is_empty() {
            return embed.field("Result", "Nothing wrong.", false);
        }
        for f in report.findings.iter().take(8) {
            embed = embed.field(f.source, finding_value(f), false);
        }
        embed
    }

    pub async fn status(&self) -> Vec<(&'static str, String)> {
        let (ok, explicit) = read_only(Store::counts);
        let (done, pending, symbols, texts) = read_only(Store::second_counts);
        let last = lock_mutex(&self.last_sweep).map_or_else(
            || "not run yet".to_owned(),
            |t| format!("<t:{}:R>", t.timestamp()),
        );
        vec![
            (
                "Mode",
                match self.cfg.mode {
                    Mode::Observar => "observe",
                    Mode::Alertar => "alert",
                }
                .to_owned(),
            ),
            (
                "Vision service",
                if self.vision_up().await { "up" } else { "down" }.to_owned(),
            ),
            ("Cached verdicts", (ok + explicit).to_string()),
            ("Ok", ok.to_string()),
            ("Explicit", explicit.to_string()),
            ("Second pass done", done.to_string()),
            ("Second pass pending", pending.to_string()),
            ("Symbol hits", symbols.to_string()),
            ("Image text hits", texts.to_string()),
            (
                "Service queue",
                self.waiting.load(Ordering::SeqCst).to_string(),
            ),
            ("Last sweep", last),
            ("Sweep every", format!("{} h", self.cfg.sweep_hours)),
            (
                "Alert channel",
                if self.cfg.alert_channel_id == 0 {
                    "not set"
                } else {
                    "set"
                }
                .to_owned(),
            ),
            (
                "Moderation admins",
                self.cfg.admin_user_ids.len().to_string(),
            ),
        ]
    }

    /// Os itens do cache com maior confianca, um por linha, com a URL em spoiler.
    pub fn top_lines(&self) -> Vec<String> {
        read_only(|st| {
            st.top(TOP_CACHED)
                .into_iter()
                .filter_map(|(key, e)| {
                    let kind = key.split(':').next().unwrap_or_default();
                    Some(format!(
                        "{:.2}% {} `{kind}` ||{}||",
                        e.confidence * 100.0,
                        e.category.label(),
                        e.url.as_deref()?
                    ))
                })
                .collect()
        })
    }

    /// Varredura lenta: um membro por vez, direto do REST. Quem ja esta no
    /// cache nao volta para o servico.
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

/// Os achados de uma segunda passada: texto grave (proposta) e simbolo (so aviso).
fn second_to_findings(
    source: &'static str,
    key: &str,
    url: &str,
    seg: &SecondPass,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if seg.text_hit && !seg.text_cleared {
        out.push(Finding {
            source,
            key: key.to_owned(),
            verdict: Verdict {
                category: Category::Explicito,
                reason: "serious offensive language in image text".to_owned(),
                confidence: 1.0,
            },
            grave: true,
            url: Some(url.to_owned()),
            seen: seg.text_seen,
            second: Some(Second::Text(seg.text.clone())),
        });
    }
    if seg.symbol && seg.symbol_review != Some(false) {
        out.push(Finding {
            source,
            key: key.to_owned(),
            verdict: Verdict {
                category: Category::Explicito,
                reason: "possible hate symbol".to_owned(),
                confidence: 1.0,
            },
            grave: false,
            url: Some(url.to_owned()),
            seen: seg.symbol_seen,
            second: Some(Second::Symbol(seg.which.clone())),
        });
    }
    out
}

/// O alistamento recusa so se algum achado pode recusar (simbolo nao pode).
fn gate_blocked(mode: Mode, bad: &[Finding]) -> bool {
    gate_refuses(mode, bad.iter().any(Finding::blocks))
}

/// Texto lido da imagem em spoiler: uma linha, curto, sem `||` solto.
fn spoiler(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("||{}||", escape_markdown(&truncate(&line, SPOILER_MAX)))
}

/// O texto de um achado no embed, com a URL da imagem em spoiler.
fn finding_value(f: &Finding) -> String {
    let mut value = match &f.second {
        Some(Second::Text(text)) => format!("Text in image: {}", spoiler(text)),
        Some(Second::Symbol(which)) if which.is_empty() => "Possible hate symbol".to_owned(),
        Some(Second::Symbol(which)) => format!(
            "Possible hate symbol: {}",
            escape_markdown(&truncate(which, 100))
        ),
        None => format!(
            "{} ({:.2}%): {}",
            f.verdict.category.label(),
            f.verdict.confidence * 100.0,
            escape_markdown(&truncate(&f.verdict.reason, 200))
        ),
    };
    if let Some(url) = &f.url {
        value.push_str(&format!("\n||{url}||"));
    }
    truncate(&value, 1000)
}

/// O apelido tem o termo grave.
fn nick_grave(fresh: &[Finding]) -> bool {
    fresh
        .iter()
        .any(|f| f.grave && f.second.is_none() && f.source == "Nickname")
}

/// Rotulo da pasta de feedback para o clique da staff.
fn feedback_label(rec: &AlertRec, false_positive: bool) -> &'static str {
    match (rec.symbol, false_positive) {
        (true, true) => "sem-simbolo",
        (true, false) => "simbolo",
        (false, true) => "ok",
        (false, false) => "explicito",
    }
}

/// Os motivos da DM, em ingles ou em portugues.
fn reason_summary(rec: &AlertRec, portuguese: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if rec.grave {
        parts.push(if portuguese {
            "ofensa grave no nome, apelido ou bio"
        } else {
            "serious offensive language in name, nickname or bio"
        });
    }
    if rec.image_text {
        parts.push(if portuguese {
            "texto ofensivo grave em imagem de perfil"
        } else {
            "serious offensive text in a profile image"
        });
    }
    if rec.image {
        parts.push(if portuguese {
            "imagem de perfil explícita"
        } else {
            "explicit profile image"
        });
    }
    parts.join(", ")
}

/// Modo observar: so o log, com o usuario, a chave e a confianca.
fn log_observed(user_id: u64, findings: &[Finding]) {
    for f in findings {
        info!(
            "moderacao (observar): usuario {user_id} chave {} confianca {:.3}{}",
            f.key,
            f.verdict.confidence,
            match &f.second {
                Some(Second::Text(_)) => " (texto na imagem)",
                Some(Second::Symbol(_)) => " (simbolo)",
                None => "",
            }
        );
    }
}

/// Extensao pelos primeiros bytes; o CDN nem sempre devolve PNG.
fn image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "jpg"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "bin"
    }
}

/// `dir/<label>/<hash da chave>.<ext>`.
fn feedback_path(dir: &str, label: &str, key: &str, ext: &str) -> std::path::PathBuf {
    std::path::Path::new(dir)
        .join(label)
        .join(format!("{:016x}.{ext}", fnv(key)))
}

/// Pastas 0700 e arquivo 0600. Se a mesma imagem ja estava no outro rotulo
/// (alguem confirmou e depois marcou falso positivo), tira de la.
fn write_feedback(dir: &str, label: &str, key: &str, bytes: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let ext = image_ext(bytes);
    let path = feedback_path(dir, label, key, ext);
    let parent = path.parent().ok_or("caminho sem pasta")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| e.to_string())?;
    let name = path.to_str().ok_or("caminho invalido")?;
    write_atomic(name, bytes).map_err(|e| e.to_string())?;
    let other = match label {
        "ok" => "explicito",
        "simbolo" => "sem-simbolo",
        "sem-simbolo" => "simbolo",
        _ => "ok",
    };
    let _ = std::fs::remove_file(feedback_path(dir, other, key, ext));
    Ok(())
}

/// Por que o bot nao pode agir nessa pessoa, ou None se pode.
fn hierarchy_block(
    ctx: &serenity::Context,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    roles: &[serenity::RoleId],
) -> Option<&'static str> {
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return Some("no server data in cache");
    };
    if guild.owner_id == user_id {
        return Some("is the server owner");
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
        return Some("bot missing from the server cache");
    };
    (top(roles) >= top(&bot.roles)).then_some("role equal to or above the bot")
}

fn buttons(user_id: u64, alert_id: &str, confirm: bool) -> Vec<serenity::CreateActionRow> {
    let id = |act: &str| format!("mod:{act}:{user_id}:{alert_id}");
    let mut row = Vec::new();
    if confirm {
        row.push(
            serenity::CreateButton::new(id("conf"))
                .label("Confirm")
                .style(serenity::ButtonStyle::Success),
        );
    }
    row.push(
        serenity::CreateButton::new(id("fp"))
            .label("False positive")
            .style(serenity::ButtonStyle::Secondary),
    );
    vec![serenity::CreateActionRow::Buttons(row)]
}

/// Botoes da proposta de punicao; `disabled` depois que alguem decidiu.
fn proposal_buttons(
    user_id: u64,
    alert_id: &str,
    disabled: bool,
) -> Vec<serenity::CreateActionRow> {
    let id = |act: &str| format!("mod:{act}:{user_id}:{alert_id}");
    vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(id("pun"))
            .label("Apply punishment")
            .style(serenity::ButtonStyle::Danger)
            .disabled(disabled),
        serenity::CreateButton::new(id("fp"))
            .label("False positive")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(disabled),
        serenity::CreateButton::new(id("ign"))
            .label("Ignore")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(disabled),
    ])]
}

fn undo_button(user_id: u64, alert_id: &str) -> Vec<serenity::CreateActionRow> {
    vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(format!("mod:undo:{user_id}:{alert_id}"))
            .label("Undo")
            .style(serenity::ButtonStyle::Danger),
    ])]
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

/// Portao do alistamento: Some(embed de recusa) quando o perfil nao e `ok`
/// (no modo observar nunca recusa).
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
    let fresh: Vec<Finding> = bad.iter().filter(|f| !f.seen).cloned().collect();
    if !gate_blocked(me.cfg.mode, &bad) {
        // Observar so loga; no alertar um simbolo avisa a staff sem recusar.
        if me.cfg.mode == Mode::Observar {
            log_observed(subject.user_id.get(), &bad);
        } else if !fresh.is_empty() {
            me.notify(ctx, &subject, Trigger::Alistamento, &fresh).await;
        }
        return None;
    }
    if !fresh.is_empty() {
        me.notify(ctx, &subject, Trigger::Alistamento, &fresh).await;
    }
    Some(embeds::error(
        "Enlistment denied - Profile refused",
        "Your profile (name, avatar or ROBLOX account) did not pass automatic moderation. \
         The staff was notified. Change what is needed and try again.",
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
                        .content("You are not on the moderation admin list.")
                        .ephemeral(true),
                ),
            )
            .await;
        return;
    }

    if act == "pun"
        || act == "ign"
        || (act == "fp" && read_only(|st| st.alert(alert_id)).is_some_and(|r| r.proposal))
    {
        me.on_proposal(ctx, press, act, alert_id).await;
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
                        .content("This alert is no longer on record.")
                        .ephemeral(true),
                ),
            )
            .await;
        return;
    };

    // Baixar a imagem demora mais que os 3 s da interacao: roda a parte.
    if act != "undo" {
        let (me, rec) = (Arc::clone(me), rec.clone());
        let label = feedback_label(&rec, act == "fp");
        tokio::spawn(async move { me.save_feedback(&rec, label).await });
    }

    // Falso positivo e Desfazer tiram o silencio que o bot pôs.
    let lifted = if rec.applied && act != "conf" {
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
        "conf" => format!("Confirmed by {}", press.user.name),
        "fp" => format!("False positive, marked by {}", press.user.name),
        _ => format!("Undone by {}", press.user.name),
    };
    let note = if lifted {
        format!("{note} (timeout removed)")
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
    // Depois de Confirmar ainda cabe o Falso positivo; o resto encerra.
    message = if act == "conf" {
        message.components(buttons(rec.user_id, alert_id, false))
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

/// Ephemeral curta para quem clicou.
async fn reply_ephemeral(
    ctx: &serenity::Context,
    press: &serenity::ComponentInteraction,
    text: &str,
) {
    let _ = press
        .create_response(
            ctx,
            serenity::CreateInteractionResponse::Message(
                serenity::CreateInteractionResponseMessage::new()
                    .content(text)
                    .ephemeral(true),
            ),
        )
        .await;
}

/// O embed da proposta com a linha de resolucao (mencao sem ping).
fn resolved_embed(
    press: &serenity::ComponentInteraction,
    note: &str,
    extra: Option<String>,
) -> Option<serenity::CreateEmbed> {
    let mut embed = serenity::CreateEmbed::from(press.message.embeds.first()?.clone());
    if let Some(extra) = extra {
        embed = embed.field("Action", extra, false);
    }
    Some(embed.field("Resolution", note, false))
}

impl Moderation {
    /// Aplicar punicao, Falso positivo e Ignorar de uma proposta. Um clique so.
    async fn on_proposal(
        self: &Arc<Self>,
        ctx: &serenity::Context,
        press: &serenity::ComponentInteraction,
        act: &str,
        alert_id: &str,
    ) {
        let rec = match with_store(|st| st.claim(alert_id)) {
            Claim::Missing => {
                reply_ephemeral(ctx, press, "This alert is no longer on record.").await;
                return;
            }
            Claim::Done => {
                reply_ephemeral(ctx, press, "Already resolved.").await;
                return;
            }
            Claim::Got(rec) => rec,
        };
        let who = press.user.id;
        if act == "pun" {
            // Timeout e DM podem passar dos 3 s da interacao.
            let _ = press.defer(ctx).await;
            let out = self.apply_punishment(ctx, &rec).await;
            if !out.timed_out {
                with_store(|st| st.release(alert_id));
                let why = out
                    .skipped
                    .as_deref()
                    .unwrap_or("Discord refused the action");
                let _ = press
                    .create_followup(
                        ctx,
                        serenity::CreateInteractionResponseFollowup::new()
                            .content(format!("Punishment not applied: {why}."))
                            .ephemeral(true),
                    )
                    .await;
                return;
            }
            with_store(|st| st.mark_applied(alert_id));
            let mut edit = serenity::EditInteractionResponse::new()
                .components(undo_button(rec.user_id, alert_id))
                .allowed_mentions(serenity::CreateAllowedMentions::new());
            if let Some(embed) = resolved_embed(
                press,
                &format!("Punishment applied by <@{who}>"),
                Some(self.outcome_lines(&out)),
            ) {
                edit = edit.embed(embed);
            }
            if let Err(cause) = press.edit_response(ctx, edit).await {
                warn!("moderacao: nao atualizei a proposta: {cause}");
            }
            return;
        }

        let note = if act == "fp" {
            with_store(|st| st.false_positive(alert_id));
            let (me, rec) = (Arc::clone(self), rec.clone());
            tokio::spawn(async move { me.save_feedback(&rec, "ok").await });
            format!("False positive, marked by <@{who}>")
        } else {
            format!("Ignored by <@{who}>")
        };
        let mut message = serenity::CreateInteractionResponseMessage::new()
            .components(proposal_buttons(rec.user_id, alert_id, true))
            .allowed_mentions(serenity::CreateAllowedMentions::new());
        if let Some(embed) = resolved_embed(press, &note, None) {
            message = message.embed(embed);
        }
        if let Err(cause) = press
            .create_response(
                ctx,
                serenity::CreateInteractionResponse::UpdateMessage(message),
            )
            .await
        {
            warn!("moderacao: nao atualizei a proposta: {cause}");
        }
    }

    fn outcome_lines(&self, o: &AutoOutcome) -> String {
        let mut lines = vec![format!(
            "{} h timeout applied.",
            self.cfg.auto_timeout_hours.clamp(1, 672)
        )];
        if o.nick_reset {
            lines.push("Nickname removed.".to_owned());
        }
        lines.push(
            if o.dm_sent {
                "DM sent."
            } else {
                "DM not sent."
            }
            .to_owned(),
        );
        lines.join("\n")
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

    fn finding(category: Category, confidence: f64, grave: bool) -> Finding {
        Finding {
            source: "Avatar do Discord",
            key: "avatar:x".to_owned(),
            verdict: verdict(category, confidence),
            grave,
            url: None,
            seen: false,
            second: None,
        }
    }

    #[test]
    fn resposta_do_servico() {
        let v = parse_classification(r#"{"categoria":"explicito","confianca":0.93,"limiar":0.5}"#)
            .unwrap();
        assert_eq!(v.category, Category::Explicito);
        assert!((v.confidence - 0.93).abs() < 1e-9);
        assert!(v.reason.contains("50.00%"));
        let v =
            parse_classification(r#"{"categoria":"Ok","confianca":0.02,"limiar":0.5}"#).unwrap();
        assert_eq!(v.category, Category::Ok);
        let v = parse_classification(r#"{"categoria":"explícito","confianca":7}"#).unwrap();
        assert_eq!(v.category, Category::Explicito);
        assert_eq!(v.confidence, 1.0);
    }

    #[test]
    fn resposta_ruim_e_erro() {
        for raw in [
            "",
            "nao sei",
            "{quebrado",
            r#"{"categoria":"sugestivo","confianca":0.9}"#,
            r#"{"categoria":"odio","confianca":0.9}"#,
            r#"{"confianca":0.9}"#,
            r#"{"categoria":"ok"}"#,
        ] {
            assert!(parse_classification(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn decisao_por_modo() {
        let min = 0.85;
        let explicit = |c| verdict(Category::Explicito, c);
        assert_eq!(
            decide(Mode::Alertar, &verdict(Category::Ok, 1.0), true, min),
            Action::Nothing
        );
        assert_eq!(
            decide(Mode::Alertar, &explicit(0.84), false, min),
            Action::Alert
        );
        assert_eq!(
            decide(Mode::Alertar, &explicit(0.85), false, min),
            Action::Proposal
        );
        assert_eq!(
            decide(Mode::Alertar, &explicit(1.0), false, min),
            Action::Proposal
        );
        assert_eq!(
            decide(Mode::Alertar, &explicit(0.0), true, min),
            Action::Proposal
        );
    }

    #[test]
    fn observar_nunca_mexe_no_discord() {
        for category in [Category::Ok, Category::Explicito] {
            for confidence in [0.0, 0.5, 0.85, 1.0] {
                for grave in [false, true] {
                    let v = verdict(category, confidence);
                    assert_eq!(decide(Mode::Observar, &v, grave, 0.85), Action::Nothing);
                    let (p, a) =
                        split(Mode::Observar, &[finding(category, confidence, grave)], 0.0);
                    assert!(p.is_empty() && a.is_empty());
                }
            }
        }
        assert!(!gate_refuses(Mode::Observar, true));
    }

    #[test]
    fn nada_pune_na_hora() {
        // Toda combinacao cai em Nothing, Alert ou Proposal: o `match` sem
        // curinga quebra a compilacao se alguem criar uma acao automatica.
        for mode in [Mode::Observar, Mode::Alertar] {
            for category in [Category::Ok, Category::Explicito] {
                for confidence in [0.0, 0.84, 0.85, 1.0] {
                    for grave in [false, true] {
                        let v = verdict(category, confidence);
                        match decide(mode, &v, grave, 0.85) {
                            Action::Nothing | Action::Alert | Action::Proposal => {}
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn divide_propostas_e_avisos() {
        let items = [
            finding(Category::Explicito, 0.9, false),
            finding(Category::Explicito, 0.5, false),
            finding(Category::Explicito, 0.1, true),
        ];
        let (p, a) = split(Mode::Alertar, &items, 0.85);
        assert_eq!((p.len(), a.len()), (2, 1));
        assert!(gate_refuses(Mode::Alertar, true));
        assert!(!gate_refuses(Mode::Alertar, false));
    }

    #[test]
    fn clique_duplo_na_proposta() {
        let mut st = Store::default();
        st.add_alert(AlertRec {
            id: "p1".to_owned(),
            proposal: true,
            ..AlertRec::default()
        });
        assert!(matches!(st.claim("p1"), Claim::Got(_)));
        assert!(matches!(st.claim("p1"), Claim::Done));
        st.release("p1");
        assert!(matches!(st.claim("p1"), Claim::Got(_)));
        assert!(matches!(st.claim("nao-existe"), Claim::Missing));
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
    fn cache_de_falso_positivo() {
        let mut st = Store::default();
        let explicit = Verdict {
            category: Category::Explicito,
            reason: "x".to_owned(),
            confidence: 0.9,
        };
        st.put("avatar:x", &explicit, "https://cdn.discordapp.com/a.png");
        st.mark_alerted(&[("avatar:x".to_owned(), explicit.clone())]);
        st.add_alert(AlertRec {
            id: "id1".to_owned(),
            guild_id: 7,
            user_id: 42,
            keys: vec!["avatar:x".to_owned()],
            applied: true,
            ..AlertRec::default()
        });
        assert!(st.verdicts["avatar:x"].alerted);
        assert_eq!(st.counts(), (0, 1));
        let rec = st.false_positive("id1").unwrap();
        assert!(rec.applied);
        assert_eq!(st.verdicts["avatar:x"].category, Category::Ok);
        assert_eq!(st.verdicts["avatar:x"].confidence, 0.9);
        assert_eq!(st.counts(), (1, 0));
        assert!(st.false_positive("nao-existe").is_none());
    }

    #[test]
    fn top_do_cache_por_confianca() {
        let mut st = Store::default();
        for (i, c) in [0.2, 0.9, 0.5].into_iter().enumerate() {
            st.put(
                &format!("avatar:{i}"),
                &verdict(Category::Explicito, c),
                &format!("https://x/{i}"),
            );
        }
        st.mark_alerted(&[("texto:1:a:b".to_owned(), verdict(Category::Explicito, 1.0))]);
        let top = st.top(2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, "avatar:1");
        assert_eq!(top[1].0, "avatar:2");
    }

    #[test]
    fn url_pela_chave() {
        assert_eq!(
            url_for_key("avatar:a_1", 7, 42).unwrap(),
            "https://cdn.discordapp.com/avatars/42/a_1.png?size=256"
        );
        assert!(
            url_for_key("avatar-servidor:2", 7, 42)
                .unwrap()
                .contains("/guilds/7/users/42/avatars/2.png")
        );
        assert!(
            url_for_key("banner:3", 7, 42)
                .unwrap()
                .contains("/banners/42/3.png")
        );
        assert_eq!(
            url_for_key("roblox:https://t.rbxcdn.com/x", 7, 42).as_deref(),
            Some("https://t.rbxcdn.com/x")
        );
        assert!(url_for_key("roblox:http://x", 7, 42).is_none());
        assert!(url_for_key("texto:42:Apelido:abc", 7, 42).is_none());
    }

    #[test]
    fn feedback_grava_com_permissao_restrita() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ccore-fb-{}", std::process::id()));
        let dir_text = dir.to_str().unwrap();
        let png = b"\x89PNG\r\n\x1a\nresto";
        write_feedback(dir_text, "ok", "avatar:x", png).unwrap();
        let path = feedback_path(dir_text, "ok", "avatar:x", "png");
        assert_eq!(std::fs::read(&path).unwrap(), png);
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        // Mudou de ideia: a copia do outro rotulo some.
        write_feedback(dir_text, "explicito", "avatar:x", png).unwrap();
        assert!(!path.exists());
        assert!(feedback_path(dir_text, "explicito", "avatar:x", "png").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extensao_pelos_bytes() {
        assert_eq!(image_ext(b"\x89PNG1234"), "png");
        assert_eq!(image_ext(&[0xFF, 0xD8, 0xFF]), "jpg");
        assert_eq!(image_ext(b"GIF89a"), "gif");
        assert_eq!(image_ext(b"RIFF\0\0\0\0WEBPVP8 "), "webp");
        assert_eq!(image_ext(b"???"), "bin");
    }

    #[test]
    fn motivos_da_dm_nos_dois_idiomas() {
        let rec = AlertRec {
            grave: true,
            image: true,
            ..AlertRec::default()
        };
        assert_eq!(
            reason_summary(&rec, false),
            "serious offensive language in name, nickname or bio, explicit profile image"
        );
        assert!(reason_summary(&rec, true).starts_with("ofensa grave"));
    }

    fn second_finding(second: Second) -> Finding {
        let grave = matches!(second, Second::Text(_));
        Finding {
            grave,
            second: Some(second),
            ..finding(Category::Explicito, 1.0, grave)
        }
    }

    #[test]
    fn resposta_da_segunda_passada() {
        let extra = vec![];
        let ok = r#"{"texto":"oi","simbolo":false,"qual":""}"#;
        let SecondReply::Done(seg) = parse_second(200, ok, &extra).unwrap() else {
            panic!("deveria ser Done");
        };
        assert!(!seg.text_hit && !seg.symbol && seg.text.is_empty());
        let bad = r#"{"texto":"oi nigger","simbolo":true,"qual":"Sonnenrad"}"#;
        let SecondReply::Done(seg) = parse_second(200, bad, &extra).unwrap() else {
            panic!("deveria ser Done");
        };
        assert!(seg.text_hit && seg.symbol);
        assert_eq!(seg.which, "Sonnenrad");
        assert_eq!(
            parse_second(503, r#"{"erro":"cpu"}"#, &extra),
            Ok(SecondReply::Busy)
        );
        assert_eq!(parse_second(404, "", &extra), Ok(SecondReply::Absent));
        assert!(parse_second(500, "", &extra).is_err());
        assert!(parse_second(200, "{quebrado", &extra).is_err());
        let terms = vec!["fascista".to_owned()];
        let SecondReply::Done(seg) = parse_second(200, r#"{"texto":"Fascista"}"#, &terms).unwrap()
        else {
            panic!("deveria ser Done");
        };
        assert!(seg.text_hit);
    }

    #[test]
    fn texto_na_imagem_vira_proposta_e_simbolo_so_aviso() {
        let text = second_finding(Second::Text("x".to_owned()));
        let symbol = second_finding(Second::Symbol("x".to_owned()));
        assert_eq!(decide_finding(Mode::Alertar, &text, 0.85), Action::Proposal);
        // Nem com confianca 1.0 e limiar zero o simbolo vira proposta.
        for min in [0.0, 0.5, 1.0] {
            assert_eq!(decide_finding(Mode::Alertar, &symbol, min), Action::Alert);
            let (p, a) = split(Mode::Alertar, std::slice::from_ref(&symbol), min);
            assert!(p.is_empty() && a.len() == 1);
        }
        for f in [&text, &symbol] {
            assert_eq!(decide_finding(Mode::Observar, f, 0.0), Action::Nothing);
            let (p, a) = split(Mode::Observar, std::slice::from_ref(f), 0.0);
            assert!(p.is_empty() && a.is_empty());
        }
        assert!(!nick_grave(&[text]));
    }

    #[test]
    fn alistamento_com_segunda_passada() {
        let text = second_finding(Second::Text("x".to_owned()));
        let symbol = second_finding(Second::Symbol("x".to_owned()));
        assert!(gate_blocked(Mode::Alertar, std::slice::from_ref(&text)));
        assert!(!gate_blocked(Mode::Alertar, std::slice::from_ref(&symbol)));
        assert!(gate_blocked(Mode::Alertar, &[symbol.clone(), text.clone()]));
        assert!(!gate_blocked(Mode::Observar, &[text, symbol]));
        assert!(!gate_blocked(Mode::Alertar, &[]));
    }

    #[test]
    fn achados_da_segunda_passada_e_decisao_da_staff() {
        let seg = SecondPass {
            text: "oi".to_owned(),
            text_hit: true,
            symbol: true,
            which: "x".to_owned(),
            ..SecondPass::default()
        };
        assert_eq!(
            second_to_findings("Discord avatar", "avatar:x", "https://u", &seg).len(),
            2
        );

        let mut st = Store::default();
        st.put("avatar:x", &verdict(Category::Ok, 0.0), "https://u");
        st.set_second("avatar:x", &seg);
        // So a primeira gravacao vale: nunca repete.
        st.set_second("avatar:x", &SecondPass::default());
        assert!(st.verdicts["avatar:x"].segunda.as_ref().unwrap().symbol);
        assert_eq!(st.second_counts(), (1, 0, 1, 1));
        st.mark_second("avatar:x", &Second::Symbol(String::new()));
        st.add_alert(AlertRec {
            id: "s1".to_owned(),
            keys: vec!["avatar:x".to_owned()],
            symbol: true,
            ..AlertRec::default()
        });
        st.confirm("s1");
        let cached = st.verdicts["avatar:x"].segunda.clone().unwrap();
        assert!(cached.symbol_seen && cached.symbol_review == Some(true));
        st.false_positive("s1");
        let cached = st.verdicts["avatar:x"].segunda.clone().unwrap();
        assert_eq!(cached.symbol_review, Some(false));
        assert!(!cached.text_cleared);
        // Falso positivo no simbolo tira o achado; o texto grave continua.
        let found = second_to_findings("Discord avatar", "avatar:x", "https://u", &cached);
        assert_eq!(found.len(), 1);
        assert!(found[0].blocks());
    }

    #[test]
    fn segunda_passada_pendente_e_contagem() {
        let mut st = Store::default();
        st.put("avatar:a", &verdict(Category::Ok, 0.0), "https://a");
        st.put("avatar:b", &verdict(Category::Explicito, 0.9), "https://b");
        st.put("avatar:c", &verdict(Category::Ok, 0.0), "https://c");
        st.set_second("avatar:c", &SecondPass::default());
        assert_eq!(
            st.pending_second(10),
            vec![("avatar:a".to_owned(), "https://a".to_owned())]
        );
        assert_eq!(st.second_counts(), (1, 1, 0, 0));
    }

    #[test]
    fn cache_antigo_sem_segunda_carrega() {
        let old = r#"{"verdicts":{"avatar:x":{"category":"ok","reason":"r","confidence":0.1,
            "alerted":false,"at":"2026-12-01T00:00:00Z","url":"https://u"}},"alerts":[]}"#;
        let st: Store = serde_json::from_str(old).unwrap();
        assert!(st.verdicts["avatar:x"].segunda.is_none());
        // E sem o campo novo ao gravar de volta.
        assert!(!serde_json::to_string(&st).unwrap().contains("segunda"));
        let with = Entry {
            segunda: Some(SecondPass {
                symbol: true,
                ..SecondPass::default()
            }),
            ..st.verdicts["avatar:x"].clone()
        };
        let back: Entry = serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(back.segunda, with.segunda);
        // Campos novos faltando dentro de `segunda` tambem tem padrao.
        let partial: SecondPass = serde_json::from_str(r#"{"symbol":true}"#).unwrap();
        assert!(partial.symbol && !partial.text_hit);
    }

    #[test]
    fn spoiler_do_texto_da_imagem() {
        assert_eq!(spoiler("a\n b"), "||a b||");
        let s = spoiler("x || y");
        assert!(!s[2..s.len() - 2].contains("||"));
        assert!(spoiler(&"a".repeat(1000)).chars().count() <= SPOILER_MAX + 4);
        let f = second_finding(Second::Symbol("Sonnenrad".to_owned()));
        assert!(finding_value(&f).starts_with("Possible hate symbol: Sonnenrad"));
        let f = second_finding(Second::Text("abc".to_owned()));
        assert!(finding_value(&f).starts_with("Text in image: ||abc||"));
    }

    #[test]
    fn saida_do_modo_cpu_e_rotulos_de_feedback() {
        assert!(device_left_cpu("cpu", "gpu"));
        assert!(!device_left_cpu("cpu", "cpu"));
        assert!(!device_left_cpu("", "gpu"));
        assert!(!device_left_cpu("gpu", "cpu"));
        assert!(!device_left_cpu("cpu", ""));
        let sym = AlertRec {
            symbol: true,
            ..AlertRec::default()
        };
        assert_eq!(feedback_label(&sym, false), "simbolo");
        assert_eq!(feedback_label(&sym, true), "sem-simbolo");
        assert_eq!(feedback_label(&AlertRec::default(), true), "ok");
        assert_eq!(feedback_label(&AlertRec::default(), false), "explicito");
    }

    #[test]
    fn feedback_de_simbolo_troca_de_pasta() {
        let dir = std::env::temp_dir().join(format!("ccore-fbs-{}", std::process::id()));
        let d = dir.to_str().unwrap();
        let png = b"\x89PNG\r\n\x1a\nresto";
        write_feedback(d, "simbolo", "avatar:x", png).unwrap();
        let a = feedback_path(d, "simbolo", "avatar:x", "png");
        assert!(a.exists());
        write_feedback(d, "sem-simbolo", "avatar:x", png).unwrap();
        assert!(!a.exists());
        assert!(feedback_path(d, "sem-simbolo", "avatar:x", "png").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
