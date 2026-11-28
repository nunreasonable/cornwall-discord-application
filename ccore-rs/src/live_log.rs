//! Log ao vivo: a cada `liveLogMinutes` (padrao 5) as linhas novas do log vao
//! para o canal `liveLogChannelId`. Sem linha nova, nada e enviado.

use std::{fmt::Write, sync::Arc, time::Duration};

use poise::serenity_prelude as serenity;
use tracing::warn;

use crate::{
    config::Config,
    embeds::fence_safe,
    log_buffer::{LogBuffer, LogLine, Severity},
};

const DEFAULT_MINUTES: u64 = 5;
/// O Discord aceita 2000 caracteres; a folga cobre o cabecalho e as cercas.
const MESSAGE_MAX: usize = 1800;
/// Mais que isso em mensagens vira um arquivo .txt so.
const MAX_MESSAGES: usize = 4;

pub fn spawn(http: Arc<serenity::Http>, config: &Config, logs: Arc<LogBuffer>) {
    let Some(channel) = config.live_log_channel_id.filter(|&id| id != 0) else {
        return;
    };
    let channel = serenity::ChannelId::new(channel);
    let every = Duration::from_secs(
        60 * config
            .live_log_minutes
            .filter(|&m| m > 0)
            .unwrap_or(DEFAULT_MINUTES),
    );

    tokio::spawn(async move {
        // Comeca do zero: a primeira leva traz o log da inicializacao.
        let mut mark = 0;
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            let (lines, next, lost) = logs.since(mark);
            mark = next;
            if lines.is_empty() {
                continue;
            }
            if let Err(cause) = post(&http, channel, &lines, lost).await {
                warn!("log ao vivo: nao consegui mandar para {channel}: {cause}");
            }
        }
    });
}

fn format_line(line: &LogLine) -> String {
    let tag = match line.severity {
        Severity::Info => "INFO ",
        Severity::Aviso => "AVISO",
        Severity::Erro => "ERRO ",
    };
    format!(
        "{} {tag} {}",
        line.at.format("%H:%M:%S"),
        fence_safe(&line.text)
    )
}

fn header(lines: &[LogLine], lost: u64) -> String {
    let warns = lines
        .iter()
        .filter(|l| l.severity == Severity::Aviso)
        .count();
    let errors = lines
        .iter()
        .filter(|l| l.severity == Severity::Erro)
        .count();
    let first = lines.first().map(|l| l.at.format("%H:%M")).unwrap();
    let last = lines.last().map(|l| l.at.format("%H:%M")).unwrap();

    let mut text = format!("**Log {first}–{last}**: {} linha(s)", lines.len());
    if warns > 0 {
        let _ = write!(text, ", {warns} aviso(s)");
    }
    if errors > 0 {
        let _ = write!(text, ", **{errors} erro(s)**");
    }
    if lost > 0 {
        let _ = write!(text, " ({lost} linha(s) saíram do buffer antes do envio)");
    }
    text
}

/// Junta as linhas em blocos de codigo que cabem numa mensagem.
fn chunks(lines: &[LogLine]) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in lines {
        let text = format_line(line);
        if !current.is_empty() && current.len() + text.len() + 1 > MESSAGE_MAX {
            out.push(std::mem::take(&mut current));
        }
        current.push_str(&text);
        current.push('\n');
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

async fn post(
    http: &serenity::Http,
    channel: serenity::ChannelId,
    lines: &[LogLine],
    lost: u64,
) -> Result<(), serenity::Error> {
    let header = header(lines, lost);
    let blocks = chunks(lines);

    if blocks.len() > MAX_MESSAGES {
        let text: String = lines.iter().map(|l| format_line(l) + "\n").collect();
        let name = format!("ccore-log-{}.txt", lines[0].at.format("%Y%m%d-%H%M"));
        let file = serenity::CreateAttachment::bytes(text.into_bytes(), name);
        channel
            .send_message(
                http,
                serenity::CreateMessage::new()
                    .content(header)
                    .add_file(file),
            )
            .await?;
        return Ok(());
    }

    for (i, block) in blocks.iter().enumerate() {
        let content = if i == 0 {
            format!("{header}\n```\n{block}```")
        } else {
            format!("```\n{block}```")
        };
        channel
            .send_message(http, serenity::CreateMessage::new().content(content))
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_pega_so_o_que_e_novo() {
        let logs = LogBuffer::default();
        logs.append(Severity::Info, "a");
        logs.append(Severity::Aviso, "b");
        let (lines, mark, lost) = logs.since(0);
        assert_eq!(lines.len(), 2);
        assert_eq!((mark, lost), (2, 0));

        let (lines, mark, _) = logs.since(mark);
        assert!(lines.is_empty());

        logs.append(Severity::Erro, "c");
        let (lines, _, _) = logs.since(mark);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "c");
    }

    #[test]
    fn blocos_cabem_numa_mensagem() {
        let logs = LogBuffer::default();
        for i in 0..200 {
            logs.append(Severity::Info, &format!("linha {i} {}", "x".repeat(60)));
        }
        let (lines, _, _) = logs.since(0);
        let blocks = chunks(&lines);
        assert!(blocks.len() > 1);
        assert!(blocks.iter().all(|b| b.len() <= MESSAGE_MAX));
        assert_eq!(blocks.iter().map(|b| b.lines().count()).sum::<usize>(), 200);
    }
}
