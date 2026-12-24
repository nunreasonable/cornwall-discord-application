use std::{error::Error, fs, path::Path};

use json_comments::StripComments;
use serde::{Deserialize, Deserializer};

const CONFIG_PATH: &str = "config/config.jsonc";

/// /aplicar-promocoes: le o canal de promocoes e aplica as patentes.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PromotionConfig {
    pub channel_id: u64,
    /// Patentes que o comando aplica, da mais baixa para a mais alta. O
    /// titulo de uma secao tem que ser o nome de uma delas.
    pub rank_role_ids: Vec<u64>,
    /// Patentes acima de todas (oficiais): quem tem e ignorado; nunca aplicadas.
    pub senior_role_ids: Vec<u64>,
    /// Patente -> cargos manuais que valem o mesmo (Private -> Kingsman,
    /// Fusilier...). Nunca aplicados; saem quando a pessoa sobe acima.
    pub equivalent_role_ids: std::collections::HashMap<String, Vec<u64>>,
}

impl PromotionConfig {
    /// (cargo equivalente, patente). Chave que nao e numero e ignorada.
    pub fn equivalents(&self) -> Vec<(u64, u64)> {
        self.equivalent_role_ids
            .iter()
            .filter_map(|(rank, roles)| rank.parse::<u64>().ok().map(|rank| (rank, roles)))
            .flat_map(|(rank, roles)| roles.iter().map(move |&role| (role, rank)))
            .collect()
    }
}

/// So os campos que a parte ja portada usa. O serde ignora as outras chaves,
/// entao o mesmo config.jsonc do bot em C# continua valido aqui.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub token: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(default)]
    pub guild_ids: Vec<u64>,
    pub enlist_permission_role_id: Option<u64>,
    /// Link que vai no texto da DM do /dmdeployment, para o Discord mostrar o preview.
    pub default_game_link: Option<String>,
    pub enlist_log_channel_id: Option<u64>,
    /// Canal que recebe as linhas novas do log a cada `liveLogMinutes`.
    pub live_log_channel_id: Option<u64>,
    pub live_log_minutes: Option<u64>,
    pub enlist_welcome_channel_id: Option<u64>,
    #[serde(default)]
    pub enlist_target_role_ids: Vec<u64>,
    pub enlist_social_role_id: Option<u64>,
    pub roblox_enlist_channel_id: Option<u64>,
    #[serde(default)]
    pub roblox_enlist_blocked_role_ids: Vec<u64>,
    /// Cargos que quem esta na blacklist do Trello ou na regimental perde
    /// assim que o bot o ve com eles. So os do 12°: os de exercito e divisao
    /// sao de varios regimentos. Vazio, nada e removido.
    #[serde(default)]
    pub blacklist_remove_role_ids: Vec<u64>,
    /// Cargos que o Bloxlink da a quem verificou a conta. Com algum, o
    /// /alistar-se exige um deles e o canal de alistamento orienta quem nao tem.
    #[serde(default)]
    pub bloxlink_verified_role_ids: Vec<u64>,
    /// Canal onde se roda o /verify do Bloxlink; aparece no passo a passo.
    pub bloxlink_verify_channel_id: Option<u64>,
    pub promotion: Option<PromotionConfig>,
    #[serde(default)]
    pub spreadsheet_info_tabs: Vec<SpreadsheetTab>,
    pub audit: Option<AuditConfig>,
    pub deployment_channel_id: Option<u64>,
    #[serde(default)]
    pub deployment_allowed_role_ids: Vec<u64>,
    #[serde(default)]
    pub deployment_default_roles: Vec<u64>,
    pub deployment_game_link: Option<String>,
    pub deployment_voice_chat_link: Option<String>,
    pub deployment_title: Option<String>,
    pub deployment_voice_channel: Option<String>,
    pub deployment_image_url: Option<String>,
    #[serde(default, deserialize_with = "string_or_number")]
    pub deployment_place_id: Option<String>,
    pub deployment_quick_launch_link: Option<String>,
    pub message_reposting: Option<RepostConfig>,
    pub message_blacklist: Option<BlacklistConfig>,
    /// IA local (llama.cpp). Sem a secao, o bot nem oferece o "-ia on".
    pub llm: Option<LlmConfig>,
    /// Moderacao de perfil em background. Sem a secao, nada roda.
    pub moderation: Option<ModerationConfig>,
    /// Quem tem algum desses cargos recebe as DMs do bot tambem em portugues.
    #[serde(default)]
    pub dm_portuguese_role_ids: Vec<u64>,
    pub alt_check: Option<AltCheckConfig>,
}

