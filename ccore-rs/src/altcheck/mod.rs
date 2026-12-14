//! Checagem de alt do /alistar-se contra a blacklist do quadro do Trello.
//!
//! - `secrets`: chaves de API, do ambiente ou do envFile
//! - `trello`: o quadro, so leitura e com cache
//! - `links`: Roblox ID provado pelo Sollarety ou pelo Bloxlink
//! - `evidence`: a PROVA que nega o alistamento (pura)

pub mod evidence;
pub mod links;
pub mod secrets;
pub mod trello;
