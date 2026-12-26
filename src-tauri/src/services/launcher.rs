use crate::error::{err, Result};
use crate::models::{GameLogEntry, Profile};
use crate::services::win::HideConsole;
use crate::services::{
    auth, authlib_injector, crash_report, instance_meta, java, paths, version_resolve, versions,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter};

struct GameSession {
    profile_id: String,
    pid: u32,
}

static GAME_SESSION: Mutex<Option<GameSession>> = Mutex::new(None);
static GAME_APP: Mutex<Option<AppHandle>> = Mutex::new(None);

/// Последняя строка вывода игры (для диагностики падения).
static LAST_GAME_LINE: Mutex<Option<String>> = Mutex::new(None);

fn set_last_game_line(line: &str) {
    let mut guard = LAST_GAME_LINE.lock().unwrap();
    *guard = Some(line.to_string());
}

pub fn is_game_running() -> bool {
    GAME_SESSION.lock().unwrap().is_some()
}

fn kill_pid(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .map_err(|e| err(format!("Failed to kill game: {e}")))?;
        if !status.success() {
            Command::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .status()
                .map_err(|e| err(format!("Failed to kill game: {e}")))?;
        }
        return Ok(());
    }
    #[cfg(windows)]
    {
        Command::new("taskkill")
            .hide_console()
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status()
            .map_err(|e| err(format!("Failed to kill game: {e}")))?;
        Ok(())
    }
}

