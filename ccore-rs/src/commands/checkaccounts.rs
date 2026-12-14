use poise::{CreateReply, serenity_prelude as serenity};

use crate::{
    Context, Error,
    embeds::{self, escape_markdown, truncate},
    enlistment::{self, RobloxCheck},
    regiment,
    roblox_info::{self, Details, Group, Membership, NwContext},
    staff,
};

/// Contas por comando: cada uma faz umas dez consultas ao ROBLOX.
const MAX_ACCOUNTS: usize = 5;

/// Consulta contas ROBLOX sem alistar, com os critérios do alistamento e as facções do NW.
#[poise::command(slash_command, rename = "checar-contas", user_cooldown = 10)]
pub async fn checar_contas(
    ctx: Context<'_>,
    #[description = "Um ou mais usernames do ROBLOX, separados por espaço ou vírgula (até 5)"]
    usernames: String,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;

    if let Some(denied) = staff::require_enlist_role(ctx).await {
        ctx.send(CreateReply::default().embed(denied).ephemeral(true))
            .await?;
        return Ok(());
    }

    let mut names: Vec<&str> = Vec::new();
    for name in usernames.split([' ', ',', ';', '\n']).filter(|n| !n.is_empty()) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name);
        }
    }
    if names.is_empty() {
        ctx.send(
            CreateReply::default()
                .embed(embeds::error("Nenhum username", "Informe pelo menos um username do ROBLOX."))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let skipped = names.len().saturating_sub(MAX_ACCOUNTS);
    names.truncate(MAX_ACCOUNTS);

    let http = &ctx.data().http;
    let nw = roblox_info::nw_context(http).await;
    let audit = ctx.data().audit.read_audit().await.ok();

    for name in names {
        let embed = match enlistment::verify_roblox(http, name).await {
            Ok(check) => {
                let details = roblox_info::details(http, check.user_id, &nw).await;
                let audit_entry = audit.as_ref().and_then(|a| {
                    a.entries
                        .iter()
                        .find(|e| e.username.eq_ignore_ascii_case(&check.username))
                        .cloned()
                });
                let discord = discord_members(ctx, &check.username).await;
                account_embed(&check, &details, &nw, audit_entry, &discord)
            }
            Err(cause) => embeds::error(format!("{name}: não consultada"), cause),
        };
        ctx.send(CreateReply::default().embed(embed).ephemeral(true))
            .await?;
    }

    if skipped > 0 {
        ctx.send(
            CreateReply::default()
                .content(format!(
                    "Consultei só as {MAX_ACCOUNTS} primeiras; {skipped} ficaram de fora. Rode de novo com o resto."
                ))
                .ephemeral(true),
        )
        .await?;
    }
    Ok(())
}

/// Membros do servidor cujo apelido ou nome tem o username. É só um indício:
/// o bot não sabe qual Discord é dono de qual conta ROBLOX.
async fn discord_members(ctx: Context<'_>, username: &str) -> Vec<String> {
    let Some(guild_id) = ctx.guild_id() else {
        return Vec::new();
    };
    let wanted = username.to_lowercase();
    guild_id
        .search_members(ctx, username, Some(10))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.nick.as_deref().is_some_and(|n| n.to_lowercase().contains(&wanted))
                || m.user.name.to_lowercase().contains(&wanted)
        })
        .map(|m| format!("<@{}>", m.user.id))
        .collect()
}

fn unavailable() -> String {
    "Indisponível".to_owned()
}

fn memberships(groups: &[Membership], wanted: &[Group]) -> String {
    let lines: Vec<String> = groups
        .iter()
        .filter(|m| wanted.iter().any(|g| g.id == m.group.id))
        .map(|m| {
            format!(
                "**{}**: {} ({})",
                escape_markdown(&m.group.name),
                escape_markdown(&m.role),
                m.rank
            )
        })
        .collect();
    if lines.is_empty() {
        "Nenhum".to_owned()
    } else {
        truncate(&lines.join("\n"), 1024)
    }
}