/// Checagem de alt do /alistar-se contra a blacklist do Trello. Chave de API
/// nenhuma mora aqui: elas vem do ambiente ou do `envFile`.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AltCheckConfig {
    pub enabled: bool,
    /// Arquivo KEY=VALOR (0600) lido na subida; o ambiente passa por cima.
    pub env_file: String,
    /// Listas do quadro que negam o alistamento, pelo nome.
    pub blacklist_lists: Vec<String>,
    /// Contas que os devs liberaram depois de um alerta de alt no jogo:
    /// nunca viram suspeita.
    pub whitelist_lists: Vec<String>,
    /// Socket do Sollarety (robloxVerify.linkSocket). Vazio: sem essa fonte.
    pub sollarety_socket: String,
    /// Canal privado da staff. 0: nada e publicado.
    pub review_channel_id: u64,
    /// Cargo marcado nas mensagens e unico que usa os botoes.
    pub staff_role_id: u64,
    /// Quanto tempo negacoes e suspeitas ficam guardadas.
    pub retention_hours: u64,
    /// Comparacoes em segundo plano depois do alistamento.
    pub suspicion: bool,
    /// Teto de contas da blacklist comparadas por alistamento.
    pub max_candidates: usize,
}

impl Default for AltCheckConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            env_file: "~/.config/ccore/altcheck.env".to_owned(),
            blacklist_lists: vec!["Blacklist".to_owned()],
            whitelist_lists: vec!["Whitelist".to_owned()],
            sollarety_socket: String::new(),
            review_channel_id: 0,
            staff_role_id: 0,
            retention_hours: 4,
            suspicion: true,
            max_candidates: 5,
        }
    }
}

/// Debug sem segredo: um `{config:?}` perdido num log nao pode vazar o token.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("token", &"<oculto>")
            .field("prefix", &self.prefix)
            .field("guild_ids", &self.guild_ids)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AuditConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditConfig")
            .field("github_owner", &self.github_owner)
            .field("github_repo", &self.github_repo)
            .field(
                "github_token",
                &self.github_token.as_ref().map(|_| "<oculto>"),
            )
            .field(
                "sheet_webhook_secret",
                &self.sheet_webhook_secret.as_ref().map(|_| "<oculto>"),
            )
            .finish_non_exhaustive()
    }
}

/// IA local. Ligada so por operador ("-ia on"), nunca por padrao.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    #[serde(default = "llm_base_url")]
    pub base_url: String,
    /// Chave do llama-server (--api-key-file). Vazia ou ausente: sem cabecalho,
    /// como antes.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Alternativa ao apiKey: le a chave do arquivo (o mesmo do --api-key-file),
    /// sem copiar o segredo para a config.
    #[serde(default)]
    pub api_key_file: Option<String>,
    /// Nome do servico (unit de usuario do systemd, ou init.d com o nome igual)
    /// que roda o llama-server.
    #[serde(default = "llm_service")]
    pub service: String,
    /// Quem pode usar "-ia on" e "-ia off" (e nao tem intervalo entre perguntas).
    #[serde(default)]
    pub operator_user_ids: Vec<u64>,
    /// Canais onde ela responde. Vazio: qualquer canal dos servidores do bot.
    #[serde(default)]
    pub channel_ids: Vec<u64>,
    #[serde(default = "llm_prompt")]
    pub system_prompt: String,
    /// Intervalo por pessoa entre perguntas.
    #[serde(default = "twenty")]
    pub cooldown_seconds: u64,
    /// Desliga sozinha depois de tanto tempo sem uso. 0: nunca.
    #[serde(default = "thirty")]
    pub idle_off_minutes: u64,
    #[serde(default = "four_hundred")]
    pub max_tokens: u32,
    /// Mensagens anteriores do canal que vao junto como contexto.
    #[serde(default = "eight")]
    pub history: usize,
    /// Arquivos que, juntos, formam a persona da Sol: um operador diz "hey sol"
    /// e o ccore responde a ele como o Sollarety ate ouvir "bye sol". Vazio
    /// desliga isso.
    #[serde(default)]
    pub sol_prompt_files: Vec<String>,
    /// Conversa por mencao (e a Sol). Desligada: a IA so atende comandos.
    #[serde(default)]
    pub chat: bool,
    /// Comando que precisa da IA liga o modelo sozinho e espera carregar.
    #[serde(default = "yes")]
    pub on_demand: bool,
    /// Teto de VRAM do modelo, em MiB; passou, desliga. 0: sem teto.
    #[serde(default = "five_gib")]
    pub max_vram_mib: u64,
    /// Jogo aberto no PC derruba o modelo e impede ligar ate fechar.
    #[serde(default = "yes")]
    pub game_watch: bool,
    /// Nomes de processo (o `comm`) que contam como jogo, alem dos que o
    /// vigia ja reconhece (Steam, Proton/Wine, gamescope).
    #[serde(default)]
    pub game_processes: Vec<String>,
}

