//! Единая точка входа для интерфейса FR-Launcher.
//!
//! Фронтенд (ui/) — это наш родной интерфейс из Electron-версии. Вместо
//! contextBridge он получает объект `window.API`, каждый метод которого
//! вызывает команду `api` с именем IPC-канала и аргументами. Здесь каналы
//! реализуются поверх Rust-ядра (за основу взяты сервисы HorizonUI, GPL-3.0).

use crate::error::{err, Result};
use crate::services::{
    auth, installer, instance_meta, java, launcher, legacy, link, paths, store, update, version_ord,
};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tauri_plugin_dialog::DialogExt;

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Null)
}

fn sarg(args: &[Value], i: usize) -> String {
    args.get(i)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn narg(args: &[Value], i: usize) -> u64 {
    args.get(i).and_then(|v| v.as_u64()).unwrap_or(0)
}

async fn get_json(url: &str) -> Result<Value> {
    let client = reqwest::Client::builder()
        .user_agent("FR-Launcher/1.0 (fr-launcher)")
        .timeout(Duration::from_secs(30))
        .build()?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(err(format!("HTTP {} for {url}", resp.status())));
    }
    Ok(resp.json().await?)
}

fn emit_log(app: &AppHandle, text: impl Into<String>, cls: &str) {
    let text = text.into();
    log::info!("{}", text.trim_end());
    let _ = app.emit("game:log", json!({ "text": text, "cls": cls }));
}

/// Минимальная версия Java для версии Minecraft.
fn required_java(mc: &str) -> u8 {
    let mut parts = mc.split('.');
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    if major >= 26 {
        25
    } else if major == 1 && minor >= 21 {
        21
    } else if major == 1 && minor >= 17 {
        17
    } else {
        8
    }
}

fn java_all() -> Vec<crate::models::JavaInstallation> {
    static CACHE: std::sync::OnceLock<Vec<crate::models::JavaInstallation>> = std::sync::OnceLock::new();
    CACHE.get_or_init(java::detect_all).clone()
}

fn java_major_of(path: &str) -> Option<u8> {
    java_all()
        .into_iter()
        .find(|j| j.path.eq_ignore_ascii_case(path))
        .map(|j| j.version)
}

fn find_java(required: u8) -> Option<String> {
    let mut list: Vec<_> = java_all()
        .into_iter()
        .filter(|j| j.version >= required)
        .collect();
    // Приоритет: ровно нужная версия, затем близкие, затем всё остальное.
    list.sort_by_key(|j| {
        let rank = if j.version == required {
            3
        } else if j.version <= required + 4 {
            2
        } else {
            1
        };
        // При равной версии предпочитаем нашу JDK из ~/.fr-launcher/jdk.
        let ours = if j.path.to_lowercase().contains("\\.fr-launcher\\jdk\\") {
            1
        } else {
            0
        };
        (rank, ours, -(j.version as i32))
    });
    list.pop().map(|j| j.path)
}

