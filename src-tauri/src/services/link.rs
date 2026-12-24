//! Раздел «Линк»: запуск сторонних лаунчеров отдельным окном, учёт времени
//! работы и статистика запусков. Повторяет поведение Electron-версии
//! (link:pick / link:icon / link:launch / link:tab* / link:stats).

use crate::services::paths;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkProc {
    key: String,
    exe: String,
    name: String,
    pid: u32,
    started_at: i64,
}

struct LinkState {
    seq: u64,
    procs: HashMap<String, LinkProc>,
    stats: Map<String, Value>,
}

static STATE: Mutex<Option<LinkState>> = Mutex::new(None);

fn stats_path() -> std::path::PathBuf {
    paths::data_root().join("link-stats.json")
}

fn load_stats_file() -> Map<String, Value> {
    std::fs::read_to_string(stats_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_stats_file(stats: &Map<String, Value>) {
    if let Some(parent) = stats_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        stats_path(),
        serde_json::to_string(stats).unwrap_or_else(|_| "{}".into()),
    );
}

fn with_state<R>(f: impl FnOnce(&mut LinkState) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(|| LinkState {
        seq: 0,
        procs: HashMap::new(),
        stats: load_stats_file(),
    });
    f(st)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn norm(exe: &str) -> String {
    exe.to_lowercase()
}

/// Возвращает (или создаёт) запись статистики по пути .exe в формате Electron:
/// `{ "name", "sessions", "totalMs" }`.
fn stat_entry<'a>(
    stats: &'a mut Map<String, Value>,
    exe: &str,
    name: &str,
) -> &'a mut Map<String, Value> {
    let entry = stats
        .entry(norm(exe))
        .or_insert_with(|| json!({ "name": name, "sessions": 0, "totalMs": 0 }));
    if !entry.is_object() {
        *entry = json!({ "name": name, "sessions": 0, "totalMs": 0 });
    }
    let obj = entry.as_object_mut().unwrap();
    if !name.is_empty() {
        obj.insert("name".into(), Value::String(name.to_string()));
    }
    if !obj.get("sessions").map(|v| v.is_number()).unwrap_or(false) {
        obj.insert("sessions".into(), json!(0));
    }
    if !obj.get("totalMs").map(|v| v.is_number()).unwrap_or(false) {
        obj.insert("totalMs".into(), json!(0));
    }
    obj
}

fn list_value(st: &LinkState) -> Value {
    let mut list: Vec<&LinkProc> = st.procs.values().collect();
    list.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.key.len().cmp(&b.key.len()))
            .then_with(|| a.key.cmp(&b.key))
    });
    json!({ "active": Value::Null, "list": list })
}

fn finalize_locked(st: &mut LinkState, key: &str, now: i64) -> bool {
    let Some(p) = st.procs.remove(key) else {
        return false;
    };
    let elapsed = (now - p.started_at).max(0) as u64;
    let entry = stat_entry(&mut st.stats, &p.exe, &p.name);
    let prev = entry.get("totalMs").and_then(|v| v.as_u64()).unwrap_or(0);
    entry.insert("totalMs".into(), json!(prev + elapsed));
    save_stats_file(&st.stats);
    true
}

fn finalize_key(key: &str, app: Option<&AppHandle>) -> bool {
    let result = with_state(|st| {
        let removed = finalize_locked(st, key, now_ms());
        if removed {
            Some(list_value(st))
        } else {
            None
        }
    });
    match result {
        Some(list) => {
            if let Some(app) = app {
                let _ = app.emit("embed:changed", list);
            }
            true
        }
        None => false,
    }
}

/// Список запущенных лаунчеров для интерфейса.
pub fn tab_list() -> Value {
    with_state(|st| list_value(st))
}

/// Статистика по .exe (ключ — путь в нижнем регистре).
pub fn stats() -> Value {
    with_state(|st| Value::Object(st.stats.clone()))
}

