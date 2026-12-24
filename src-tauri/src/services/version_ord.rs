//! Сравнение и разбор версий загрузчиков (NeoForge, Forge, Fabric, Quilt).
//!
//! Строковое сравнение версий ошибается: "21.1.9" > "21.1.233" лексикографически,
//! а префикс "21.1" без точки цепляет "21.11.48" (это уже другая версия Minecraft).
//! Поэтому сравниваем числовые компоненты, а релиз считаем старше beta/alpha.

/// Ключ сортировки: (релиз=1 / пререлиз=0, числовые компоненты, исходная строка).
pub fn version_sort_key(v: &str) -> (u8, Vec<u64>, String) {
    let low = v.trim().to_lowercase();
    let pre = low.contains("beta")
        || low.contains("alpha")
        || low.contains("snapshot")
        || low.contains("-rc")
        || low.contains("pre");
    let nums: Vec<u64> = low
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    (if pre { 0 } else { 1 }, nums, low)
}

/// Префикс версии NeoForge для версии Minecraft (1.21.1 -> "21.1", 1.21 -> "21.0").
pub fn neoforge_prefix(mc_version: &str) -> String {
    let parts: Vec<&str> = mc_version.split('.').collect();
    if parts.len() >= 3 && parts[0] == "1" {
        format!("{}.{}", parts[1], parts[2])
    } else if parts.len() == 2 && parts[0] == "1" {
        format!("{}.0", parts[1])
    } else if parts.len() >= 2 {
        format!("{}.{}", parts[0], parts[1])
    } else {
        mc_version.to_string()
    }
}

/// Совпадает ли версия NeoForge с данной версией Minecraft по префиксу:
/// строго "21.1." — чтобы 21.11.x не попадала к 1.21.1.
pub fn neoforge_version_matches_prefix(version: &str, mc_version: &str) -> bool {
    let p = neoforge_prefix(mc_version);
    version == p || version.starts_with(&format!("{p}."))
}

/// Достаёт версию загрузчика из id версии в .minecraft/versions.
pub fn extract_loader_version(loader: &str, mc: &str, version_id: &str) -> Option<String> {
    let low = version_id.to_lowercase();
    let mc_low = mc.to_lowercase();
    match loader {
        "neoforge" => low.strip_prefix("neoforge-").map(|s| s.to_string()),
        "forge" => {
            let pref = format!("{mc_low}-forge-");
            if let Some(v) = low.strip_prefix(&pref) {
                Some(v.to_string())
            } else {
                low.find("-forge-").map(|i| low[i + 7..].to_string())
            }
        }
        "fabric" => {
            let pref = "fabric-loader-";
            let suf = format!("-{mc_low}");
            low.strip_prefix(pref)
                .and_then(|s| s.strip_suffix(&suf))
                .map(|s| s.to_string())
        }
        "quilt" => {
            let pref = "quilt-loader-";
            let suf = format!("-{mc_low}");
            low.strip_prefix(pref)
                .and_then(|s| s.strip_suffix(&suf))
                .map(|s| s.to_string())
        }
        _ => None,
    }
}
