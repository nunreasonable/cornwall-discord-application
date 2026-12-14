//! Prova de que a pessoa e dona da conta ROBLOX: um codigo no perfil (bio).
//! Um codigo ativo por pessoa; pedir outro invalida o anterior.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use unicode_normalization::UnicodeNormalization;

/// Sem 0/O e 1/I/L: o codigo e copiado para o perfil a olho.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_CHARS: usize = 8;
pub const TTL: Duration = Duration::from_secs(14 * 60);
const MAX_ATTEMPTS: u8 = 8;
const MAX_PENDING: usize = 1024;

struct Pending {
    code: String,
    roblox_id: u64,
    issued: Instant,
    attempts: u8,
}

static PENDING: LazyLock<Mutex<HashMap<u64, Pending>>> = LazyLock::new(Default::default);

#[derive(Debug, PartialEq, Eq)]
pub enum Proof {
    Confirmed,
    /// O codigo nao esta no perfil (ainda).
    Missing,
    /// Sem codigo ativo, vencido ou conta diferente: pedir de novo.
    Expired,
    TooMany,
}

/// CORN-XXXX-XXXX do sistema operacional. Bytes acima de 247 sao descartados
/// para nao viciar o sorteio.
pub fn generate_code() -> String {
    let limit = (256 / ALPHABET.len() * ALPHABET.len()) as u8;
    let mut chars = String::with_capacity(CODE_CHARS);
    while chars.len() < CODE_CHARS {
        let mut buf = [0u8; 16];
        getrandom::fill(&mut buf).expect("sem fonte de aleatoriedade do sistema");
        for byte in buf {
            if byte < limit && chars.len() < CODE_CHARS {
                chars.push(ALPHABET[byte as usize % ALPHABET.len()] as char);
            }
        }
    }
    format!("CORN-{}-{}", &chars[..4], &chars[4..])
}

/// So letras e numeros, em maiusculas: o perfil pode ter o codigo colado a
/// outro texto, com outro tipo de hifen ou em caixa diferente.
fn normalize(text: &str) -> String {
    text.nfkc()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_uppercase)
        .collect()
}

/// O perfil tem o codigo, depois de normalizar os dois lados.
pub fn bio_has_code(code: &str, bio: &str) -> bool {
    let code = normalize(code);
    !code.is_empty() && normalize(bio).contains(&code)
}

/// Gera o codigo da pessoa para essa conta ROBLOX.
pub fn issue(user: u64, roblox_id: u64) -> String {
    let code = generate_code();
    let mut map = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, p| now.saturating_duration_since(p.issued) < TTL);
    if map.len() >= MAX_PENDING {
        map.clear();
    }
    map.insert(
        user,
        Pending {
            code: code.clone(),
            roblox_id,
            issued: now,
            attempts: 0,
        },
    );
    code
}

/// Confere o perfil lido agora. So `Confirmed` gasta o codigo.
pub fn check(user: u64, roblox_id: u64, bio: &str) -> Proof {
    let mut map = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    check_in(&mut map, user, roblox_id, bio, Instant::now())
}

fn check_in(
    map: &mut HashMap<u64, Pending>,
    user: u64,
    roblox_id: u64,
    bio: &str,
    now: Instant,
) -> Proof {
    let Some(pending) = map.get_mut(&user) else {
        return Proof::Expired;
    };
    if pending.roblox_id != roblox_id || now.saturating_duration_since(pending.issued) >= TTL {
        map.remove(&user);
        return Proof::Expired;
    }
    pending.attempts += 1;
    if bio_has_code(&pending.code, bio) {
        map.remove(&user);
        return Proof::Confirmed;
    }
    if pending.attempts >= MAX_ATTEMPTS {
        map.remove(&user);
        return Proof::TooMany;
    }
    Proof::Missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codigo_tem_formato_e_alfabeto() {
        for _ in 0..200 {
            let code = generate_code();
            assert_eq!(code.len(), 14);
            let body: Vec<u8> = code[5..].bytes().filter(|b| *b != b'-').collect();
            assert_eq!(body.len(), 8);
            assert!(code.starts_with("CORN-") && code.as_bytes()[9] == b'-');
            assert!(body.iter().all(|b| ALPHABET.contains(b)));
        }
        assert_ne!(generate_code(), generate_code());
    }

    #[test]
    fn perfil_com_o_codigo_confere() {
        assert!(bio_has_code("CORN-AB2C-D3EF", "Oi! corn-ab2c-d3ef  fim"));
        assert!(bio_has_code("CORN-AB2C-D3EF", "CORNAB2CD3EF"));
        assert!(bio_has_code("CORN-AB2C-D3EF", "ＣＯＲＮ‑ＡＢ２Ｃ‑Ｄ３ＥＦ"));
        assert!(!bio_has_code("CORN-AB2C-D3EF", "CORN-AB2C-D3EG"));
        assert!(!bio_has_code("CORN-AB2C-D3EF", ""));
        assert!(!bio_has_code("", "qualquer coisa"));
    }

    #[test]
    fn prova_vale_uma_vez_e_expira() {
        let mut map = HashMap::new();
        let now = Instant::now();
        let at = |ago: u64| now - Duration::from_secs(ago);
        let put = |map: &mut HashMap<u64, Pending>, issued| {
            map.insert(
                1,
                Pending {
                    code: "CORN-AAAA-BBBB".into(),
                    roblox_id: 7,
                    issued,
                    attempts: 0,
                },
            );
        };

        put(&mut map, at(0));
        assert_eq!(check_in(&mut map, 1, 7, "nada", now), Proof::Missing);
        assert_eq!(
            check_in(&mut map, 1, 8, "CORN-AAAA-BBBB", now),
            Proof::Expired
        );
        assert_eq!(
            check_in(&mut map, 1, 7, "CORN-AAAA-BBBB", now),
            Proof::Expired
        );

        put(&mut map, at(0));
        assert_eq!(
            check_in(&mut map, 1, 7, "cornaaaabbbb", now),
            Proof::Confirmed
        );
        assert_eq!(
            check_in(&mut map, 1, 7, "cornaaaabbbb", now),
            Proof::Expired
        );

        put(&mut map, at(15 * 60));
        assert_eq!(
            check_in(&mut map, 1, 7, "CORN-AAAA-BBBB", now),
            Proof::Expired
        );

        put(&mut map, at(0));
        for _ in 0..MAX_ATTEMPTS - 1 {
            assert_eq!(check_in(&mut map, 1, 7, "x", now), Proof::Missing);
        }
        assert_eq!(check_in(&mut map, 1, 7, "x", now), Proof::TooMany);
    }

    #[test]
    fn pedir_outro_codigo_invalida_o_anterior() {
        let first = issue(900_001, 5);
        let second = issue(900_001, 5);
        assert_eq!(check(900_001, 5, &first), Proof::Missing);
        assert_eq!(check(900_001, 5, &second), Proof::Confirmed);
    }
}
