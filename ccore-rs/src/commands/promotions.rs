use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use poise::{CreateReply, serenity_prelude as serenity};
use tracing::{info, warn};

use crate::{
    Context, Error, embeds,
    promotion::{self, Decision},
};

/// Teto de mensagens por execucao (cada pagina do Discord tem 100).
const MAX_MESSAGES: u32 = 500;
const DEFAULT_FIRST_RUN: u32 = 50;
/// O embed de progresso nao e editado mais rapido que isso.
const PROGRESS_EVERY: Duration = Duration::from_millis(1500);

static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunGuard;
impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Report {
    messages: usize,
    promoted: Vec<String>,
    same: Vec<String>,
    above: Vec<String>,
    missing: Vec<String>,
    failed: Vec<String>,
}

fn progress(stage: &str, done: usize, total: usize) -> serenity::CreateEmbed {
    let bar = (done * 20)
        .checked_div(total)
        .map_or_else(String::new, |filled| {
            let filled = filled.min(20);
            format!(
                "\n`[{}{}]` {done}/{total}",
                "█".repeat(filled),
                "░".repeat(20 - filled)
            )
        });
    serenity::CreateEmbed::new()
        .title("Aplicando promoções")
        .description(format!("{stage}{bar}"))
        .colour(serenity::Colour::BLUE)
}

/// Lista num campo de embed: corta no limite e diz quantos ficaram de fora.
fn field_list(items: &[String]) -> String {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        if out.len() + item.len() + 1 > 1000 {
            out.push_str(&format!("… e mais {}", items.len() - i));
            break;
        }
        out.push_str(item);
        out.push('\n');
    }
    out
}

fn report_embed(r: &Report, guild: u64, channel: u64, last: Option<u64>) -> serenity::CreateEmbed {
    let range = match last {
        Some(l) => format!(
            "{} mensagem(ns) lida(s) em <#{channel}>, até https://discord.com/channels/{guild}/{channel}/{l}",
            r.messages
        ),
        None => format!("Nenhuma mensagem nova em <#{channel}>."),
    };
    let mut embed = serenity::CreateEmbed::new()
        .title("Relatório de promoções")
        .description(range)
        .colour(if r.failed.is_empty() {
            serenity::Colour::DARK_GREEN
        } else {
            serenity::Colour::ORANGE
        })
        .timestamp(serenity::Timestamp::now());
    let sections = [
        ("Promovidos", &r.promoted),
        ("Já tinham a patente", &r.same),
        ("Já tinham patente acima", &r.above),
        ("Fora do servidor", &r.missing),
        ("Falharam", &r.failed),
    ];
    for (name, items) in sections {
        if !items.is_empty() {
            embed = embed.field(
                format!("{name} ({})", items.len()),
                field_list(items),
                false,
            );
        }
    }
    embed
}

/// Mensagens novas do canal, da mais antiga para a mais nova.
async fn fetch_messages(
    http: &serenity::Http,
    channel: serenity::ChannelId,
    after: Option<u64>,
    first_run: u32,
) -> Result<Vec<serenity::Message>, String> {
    let mut all: Vec<serenity::Message> = Vec::new();
    match after {
        Some(mut cursor) => loop {
            let page = channel
                .messages(
                    http,
                    serenity::GetMessages::new()
                        .after(serenity::MessageId::new(cursor))
                        .limit(100),
                )
                .await
                .map_err(|e| e.to_string())?;
            let Some(newest) = page.iter().map(|m| m.id.get()).max() else {
                break;
            };
            let full = page.len() == 100;
            all.extend(page);
            cursor = newest;
            if !full || all.len() >= MAX_MESSAGES as usize {
                break;
            }
        },
        None => {
            let mut before: Option<serenity::MessageId> = None;
            while all.len() < first_run as usize {
                let want = (first_run as usize - all.len()).min(100) as u8;
                let mut req = serenity::GetMessages::new().limit(want);
                if let Some(b) = before {
                    req = req.before(b);
                }
                let page = channel
                    .messages(http, req)
                    .await
                    .map_err(|e| e.to_string())?;
                let Some(oldest) = page.iter().map(|m| m.id).min() else {
                    break;
                };
                let len = page.len();
                all.extend(page);
                before = Some(oldest);
                if len < usize::from(want) {
                    break;
                }
            }
        }
    }
    all.sort_by_key(|m| m.id);
    all.truncate(MAX_MESSAGES as usize);
    Ok(all)
}

