use std::time::Duration;

use poise::{CreateReply, serenity_prelude as serenity};

use crate::{
    Context, Error,
    audit::model::AuditEntry,
    british_army::{self, GROUP_ID, PORTAL},
    embeds::{self, truncate},
    enlistment, staff,
};

/// Espaco entre consultas de grupo no /exercito conferir.
const SPACING: Duration = Duration::from_millis(300);
/// Nomes listados por grupo no relatorio.
const LIST_MAX: usize = 25;

/// O grupo British Army no ROBLOX (só leitura).
#[poise::command(slash_command, subcommands("numeros", "membro", "conferir"))]
pub async fn exercito(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Total de membros e de oficiais do British Army, pelo portal do exército.
#[poise::command(slash_command, user_cooldown = 5)]
async fn numeros(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer().await?;
    let embed = match british_army::stats(&ctx.data().http).await {
        Ok(s) => {
            let updated = chrono::DateTime::parse_from_rfc3339(&s.updated_at)
                .map(|t| format!("<t:{}:R>", t.timestamp()))
                .unwrap_or_else(|_| s.updated_at.clone());
            let mut e = serenity::CreateEmbed::new()
                .title("British Army")
                .url(format!("https://www.roblox.com/communities/{GROUP_ID}"))
                .colour(serenity::Colour::from_rgb(0xF8, 0x71, 0x71))
                .field("Membros", s.members.to_string(), true)
                .field("Oficiais", s.officers.to_string(), true)
                .field("Atualizado", updated, true)
                .footer(serenity::CreateEmbedFooter::new(format!(
                    "Dados públicos do portal do exército ({})",
                    PORTAL.trim_start_matches("https://")
                )));
            if s.stale {
                e = e.description("O portal avisou que estes números podem estar desatualizados.");
            }
            e
        }
        Err(cause) => embeds::error("Portal indisponível", cause),
    };
    ctx.send(CreateReply::default().embed(embed)).await?;
    Ok(())
}

/// Mostra se uma conta ROBLOX está no British Army e com qual patente.
#[poise::command(slash_command, user_cooldown = 5)]
async fn membro(
    ctx: Context<'_>,
    #[description = "Username do ROBLOX"] roblox_username: String,
) -> Result<(), Error> {
    ctx.defer().await?;
    let http = &ctx.data().http;
    let (id, name) = match enlistment::roblox_lookup(http, &roblox_username).await {
        Ok(found) => found,
        Err(cause) => {
            ctx.send(CreateReply::default().embed(embeds::error("Conta não encontrada", cause)))
                .await?;
            return Ok(());
        }
    };
    let embed = match british_army::rank_of(http, id).await {
        Ok(Some(r)) => embeds::success(
            format!("{name} no British Army"),
            format!("Patente no grupo: **{}** (nível {}).", r.name, r.rank),
        ),
        Ok(None) => embeds::success(
            format!("{name} no British Army"),
            "Esta conta não está no grupo British Army.",
        ),
        Err(cause) => embeds::error("Não deu para consultar", cause),
    }
    .url(format!("https://www.roblox.com/users/{id}/profile"));
    ctx.send(CreateReply::default().embed(embed)).await?;
    Ok(())
}

/// Compara as patentes da auditoria com as do grupo British Army.
#[poise::command(slash_command, user_cooldown = 30)]
async fn conferir(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    if let Some(denied) = staff::check(ctx).await {
        ctx.send(CreateReply::default().embed(denied).ephemeral(true))
            .await?;
        return Ok(());
    }
    let audit = match ctx.data().audit.read_audit().await {
        Ok(a) => a,
        Err(cause) => {
            ctx.send(
                CreateReply::default()
                    .embed(embeds::error("Não consegui ler a auditoria", cause))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let http = &ctx.data().http;
    let names: Vec<String> = audit.entries.iter().map(|e| e.username.clone()).collect();
    let ids = match british_army::ids_of(http, &names).await {
        Ok(ids) => ids,
        Err(cause) => {
            ctx.send(
                CreateReply::default()
                    .embed(embeds::error("Não deu para consultar", cause))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };

    let mut differ = Vec::new();
    let mut outside = Vec::new();
    let mut missing = Vec::new();
    let mut failed = Vec::new();
    let mut matched = 0;
    for (i, entry) in audit.entries.iter().enumerate() {
        let Some((id, _)) = ids.get(&entry.username.to_lowercase()) else {
            missing.push(entry.username.clone());
            continue;
        };
        if i > 0 {
            tokio::time::sleep(SPACING).await;
        }
        match british_army::rank_of(http, *id).await {
            Ok(Some(r)) if comparable(entry) && !british_army::same_rank(&entry.rank, &r.name) => {
                differ.push(format!(
                    "{}: auditoria **{}**, grupo **{}**",
                    entry.username, entry.rank, r.name
                ));
            }
            Ok(Some(_)) => matched += 1,
            Ok(None) => outside.push(entry.username.clone()),
            Err(_) => failed.push(entry.username.clone()),
        }
    }

    let mut embed = serenity::CreateEmbed::new()
        .title("Patentes: auditoria x British Army")
        .colour(if differ.is_empty() {
            serenity::Colour::DARK_GREEN
        } else {
            serenity::Colour::ORANGE
        })
        .description(format!(
            "{} jogador(es) na auditoria; {matched} com a patente igual ou sem patente comparável. Só leitura: nada foi alterado.",
            audit.entries.len()
        ));
    for (title, list) in [
        ("Patente diferente", &differ),
        ("Fora do grupo", &outside),
        ("Conta não encontrada no ROBLOX", &missing),
        ("Consulta falhou", &failed),
    ] {
        if !list.is_empty() {
            embed = embed.field(
                format!("{title} ({})", list.len()),
                names_value(list),
                false,
            );
        }
    }
    ctx.send(CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Patente vazia ou de fora da escada do exército (como Merc) não entra na
/// comparação.
fn comparable(entry: &AuditEntry) -> bool {
    let rank = entry.rank.trim();
    !rank.is_empty() && !rank.eq_ignore_ascii_case("merc")
}

fn names_value(list: &[String]) -> String {
    let mut out: Vec<String> = list.iter().take(LIST_MAX).cloned().collect();
    if list.len() > LIST_MAX {
        out.push(format!("…e mais {}.", list.len() - LIST_MAX));
    }
    truncate(&out.join("\n"), 1024)
}