fn account_embed(
    check: &RobloxCheck,
    d: &Details,
    nw: &NwContext,
    audit: Option<crate::audit::model::AuditEntry>,
    discord: &[String],
) -> serenity::CreateEmbed {
    let blocked = regiment::blocked(check.user_id);

    let (verdict, colour) = if blocked.is_some() {
        ("⛔ Na blacklist regimental: o alistamento seria recusado.", embeds::ERROR_COLOUR)
    } else if d.banned == Some(true) {
        ("⛔ Conta banida no ROBLOX.", embeds::ERROR_COLOUR)
    } else if !check.is_likely_main() {
        (
            "⚠️ Provável alt: o alistamento seria recusado (idade ou amigos abaixo do mínimo).",
            serenity::Colour::ORANGE,
        )
    } else {
        ("✅ Passaria na verificação do alistamento.", serenity::Colour::DARK_GREEN)
    };

    let created = chrono::Utc::now() - chrono::Duration::days(check.account_age_days);
    let mut embed = serenity::CreateEmbed::new()
        .title(&check.username)
        .url(format!("https://www.roblox.com/users/{}/profile", check.user_id))
        .description(verdict)
        .colour(colour)
        .field("ID", check.user_id.to_string(), true)
        .field(
            "Nome de exibição",
            d.display_name
                .as_deref()
                .map_or_else(unavailable, escape_markdown),
            true,
        )
        .field(
            "Criada",
            format!("<t:{}:D>\n{} dias", created.timestamp(), check.account_age_days),
            true,
        )
        .field("Amigos", check.friends.to_string(), true)
        .field("Seguidores", d.followers.map_or_else(unavailable, |c| c.to_string()), true)
        .field("Seguindo", d.followings.map_or_else(unavailable, |c| c.to_string()), true)
        .field(
            "Verificada",
            d.verified.map_or_else(unavailable, |v| if v { "Sim" } else { "Não" }.to_owned()),
            true,
        )
        .field(
            "Status",
            d.presence.as_ref().map_or_else(unavailable, |(kind, place)| {
                let label = roblox_info::presence_label(*kind);
                if place.is_empty() || *kind == 0 {
                    label.to_owned()
                } else {
                    format!("{label} ({place})")
                }
            }),
            true,
        );

    // A lista de badges passou a exigir login no ROBLOX; sem ela, o campo some.
    if let Some(count) = check.badges {
        let count = if count >= 100 { "100+".to_owned() } else { count.to_string() };
        embed = embed.field("Badges", count, true);
    }

    if let Some(thumb) = &d.headshot {
        embed = embed.thumbnail(thumb);
    }

    if let Some(names) = d.old_names.as_ref().filter(|n| !n.is_empty()) {
        embed = embed.field("Nomes antigos", truncate(&escape_markdown(&names.join(", ")), 1024), false);
    }

    match &d.groups {
        Some(groups) => {
            let nw_role = groups
                .iter()
                .find(|m| m.group.id == roblox_info::NW_GROUP_ID)
                .map_or_else(
                    || "Fora do grupo".to_owned(),
                    |m| format!("{} ({})", escape_markdown(&m.role), m.rank),
                );
            embed = embed.field("Grupo do NW", nw_role, false);
            embed = embed.field(
                "NW: Coligação",
                nw.allies.as_deref().map_or_else(unavailable, |a| memberships(groups, a)),
                false,
            );
            embed = embed.field(
                "NW: Imperial",
                nw.enemies.as_deref().map_or_else(unavailable, |e| memberships(groups, e)),
                false,
            );
            let known = |id: u64| {
                id == roblox_info::NW_GROUP_ID
                    || nw.allies.iter().flatten().any(|g| g.id == id)
                    || nw.enemies.iter().flatten().any(|g| g.id == id)
            };
            let others: Vec<String> = groups
                .iter()
                .filter(|m| !known(m.group.id))
                .map(|m| {
                    format!(
                        "{} ({} membros): {}",
                        escape_markdown(&m.group.name),
                        m.members,
                        escape_markdown(&m.role)
                    )
                })
                .collect();
            embed = embed.field(
                format!("Outros grupos ({})", others.len()),
                if others.is_empty() { "Nenhum".to_owned() } else { truncate(&others.join("\n"), 1024) },
                false,
            );
        }
        None => {
            embed = embed.field("Grupos", unavailable(), false);
        }
    }

    embed = embed.field(
        "Badges do NW",
        match (&d.nw_badges, &nw.badges) {
            (Some(got), Some(all)) if got.is_empty() => format!("Nenhuma de {}", all.len()),
            (Some(got), Some(all)) => {
                truncate(
                    &format!(
                        "{} de {}: {}",
                        got.len(),
                        all.len(),
                        escape_markdown(&got.join(", "))
                    ),
                    1024,
                )
            }
            _ => unavailable(),
        },
        false,
    );

    embed = embed.field(
        "Auditoria do 12°",
        match audit {
            Some(e) => format!(
                "{} · {} batalhas · K/D {:.2} ({}/{}/{})",
                if e.rank.is_empty() { "Sem patente" } else { &e.rank },
                e.battles,
                e.kd(),
                e.kills,
                e.deaths,
                e.assists
            ),
            None => "Não está na auditoria".to_owned(),
        },
        false,
    );

    embed = embed.field(
        "No Discord (pelo apelido)",
        if discord.is_empty() { "Ninguém encontrado".to_owned() } else { discord.join(" ") },
        false,
    );

    if let Some(entry) = blocked {
        let mut text = format!(
            "Adicionada por <@{}> em <t:{}:d>",
            entry.added_by,
            entry.added_at.timestamp()
        );
        if let Some(reason) = &entry.reason {
            text.push_str(&format!("\nMotivo: {}", escape_markdown(reason)));
        }
        embed = embed.field("Blacklist", truncate(&text, 1024), false);
    }

    if let Some(bio) = d.description.as_ref().filter(|b| !b.is_empty()) {
        embed = embed.field("Descrição", truncate(&escape_markdown(bio), 300), false);
    }

    embed.footer(serenity::CreateEmbedFooter::new(
        "Só consulta: ninguém foi alistado e nada foi alterado.",
    ))
}