/// Lê o canal de promoções e aplica as patentes.
#[poise::command(slash_command, rename = "aplicar-promocoes", guild_only)]
pub async fn aplicar_promocoes(
    ctx: Context<'_>,
    #[description = "Na primeira vez, quantas mensagens recentes ler (padrão 50, máx. 500)"]
    #[min = 1]
    #[max = 500]
    quantidade: Option<u32>,
) -> Result<(), Error> {
    if let Some(denied) = crate::staff::check(ctx).await {
        ctx.send(CreateReply::default().embed(denied).ephemeral(true))
            .await?;
        return Ok(());
    }
    let config = &ctx.data().config;
    let Some(cfg) = config
        .promotion
        .as_ref()
        .filter(|p| p.channel_id != 0 && !p.rank_role_ids.is_empty())
    else {
        ctx.send(
            CreateReply::default()
                .embed(embeds::error(
                    "Configuração ausente",
                    "A seção `promotion` (canal e patentes) não está no config.jsonc.",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(());
    };
    if RUNNING.swap(true, Ordering::SeqCst) {
        ctx.send(
            CreateReply::default()
                .embed(embeds::error(
                    "Já em andamento",
                    "Outra execução está aplicando promoções agora. Espere ela terminar.",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let _guard = RunGuard;

    let http = ctx.serenity_context().http.clone();
    let channel = serenity::ChannelId::new(cfg.channel_id);
    let handle = ctx
        .send(
            CreateReply::default()
                .embed(progress("Lendo o canal de promoções…", 0, 0))
                .allowed_mentions(serenity::CreateAllowedMentions::new()),
        )
        .await?;
    let update = |embed: serenity::CreateEmbed| {
        CreateReply::default()
            .embed(embed)
            .allowed_mentions(serenity::CreateAllowedMentions::new())
    };

    // Nomes atuais dos cargos de patente: o titulo da secao casa com eles.
    let guild_roles = match guild_id.roles(&http).await {
        Ok(roles) => roles,
        Err(cause) => {
            handle
                .edit(
                    ctx,
                    update(embeds::error(
                        "Falhou",
                        format!("Não consegui ler os cargos: {cause}"),
                    )),
                )
                .await?;
            return Ok(());
        }
    };
    let ranks: Vec<(u64, String)> = cfg
        .rank_role_ids
        .iter()
        .filter_map(|id| {
            guild_roles
                .get(&serenity::RoleId::new(*id))
                .map(|r| (*id, r.name.clone()))
        })
        .collect();
    let role_name = |id: u64| {
        guild_roles
            .get(&serenity::RoleId::new(id))
            .map_or_else(|| id.to_string(), |r| r.name.clone())
    };

    let after = promotion::last_read(cfg.channel_id);
    let messages = match fetch_messages(
        &http,
        channel,
        after,
        quantidade.unwrap_or(DEFAULT_FIRST_RUN).min(MAX_MESSAGES),
    )
    .await
    {
        Ok(m) => m,
        Err(cause) => {
            handle
                .edit(
                    ctx,
                    update(embeds::error(
                        "Falhou",
                        format!("Não consegui ler o canal: {cause}"),
                    )),
                )
                .await?;
            return Ok(());
        }
    };

    let mut found = Vec::new();
    for m in &messages {
        found.extend(promotion::parse(&m.content, &ranks));
    }
    let targets = promotion::highest_per_user(&found, &cfg.rank_role_ids);
    let equivalents = cfg.equivalents();
    let ladder = promotion::Ladder {
        ranks: &cfg.rank_role_ids,
        equivalents: &equivalents,
        senior: &cfg.senior_role_ids,
    };

    let mut report = Report {
        messages: messages.len(),
        ..Report::default()
    };
    let total = targets.len();
    let mut last_edit = Instant::now();
    for (i, &(rank, user)) in targets.iter().enumerate() {
        if last_edit.elapsed() >= PROGRESS_EVERY {
            let _ = handle
                .edit(
                    ctx,
                    update(progress("Conferindo os mencionados…", i, total)),
                )
                .await;
            last_edit = Instant::now();
        }
        let mention = format!("<@{user}>");
        let member = match guild_id.member(&http, serenity::UserId::new(user)).await {
            Ok(m) => m,
            Err(_) => {
                report
                    .missing
                    .push(format!("{mention} ({})", role_name(rank)));
                continue;
            }
        };
        let roles: Vec<u64> = member.roles.iter().map(|r| r.get()).collect();
        match promotion::decide(&roles, rank, &ladder) {
            Decision::Same => report.same.push(format!("{mention} ({})", role_name(rank))),
            Decision::Above(r) => report.above.push(format!(
                "{mention} ({}, listado como {})",
                role_name(r),
                role_name(rank)
            )),
            Decision::Promote { from, remove } => {
                let mut new_roles: Vec<serenity::RoleId> = member
                    .roles
                    .iter()
                    .copied()
                    .filter(|r| !remove.contains(&r.get()))
                    .collect();
                new_roles.push(serenity::RoleId::new(rank));
                let edit = serenity::EditMember::new()
                    .roles(new_roles)
                    .audit_log_reason("promocao lida do canal de promocoes");
                let from = from.map_or_else(|| "sem patente".to_owned(), role_name);
                match guild_id.edit_member(&http, member.user.id, edit).await {
                    Ok(_) => report
                        .promoted
                        .push(format!("{mention}: {from} → {}", role_name(rank))),
                    Err(cause) => {
                        warn!("promocoes: nao promovi um membro: {cause}");
                        report
                            .failed
                            .push(format!("{mention}: {from} → {} ({cause})", role_name(rank)));
                    }
                }
            }
        }
    }

    let last = messages.last().map(|m| m.id.get());
    if let Some(last) = last {
        promotion::set_last_read(cfg.channel_id, last);
    }
    info!(
        "promocoes: {} mensagens, {} promovidos, {} falhas",
        report.messages,
        report.promoted.len(),
        report.failed.len()
    );

    let _ = handle
        .edit(
            ctx,
            update(
                serenity::CreateEmbed::new()
                    .title("Promoções aplicadas")
                    .description(format!(
                        "{} mensagem(ns) lida(s), {total} pessoa(s) conferida(s). Relatório abaixo.",
                        report.messages
                    ))
                    .colour(serenity::Colour::DARK_GREEN),
            ),
        )
        .await;
    ctx.send(
        CreateReply::default()
            .embed(report_embed(&report, guild_id.get(), cfg.channel_id, last))
            .allowed_mentions(serenity::CreateAllowedMentions::new()),
    )
    .await?;
    Ok(())
}
