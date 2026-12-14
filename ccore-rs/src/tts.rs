//! TTS na call: o bot entra na call de quem usou /tts e le em voz alta o chat
//! de texto dessa call. Mensagem que comeca com "!" fica de fora, e quem usou
//! /ignorar-tts tambem. A voz e do espeak-ng, em ingles ou portugues conforme
//! o texto; o audio vai pela songbird.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

use poise::serenity_prelude as serenity;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::regiment;

/// Texto maior que isso e cortado: ninguem quer ouvir um textao inteiro.
const MAX_CHARS: usize = 200;
/// Fila cheia: a mensagem nova fica de fora em vez de atrasar todo mundo.
const MAX_QUEUE: usize = 5;
const SPEAK_LIMIT: Duration = Duration::from_secs(10);
/// Quantos espeak-ng rodam ao mesmo tempo: mensagem demais nao vira processo demais.
const MAX_SPEAKING: usize = 2;
/// Intervalo minimo entre duas mensagens da mesma pessoa lidas em voz alta.
const MIN_GAP: Duration = Duration::from_millis(1500);
const MAX_TRACKED: usize = 1024;

static SPEAKING: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_SPEAKING));

/// Ultima mensagem lida de cada pessoa.
fn last_read() -> &'static Mutex<HashMap<u64, Instant>> {
    static LAST: OnceLock<Mutex<HashMap<u64, Instant>>> = OnceLock::new();
    LAST.get_or_init(Mutex::default)
}

/// true quando a pessoa mandou outra mensagem cedo demais; senao marca agora.
fn too_soon(map: &mut HashMap<u64, Instant>, user: u64, now: Instant) -> bool {
    if map.len() > MAX_TRACKED {
        map.retain(|_, at| now.duration_since(*at) < MIN_GAP);
    }
    if map
        .get(&user)
        .is_some_and(|at| now.duration_since(*at) < MIN_GAP)
    {
        return true;
    }
    map.insert(user, now);
    false
}

pub enum Joined {
    Now,
    Already,
}

/// Quem falou por ultimo em cada servidor. O nome so e lido quando muda.
fn last_speaker() -> &'static Mutex<HashMap<u64, u64>> {
    static LAST: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();
    LAST.get_or_init(Mutex::default)
}

async fn manager(ctx: &serenity::Context) -> Option<std::sync::Arc<songbird::Songbird>> {
    let manager = songbird::get(ctx).await;
    if manager.is_none() {
        warn!("songbird nao foi registrado no cliente");
    }
    manager
}

/// A call em que o bot esta neste servidor.
pub async fn current_channel(ctx: &serenity::Context, guild: serenity::GuildId) -> Option<u64> {
    let call = manager(ctx).await?.get(guild)?;
    let channel = call.lock().await.current_channel()?;
    Some(channel.0.get())
}

fn humans_in(ctx: &serenity::Context, guild: serenity::GuildId, channel: u64) -> usize {
    let Some(g) = ctx.cache.guild(guild) else {
        return 0;
    };
    g.voice_states
        .values()
        .filter(|v| v.channel_id.map(|c| c.get()) == Some(channel))
        .filter(|v| {
            g.members
                .get(&v.user_id)
                .is_none_or(|m| !m.user.bot)
        })
        .count()
}

/// Entra na call. Err com o motivo quando o bot ja le outra call com gente.
pub async fn join(
    ctx: &serenity::Context,
    guild: serenity::GuildId,
    channel: serenity::ChannelId,
) -> Result<Joined, String> {
    let manager = manager(ctx).await.ok_or("O TTS não está disponível agora.")?;
    if let Some(current) = current_channel(ctx, guild).await {
        if current == channel.get() {
            return Ok(Joined::Already);
        }
        if humans_in(ctx, guild, current) > 0 {
            return Err(format!("Já estou lendo o chat de <#{current}>."));
        }
    }
    manager.join(guild, channel).await.map_err(|e| {
        warn!("nao entrei na call {channel}: {e}");
        "Não consegui entrar na call. Confira se eu posso conectar e falar nela.".to_owned()
    })?;
    last_speaker().lock().unwrap_or_else(|e| e.into_inner()).remove(&guild.get());
    info!("tts: entrei na call {channel}");
    Ok(Joined::Now)
}