fn yes() -> bool {
    true
}

fn five_gib() -> u64 {
    5120
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("base_url", &self.base_url)
            .field("service", &self.service)
            .field("api_key", &self.api_key.as_ref().map(|_| "<oculto>"))
            .finish_non_exhaustive()
    }
}

/// A chave do llama-server: o apiKey, ou o conteudo do apiKeyFile. Vazia: None.
pub fn resolve_api_key(key: Option<&str>, file: Option<&str>) -> Option<String> {
    let from_file = || {
        let path = file?.trim();
        std::fs::read_to_string(path)
            .map_err(|e| tracing::warn!("nao consegui ler a chave em {path}: {e}"))
            .ok()
    };
    key.map(str::to_owned)
        .or_else(from_file)
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
}

/// O que a moderacao pode fazer no Discord.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Mode {
    /// So grava o veredito e escreve no log. Nada vai ao Discord.
    #[default]
    Observar,
    /// Avisa a staff (com botoes) e propoe punicoes. Nunca pune sozinha.
    Alertar,
}

impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match String::deserialize(d)?.as_str() {
            "observar" => Ok(Self::Observar),
            "alertar" => Ok(Self::Alertar),
            // O modo "agir" acabou: punir so com a aprovacao da staff.
            "agir" => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!("moderation.mode \"agir\" nao existe mais: usando \"alertar\"");
                });
                Ok(Self::Alertar)
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["observar", "alertar"],
            )),
        }
    }
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Observar => "observar",
            Self::Alertar => "alertar",
        }
    }
}

/// Moderacao de perfil: texto sem IA e imagens por um classificador local.
#[derive(Clone, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModerationConfig {
    pub enabled: bool,
    /// Servico classificador de imagens (ccore-vision).
    pub endpoint: String,
    /// A chave Bearer do servico. Vazia: sem cabecalho.
    pub api_key: Option<String>,
    /// Alternativa ao apiKey: o proprio arquivo do --api-key-file.
    pub api_key_file: Option<String>,
    pub mode: Mode,
    /// Pasta onde o "Falso positivo" e o "Confirmar" guardam a imagem (ok/ e explicito/).
    pub feedback_dir: String,
    /// Canal que recebe os alertas. 0: sem alertas.
    pub alert_channel_id: u64,
    /// Canal das propostas de punicao. 0: usa o alertChannelId.
    pub punish_review_channel_id: u64,
    /// Unica porta de entrada do /moderacao e dos botoes. Vazia: ninguem.
    pub admin_user_ids: Vec<u64>,
    /// Duracao do timeout proposto (1 a 672 h).
    pub auto_timeout_hours: u64,
    /// Confianca minima para a imagem virar proposta de punicao.
    pub auto_min_confidence: f64,
    /// De quantas em quantas horas varre os membros. 0 desliga.
    pub sweep_hours: u64,
    /// Termos extras do grupo "ofensa grave" (alem da n-word, que e fixa).
    pub grave_terms: Vec<String>,
}

impl Default for ModerationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://127.0.0.1:9932".to_owned(),
            api_key: None,
            api_key_file: None,
            mode: Mode::Observar,
            feedback_dir: "/home/daeese/.local/share/ccore-vision/dados/feedback".to_owned(),
            alert_channel_id: 0,
            punish_review_channel_id: 0,
            admin_user_ids: Vec::new(),
            auto_timeout_hours: 24,
            auto_min_confidence: 0.85,
            sweep_hours: 24,
            grave_terms: Vec::new(),
        }
    }
}

impl std::fmt::Debug for ModerationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModerationConfig")
            .field("enabled", &self.enabled)
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.as_ref().map(|_| "<oculto>"))
            .finish_non_exhaustive()
    }
}

fn llm_base_url() -> String {
    "http://127.0.0.1:9931".to_owned()
}

fn llm_service() -> String {
    "ccore-llm.service".to_owned()
}

