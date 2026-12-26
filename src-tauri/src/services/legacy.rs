//! Одноразовая миграция данных пользователя из Electron-версии FR-Launcher.
//!
//! Electron хранил настройки в `%APPDATA%\FR-Launcher` (userData):
//!   - playtime.json        -> ~/.fr-launcher/stats.json (суммируем секунды/сессии)
//!   - theme/bg.*           -> ~/.fr-launcher/backgrounds/bg.*
//!   - link-stats.json      -> ~/.fr-launcher/link-stats.json
//!   - Local Storage (leveldb): fr_account, fr_links
//!   - ~/.fr-launcher/ms_account.json -> accounts.json
//!
//! Запускается один раз при старте; маркер — ~/.fr-launcher/.legacy-migrated.
//! Настройки интерфейса (fr_cust/fr_settings) и config.json с токеном не трогаем.

use crate::error::Result;
use crate::models::{AccountsStore, AuthAccount};
use crate::services::{auth, paths};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn legacy_root() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("FR-Launcher"))
}

fn migrated_marker() -> PathBuf {
    paths::data_root().join(".legacy-migrated")
}

/// Выполняет миграцию, если она ещё не делалась и старые данные существуют.
pub fn run() {
    cleanup_old_install();
    let marker = migrated_marker();
    if marker.exists() {
        return;
    }
    let Some(root) = legacy_root() else {
        return;
    };
    if !root.exists() {
        // Старой версии нет — переносить нечего (маркер не ставим).
        return;
    }
    let _ = std::fs::create_dir_all(paths::data_root());

    if let Err(e) = migrate_stats(&root) {
        log::warn!("legacy: не удалось перенести playtime.json: {e}");
    }
    if let Err(e) = migrate_background(&root) {
        log::warn!("legacy: не удалось перенести фон: {e}");
    }
    if let Err(e) = migrate_link_stats(&root) {
        log::warn!("legacy: не удалось перенести link-stats.json: {e}");
    }
    let level = read_leveldb_values(&root);
    if let Err(e) = migrate_account(&level) {
        log::warn!("legacy: не удалось перенести аккаунт: {e}");
    }
    if let Err(e) = save_legacy_links(&level) {
        log::warn!("legacy: не удалось сохранить список лаунчеров: {e}");
    }

    let _ = std::fs::write(&marker, chrono::Utc::now().to_rfc3339());
    log::info!("legacy: миграция данных из Electron-версии завершена");
}

/// Удаляет старую установку Electron-лаунчера (FR-Launcher 0.1.x) через её
/// собственный uninstaller. Вызывается один раз при старте новой версии,
/// когда старый процесс уже завершён. Данные `.fr-launcher` и `.minecraft` не трогаем.
fn cleanup_old_install() {
    #[cfg(windows)]
    {
        use crate::services::win::HideConsole;
        use std::process::Command;
        let marker = paths::data_root().join(".legacy-uninstalled");
        if marker.exists() {
            return;
        }
        let Some(uninstaller) = find_old_uninstaller() else {
            return;
        };
        log::info!("legacy: удаляю старую установку {}", uninstaller.display());
        let mut cmd = Command::new(&uninstaller);
        cmd.hide_console();
        cmd.arg("/S").arg("/allusers");
        let _ = cmd.status();
        let _ = std::fs::write(&marker, chrono::Utc::now().to_rfc3339());
    }
}

