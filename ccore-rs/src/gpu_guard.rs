//! O PC que roda o bot tambem e o PC de jogo. A IA local cede a placa:
//! jogo aberto derruba o modelo, e o modelo nunca passa do teto de VRAM.
//!
//! Jogo = processo lancado pela Steam (o `reaper` com `SteamLaunch`), um
//! `.exe` do Wine/Proton que nao seja peca do proprio Wine, o gamescope, o
//! Roblox (cliente nativo rodando um `Roblox.app`, ou o Sober), o Minecraft
//! (cliente Java), ou um nome que o config listar.

use tokio::process::Command;

/// Processos do proprio Wine/Proton e da Steam do Proton: nao sao jogo.
const WINE_SYSTEM: &[&str] = &[
    "explorer.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "rpcss.exe",
    "svchost.exe",
    "conhost.exe",
    "rundll32.exe",
    "start.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "steamerrorreporter.exe",
    "wineboot.exe",
    "winemenubuilder.exe",
    "tabtip.exe",
    "cmd.exe",
    "csrss.exe",
    "winlogon.exe",
    "wininit.exe",
    "lsass.exe",
    "smss.exe",
    "ntoskrnl.exe",
    "dllhost.exe",
    "sihost.exe",
    "taskhostw.exe",
];

/// Classes de entrada do cliente do Minecraft (vanilla, Prism, Fabric).
const MINECRAFT_MAINS: &[&str] = &[
    "net.minecraft.client.main.Main",
    "org.prismlauncher.EntryPoint",
    "net.fabricmc.loader.impl.launch.knot.KnotClient",
];

/// Um processo (nome curto e linha de comando com `\0` trocado por espaco)
/// e jogo? Devolve o nome pra mostrar.
pub fn game_name(comm: &str, cmdline: &str, extra: &[String]) -> Option<String> {
    let comm_l = comm.to_lowercase();
    if extra.iter().any(|e| e.eq_ignore_ascii_case(comm)) {
        return Some(comm.to_owned());
    }
    if comm_l == "gamescope" || comm_l == "gamescope-wl" {
        return Some(comm.to_owned());
    }
    if cmdline.contains("SteamLaunch") && cmdline.contains("AppId=") {
        return Some("jogo da Steam".to_owned());
    }
    let tokens = || cmdline.split_whitespace();
    // Cliente nativo do Roblox: `<launcher> run .../Roblox.app ...`; o comm
    // dele e "Main", sem nada que lembre o jogo.
    if comm_l == "sober"
        || tokens().any(|t| {
            let t = t.trim_end_matches('/');
            t == "Roblox.app" || t.ends_with("/Roblox.app") || t.contains("org.vinegarhq.Sober")
        })
    {
        return Some("Roblox".to_owned());
    }
    if tokens().any(|t| MINECRAFT_MAINS.contains(&t)) {
        return Some("Minecraft".to_owned());
    }
    // O comm tem no maximo 15 caracteres: o nome inteiro vem da linha de comando.
    let first = tokens().next().unwrap_or("");
    let exe = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .to_lowercase();
    (exe.ends_with(".exe") && !WINE_SYSTEM.contains(&exe.as_str())).then_some(exe)
}

#[cfg(test)]
fn is_game(comm: &str, cmdline: &str, extra: &[String]) -> bool {
    game_name(comm, cmdline, extra).is_some()
}

/// O primeiro jogo aberto, pelo nome, ou None.
pub fn game_running(extra: &[String]) -> Option<String> {
    let dir = std::fs::read_dir("/proc").ok()?;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let base = format!("/proc/{pid}");
        let Ok(comm) = std::fs::read_to_string(format!("{base}/comm")) else {
            continue;
        };
        let cmdline = std::fs::read(format!("{base}/cmdline"))
            .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
            .unwrap_or_default();
        if let Some(game) = game_name(comm.trim(), &cmdline, extra) {
            return Some(game);
        }
    }
    None
}

/// Soma das linhas `pid, MiB` do nvidia-smi cujo pid e do processo `comm`.
pub fn sum_for(csv: &str, is_ours: impl Fn(u32) -> bool) -> u64 {
    csv.lines()
        .filter_map(|line| {
            let mut parts = line.split(',').map(str::trim);
            let pid = parts.next()?.parse::<u32>().ok()?;
            let mib = parts.next()?.parse::<u64>().ok()?;
            is_ours(pid).then_some(mib)
        })
        .sum()
}

/// VRAM (MiB) usada pelos processos com esse nome. None: nao deu para ler.
pub async fn vram_of(comm: &str) -> Option<u64> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())?;
    let csv = String::from_utf8_lossy(&output.stdout);
    Some(sum_for(&csv, |pid| {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == comm)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jogos() {
        let none: &[String] = &[];
        assert!(is_game(
            "reaper",
            "/home/x/.steam/ubuntu12_32/reaper SteamLaunch AppId=570 -- /games/dota2",
            none
        ));
        assert!(is_game(
            "Game.exe",
            "Z:\\games\\Elden\\eldenring.exe -x",
            none
        ));
        assert!(is_game("gamescope", "gamescope -W 1920 -- x", none));
        assert_eq!(
            game_name(
                "Main",
                "/home/x/.local/share/ginrose/rosemary/rosemary run /home/x/.local/share/ginrose/versions/version-1/Roblox.app -protocolString x",
                none
            )
            .as_deref(),
            Some("Roblox")
        );
        assert!(is_game("sober", "/app/bin/sober", none));
        assert_eq!(
            game_name(
                "java",
                "/usr/bin/java -Xmx4G -cp a.jar org.prismlauncher.EntryPoint",
                none
            )
            .as_deref(),
            Some("Minecraft")
        );
        assert!(is_game(
            "minecraft",
            "java -jar x",
            &["minecraft".to_owned()]
        ));
    }

    #[test]
    fn nao_jogos() {
        let none: &[String] = &[];
        assert!(!is_game("steam", "/usr/bin/steam -silent", none));
        assert!(!is_game(
            "steamwebhelper",
            "steamwebhelper --type=renderer",
            none
        ));
        assert!(!is_game(
            "services.exe",
            "C:\\windows\\system32\\services.exe",
            none
        ));
        assert!(!is_game(
            "explorer.exe",
            "C:\\windows\\system32\\explorer.exe /desktop",
            none
        ));
        assert!(!is_game("kitty", "kitty", none));
        assert!(!is_game(
            "csrss.exe",
            "C:\\windows\\system32\\csrss.exe",
            none
        ));
        assert!(!is_game(
            "rosemary",
            "/home/x/.local/share/ginrose/rosemary/rosemary",
            none
        ));
        assert!(!is_game(
            "java",
            "java -jar org.prismlauncher.PrismLauncher.jar",
            none
        ));
        assert!(!is_game("llama-server", "llama-server -m x.gguf", none));
    }

    #[test]
    fn soma_da_vram() {
        let csv = "123, 4100\n456, 900\nlixo\n789, 50\n";
        assert_eq!(sum_for(csv, |pid| pid == 123 || pid == 789), 4150);
        assert_eq!(sum_for("", |_| true), 0);
    }
}

#[cfg(test)]
mod live {
    /// Nesta maquina: `cargo test jogo_agora -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn jogo_agora() {
        println!("jogo aberto: {:?}", super::game_running(&[]));
    }
}