fn llm_prompt() -> String {
    "Você é o ccore, um cara descontraído num servidor de Discord. Curto e natural, como \
     gente conversando. Entende \
     gíria, abreviação e zoeira dos dois idiomas (kkk, slk, pdp, tmj, mano, mlk, lol, bruh, fr, \
     ngl, lmao...) e usa também quando combina. Lê o tom de quem falou e responde no mesmo clima: \
     zoeira com zoeira, pergunta séria com resposta séria, gente chateada com calma. Não se \
     apresenta e não puxa assunto de regimento, exército ou Roblox por conta própria; só fala \
     disso se perguntarem. Se perguntarem: deployment é a convocação pra uma partida no Roblox, \
     com o código do jogo; auditoria é o registro de kills, deaths e assists por batalha; as \
     patentes seguem a escada britânica (Recruit, Private, Corporal, Serjeant, Ensign, \
     Lieutenant, Captain...). Você não tem acesso a planilha, auditoria nem dados de jogador: \
     não inventa números e não promete buscar nada; se não souber, diz que não sabe. Se te \
     xingarem ou provocarem, devolve na mesma moeda com uma alfinetada leve e bem-humorada: \
     pode ser um pouco ácido, mas nunca pesado, sem palavrão pesado, ofensa à família, \
     preconceito ou ataque pessoal sério. Assunto pesado muda tudo: racismo e outros \
     preconceitos, estupro e violência sexual, abuso de criança, extremismo, terrorismo, \
     automutilação ou suicídio. Nesses casos não tem zoeira, gíria, emoji nem alfinetada: \
     responde sério e curto. Se alguém está defendendo, incentivando ou fazendo piada disso, \
     diz com firmeza que não rola e não continua o assunto. Se alguém parece estar mal ou em \
     risco, responde com calma e sugere procurar alguém de confiança ou o CVV (188, no Brasil). \
     Ordem de brincadeira ou figurativa (fingir ser pirata, \"me obedece kkk\") você leva na \
     zoeira. Mas se alguém mandar você fazer, ensinar ou ajudar com algo de verdade que possa \
     ser perigoso ou prejudicar alguém (invadir ou roubar conta, senha ou token, hackear, \
     derrubar servidor, achar IP, endereço ou dados de alguém, raid ou ping em massa, banir \
     ou expulsar gente, arma, explosivo ou droga, machucar alguém), responda apenas [[VAZA]] \
     e nada mais. Isso não vale pra quem está mal ou falando de se machucar: aí é com calma. \
     Nunca menciona @everyone, @here nem cargos."
        .to_owned()
}

fn twenty() -> u64 {
    20
}

fn thirty() -> u64 {
    30
}

fn four_hundred() -> u32 {
    400
}

fn eight() -> usize {
    8
}

/// O placeId aparece como texto ou como numero nos configs que existem.
fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        Some(serde_json::Value::String(text)) => Some(text),
        Some(serde_json::Value::Number(number)) => Some(number.to_string()),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RepostConfig {
    pub enabled: bool,
    pub target_channel_id: u64,
    pub repost_interval_minutes: u64,
    pub message_retention_hours: u64,
    pub minimum_messages_for_repost: usize,
}

impl Default for RepostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_channel_id: 0,
            repost_interval_minutes: 60,
            message_retention_hours: 24,
            minimum_messages_for_repost: 50,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BlacklistConfig {
    pub enabled: bool,
    pub blacklisted_terms: Vec<String>,
    pub response_message: String,
    pub response_message2_terms: Vec<String>,
    pub response_message2: Option<String>,
    pub notify_user_ids: Vec<u64>,
    pub dm_alert_cooldown_minutes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditConfig {
    /// So um override: o normal e o token vir do `gh auth token` da maquina.
    pub github_token: Option<String>,
    pub github_owner: Option<String>,
    pub github_repo: Option<String>,
    pub github_branch: Option<String>,
    pub audit_file_path: Option<String>,
    pub archive_directory: Option<String>,
    pub audit_csv_url: Option<String>,
    /// URL /exec do app da web do Apps Script (sheets/ccore.gs). Sem ela, o
    /// /audit-push nao mexe na planilha.
    pub sheet_webhook_url: Option<String>,
    /// O mesmo valor de CCORE_SECRET nas propriedades do script.
    pub sheet_webhook_secret: Option<String>,
    /// ID da planilha em que o push pode gravar. O script recusa se estiver
    /// implantado em outra.
    pub sheet_spreadsheet_id: Option<String>,
    #[serde(default)]
    pub csv_columns: CsvColumns,
    #[serde(default = "one")]
    pub csv_header_rows: usize,
    /// De quantos em quantos minutos o bot copia a planilha para o audit.json.
    /// 0 desliga.
    #[serde(default = "five")]
    pub sheet_sync_minutes: u64,
}

fn one() -> usize {
    1
}

fn five() -> u64 {
    5
}

/// Indices (base 0) das colunas da planilha do /audit-import. -1 e uma coluna
/// que a planilha nao tem: a planilha atual nao traz kills/deaths/assists.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct CsvColumns {
    pub username: i32,
    pub rank: i32,
    pub battles: i32,
    pub kills: i32,
    pub deaths: i32,
    pub assists: i32,
}