#[cfg(windows)]
fn find_old_uninstaller() -> Option<PathBuf> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let root = hkcu.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Uninstall").ok()?;
    for name in root.enum_keys().flatten() {
        let Ok(sk) = root.open_subkey(&name) else { continue };
        let Ok(display) = sk.get_value::<String, _>("DisplayName") else { continue };
        let Ok(ver) = sk.get_value::<String, _>("DisplayVersion") else { continue };
        if !display.to_lowercase().starts_with("fr-launcher") || !ver.starts_with("0.") {
            continue;
        }
        let Ok(cmd) = sk.get_value::<String, _>("UninstallString") else { continue };
        let path = cmd.trim().trim_matches('"');
        if path.to_lowercase().contains("uninstall fr-launcher.exe") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// Состояние, которое фронтенд запрашивает при инициализации (например, ссылки Линка).
pub fn state() -> Value {
    let links = std::fs::read_to_string(paths::data_root().join("legacy-links.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    json!({ "links": links })
}

// ===== playtime.json -> stats.json =====

fn migrate_stats(root: &Path) -> Result<()> {
    let src = root.join("playtime.json");
    if !src.exists() {
        return Ok(());
    }
    let old: Value = serde_json::from_str(&std::fs::read_to_string(&src)?).unwrap_or_else(|_| json!({}));
    let Some(old_obj) = old.as_object() else {
        return Ok(());
    };

    let dst = paths::data_root().join("stats.json");
    let mut cur: Value = std::fs::read_to_string(&dst)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    if !cur.is_object() {
        cur = json!({});
    }
    let cur_obj = cur.as_object_mut().unwrap();

    for (id, v) in old_obj {
        let o_seconds = v.get("seconds").and_then(|x| x.as_u64()).unwrap_or(0);
        let o_sessions = v.get("sessions").and_then(|x| x.as_u64()).unwrap_or(0);
        let o_last = v.get("last").and_then(|x| x.as_i64()).unwrap_or(0);
        if o_seconds == 0 && o_sessions == 0 && o_last == 0 {
            continue;
        }
        let entry = cur_obj.entry(id.clone()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let c_seconds = entry.get("seconds").and_then(|x| x.as_u64()).unwrap_or(0);
        let c_sessions = entry.get("sessions").and_then(|x| x.as_u64()).unwrap_or(0);
        let c_last = entry.get("last").and_then(|x| x.as_i64()).unwrap_or(0);
        // Свежие сессии Rust-версии считались отдельно — суммируем.
        entry["seconds"] = json!(c_seconds + o_seconds);
        entry["sessions"] = json!(c_sessions + o_sessions);
        entry["last"] = json!(c_last.max(o_last));
    }

    std::fs::write(&dst, serde_json::to_string_pretty(&cur)?)?;
    Ok(())
}

// ===== theme/bg.* -> backgrounds/bg.* =====

const BG_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "gif"];

fn migrate_background(root: &Path) -> Result<()> {
    let bg_dir = paths::data_root().join("backgrounds");
    if BG_EXTS
        .iter()
        .any(|e| bg_dir.join(format!("bg.{e}")).exists())
    {
        return Ok(());
    }
    for ext in BG_EXTS {
        let src = root.join("theme").join(format!("bg.{ext}"));
        if src.exists() {
            std::fs::create_dir_all(&bg_dir)?;
            std::fs::copy(&src, bg_dir.join(format!("bg.{ext}")))?;
            log::info!("legacy: фон перенесён (bg.{ext})");
            break;
        }
    }
    Ok(())
}

// ===== link-stats.json =====

fn migrate_link_stats(root: &Path) -> Result<()> {
    let src = root.join("link-stats.json");
    if !src.exists() {
        return Ok(());
    }
    let dst = paths::data_root().join("link-stats.json");
    if dst.exists() {
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&src)?).unwrap_or_else(|_| json!({}));
    if value.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        return Ok(());
    }
    std::fs::write(&dst, serde_json::to_string(&value)?)?;
    Ok(())
}

// ===== LevelDB старого localStorage (fr_account, fr_links) =====

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn read_leveldb_values(root: &Path) -> HashMap<String, Value> {
    let dir = root.join("Local Storage").join("leveldb");
    let mut out: HashMap<String, Value> = HashMap::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("log") || e.eq_ignore_ascii_case("ldb"))
                .unwrap_or(false)
        })
        .collect();
    // Сначала более старые .ldb, затем append-only .log: последнее значение побеждает.
    files.sort_by_key(|p| {
        let is_log = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("log"))
            .unwrap_or(false);
        (if is_log { 1u8 } else { 0u8 }, p.clone())
    });

    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        for key in ["fr_account", "fr_links"] {
            let needle = key.as_bytes();
            let mut from = 0usize;
            while from < bytes.len() {
                let Some(rel) = find_bytes(&bytes[from..], needle) else {
                    break;
                };
                let pos = from + rel;
                from = pos + needle.len();
                let after = pos + needle.len();
                let window_end = (after + 12).min(bytes.len());
                let Some(off) = bytes[after..window_end]
                    .iter()
                    .position(|b| *b == b'{' || *b == b'[')
                else {
                    continue;
                };
                let start = after + off;
                let mut de = serde_json::Deserializer::from_slice(&bytes[start..]);
                if let Ok(val) = Value::deserialize(&mut de) {
                    out.insert(key.to_string(), val);
                }
            }
        }
    }
    out
}