/// Sai da call. false quando o bot nao estava em nenhuma.
pub async fn leave(ctx: &serenity::Context, guild: serenity::GuildId) -> bool {
    let Some(manager) = manager(ctx).await else {
        return false;
    };
    if manager.get(guild).is_none() {
        return false;
    }
    if let Err(e) = manager.remove(guild).await {
        warn!("tts: erro ao sair da call: {e}");
    }
    info!("tts: sai da call");
    true
}

/// Sai quando nao sobra ninguem (fora bots) na call do bot.
pub async fn on_voice_update(ctx: &serenity::Context, guild: serenity::GuildId) {
    let Some(channel) = current_channel(ctx, guild).await else {
        return;
    };
    if humans_in(ctx, guild, channel) == 0 {
        leave(ctx, guild).await;
    }
}

/// Le a mensagem se ela veio do chat da call em que o bot esta.
pub async fn on_message(ctx: &serenity::Context, msg: &serenity::Message, prefix: &str) {
    let Some(guild) = msg.guild_id else {
        return;
    };
    let Some(manager) = manager(ctx).await else {
        return;
    };
    let Some(call) = manager.get(guild) else {
        return;
    };
    let in_call_chat = call
        .lock()
        .await
        .current_channel()
        .is_some_and(|c| c.0.get() == msg.channel_id.get());
    if !in_call_chat {
        return;
    }

    let raw = msg.content.trim_start();
    if raw.starts_with('!') || (!prefix.is_empty() && raw.starts_with(prefix)) {
        return;
    }
    if regiment::tts_ignored(msg.author.id.get()) {
        return;
    }

    let text = clean(&msg.content_safe(&ctx.cache));
    if text.is_empty() {
        return;
    }
    if call.lock().await.queue().len() >= MAX_QUEUE {
        return;
    }
    if too_soon(
        &mut last_read().lock().unwrap_or_else(|e| e.into_inner()),
        msg.author.id.get(),
        Instant::now(),
    ) {
        return;
    }
    let Ok(_permit) = SPEAKING.try_acquire() else {
        return;
    };

    let speaker = msg
        .member
        .as_ref()
        .and_then(|m| m.nick.clone())
        .or_else(|| msg.author.global_name.clone())
        .unwrap_or_else(|| msg.author.name.clone());
    let changed = last_speaker()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(guild.get(), msg.author.id.get())
        != Some(msg.author.id.get());
    let english = looks_english(&text);
    let line = match (changed, english) {
        (false, _) => text,
        (true, true) => format!("{speaker} said: {text}"),
        (true, false) => format!("{speaker} disse: {text}"),
    };
    let voice = if english { "en-us" } else { "pt-br" };

    let audio = match speak(&line, voice).await {
        Ok(audio) => audio,
        Err(e) => {
            warn!("tts: espeak-ng falhou: {e}");
            return;
        }
    };

    let mut call = call.lock().await;
    if call.queue().len() >= MAX_QUEUE {
        return;
    }
    call.enqueue_input(audio.into()).await;
}

/// Tira o que nao faz sentido em voz: links, emojis do servidor, marcadores.
fn clean(content: &str) -> String {
    let words: Vec<String> = content
        .split_whitespace()
        .map(|w| {
            if w.starts_with("http://") || w.starts_with("https://") {
                "link".to_owned()
            } else {
                emoji_name(w).unwrap_or_else(|| w.trim_start_matches(['@', '#']).to_owned())
            }
        })
        .filter(|w| !w.is_empty())
        .collect();
    let text = words.join(" ");
    match text.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => text[..cut].to_owned(),
        None => text,
    }
}

/// Palavras comuns que so existem num dos dois idiomas.
const ENGLISH: &[&str] = &[
    "the", "you", "is", "are", "i", "i'm", "im", "to", "and", "of", "it", "it's", "that", "this",
    "what", "why", "how", "don't", "dont", "not", "yes", "yeah", "we", "they", "he", "she", "my",
    "your", "have", "has", "was", "were", "for", "with", "on", "in", "can", "will", "just", "lol",
    "bro", "go", "get", "got", "be", "good", "thanks", "hello", "hi", "who", "where", "there",
];
const PORTUGUESE: &[&str] = &[
    "que", "não", "nao", "de", "é", "você", "voce", "vc", "eu", "um", "uma", "os", "pra", "para",
    "com", "tá", "ta", "isso", "mas", "por", "mais", "muito", "vai", "aqui", "ele", "ela", "sim",
    "oi", "mano", "cara", "tem", "foi", "na", "no", "do", "da", "em", "meu", "minha", "kkk",
    "kkkk", "tudo", "bem", "obrigado", "quem", "onde", "porque", "agora", "também", "tambem",
];

