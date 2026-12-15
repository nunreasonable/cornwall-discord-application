//! Verificacao do Bloxlink como porta do alistamento. Quem nao tem o cargo de
//! verificado nao passa do /alistar-se, e quem escreve no canal de
//! alistamento sem o cargo recebe o passo a passo. Pergunta ("como?",
//! "ajuda") tambem recebe resposta: como verificar, ou como se alistar se ja
//! estiver verificado.
//!
//! Sem `bloxlinkVerifiedRoleIds` no config, nada disso liga.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use poise::serenity_prelude as serenity;
use tracing::warn;

use crate::config::Config;

/// Aviso espontaneo (mensagem qualquer sem o cargo): um por pessoa nesse tempo.
const NAG_EVERY: Duration = Duration::from_secs(600);
/// Resposta a pergunta: uma por pessoa nesse tempo, contra flood.
const ANSWER_EVERY: Duration = Duration::from_secs(45);
/// A resposta do bot some do canal depois disso, pra nao entulhar.
const REPLY_LIFETIME: Duration = Duration::from_secs(180);

pub fn enabled(config: &Config) -> bool {
    config.bloxlink_verified_role_ids.iter().any(|&id| id != 0)
}

pub fn is_verified(config: &Config, roles: &[serenity::RoleId]) -> bool {
    roles
        .iter()
        .any(|r| config.bloxlink_verified_role_ids.contains(&r.get()))
}

pub const VERIFY_TITLE: &str = "Verifique sua conta ROBLOX primeiro";

pub fn verify_text(config: &Config) -> String {
    let channel = config
        .roblox_enlist_channel_id
        .filter(|&id| id != 0)
        .map_or_else(
            || "o canal de alistamento".to_owned(),
            |id| format!("<#{id}>"),
        );
    format!(
        "Para se alistar, sua conta ROBLOX precisa estar verificada pelo **Bloxlink**.\n\n\
         **1.** Digite `/verify` aqui no servidor (comando do Bloxlink) e clique no link que ele mandar.\n\
         **2.** Entre na sua conta ROBLOX e confirme. Se preferir, faça direto em https://blox.link/verify\n\
         **3.** Espere receber o cargo de verificado (se demorar, rode `/verify` de novo).\n\
         **4.** Volte em {channel} e use `/alistar-se`.\n\n\
         Enquanto a conta não estiver verificada, o `/alistar-se` não funciona."
    )
}

pub fn enlist_text() -> &'static str {
    "Sua conta já está verificada. Para se alistar, digite `/alistar-se` aqui no canal, \
     escolha as opções do formulário e preencha seu nome do ROBLOX."
}

fn fold(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
        'é' | 'ê' | 'è' => 'e',
        'í' | 'ì' => 'i',
        'ó' | 'ô' | 'õ' | 'ò' => 'o',
        'ú' | 'ü' | 'ù' => 'u',
        'ç' => 'c',
        c => c,
    }
}

/// Pergunta de "como faz": curta, com palavra de duvida, ou so interrogacao.
pub fn is_question(text: &str) -> bool {
    let lower: String = text.to_lowercase().chars().map(fold).collect();
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().all(|c| c == '?' || c.is_whitespace()) {
        return true;
    }
    let words: Vec<&str> = trimmed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    const SINGLE: &[&str] = &[
        "como",
        "how",
        "ajuda",
        "help",
        "socorro",
        "verificar",
        "verify",
        "verificacao",
        "alistar",
        "alistamento",
        "comofaz",
        "cmo",
        "cm",
    ];
    const PHRASES: &[&str] = &[
        "o que faco",
        "oq faco",
        "q faco",
        "nao consigo",
        "n consigo",
        "nao sei",
        "n sei",
        "nao da",
        "nao funciona",
        "nao foi",
        "what do i do",
        "how do i",
        "can t",
        "cant",
    ];
    // Conversa longa nao e pergunta pro bot.
    if words.len() > 25 {
        return false;
    }
    words.iter().any(|w| SINGLE.contains(w))
        || PHRASES.iter().any(|p| {
            let joined = format!(" {} ", words.join(" "));
            joined.contains(&format!(" {p} "))
        })
}

static LAST: LazyLock<Mutex<HashMap<(u64, bool), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// true se pode responder agora (e marca).
fn take_turn(user: u64, question: bool) -> bool {
    let every = if question { ANSWER_EVERY } else { NAG_EVERY };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    last.retain(|_, at| now.duration_since(*at) < NAG_EVERY);
    match last.get(&(user, question)) {
        Some(at) if now.duration_since(*at) < every => false,
        _ => {
            last.insert((user, question), now);
            true
        }
    }
}

/// Staff e quem ja esta alistado conversam no canal sem o bot se meter.
fn exempt(config: &Config, roles: &[serenity::RoleId]) -> bool {
    roles.iter().any(|r| {
        let id = r.get();
        config.enlist_permission_role_id == Some(id) || config.enlist_target_role_ids.contains(&id)
    })
}

async fn reply(ctx: &serenity::Context, msg: &serenity::Message, title: &str, text: String) {
    let embed = serenity::CreateEmbed::new()
        .title(title)
        .description(text)
        .colour(serenity::Colour::ORANGE);
    let message = serenity::CreateMessage::new()
        .embed(embed)
        .reference_message(msg)
        .allowed_mentions(serenity::CreateAllowedMentions::new().replied_user(true));
    match msg.channel_id.send_message(ctx, message).await {
        Ok(sent) => {
            let http = ctx.http.clone();
            tokio::spawn(async move {
                tokio::time::sleep(REPLY_LIFETIME).await;
                let _ = sent.delete(&http).await;
            });
        }
        Err(cause) => warn!("verificacao: nao respondi no canal de alistamento: {cause}"),
    }
}

/// Mensagem no canal de alistamento.
pub async fn on_message(ctx: &serenity::Context, msg: &serenity::Message, config: &Config) {
    if !enabled(config)
        || msg.guild_id.is_none()
        || config.roblox_enlist_channel_id != Some(msg.channel_id.get())
    {
        return;
    }
    let roles = match &msg.member {
        Some(member) => member.roles.clone(),
        None => return,
    };
    if exempt(config, &roles) {
        return;
    }
    let question = is_question(&msg.content);
    let verified = is_verified(config, &roles);
    if verified && !question {
        return;
    }
    if !take_turn(msg.author.id.get(), question) {
        return;
    }
    if verified {
        reply(ctx, msg, "Como se alistar", enlist_text().to_owned()).await;
    } else {
        reply(ctx, msg, VERIFY_TITLE, verify_text(config)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perguntas() {
        for q in [
            "como?",
            "Como faço?",
            "?",
            "??",
            "como se verifica",
            "não consigo",
            "nao consigo me alistar",
            "o que faço",
            "ajuda pf",
            "how do i verify",
            "cmo",
            "VERIFICAR",
        ] {
            assert!(is_question(q), "{q}");
        }
    }

    #[test]
    fn conversa_nao_e_pergunta() {
        for q in ["oi", "bom dia", "ok", "valeu", "", "kkkkk", "cheguei agora"] {
            assert!(!is_question(q), "{q}");
        }
        let long = "como ".to_owned() + &"palavra ".repeat(30);
        assert!(!is_question(&long));
    }

    #[test]
    fn vez_de_responder() {
        assert!(take_turn(42, true));
        assert!(!take_turn(42, true), "flood de pergunta");
        assert!(take_turn(42, false), "aviso e pergunta contam separado");
        assert!(!take_turn(42, false));
        assert!(take_turn(43, false), "outra pessoa");
    }
}