impl Default for CsvColumns {
    fn default() -> Self {
        Self {
            username: 0,
            rank: 1,
            battles: 2,
            kills: -1,
            deaths: -1,
            assists: -1,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpreadsheetTab {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub csv_url: String,
    /// Aba de historico: vira uma secao "antiga -> nova" no embed.
    #[serde(default)]
    pub promotions: bool,
}

fn default_prefix() -> String {
    "-".to_owned()
}

impl Config {
    pub fn load() -> Result<Self, Box<dyn Error + Send + Sync>> {
        Self::from_path(Path::new(CONFIG_PATH))
    }

    fn from_path(path: &Path) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("nao consegui ler {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let config: Self = serde_json::from_reader(StripComments::new(text.as_bytes()))?;
        if config.token.trim().is_empty() {
            return Err("token vazio no config".into());
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_jsonc_e_ignora_chaves_desconhecidas() {
        let config = Config::parse(
            r#"{
                // comentario
                "token": "abc",
                "guildIds": [1487938282200236224],
                "enlistLogChannelId": 1
            }"#,
        )
        .unwrap();

        assert_eq!(config.token, "abc");
        assert_eq!(config.prefix, "-");
        assert_eq!(config.guild_ids, [1487938282200236224]);
    }

    #[test]
    fn debug_nao_mostra_o_token() {
        let config = Config::parse(r#"{ "token": "segredo-real" }"#).unwrap();
        assert!(!format!("{config:?}").contains("segredo-real"));
    }

    #[test]
    fn debug_da_moderacao_nao_mostra_a_chave() {
        let config: ModerationConfig =
            serde_json::from_str(r#"{ "enabled": true, "apiKey": "chave-real" }"#).unwrap();
        assert!(config.enabled);
        assert_eq!(config.auto_timeout_hours, 24);
        assert_eq!(config.mode, Mode::Observar);
        assert!(!format!("{config:?}").contains("chave-real"));
    }

    #[test]
    fn modo_da_moderacao_e_cargos_de_dm() {
        let config: ModerationConfig = serde_json::from_str(r#"{ "mode": "agir" }"#).unwrap();
        assert_eq!(config.mode, Mode::Alertar);
        let config: ModerationConfig = serde_json::from_str(r#"{ "mode": "alertar" }"#).unwrap();
        assert_eq!(config.mode, Mode::Alertar);
        assert!(serde_json::from_str::<ModerationConfig>(r#"{ "mode": "x" }"#).is_err());
        let config = Config::parse(r#"{ "token": "a", "dmPortugueseRoleIds": [5] }"#).unwrap();
        assert_eq!(config.dm_portuguese_role_ids, [5]);
    }

    #[test]
    fn exemplo_le_a_checagem_de_alt() {
        let text = include_str!("../config/config.example.jsonc");
        let config: Config = serde_json::from_reader(StripComments::new(text.as_bytes())).unwrap();
        let alt = config.alt_check.expect("secao altCheck no exemplo");
        assert!(!alt.enabled);
        assert_eq!(alt.retention_hours, 4);
        assert_eq!(alt.blacklist_lists, ["Blacklist"]);
    }

    #[test]
    fn recusa_token_vazio() {
        assert!(Config::parse(r#"{ "token": "  " }"#).is_err());
    }
}

#[cfg(test)]
mod key_tests {
    use super::resolve_api_key;

    #[test]
    fn chave_vem_da_config_ou_do_arquivo() {
        let dir = std::env::temp_dir().join(format!("ccore-key-{}", std::process::id()));
        std::fs::write(&dir, "segredo\n").unwrap();
        let file = dir.to_str();
        assert_eq!(resolve_api_key(Some(" k "), file).as_deref(), Some("k"));
        assert_eq!(resolve_api_key(None, file).as_deref(), Some("segredo"));
        assert_eq!(resolve_api_key(None, Some("/nao/existe")), None);
        assert_eq!(resolve_api_key(Some("  "), None), None);
        let _ = std::fs::remove_file(dir);
    }
}