/// Запуск установки + игры. Возвращает pid java-процесса.
async fn launch_instance(args: &[Value], app: AppHandle) -> Result<Value> {
    let opts = arg(args, 0);
    let id = opts
        .get("instanceId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        return Err(err("instanceId is required"));
    }
    let inst = store::get(&id).ok_or_else(|| err("Instance not found"))?;

    // Настройки, изменённые в интерфейсе, сохраняем перед запуском.
    let ram = opts.get("ram").and_then(|v| v.as_u64()).map(|v| v as u32);
    let java_path = opts.get("javaPath").and_then(|v| v.as_str()).unwrap_or("");
    if ram.is_some() || (inst.java_path.is_empty() && !java_path.is_empty()) {
        let _ = store::update(&id, |i| {
            if let Some(r) = ram {
                i.ram = r;
            }
            if i.java_path.is_empty() && !java_path.is_empty() {
                i.java_path = java_path.to_string();
            }
        });
    }

    log::info!(
        "launch: {} | MC {} | {} | java {}",
        inst.name,
        inst.mc_version,
        inst.loader,
        inst.java_path
    );

    // Java: если выбранная не подходит по версии — подбираем подходящую.
    let required = required_java(&inst.mc_version);
    let current = store::get(&id).map(|i| i.java_path).unwrap_or_default();
    // Держим Java близко к требуемой: 25-я для 1.20.1 — лишний риск.
    let current_ok = !current.is_empty()
        && java_major_of(&current)
            .map(|v| v >= required && v <= required + 4)
            .unwrap_or(false);
    if !current_ok {
        if let Some(p) = find_java(required) {
            log::info!("launch: выбираю Java {p} (нужна {required}+)");
            let _ = store::update(&id, |i| i.java_path = p.clone());
        } else {
            log::warn!("launch: Java {required}+ не найдена");
        }
    }

    // Подхватываем уже установленную версию (например, из Electron-версии).
    let loader_key = store::loader_key(&inst.loader);
    let mut profile = store::to_profile(&store::get(&id).unwrap_or(inst.clone()));
    let remember_loader_version = |version_id: &str| {
        if !inst.loader_version.trim().is_empty() {
            return;
        }
        if let Some(lv) =
            version_ord::extract_loader_version(&loader_key, &inst.mc_version, version_id)
        {
            let _ = store::update(&id, |i| i.loader_version = lv);
        }
    };
    if !profile.installed {
        if let Some(v) = store::detect_installed_version(
            &inst.mc_version,
            &loader_key,
            &inst.loader_version,
        ) {
            log::info!("launch: найдена готовая версия {v}, установка не нужна");
            remember_loader_version(&v);
            instance_meta::save_instance_meta(&id, &loader_key, &v)?;
            store::mark_installed(&id, &v)?;
            profile = store::to_profile(&store::get(&id).ok_or_else(|| err("Instance lost"))?);
        }
    }

    if !profile.installed {
        emit_log(&app, "[FR] Установка инстанса…\n", "ok");
        installer::install_profile(&profile, app.clone())
            .await
            .map_err(|e| {
                let msg = e.to_string();
                log::error!("install failed: {msg}");
                if msg.contains("neoforged") {
                    err("NeoForge недоступен: maven.neoforged.net не отвечает. \
                         Включите VPN/прокси и повторите установку.")
                } else {
                    e
                }
            })?;
        let meta = instance_meta::load_instance_meta(&id)?;
        remember_loader_version(&meta.version_id);
        store::mark_installed(&id, &meta.version_id)?;
    }

    let profile = store::to_profile(&store::get(&id).ok_or_else(|| err("Instance lost"))?);
    let username = opts
        .get("username")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());
    // Держим активный аккаунт ядра в согласии с ником из интерфейса:
    // если в UI выбран другой ник — сохраняем офлайн-аккаунт с этим именем.
    if let Some(name) = username.as_ref() {
        let cur = auth::get_account().ok().flatten();
        let need_offline = match cur.as_ref() {
            None => true,
            Some(acc) => acc.username != *name,
        };
        if need_offline {
            if let Err(e) = auth::login_offline(name.clone()) {
                log::warn!("launch: не удалось выбрать офлайн-аккаунт {name}: {e}");
            }
        }
    }
    let pid = launcher::launch(&profile, app.clone(), username).await?;

    // Учёт игрового времени: пишем в наш stats.json по завершении процесса.
    let app_exit = app.clone();
    let id_exit = id.clone();
    let started = std::time::Instant::now();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if !launcher::is_game_running() {
                break;
            }
        }
        let seconds = started.elapsed().as_secs();
        record_playtime(&id_exit, seconds);
        let _ = app_exit.emit("stats:changed", json!({}));
    });

    Ok(json!({ "ok": true, "pid": pid }))
}

fn stats_path() -> std::path::PathBuf {
    paths::data_root().join("stats.json")
}

fn load_stats() -> Value {
    std::fs::read_to_string(stats_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn record_playtime(instance_id: &str, seconds: u64) {
    let mut stats = load_stats();
    if !stats.is_object() {
        stats = json!({});
    }
    let obj = stats.as_object_mut().unwrap();
    let entry = obj
        .entry(instance_id.to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    let cur_seconds = entry.get("seconds").and_then(|v| v.as_u64()).unwrap_or(0);
    let cur_sessions = entry.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0);
    entry["seconds"] = json!(cur_seconds + seconds);
    entry["sessions"] = json!(cur_sessions + 1);
    entry["last"] = json!(chrono::Utc::now().timestamp_millis());
    let _ = std::fs::write(
        stats_path(),
        serde_json::to_string_pretty(&stats).unwrap_or_default(),
    );
}

fn backgrounds_dir() -> std::path::PathBuf {
    paths::data_root().join("backgrounds")
}

fn find_bg() -> Option<std::path::PathBuf> {
    ["png", "jpg", "jpeg", "webp", "bmp", "gif"]
        .iter()
        .map(|ext| backgrounds_dir().join(format!("bg.{ext}")))
        .find(|p| p.exists())
}

fn bg_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        _ => "image/png",
    }
}

fn get_bg() -> Value {
    let Some(path) = find_bg() else {
        return Value::Null;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return Value::Null;
    };
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    json!({
        "path": path.to_string_lossy(),
        "dataUrl": format!("data:{};base64,{}", bg_mime(&path), data),
    })
}

async fn pick_file(app: &AppHandle, title: &str) -> Option<std::path::PathBuf> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .pick_file(move |p| {
            let _ = tx.send(p);
        });
    rx.await
        .ok()
        .flatten()
        .map(|p| std::path::PathBuf::from(p.to_string()))
}

async fn pick_exe(app: &AppHandle, title: &str) -> Option<std::path::PathBuf> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .add_filter("Applications", &["exe"])
        .pick_file(move |p| {
            let _ = tx.send(p);
        });
    rx.await
        .ok()
        .flatten()
        .map(|p| std::path::PathBuf::from(p.to_string()))
}

async fn modrinth_search(query: &str, opts: &Value) -> Result<Value> {
    let limit = opts.get("limit").and_then(|v| v.as_u64()).unwrap_or(12);
    let index = opts
        .get("index")
        .and_then(|v| v.as_str())
        .unwrap_or("relevance");
    let mut url = format!(
        "https://api.modrinth.com/v2/search?query={}&limit={}&index={}",
        urlencode(query),
        limit,
        index
    );
    if let Some(offset) = opts.get("offset").and_then(|v| v.as_u64()) {
        url.push_str(&format!("&offset={offset}"));
    }
    if let Some(facets) = opts.get("facets") {
        if !facets.is_null() {
            url.push_str(&format!("&facets={}", urlencode(&facets.to_string())));
        }
    }
    let data = get_json(&url).await?;
    Ok(data.get("hits").cloned().unwrap_or_else(|| json!([])))
}