pub async fn launch(profile: &Profile, app: AppHandle, username: Option<String>) -> Result<u32> {
    if GAME_SESSION.lock().unwrap().is_some() {
        return Err(err("A game instance is already running"));
    }

    if !profile.installed {
        return Err(err("Instance not installed. Run Install first."));
    }

    *GAME_APP.lock().unwrap() = Some(app.clone());

    let java_path = resolve_java(profile)?;
    let game = paths::game_dir(&profile.id);
    let meta = instance_meta::load_instance_meta(&profile.id)?;
    let version_id = meta.version_id.clone();

    paths::migrate_instance_layout(&profile.id)?;

    let _ = emit_game_log(&app, "Preparing libraries and assets…", "info");

    let resolved = tokio::task::spawn_blocking({
        let version_id = version_id.clone();
        move || version_resolve::resolve_launch(&version_id)
    })
    .await
    .map_err(|e| err(format!("Launch preparation failed: {e}")))??;

    let natives = paths::natives_dir(&version_id);

    let separator = if cfg!(windows) { ";" } else { ":" };
    let cp = resolved
        .classpath
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(separator);

    let account = auth::get_account()?;
    let asset_index = resolve_asset_index(&profile.mc_version)?;

    let game_dir_str = game.to_string_lossy().to_string();
    let assets_root = paths::assets_dir().to_string_lossy().to_string();
    let library_dir = paths::libraries_dir().to_string_lossy().to_string();
    let natives_path = natives.to_string_lossy().to_string();

    // Данные аккаунта для плейсхолдеров игровых аргументов (как в Electron).
    let (player_name, player_uuid, access_token, user_type) = match &account {
        Some(acc) => {
            let ut = match acc.auth_type.as_str() {
                "microsoft" => "msa",
                "elyby" => "mojang",
                _ => "legacy",
            };
            (
                acc.username.clone(),
                acc.uuid.replace('-', ""),
                acc.access_token.clone(),
                ut.to_string(),
            )
        }
        None => {
            let name = username
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Player".to_string());
            let uuid = offline_uuid(&name);
            (name, uuid, "0".to_string(), "legacy".to_string())
        }
    };
    let user_properties = if user_type == "msa" {
        r#"{"premium":true,"signedMinecraftJar":false}"#.to_string()
    } else {
        "{}".to_string()
    };

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("auth_player_name", player_name);
    vars.insert("version_name", resolved.version_id.clone());
    vars.insert("game_directory", game_dir_str);
    vars.insert("assets_root", assets_root.clone());
    vars.insert("assets_index_name", asset_index);
    vars.insert("auth_uuid", player_uuid);
    vars.insert("auth_access_token", access_token.clone());
    vars.insert("user_type", user_type);
    vars.insert("version_type", "release".to_string());
    vars.insert("natives_directory", natives_path.clone());
    vars.insert("launcher_name", "FR-Launcher".to_string());
    vars.insert("launcher_version", "1.0".to_string());
    vars.insert("classpath", cp.clone());
    vars.insert("library_directory", library_dir);
    vars.insert("classpath_separator", separator.to_string());
    vars.insert("resolution_width", "854".to_string());
    vars.insert("resolution_height", "480".to_string());
    vars.insert("auth_session", access_token);
    vars.insert("user_properties", user_properties);
    vars.insert("game_assets", assets_root);
    vars.insert("tlauncher_skin", String::new());
    vars.insert("clientid", String::new());
    vars.insert("auth_xuid", String::new());

    // JVM-аргументы: раскрываем плейсхолдеры (${library_directory}, ${classpath} и т.д.),
    // как Electron перед spawn.
    let mut jvm_args: Vec<String> = resolved
        .jvm_args
        .iter()
        .map(|raw| subst_placeholders(raw, &vars))
        .collect();
    let has_cp_in_jvm = jvm_args.iter().any(|a| a == "-cp" || a.starts_with("-cp "));

    // Память как в Electron: если профиль не задаёт -Xmx — добавляем сами.
    if !jvm_args.iter().any(|a| a.contains("-Xmx")) {
        jvm_args.insert(0, format!("-Xmx{}M", profile.ram_mb));
        if !jvm_args.iter().any(|a| a.contains("-Xms")) {
            jvm_args.push("-Xms256M".to_string());
        }
    }
    if !jvm_args.iter().any(|a| a.contains("java.library.path")) {
        jvm_args.push(format!("-Djava.library.path={natives_path}"));
    }

    let game_args: Vec<String> = resolved
        .game_args
        .iter()
        .map(|raw| subst_placeholders(raw, &vars))
        .collect();

    let mut cmd = Command::new(&java_path);
    // Без этого Windows открывает лишнее окно консоли рядом с окном игры.
    cmd.hide_console();
    if let Some(acc) = &account {
        if acc.auth_type == "elyby" {
            let injector = authlib_injector::ensure_jar_or_err().await?;
            cmd.arg(format!("-javaagent:{}=ely.by", injector.to_string_lossy()));
        }
    }
    for arg in &jvm_args {
        cmd.arg(arg);
    }
    // Современный формат кладёт `-cp ${classpath}` в jvm args; старому нужен ручной.
    if !has_cp_in_jvm {
        cmd.arg("-cp").arg(&cp);
    }
    cmd.arg(&resolved.main_class);
    for arg in &game_args {
        cmd.arg(arg);
    }
    cmd.current_dir(&game)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    log::info!(
        "fr-launch: java={} version={} classpath_entries={} jvm_args={} game_args={} cp_in_jvm={}",
        java_path,
        version_id,
        resolved.classpath.len(),
        jvm_args.len(),
        game_args.len(),
        has_cp_in_jvm
    );

    emit_game_log(
        &app,
        format!("Launching {} ({})", profile.name, resolved.version_id),
        "info",
    )?;

    log::info!(
        "fr-launch: cwd={} main={} natives={} assets={}",
        game.display(),
        resolved.main_class,
        natives.display(),
        paths::assets_dir().display()
    );

    let started_at = std::time::SystemTime::now();
    let game_for_crash = game.clone();
    let mut child = cmd
        .spawn()
        .map_err(|e| err(format!("Failed to launch: {e}")))?;

    let pid = child.id();

    GAME_SESSION.lock().unwrap().replace(GameSession {
        profile_id: profile.id.clone(),
        pid,
    });

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let app_stdout = app.clone();
    let app_stderr = app.clone();
    let app_exit = app.clone();
    let profile_id = profile.id.clone();

    let mut stream_threads = Vec::new();
    if let Some(out) = stdout {
        stream_threads.push(std::thread::spawn(move || stream_game_output(out, app_stdout, false)));
    }
    if let Some(out) = stderr {
        stream_threads.push(std::thread::spawn(move || stream_game_output(out, app_stderr, true)));
    }

    std::thread::spawn(move || {
        // Ждём завершения чтения вывода игры, чтобы LAST_GAME_LINE был заполнен.
        for t in stream_threads {
            let _ = t.join();
        }
        let status = child.wait();
        GAME_SESSION.lock().unwrap().take();
        let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
        log::info!("fr-launch: процесс завершился, код {code}");
        // Если процесс упал, разбираем crash-report и показываем окно с отчётом.
        if code != 0 {
            let last = LAST_GAME_LINE.lock().unwrap().clone();
            let msg = if let Some(l) = last.clone() {
                format!("Game crashed (code {code}): {l}")
            } else {
                format!("Game crashed (code {code})")
            };
            let _ = emit_game_log(&app_exit, msg, "error");
            let report = crash_report::analyze(&game_for_crash, started_at, code, last);
            crash_report::set_last(report.clone());
            let _ = app_exit.emit(
                "game:crash",
                serde_json::json!({ "code": code, "exitCode": code, "report": report }),
            );
            crash_report::show_window(&app_exit);
        } else {
            let _ = emit_game_log(
                &app_exit,
                format!("Game exited (code {code})"),
                if code == 0 { "success" } else { "error" },
            );
        }
        let _ = app_exit.emit(
            "game-exit",
            serde_json::json!({
                "profileId": profile_id,
                "exitCode": code,
            }),
        );
    });

    Ok(pid)
}