pub fn stats_reset() -> Value {
    with_state(|st| {
        st.stats = Map::new();
        save_stats_file(&st.stats);
        Value::Object(st.stats.clone())
    })
}

fn exe_name(exe: &str) -> String {
    Path::new(exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

/// Запускает .exe отдельным процессом без окна консоли (как detached в Electron).
fn spawn_detached(exe: &str) -> std::result::Result<Child, String> {
    let path = Path::new(exe);
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            cmd.current_dir(dir);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
    cmd.spawn().map_err(|e| e.to_string())
}

/// Простой запуск без отслеживания (link:launch).
pub fn launch_detached(exe: &str) -> std::result::Result<(), String> {
    if exe.is_empty() || !Path::new(exe).exists() {
        return Err("File not found".into());
    }
    spawn_detached(exe).map(|_| ())
}

/// Запуск с отслеживанием: возвращает ключ вкладки, pid и имя.
pub fn tab_launch(exe: &str, app: &AppHandle) -> Value {
    if exe.is_empty() || !Path::new(exe).exists() {
        return json!({ "ok": false, "error": "file not found" });
    }
    let mut child = match spawn_detached(exe) {
        Ok(child) => child,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let pid = child.id();
    let name = exe_name(exe);
    let (key, list) = with_state(|st| {
        st.seq += 1;
        let key = format!("lk{}", st.seq);
        let proc = LinkProc {
            key: key.clone(),
            exe: exe.to_string(),
            name: name.clone(),
            pid,
            started_at: now_ms(),
        };
        st.procs.insert(key.clone(), proc);
        let entry = stat_entry(&mut st.stats, exe, &name);
        let prev = entry.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0);
        entry.insert("sessions".into(), json!(prev + 1));
        save_stats_file(&st.stats);
        (key, list_value(st))
    });
    let _ = app.emit("embed:changed", list.clone());

    let key_thread = key.clone();
    let app_thread = app.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        finalize_key(&key_thread, Some(&app_thread));
    });

    json!({ "ok": true, "key": key, "pid": pid, "name": name })
}

#[cfg(windows)]
fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(windows))]
fn kill_tree(pid: u32) {
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Закрывает запущенный лаунчер (вместе с дочерними процессами) и фиксирует время.
pub fn tab_close(key: &str, app: Option<&AppHandle>) -> bool {
    let pid = with_state(|st| st.procs.get(key).map(|p| p.pid));
    if let Some(pid) = pid {
        kill_tree(pid);
    }
    finalize_key(key, app)
}

/// Закрытие приложения: фиксируем время всех ещё запущенных сессий без событий.
pub fn finalize_all() {
    with_state(|st| {
        let keys: Vec<String> = st.procs.keys().cloned().collect();
        if keys.is_empty() {
            return;
        }
        let now = now_ms();
        for key in keys {
            finalize_locked(st, &key, now);
        }
    });
}

/// Достаёт иконку .exe через System.Drawing и отдаёт её как data URL PNG.
pub fn extract_icon(exe: &str) -> Option<String> {
    if exe.is_empty() || !Path::new(exe).exists() {
        return None;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "frlink_icon_{}_{}.png",
        std::process::id(),
        stamp
    ));
    let tmp_str = tmp.to_string_lossy().to_string();
    let exe_esc = exe.replace('\'', "''");
    let tmp_esc = tmp_str.replace('\'', "''");
    let ps = format!(
        "Add-Type -AssemblyName System.Drawing; $i=[System.Drawing.Icon]::ExtractAssociatedIcon('{exe_esc}'); if ($null -eq $i) {{ exit 1 }}; $b=$i.ToBitmap(); $b.Save('{tmp_esc}',[System.Drawing.Imaging.ImageFormat]::Png); $i.Dispose(); $b.Dispose();"
    );
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    let bytes = match std::fs::read(&tmp) {
        Ok(b) => b,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    };
    let _ = std::fs::remove_file(&tmp);
    if bytes.is_empty() {
        return None;
    }
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!("data:image/png;base64,{data}"))
}