fn urlencode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn modrinth_versions(slug: &str, mc: &str, loader: &str, kind: &str) -> Result<Value> {
    let mut url = format!(
        "https://api.modrinth.com/v2/project/{}/version",
        urlencode(slug)
    );
    let mut params: Vec<String> = Vec::new();
    if !mc.is_empty() {
        params.push(format!("game_versions={}", urlencode(&json!([mc]).to_string())));
    }
    if !loader.is_empty() {
        params.push(format!("loaders={}", urlencode(&json!([loader]).to_string())));
    }
    if kind == "modpack" {
        params.push(format!(
            "featured={}",
            urlencode(&json!([true]).to_string())
        ));
    }
    if !params.is_empty() {
        url.push('?');
        url.push_str(&params.join("&"));
    }
    get_json(&url).await
}

async fn download_file(url: &str, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let client = reqwest::Client::builder()
        .user_agent("FR-Launcher/1.0 (fr-launcher)")
        .timeout(Duration::from_secs(600))
        .build()?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(err(format!("Download failed: HTTP {}", resp.status())));
    }
    let bytes = resp.bytes().await?;
    std::fs::write(dest, &bytes)?;
    Ok(())
}

fn content_dir(instance_id: &str, kind: &str) -> std::path::PathBuf {
    let base = paths::instance_dir(instance_id);
    match kind {
        "shader" | "shaders" => base.join("shaderpacks"),
        "resourcepack" | "resourcepacks" | "resource" => base.join("resourcepacks"),
        _ => base.join("mods"),
    }
}

fn loader_filter(kind: &str, loader: &str) -> Option<&'static str> {
    if kind == "mod" || kind.is_empty() {
        match loader.to_lowercase().as_str() {
            "fabric" => Some("fabric"),
            "forge" => Some("forge"),
            "neoforge" => Some("neoforge"),
            "quilt" => Some("quilt"),
            _ => None,
        }
    } else {
        None
    }
}

async fn project_versions(slug: &str, mc: &str, kind: &str, loader: &str) -> Result<Vec<Value>> {
    let mut url = format!(
        "https://api.modrinth.com/v2/project/{}/version",
        urlencode(slug)
    );
    let mut params: Vec<String> = Vec::new();
    if !mc.is_empty() {
        params.push(format!(
            "game_versions={}",
            urlencode(&json!([mc]).to_string())
        ));
    }
    if let Some(l) = loader_filter(kind, loader) {
        params.push(format!("loaders={}", urlencode(&json!([l]).to_string())));
    }
    if !params.is_empty() {
        url.push('?');
        url.push_str(&params.join("&"));
    }
    let data = get_json(&url).await?;
    Ok(data.as_array().cloned().unwrap_or_default())
}

async fn pick_project_version(slug: &str, mc: &str, loader: &str, kind: &str) -> Result<Value> {
    project_versions(slug, mc, kind, loader)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| err(format!("Нет версии для Minecraft {mc}")))
}

async fn find_modrinth_slug(dep: &str) -> Option<String> {
    let want: String = dep
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let url = format!(
        "https://api.modrinth.com/v2/search?query={}&limit=10",
        urlencode(dep)
    );
    let v = get_json(&url).await.ok()?;
    let hits = v.get("hits")?.as_array()?;
    for h in hits {
        if let Some(slug) = h.get("slug").and_then(|s| s.as_str()) {
            let n: String = slug
                .to_lowercase()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            if n == want {
                return Some(slug.to_string());
            }
        }
    }
    None
}

async fn install_version_files(
    instance_id: &str,
    kind: &str,
    version: &Value,
    app: &AppHandle,
) -> Result<Vec<String>> {
    let dir = content_dir(instance_id, kind);
    std::fs::create_dir_all(&dir)?;
    let files = version
        .get("files")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let Some(file) = files
        .iter()
        .find(|f| f.get("primary").and_then(|p| p.as_bool()).unwrap_or(false))
        .or_else(|| files.first())
    else {
        return Ok(Vec::new());
    };
    let filename = file
        .get("filename")
        .and_then(|v| v.as_str())
        .unwrap_or("file.jar");
    let Some(url) = file.get("url").and_then(|v| v.as_str()) else {
        return Ok(Vec::new());
    };
    let safe = paths::safe_filename(filename)?;
    let dest = dir.join(&safe);
    if !dest.exists() {
        emit_log(app, format!("[FR] Скачивание {safe}…\n"), "ok");
        download_file(url, &dest).await?;
    }
    Ok(vec![safe])
}