/// Ingles quando tem mais palavras so do ingles que do portugues. Empate,
/// acento ou til ficam no portugues, que e o idioma do servidor.
fn looks_english(text: &str) -> bool {
    if text.chars().any(|c| "ãõçáéíóúâêôàÃÕÇÁÉÍÓÚÂÊÔÀ".contains(c)) {
        return false;
    }
    let (mut en, mut pt) = (0, 0);
    for word in text.split(|c: char| !c.is_alphanumeric() && c != '\'') {
        let word = word.to_lowercase();
        en += usize::from(ENGLISH.contains(&word.as_str()));
        pt += usize::from(PORTUGUESE.contains(&word.as_str()));
    }
    en > pt
}

/// "<:nome:123>" ou "<a:nome:123>" vira "nome".
fn emoji_name(word: &str) -> Option<String> {
    let inner = word.strip_prefix('<')?.strip_suffix('>')?;
    let inner = inner.strip_prefix('a').unwrap_or(inner);
    let mut parts = inner.strip_prefix(':')?.split(':');
    let name = parts.next()?;
    parts.next()?.parse::<u64>().ok()?;
    Some(name.replace('_', " "))
}

/// WAV com a fala. O texto vai pelo stdin: comecar com "-" nao vira opcao.
async fn speak(text: &str, voice: &str) -> Result<Vec<u8>, String> {
    let mut child = tokio::process::Command::new("espeak-ng")
        .args(["-v", voice, "-s", "170", "--stdin", "--stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("sem stdin")?;
    stdin.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
    drop(stdin);
    let output = tokio::time::timeout(SPEAK_LIMIT, child.wait_with_output())
        .await
        .map_err(|_| "demorou demais".to_owned())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(format!("saiu com {}", output.status));
    }
    Ok(fix_wav_sizes(output.stdout))
}

/// O espeak-ng escreve o WAV como fluxo, com tamanhos de 2 GB no cabecalho.
/// Com os tamanhos reais, o decoder acaba no fim do audio sem erro.
fn fix_wav_sizes(mut wav: Vec<u8>) -> Vec<u8> {
    if wav.len() > 44 && &wav[0..4] == b"RIFF" && &wav[36..40] == b"data" {
        let riff = u32::try_from(wav.len() - 8).unwrap_or(u32::MAX);
        let data = u32::try_from(wav.len() - 44).unwrap_or(u32::MAX);
        wav[4..8].copy_from_slice(&riff.to_le_bytes());
        wav[40..44].copy_from_slice(&data.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_swaps_links_and_emojis() {
        assert_eq!(
            clean("olha https://x.com <:pog_champ:123> @Fulano"),
            "olha link pog champ Fulano"
        );
    }

    #[test]
    fn wav_sizes_match_the_file() {
        let mut wav = b"RIFF\xff\xff\xff\x7fWAVEfmt ".to_vec();
        wav.resize(36, 0);
        wav.extend_from_slice(b"data\xff\xff\xff\x7f");
        wav.resize(144, 0);
        let wav = fix_wav_sizes(wav);
        assert_eq!(wav[4..8], 136u32.to_le_bytes());
        assert_eq!(wav[40..44], 100u32.to_le_bytes());
    }

    #[test]
    fn picks_the_language() {
        assert!(looks_english("hey guys, what are you doing tonight?"));
        assert!(looks_english("lol that was good"));
        assert!(!looks_english("bora jogar, vc vem?"));
        assert!(!looks_english("não sei"));
        assert!(!looks_english("ok"));
        assert!(!looks_english("o mano is muito bom"));
    }

    #[test]
    fn mensagens_seguidas_da_mesma_pessoa_sao_puladas() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        assert!(!too_soon(&mut map, 1, t0));
        assert!(too_soon(&mut map, 1, t0 + Duration::from_millis(500)));
        assert!(!too_soon(&mut map, 2, t0 + Duration::from_millis(500)));
        assert!(!too_soon(&mut map, 1, t0 + MIN_GAP));
    }

    #[test]
    fn clean_cuts_long_text() {
        assert_eq!(clean(&"a".repeat(500)).chars().count(), MAX_CHARS);
    }
}
