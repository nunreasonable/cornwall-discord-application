use poise::serenity_prelude as serenity;

pub const ERROR_COLOUR: serenity::Colour = serenity::Colour::new(0xCD5C5C);

pub fn error(title: impl Into<String>, text: impl Into<String>) -> serenity::CreateEmbed {
    serenity::CreateEmbed::new()
        .title(title)
        .description(text)
        .colour(ERROR_COLOUR)
}

pub fn success(title: impl Into<String>, text: impl Into<String>) -> serenity::CreateEmbed {
    serenity::CreateEmbed::new()
        .title(title)
        .description(text)
        .colour(serenity::Colour::DARK_GREEN)
}

/// Corta por caractere, e nao por byte: cortar um acento ao meio daria panic.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }

    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Deixa o texto seguro dentro de um bloco ```: a crase tripla fecharia o bloco
/// e o resto viraria markdown solto. O zero-width space separa as crases.
pub fn fence_safe(text: &str) -> String {
    text.replace("```", "`\u{200b}`\u{200b}`")
}

/// Escapa o markdown de texto que vem de fora (nome de grupo, bio do ROBLOX):
/// em embed, `[x](url)` vira link clicavel e o resto muda a formatacao.
pub fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '[' | ']' | '(' | ')' | '#' | '<' | '@'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Caractere de controle ou invisivel (largura zero, bidi, soft hyphen): serve
/// para esconder ou trocar a ordem de um nome.
pub fn has_hidden_chars(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{00AD}'
                    | '\u{034F}'
                    | '\u{061C}'
                    | '\u{180E}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
                    | '\u{FFF9}'..='\u{FFFB}'
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapa_link_e_mencao() {
        assert_eq!(
            escape_markdown("[clique](https://x.test) @everyone"),
            "\\[clique\\]\\(https://x.test\\) \\@everyone"
        );
        assert_eq!(escape_markdown("plain"), "plain");
    }

    #[test]
    fn acha_caractere_escondido() {
        assert!(has_hidden_chars("ab\u{200B}c"));
        assert!(has_hidden_chars("a\u{202E}b"));
        assert!(has_hidden_chars("a\nb"));
        assert!(!has_hidden_chars("Ana María_1"));
    }
}
