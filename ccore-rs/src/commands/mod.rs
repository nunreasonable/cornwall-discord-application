mod ai;
mod army;
mod audit;
mod checkaccounts;
mod checkspreadsheetinfo;
mod dashboardlink;
mod deployment;
mod enlistuser;
mod llm;
mod logs;
pub mod massdm;
mod messages;
mod moderation;
mod ping;
mod promotions;
mod regiment;
mod robloxenlist;
mod tts;
mod utility;

use crate::{Data, Error};

/// Um lugar so para a lista: comando fora daqui nao existe para o Discord.
pub fn all() -> Vec<poise::Command<Data, Error>> {
    let mut commands = vec![
        ping::ping(),
        logs::logs(),
        checkspreadsheetinfo::checkspreadsheetinfo(),
        enlistuser::enlistuser(),
        robloxenlist::alistar_se(),
        checkaccounts::checar_contas(),
        regiment::blacklist(),
        army::exercito(),
        regiment::nao_receber_dm(),
        regiment::receber_dm(),
        tts::tts(),
        tts::parar_tts(),
        tts::ignorar_tts(),
        massdm::dmreminder(),
        massdm::dmdeployment(),
        deployment::deployment(),
        messages::repost(),
        messages::messages(),
        utility::osinfo(),
        utility::vsfdliliane(),
        dashboardlink::dashboardlink(),
        llm::ia(),
        llm::llm_status(),
        ai::traduzir(),
        ai::resumo(),
        ai::desempenho(),
        ai::anuncio(),
        moderation::moderacao(),
        promotions::aplicar_promocoes(),
    ];
    commands.extend(audit::all());
    commands
}