async fn install_dependencies(
    instance_id: &str,
    kind: &str,
    mc: &str,
    loader: &str,
    version: &Value,
    app: &AppHandle,
) -> Result<usize> {
    let mut queue: Vec<Value> = version
        .get("dependencies")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut count = 0usize;
    let mut guard = 0;
    while let Some(dep) = queue.pop() {
        guard += 1;
        if guard > 50 {
            break;
        }
        if dep.get("dependency_type").and_then(|v| v.as_str()) != Some("required") {
            continue;
        }
        let project_id = dep.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
        if project_id.is_empty() || !seen.insert(project_id.to_string()) {
            continue;
        }
        let version_id = dep.get("version_id").and_then(|v| v.as_str()).unwrap_or("");
        let resolved = if !version_id.is_empty() {
            get_json(&format!(
                "https://api.modrinth.com/v2/version/{}",
                urlencode(version_id)
            ))
            .await
            .ok()
        } else {
            None
        };
        let resolved = match resolved {
            Some(v) => v,
            None => match pick_project_version(project_id, mc, loader, kind).await {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("зависимость {project_id}: {e}");
                    continue;
                }
            },
        };
        count += install_version_files(instance_id, kind, &resolved, app)
            .await?
            .len();
        if let Some(deps) = resolved.get("dependencies").and_then(|d| d.as_array()) {
            queue.extend(deps.iter().cloned());
        }
    }
    Ok(count)
}
async fn install_modpack(slug: &str, mc: &str, app: &AppHandle) -> Result<Value> {
    let mut url = format!(
        "https://api.modrinth.com/v2/project/{}/version",
        urlencode(slug)
    );
    if !mc.is_empty() {
        url.push_str(&format!(
            "?game_versions={}",
            urlencode(&json!([mc]).to_string())
        ));
    }
    let versions = get_json(&url).await?;
    let list = versions.as_array().cloned().unwrap_or_default();
    let version = list.first().cloned().ok_or_else(|| err("Модпак не найден"))?;
    let files = version
        .get("files")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let file = files
        .iter()
        .find(|f| f.get("primary").and_then(|p| p.as_bool()).unwrap_or(false))
        .or_else(|| files.first())
        .ok_or_else(|| err("Файл модпака не найден"))?;
    let pack_url = file
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("url модпака не найден"))?;
    let filename = file
        .get("filename")
        .and_then(|v| v.as_str())
        .unwrap_or("pack.mrpack");

    let dir = paths::cache_dir().join("modpacks");
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(paths::safe_filename(filename)?);
    emit_log(app, "[FR] Загрузка модпака…\n", "ok");
    download_file(pack_url, &tmp).await?;

    let file_handle = std::fs::File::open(&tmp)?;
    let mut zip = zip::ZipArchive::new(file_handle).map_err(|e| err(format!("zip: {e}")))?;
    let index_raw = {
        let mut zf = zip
            .by_name("modrinth.index.json")
            .map_err(|e| err(format!("index: {e}")))?;
        let mut s = String::new();
        std::io::Read::read_to_string(&mut zf, &mut s)?;
        s
    };
    let index: Value = serde_json::from_str(&index_raw)?;
    let name = index
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(slug)
        .to_string();
    let deps = index
        .get("dependencies")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mc_version = deps
        .get("minecraft")
        .and_then(|v| v.as_str())
        .unwrap_or(mc)
        .to_string();
    let (loader, loader_version) = if let Some(v) = deps.get("fabric-loader").and_then(|v| v.as_str())
    {
        ("fabric".to_string(), v.to_string())
    } else if let Some(v) = deps.get("quilt-loader").and_then(|v| v.as_str()) {
        ("quilt".to_string(), v.to_string())
    } else if let Some(v) = deps.get("neoforge").and_then(|v| v.as_str()) {
        ("neoforge".to_string(), v.to_string())
    } else if let Some(v) = deps.get("forge").and_then(|v| v.as_str()) {
        ("forge".to_string(), v.to_string())
    } else {
        ("vanilla".to_string(), String::new())
    };

    let inst = store::create(&json!({
        "name": name,
        "mcVersion": mc_version,
        "loader": loader,
        "loaderVersion": loader_version,
        "ram": 4096,
    }))?;
    let inst_dir = paths::instance_dir(&inst.id);
    std::fs::create_dir_all(&inst_dir)?;

    let names: Vec<String> = zip.file_names().map(|s| s.to_string()).collect();
    for entry_name in names {
        let rel = if let Some(r) = entry_name.strip_prefix("overrides/") {
            r.to_string()
        } else if let Some(r) = entry_name.strip_prefix("client-overrides/") {
            r.to_string()
        } else {
            continue;
        };
        if rel.is_empty() || rel.ends_with('/') {
            continue;
        }
        let dest = paths::join_contained(&inst_dir, &rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut zf = zip
            .by_name(&entry_name)
            .map_err(|e| err(format!("zip: {e}")))?;
        let mut out = std::fs::File::create(&dest)?;
        std::io::copy(&mut zf, &mut out)?;
    }
    drop(zip);

    let files = index
        .get("files")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let total = files.len();
    let mut downloaded = 0usize;
    for item in files {
        let path = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let dest = paths::join_contained(&inst_dir, path)?;
        if dest.exists() {
            downloaded += 1;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut ok = false;
        if let Some(urls) = item.get("downloads").and_then(|v| v.as_array()) {
            for u in urls {
                if let Some(u) = u.as_str() {
                    match download_file(u, &dest).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => log::warn!("modpack file {path}: {e}"),
                    }
                }
            }
        }
        if ok {
            downloaded += 1;
        }
    }

    log::info!(
        "modpack: {} | MC {} | {} {} | файлов {}/{}",
        name,
        mc_version,
        loader,
        loader_version,
        downloaded,
        total
    );

    Ok(json!({
        "ok": true,
        "instanceId": inst.id,
        "name": inst.name,
        "mcVersion": mc_version,
        "loader": store::canon_loader(&loader),
        "downloaded": downloaded,
        "total": total,
    }))
}
fn instance_by_id(id: &str) -> Result<store::Instance> {
    store::get(id).ok_or_else(|| err("Instance not found"))
}