// ===== аккаунт =====

fn has_accounts() -> bool {
    std::fs::read_to_string(paths::accounts_file())
        .ok()
        .and_then(|s| serde_json::from_str::<AccountsStore>(&s).ok())
        .map(|s| !s.accounts.is_empty())
        .unwrap_or(false)
}

fn migrate_account(level: &HashMap<String, Value>) -> Result<()> {
    if has_accounts() {
        return Ok(());
    }

    let mut account: Option<AuthAccount> = None;

    // 1) Microsoft-аккаунт старого клиента: ~/.fr-launcher/ms_account.json
    let ms_path = paths::data_root().join("ms_account.json");
    if let Ok(text) = std::fs::read_to_string(&ms_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let username = v
                .get("username")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let access = v
                .get("accessToken")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let uuid_raw = v.get("uuid").and_then(|x| x.as_str()).unwrap_or("");
            if !username.is_empty() && !access.is_empty() && !uuid_raw.is_empty() {
                account = Some(AuthAccount {
                    username,
                    uuid: auth::format_uuid(uuid_raw),
                    access_token: access,
                    refresh_token: v
                        .get("refreshToken")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                    auth_type: "microsoft".into(),
                    client_token: None,
                });
            }
        }
    }

    // 2) Аккаунт из localStorage старого клиента (fr_account)
    if account.is_none() {
        if let Some(v) = level.get("fr_account") {
            let username = v
                .get("username")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let mode = v.get("mode").and_then(|x| x.as_str()).unwrap_or("offline");
            let access = v.get("accessToken").and_then(|x| x.as_str()).unwrap_or("");
            if !username.is_empty() && username.chars().count() <= 16 {
                if mode == "msa" && !access.is_empty() {
                    let uuid_raw = v.get("uuid").and_then(|x| x.as_str()).unwrap_or("");
                    let uuid = if uuid_raw.is_empty() {
                        auth::offline_uuid(&username)
                    } else {
                        auth::format_uuid(uuid_raw)
                    };
                    account = Some(AuthAccount {
                        username,
                        uuid,
                        access_token: access.to_string(),
                        refresh_token: v
                            .get("refreshToken")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string()),
                        auth_type: "microsoft".into(),
                        client_token: None,
                    });
                } else {
                    let uuid = auth::offline_uuid(&username);
                    account = Some(AuthAccount {
                        username,
                        uuid,
                        access_token: "offline".into(),
                        refresh_token: None,
                        auth_type: "offline".into(),
                        client_token: None,
                    });
                }
            }
        }
    }

    if let Some(acc) = account {
        log::info!("legacy: перенесён аккаунт {} ({})", acc.username, acc.auth_type);
        auth::save_account(&acc)?;
    }
    Ok(())
}

// ===== fr_links -> ~/.fr-launcher/legacy-links.json =====

fn save_legacy_links(level: &HashMap<String, Value>) -> Result<()> {
    let Some(Value::Array(links)) = level.get("fr_links") else {
        return Ok(());
    };
    let cleaned: Vec<Value> = links
        .iter()
        .filter_map(|l| {
            let path = l.get("path").and_then(|x| x.as_str())?.to_string();
            if path.is_empty() {
                return None;
            }
            let name = l
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let icon = l
                .get("icon")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            Some(json!({ "path": path, "name": name, "icon": icon }))
        })
        .collect();
    if cleaned.is_empty() {
        return Ok(());
    }
    std::fs::write(
        paths::data_root().join("legacy-links.json"),
        serde_json::to_string(&cleaned)?,
    )?;
    log::info!("legacy: сохранено ссылок Линка: {}", cleaned.len());
    Ok(())
}