pub fn kill_game() -> Result<()> {
    let session = GAME_SESSION.lock().unwrap().take();
    if let Some(session) = session {
        kill_pid(session.pid)?;
        if let Some(app) = GAME_APP.lock().unwrap().as_ref() {
            let _ = emit_game_log(app, "Game killed by user.", "warn");
        }
        Ok(())
    } else {
        Err(err("No game is running"))
    }
}

/// Подстановка `${key}` как в Electron: неизвестные плейсхолдеры -> "".
fn subst_placeholders(input: &str, vars: &HashMap<&str, String>) -> String {
    if !input.contains("${") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            if let Some(value) = vars.get(key) {
                out.push_str(value);
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Офлайн-UUID как у Java `UUID.nameUUIDFromBytes("OfflinePlayer:"+name)` (MD5, v3).
fn offline_uuid(name: &str) -> String {
    let digest = md5::compute(format!("OfflinePlayer:{name}").as_bytes());
    let mut bytes = digest.0;
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    hex::encode(bytes)
}

fn resolve_asset_index(mc_version: &str) -> Result<String> {
    let json_path = paths::versions_dir()
        .join(mc_version)
        .join(format!("{mc_version}.json"));
    if json_path.exists() {
        let raw = std::fs::read_to_string(&json_path)?;
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        if let Some(id) = value["assetIndex"]["id"].as_str() {
            return Ok(id.to_string());
        }
    }
    Ok(mc_version.to_string())
}

fn stream_game_output<R: std::io::Read + Send + 'static>(
    reader: R,
    app: AppHandle,
    is_stderr: bool,
) {
    let buf = BufReader::new(reader);
    for line in buf.lines() {
        let line = match line {
            Ok(value) => value,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        set_last_game_line(trimmed);
        log::info!("game{}: {}", if is_stderr { "!" } else { "" }, trimmed);
        if should_skip_game_log(trimmed, is_stderr) {
            continue;
        }
        let level = if trimmed.contains("ERROR") {
            "error"
        } else if trimmed.contains("WARN") {
            "warn"
        } else {
            "info"
        };
        let _ = emit_game_log(&app, trimmed, level);
    }
}

fn should_skip_game_log(line: &str, is_stderr: bool) -> bool {
    let lower = line.to_lowercase();
    // Пропускаем только чисто отладочные строки про mixin,
    // но показываем предупреждения/ошибки, связанные с mixin.
    if lower.contains("mixin") && (lower.contains("debug") || lower.contains("loading mixin")) {
        return true;
    }
    if !is_stderr && lower.starts_with("[") && lower.contains("]") && !lower.contains("error") {
        if lower.contains("sponge") || lower.contains("fabric") && lower.contains("loading") {
            return true;
        }
    }
    false
}

fn emit_game_log(app: &AppHandle, message: impl Into<String>, level: &str) -> Result<()> {
    let message = message.into();
    log::info!("game[{}]: {}", level, message);
    let _ = app.emit(
        "game-log",
        GameLogEntry {
            message: message.clone(),
            level: level.into(),
        },
    );
    // Формат лога нашего интерфейса (Electron: канал "game:log").
    let cls = match level {
        "error" => "err",
        "warn" => "warn",
        "success" => "ok",
        _ => "",
    };
    let _ = app.emit(
        "game:log",
        serde_json::json!({ "text": format!("{message}\n"), "cls": cls }),
    );
    Ok(())
}

fn resolve_java(profile: &Profile) -> Result<String> {
    if let Some(path) = &profile.java_path {
        if std::path::Path::new(path).exists() {
            return Ok(path.clone());
        }
    }
    let required = versions::required_java(&profile.mc_version);
    let installs = java::detect_all();
    installs
        .into_iter()
        .find(|j| j.version >= required)
        .map(|j| j.path)
        .ok_or_else(|| {
            err(format!(
                "Java {}+ required for Minecraft {}.",
                required, profile.mc_version
            ))
        })
}