#[tauri::command]
pub async fn api(method: String, args: Vec<Value>, app: AppHandle) -> Result<Value> {
    log::debug!("api: {method}");
    match method.as_str() {
        "app:info" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "portable": true,
        })),

        "fs:exists" => Ok(json!(Path::new(&sarg(&args, 0)).exists())),

        "dialog:open" => {
            let title = arg(&args, 0)
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Выберите файл")
                .to_string();
            Ok(match pick_file(&app, &title).await {
                Some(p) => json!(p.to_string_lossy()),
                None => Value::Null,
            })
        }

        // ===== Java =====
        "java:detect" => {
            let required = narg(&args, 0).max(1) as u8;
            let mut list = java_all();
            list.sort_by(|a, b| b.version.cmp(&a.version));
            let installations: Vec<Value> = list
                .iter()
                .filter(|j| j.version >= required)
                .map(|j| {
                    json!({
                        "path": j.path,
                        "version": j.version,
                        "vendor": j.vendor,
                        "major": j.version,
                    })
                })
                .collect();
            Ok(json!(installations))
        }
        "java:ensure" => {
            let mut list = java_all();
            list.sort_by(|a, b| b.version.cmp(&a.version));
            let best = list
                .iter()
                .filter(|j| j.version >= 17)
                .max_by_key(|j| {
                    // Предпочитаем 17/21, а не самые новые сборки.
                    if j.version <= 21 {
                        j.version as i32
                    } else {
                        100 - j.version as i32
                    }
                });
            Ok(match best {
                Some(j) => json!({
                    "path": j.path,
                    "raw": format!("{} ({})", j.vendor, j.version),
                    "system": true,
                    "major": j.version,
                    "version": j.version,
                }),
                None => json!({ "error": "Java 17+ не найдена" }),
            })
        }

        // ===== Minecraft =====
        "mc:versions" => {
            let data =
                get_json("https://launchermeta.mojang.com/mc/game/version_manifest_v2.json").await?;
            let versions: Vec<Value> = data
                .get("versions")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    json!({
                        "id": v.get("id").cloned().unwrap_or(Value::Null),
                        "type": v.get("type").cloned().unwrap_or(Value::Null),
                        "releaseTime": v.get("releaseTime").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Ok(json!(versions))
        }
        "mc:dir" => Ok(json!(paths::game_root().to_string_lossy())),

        "loader:fabric:versions" => {
            let mc = sarg(&args, 0);
            let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc}");
            let data = get_json(&url).await?;
            let list: Vec<String> = data
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .take(20)
                .filter_map(|v| {
                    v.get("loader")
                        .and_then(|l| l.get("version"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect();
            Ok(json!(list))
        }

        // ===== Instances =====
        "instances:list" => Ok(json!(store::list())),
        "instances:create" => Ok(serde_json::to_value(store::create(&arg(&args, 0))?)?),
        "instances:delete" => {
            store::delete(&sarg(&args, 0))?;
            Ok(Value::Null)
        }
        "instances:dir" => {
            let id = sarg(&args, 0);
            if id.is_empty() {
                return Ok(Value::Null);
            }
            Ok(json!(paths::instance_dir(&id).to_string_lossy()))
        }
        "instances:saveMods" => {
            let id = sarg(&args, 0);
            let mods = arg(&args, 1).as_array().cloned().unwrap_or_default();
            store::save_mods(&id, mods)
        }
        "instance:mods" => Ok(json!(store::mod_files(&sarg(&args, 0)))),
        "instance:modDelete" => Ok(json!(store::delete_mod_by_slug(
            &sarg(&args, 0),
            &sarg(&args, 1)
        ))),
        "instance:modDeleteFile" => Ok(json!(store::delete_mod_file(
            &sarg(&args, 0),
            &sarg(&args, 1)
        ))),
        "instance:files" => Ok(json!(store::files_in(&sarg(&args, 0), &sarg(&args, 1)))),
        "instance:fileDelete" => Ok(json!(store::delete_file_in(
            &sarg(&args, 0),
            &sarg(&args, 1),
            &sarg(&args, 2)
        ))),

        // ===== Modrinth =====
        "modrinth:search" => {
            let query = sarg(&args, 0);
            let opts = arg(&args, 1);
            match modrinth_search(&query, &opts).await {
                Ok(v) => Ok(v),
                Err(e) => {
                    log::warn!("modrinth search failed: {e}");
                    Ok(Value::Null)
                }
            }
        }
        "modrinth:project" => {
            let slug = sarg(&args, 0);
            let url = format!("https://api.modrinth.com/v2/project/{}", urlencode(&slug));
            match get_json(&url).await {
                Ok(v) => Ok(v),
                Err(e) => {
                    log::warn!("modrinth project failed: {e}");
                    Ok(Value::Null)
                }
            }
        }
        "modrinth:versions" => {
            let slug = sarg(&args, 0);
            let mc = sarg(&args, 1);
            let loader = sarg(&args, 2);
            let kind = sarg(&args, 3);
            match modrinth_versions(&slug, &mc, &loader, &kind).await {
                Ok(v) => Ok(v),
                Err(e) => {
                    log::warn!("modrinth versions failed: {e}");
                    Ok(Value::Null)
                }
            }
        }

        // Прямая установка файла по URL (мод / шейдер / ресурспак).
        "mod:installDirect" => {
            let data = arg(&args, 0);
            let id = data
                .get("instanceId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("instanceId is required"))?;
            let kind = data.get("type").and_then(|v| v.as_str()).unwrap_or("mod");
            let url = data
                .get("url")
                .or_else(|| data.get("downloadUrl"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("url is required"))?;
            let filename = data
                .get("filename")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    url.split('/')
                        .last()
                        .unwrap_or("file.jar")
                        .split('?')
                        .next()
                        .unwrap_or("file.jar")
                        .to_string()
                });
            let safe = paths::safe_filename(&filename)?;
            let dir = content_dir(id, kind);
            std::fs::create_dir_all(&dir)?;
            let dest = dir.join(&safe);
            emit_log(&app, format!("[FR] Скачивание {safe}…\n"), "ok");
            download_file(url, &dest).await?;
            emit_log(&app, format!("[FR] Установлено: {safe}\n"), "ok");
            Ok(json!({ "ok": true, "file": safe, "path": dest.to_string_lossy() }))
        }

        // Установка последней подходящей версии проекта Modrinth.
        "mod:install" => {
            let data = arg(&args, 0);
            let id = data
                .get("instanceId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("instanceId is required"))?;
            let kind = data.get("type").and_then(|v| v.as_str()).unwrap_or("mod");
            let mc = data.get("mcVersion").and_then(|v| v.as_str()).unwrap_or("");
            let loader = data.get("loader").and_then(|v| v.as_str()).unwrap_or("fabric");
            let slug = data.get("slug").and_then(|v| v.as_str()).unwrap_or("");
            if slug.is_empty() {
                return Err(err("slug is required"));
            }
            let version = pick_project_version(slug, mc, loader, kind).await?;
            let installed = install_version_files(id, kind, &version, &app).await?;
            Ok(json!({ "ok": true, "installed": installed }))
        }

        // Установка обязательных зависимостей проекта.
        "mod:deps" => {
            let data = arg(&args, 0);
            let id = data
                .get("instanceId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("instanceId is required"))?;
            let kind = data.get("type").and_then(|v| v.as_str()).unwrap_or("mod");
            let mc = data.get("mcVersion").and_then(|v| v.as_str()).unwrap_or("");
            let loader = data.get("loader").and_then(|v| v.as_str()).unwrap_or("fabric");
            let slug = data.get("slug").and_then(|v| v.as_str()).unwrap_or("");
            if slug.is_empty() {
                return Ok(json!({ "ok": true, "installed": 0 }));
            }
            let version = pick_project_version(slug, mc, loader, kind).await?;
            let count = install_dependencies(id, kind, mc, loader, &version, &app).await?;
            Ok(json!({ "ok": true, "installed": count }))
        }

        "modpack:install" => {
            let slug = sarg(&args, 0);
            let mc = arg(&args, 1).as_str().unwrap_or("").to_string();
            if slug.is_empty() {
                return Err(err("slug is required"));
            }
            install_modpack(&slug, &mc, &app).await
        }
        // ===== Launch =====
        "game:launch" => launch_instance(&args, app.clone()).await,

        // ===== Shell =====
        "open:external" => {
            let url = sarg(&args, 0);
            if url.starts_with("http://") || url.starts_with("https://") {
                let _ = open::that(&url);
            }
            Ok(Value::Null)
        }
        "open:path" => {
            let p = sarg(&args, 0);
            if !p.is_empty() && Path::new(&p).exists() {
                let _ = open::that(&p);
            }
            Ok(Value::Null)
        }

        // ===== Background =====
        "ui:getBg" => Ok(get_bg()),
        "ui:setBg" => {
            let src = sarg(&args, 0);
            let path = Path::new(&src);
            if src.is_empty() || !path.exists() {
                return Ok(json!({ "ok": false }));
            }
            std::fs::create_dir_all(backgrounds_dir())?;
            for ext in ["png", "jpg", "jpeg", "webp", "bmp", "gif"] {
                let _ = std::fs::remove_file(backgrounds_dir().join(format!("bg.{ext}")));
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase())
                .filter(|s| ["png", "jpg", "jpeg", "webp", "bmp", "gif"].contains(&s.as_str()))
                .unwrap_or_else(|| "png".into());
            let dest = backgrounds_dir().join(format!("bg.{ext}"));
            std::fs::copy(path, &dest)?;
            Ok(json!({ "ok": true, "path": dest.to_string_lossy() }))
        }
        "ui:clearBg" => {
            for ext in ["png", "jpg", "jpeg", "webp", "bmp", "gif"] {
                let _ = std::fs::remove_file(backgrounds_dir().join(format!("bg.{ext}")));
            }
            Ok(json!({ "ok": true }))
        }
        "ui:pickBg" => Ok(match pick_file(&app, "Выберите фон").await {
            Some(p) => json!(p.to_string_lossy()),
            None => Value::Null,
        }),

        // ===== Stats / metrics =====
        "stats:get" => Ok(load_stats()),
        "stats:reset" => {
            let _ = std::fs::write(stats_path(), "{}");
            Ok(json!({}))
        }
        "metrics:history" | "metrics:historyFor" => {
            Ok(json!({ "ok": true, "sessions": [], "analysis": null }))
        }

        // ===== Microsoft account =====
        "ms:status" => match auth::get_account() {
            Ok(Some(acc)) => Ok(json!({
                "mode": if acc.auth_type == "microsoft" { "msa".to_string() } else { acc.auth_type.clone() },
                "username": acc.username,
                "uuid": acc.uuid,
                "accessToken": acc.access_token,
                "skinB64": "",
            })),
            _ => Ok(Value::Null),
        },
        "ms:start" => match auth::begin_device_login().await {
            Ok(session) => Ok(json!({
                "ok": true,
                "deviceCode": session.device_code,
                "userCode": session.user_code,
                "verificationUri": session.verification_uri,
                "verificationUriComplete": session.verification_uri_complete,
                "expiresIn": session.expires_in,
                "interval": session.interval,
                "message": session.message,
            })),
            Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
        },
        "ms:poll" => {
            // Сюда передаётся device_code; отвечаем в формате Electron-версии.
            let token = sarg(&args, 0);
            match auth::poll_device_code(&token).await {
                Ok(auth::DevicePoll::Pending) => Ok(json!({ "status": "pending" })),
                Ok(auth::DevicePoll::SlowDown) => {
                    Ok(json!({ "status": "pending", "slowDown": true }))
                }
                Ok(auth::DevicePoll::Denied) => Ok(json!({ "status": "denied" })),
                Ok(auth::DevicePoll::Expired) => Ok(json!({ "status": "expired" })),
                Ok(auth::DevicePoll::Done {
                    access_token,
                    refresh_token,
                }) => Ok(json!({
                    "status": "done",
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                })),
                Err(e) => Ok(json!({ "status": "error", "error": e.to_string() })),
            }
        }
        "ms:auth" => {
            // Сюда приходит результат ms:poll с токенами Microsoft.
            let data = arg(&args, 0);
            let access = data
                .get("access_token")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let refresh = data
                .get("refresh_token")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if access.is_empty() {
                return Ok(json!({ "ok": false, "error": "missing access token" }));
            }
            match auth::complete_ms_token(access, refresh).await {
                Ok(acc) => {
                    let payload = json!({
                        "mode": "msa",
                        "username": acc.username,
                        "uuid": acc.uuid,
                        "accessToken": acc.access_token,
                        "skinB64": "",
                    });
                    let _ = app.emit("account:changed", payload.clone());
                    Ok(json!({ "ok": true, "account": payload }))
                }
                Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
            }
        }
        "ms:logout" => {
            let _ = auth::logout();
            let _ = app.emit("account:changed", Value::Null);
            Ok(json!({ "ok": true }))
        }

        // ===== Network =====
        "net:check" => {
            let host = sarg(&args, 0);
            let port = narg(&args, 1) as u16;
            let addr = format!("{host}:{port}");
            let ok = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::TcpStream::connect(addr.as_str()),
            )
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);
            Ok(json!(ok))
        }

        // ===== Диагностика и ремонт сборки =====
        "deps:analyze" => {
            let opts = arg(&args, 0);
            let id = opts.get("instanceId").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() {
                return Ok(json!({ "ok": false, "error": "Инстанс не выбран" }));
            }
            let mc = opts.get("mcVersion").and_then(|v| v.as_str()).unwrap_or("");
            let loader = opts.get("loader").and_then(|v| v.as_str()).unwrap_or("");
            Ok(crate::services::jar_deps::analyze(id, mc, loader))
        }
        "repair:scan" => {
            let opts = arg(&args, 0);
            let id = opts.get("instanceId").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() {
                return Ok(json!({ "ok": false, "error": "Инстанс не выбран" }));
            }
            Ok(crate::services::jar_deps::scan(id))
        }
        "repair:run" => {
            let opts = arg(&args, 0);
            let id = opts
                .get("instanceId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                return Ok(json!({ "ok": false, "error": "Инстанс не выбран" }));
            }
            let inst = store::get(&id);
            let mc = inst.as_ref().map(|i| i.mc_version.clone()).unwrap_or_default();
            let ld = {
                let l = inst.as_ref().map(|i| i.loader.clone()).unwrap_or_default();
                if l.is_empty() || l == "vanilla" {
                    "fabric".to_string()
                } else {
                    l.to_lowercase()
                }
            };
            let issues = opts
                .get("issues")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut done: Vec<String> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            for it in &issues {
                let typ = it.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if typ == "missing-mod" || typ == "missing-dep" {
                    let dep = it.get("dep").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if dep.is_empty() {
                        errors.push("Неизвестная зависимость".into());
                        continue;
                    }
                    match find_modrinth_slug(&dep).await {
                        Some(slug) => match pick_project_version(&slug, &mc, &ld, "mod").await {
                            Ok(version) => match install_version_files(&id, "mod", &version, &app).await {
                                Ok(files) => done.push(format!("Установлено: {} ({})", slug, files.join(", "))),
                                Err(e) => errors.push(format!("{}: {}", slug, e)),
                            },
                            Err(e) => errors.push(format!("{}: {}", slug, e)),
                        },
                        None => errors.push(format!(
                            "На Modrinth нет проекта «{}» — поставь вручную",
                            dep
                        )),
                    }
                } else if typ == "wrong-loader" {
                    errors.push(format!(
                        "{} — поставь мод для {} или удали файл",
                        it.get("file").and_then(|v| v.as_str()).unwrap_or("?"),
                        ld
                    ));
                } else if let Some(fix) = it.get("fixFiles").and_then(|v| v.as_array()) {
                    for f in fix {
                        if let Some(f) = f.as_str() {
                            if store::delete_mod_file(&id, f) {
                                done.push(format!("Удалён: {f}"));
                            } else {
                                errors.push(format!("{f}: не удалось удалить"));
                            }
                        }
                    }
                }
            }
            Ok(json!({ "ok": true, "done": done, "errors": errors }))
        }

        // ===== Данные Electron-версии =====
        "legacy:state" => Ok(legacy::state()),

        // ===== Линк: другие лаунчеры =====
        "link:pick" => Ok(match pick_exe(&app, "Choose a launcher (.exe)").await {
            Some(p) => json!(p.to_string_lossy()),
            None => Value::Null,
        }),
        "link:icon" => {
            let exe = sarg(&args, 0);
            if exe.is_empty() {
                return Ok(Value::Null);
            }
            Ok(
                match tokio::task::spawn_blocking(move || link::extract_icon(&exe)).await {
                    Ok(Some(url)) => json!(url),
                    _ => Value::Null,
                },
            )
        }
        "link:launch" => {
            let exe = sarg(&args, 0);
            Ok(match link::launch_detached(&exe) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "error": e }),
            })
        }
        "link:tabLaunch" => Ok(link::tab_launch(&sarg(&args, 0), &app)),
        "link:tabSwitch" | "link:tabDetach" => Ok(json!({ "ok": true })),
        "link:tabClose" => {
            link::tab_close(&sarg(&args, 0), Some(&app));
            Ok(json!({ "ok": true }))
        }
        "link:tabList" => Ok(link::tab_list()),
        "link:stats" => Ok(link::stats()),
        "link:statsReset" => Ok(link::stats_reset()),

        // ===== Автообновление лаунчера (GitHub Releases) =====
        "autoUpdate:check" => {
            let current = env!("CARGO_PKG_VERSION");
            match update::check_for_update(current).await {
                Ok(Some(info)) => {
                    if update::skipped_version().as_deref() == Some(info.version.as_str()) {
                        return Ok(Value::Null);
                    }
                    let release_url = format!(
                        "https://github.com/{}/{}/releases/tag/fr-launcher-{}",
                        update::UPDATE_REPO_OWNER,
                        update::UPDATE_REPO,
                        info.version
                    );
                    Ok(json!({
                        "version": info.version,
                        "changelog": info.changelog,
                        "downloadUrl": info.download_url,
                        "releaseUrl": release_url,
                        "portable": info.portable,
                    }))
                }
                Ok(None) => Ok(Value::Null),
                Err(e) => Err(e),
            }
        }
        "autoUpdate:skip" => {
            update::set_skipped_version(Some(sarg(&args, 0)));
            Ok(json!({ "ok": true }))
        }
        "autoUpdate:clearSkip" => {
            update::set_skipped_version(None);
            Ok(json!({ "ok": true }))
        }
        "autoUpdate:download" => {
            let url = sarg(&args, 0);
            let ext = if url.to_lowercase().contains(".zip") { ".zip" } else { ".exe" };
            let dir = std::env::temp_dir().join("fr-launcher-updates");
            let dest = dir.join(format!("FR-Launcher-Update{ext}"));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return Ok(json!({ "ok": false, "error": e.to_string() }));
            }
            match update::download_update(&url, &dest).await {
                Ok(_) => Ok(json!({ "ok": true, "path": dest.to_string_lossy() })),
                Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
            }
        }
        "autoUpdate:install" => {
            let path = std::path::PathBuf::from(sarg(&args, 0));
            let res = if path.to_string_lossy().to_lowercase().ends_with(".zip") {
                update::install_update_zip(&path)
            } else {
                update::install_update_exe(&path)
            };
            match res {
                Ok(()) => Ok(json!({ "ok": true })),
                Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
            }
        }

        // ===== Ещё не перенесённые разделы (не ломаем интерфейс) =====
        "lans:hostInfo"
        | "lans:join"
        | "lans:leave"
        | "lans:status"
        | "sync:status"
        | "sync:enable"
        | "sync:disable"
        | "sync:pull"
        | "sync:announce" => Ok(Value::Null),

        other => {
            log::warn!("api: неизвестный метод {other}");
            Ok(Value::Null)
        }
    }
}
