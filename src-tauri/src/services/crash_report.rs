//! Локальный анализатор причины вылета игры (без ИИ, по правилам).
//! Читает свежий crash-report и latest.log, находит корневую причину,
//! виноватый мод и даёт понятные шаги по исправлению.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

static LAST_CRASH: Mutex<Option<CrashReport>> = Mutex::new(None);

pub fn set_last(report: CrashReport) {
    *LAST_CRASH.lock().unwrap() = Some(report);
}

pub fn last() -> Option<CrashReport> {
    LAST_CRASH.lock().unwrap().clone()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrashReport {
    pub title: String,
    pub cause: String,
    pub culprit: Option<String>,
    pub details: Vec<String>,
    pub advice: Vec<String>,
    pub report_path: Option<String>,
    pub log_path: Option<String>,
    pub exit_code: i32,
    pub exit_line: Option<String>,
}

/// Ищет самый свежий crash-report, созданный после запуска игры.
/// Проверяет папку инстанса и папки версий в `.minecraft/versions/*`,
/// т.к. NeoForge/Forge иногда пишут отчёт не в gameDir.
fn find_fresh_file(dirs: Vec<PathBuf>, prefix: &str, ext: &str, since: SystemTime) -> Option<(PathBuf, String)> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.starts_with(prefix) || !name.to_lowercase().ends_with(ext) {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let Ok(mtime) = meta.modified() else { continue };
            // Небольшой допуск на рассинхрон часов/записи.
            if mtime + std::time::Duration::from_secs(10) < since {
                continue;
            }
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, path));
            }
        }
    }
    let (_, path) = best?;
    let text = std::fs::read_to_string(&path).ok()?;
    Some((path, text))
}

fn candidate_dirs(game_dir: &Path, sub: &str) -> Vec<PathBuf> {
    let mut dirs = vec![game_dir.join(sub)];
    let versions = crate::services::paths::versions_dir();
    if let Ok(entries) = std::fs::read_dir(&versions) {
        for e in entries.flatten() {
            let p = e.path().join(sub);
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    dirs
}

fn description_of(text: &str) -> Option<String> {
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Description:") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// Последняя (самая глубокая) строка `Caused by:` без стек-трейса.
fn root_cause_line(text: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Caused by:") {
            // Обрезаем до первого `\n\tat` — т.е. берём только сообщение.
            last = Some(rest.trim().to_string());
        }
    }
    last.or_else(|| {
        text.lines()
            .find(|l| l.trim().contains("Exception") || l.trim().contains("Error"))
            .map(|l| l.trim().to_string())
    })
}

/// Извлекает id мода из строк вида `... from mod mapboost ...`.
fn mod_id_from_line(line: &str) -> Option<String> {
    const MARK: &str = "from mod ";
    let mut rest = line;
    while let Some(pos) = rest.find(MARK) {
        let after = &rest[pos + MARK.len()..];
        let id: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .collect();
        if !id.is_empty() && id.len() < 80 {
            return Some(id);
        }
        rest = after;
    }
    None
}

fn mod_from_mixin_line(line: &str) -> Option<String> {
    // Mixin [mapboost.mixins.json:MapStateMixin from mod mapboost] ...
    if let Some(start) = line.find("from mod ") {
        return mod_id_from_line(&line[start..]);
    }
    mod_id_from_line(line)
}

fn mod_loading_issues(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for i in 0..lines.len() {
        let l = lines[i].trim();
        if let Some(rest) = l.strip_prefix("-- Mod loading issue for: ") {
            let mod_id = rest.trim_end_matches(" --").trim().to_string();
            let mut msg = String::new();
            for j in i + 1..lines.len().min(i + 12) {
                if let Some(m) = lines[j].trim().strip_prefix("Failure message:") {
                    msg = m.trim().to_string();
                    break;
                }
            }
            out.push((mod_id, msg));
        }
    }
    out
}

fn push_unique(v: &mut Vec<String>, s: String) {
    let s = s.trim().to_string();
    if !s.is_empty() && s.len() <= 600 && !v.contains(&s) {
        v.push(s);
    }
}

fn collect_details(crash_text: &str, log_text: &str, fallback_line: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for line in crash_text.lines() {
        let l = line.trim();
        if l.starts_with("Caused by:")
            || l.contains("Invalid descriptor on")
            || l.contains("MixinApplyError:")
            || l.contains("MixinPreProcessorException:")
            || l.contains("Attach error for")
            || l.contains("Failure message:")
            || l.starts_with("-- Mod loading issue for:")
            || l.contains("Incompatible")
            || l.contains("incompatible with")
            || l.contains("only supports")
        {
            push_unique(&mut out, truncate(l, 420));
        }
    }
    if out.is_empty() {
        for line in log_text.lines().rev().take(200) {
            let l = line.trim();
            if l.contains("/ERROR]") || l.contains("Exception") || l.contains("Caused by:") {
                push_unique(&mut out, truncate(l, 420));
            }
            if out.len() >= 8 {
                break;
            }
        }
    }
    if let Some(l) = fallback_line {
        push_unique(&mut out, truncate(l, 420));
    }
    out.truncate(12);
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}

/// Анализ по правилам. Возвращает структурированный отчёт для окна.
pub fn analyze(
    game_dir: &Path,
    since: SystemTime,
    exit_code: i32,
    last_line: Option<String>,
) -> CrashReport {
    let report_found = find_fresh_file(candidate_dirs(game_dir, "crash-reports"), "crash-", ".txt", since);
    let log_found = find_fresh_file(candidate_dirs(game_dir, "logs"), "latest", ".log", since);

    let report_path = report_found.as_ref().map(|(p, _)| p.clone());
    let log_path = log_found.as_ref().map(|(p, _)| p.clone());
    let crash_text = report_found.as_ref().map(|(_, t)| t.as_str()).unwrap_or("");
    let log_text = log_found.as_ref().map(|(_, t)| t.as_str()).unwrap_or("");
    let combined = format!("{crash_text}\n{log_text}\n{}", last_line.clone().unwrap_or_default());
    let lower = combined.to_lowercase();

    let root = root_cause_line(&combined);
    let desc = description_of(crash_text);
    let mut details = collect_details(crash_text, log_text, last_line.as_deref());
    let mut advice: Vec<String> = Vec::new();
    let mut culprit: Option<String> = None;
    let title: String;
    let mut cause = root
        .clone()
        .or(desc.clone())
        .unwrap_or_else(|| "Причина в логе не найдена".into());

    // 1. Ошибки загрузки модов (зависимости/версии) — самый частый и понятный случай.
    let issues = mod_loading_issues(&combined);
    if !issues.is_empty() {
        title = "Конфликт версий или зависимостей модов".into();
        let names: Vec<String> = issues.iter().map(|(m, _)| m.clone()).collect();
        culprit = Some(names.join(", "));
        for (m, msg) in &issues {
            advice.push(format!("{m}: {msg}"));
        }
        advice.push("Обнови или понизь указанные моды до версий, совместимых с этой сборкой.".into());
        advice.push("Проверь, что в папке mods нет двух версий одного мода одновременно.".into());
        cause = issues
            .iter()
            .map(|(m, msg)| format!("{m}: {msg}"))
            .collect::<Vec<_>>()
            .join("; ");
    }
    // 2. Mixin-ошибки: почти всегда конкретный мод ломает targets.
    else if lower.contains("mixintransformererror")
        || lower.contains("mixinapplyerror")
        || lower.contains("invalidinjectioneexception")
        || lower.contains("mixinpreprocessorexception")
    {
        title = "Конфликт Mixin — один из модов несовместим".into();
        // Ищем виноватый мод именно в строках с Mixin/Caused by.
        for line in combined.lines() {
            let l = line.trim();
            if l.contains("Mixin [") || l.contains("Invalid descriptor on") || l.contains("Attach error for") || l.contains("Caused by:") {
                if let Some(m) = mod_from_mixin_line(l) {
                    if culprit.as_ref().map(|c| c != &m).unwrap_or(true) {
                        culprit = Some(m.clone());
                        break;
                    }
                }
            }
        }
        if let Some(m) = &culprit {
            advice.push(format!("Мод «{m}» пытается пропатчить класс, который изменился или уже пропатчен другим модом."));
            advice.push(format!("Обнови «{m}» до версии под эту версию Minecraft/NeoForge, либо убери его из mods."));
        } else {
            advice.push("Обнови моды до версий под текущий Minecraft/загрузчик или убери несовместимый мод.".into());
        }
        advice.push("Если не помогло — удали половину модов и запусти снова, чтобы найти конфликтующий.".into());
    }
    // 3. Нехватка памяти.
    else if lower.contains("outofmemoryerror") || lower.contains("java heap space") {
        title = "Не хватило памяти (OOM)".into();
        culprit = None;
        advice.push("Увеличь объём RAM для профиля в настройках лаунчера (рекомендуется 4096–8192 МБ).".into());
        advice.push("Закрой лишние программы и убедись, что на диске есть место для страничного файла.".into());
    }
    // 4. Слишком старая Java.
    else if lower.contains("unsupportedclassversionerror") || lower.contains("requires java 21") || lower.contains("wrong java version") {
        title = "Неподходящая версия Java".into();
        advice.push("В настройках лаунчера выбери Java 21 (для Minecraft 1.20.5+ / 1.21.x).".into());
        advice.push("Старая Java не умеет читать классы новой версии — игра падает при загрузке.".into());
    }
    // 5. Отсутствующий класс/метод/зависимость.
    else if lower.contains("classnotfoundexception")
        || lower.contains("noclassdeffounderror")
        || lower.contains("nosuchmethoderror")
        || lower.contains("modloadingcrashexception")
    {
        title = "Не найден класс или зависимость мода".into();
        for line in combined.lines() {
            let l = line.trim();
            if let Some(m) = mod_id_from_line(l) {
                culprit = Some(m);
                break;
            }
        }
        advice.push("Поставь недостающую зависимость или обнови мод до версии под этот загрузчик.".into());
        advice.push("Проверь, что все моды скачаны для NeoForge/Forge/Fabric именно этой версии Minecraft.".into());
    }
    // 6. Прочее.
    else {
        title = format!("Игра завершилась с ошибкой (код {exit_code})");
        if let Some(d) = desc {
            cause = d;
        }
        advice.push("Посмотри подробности ниже и полный лог в папке crash-reports.".into());
        advice.push("Если не поможет — обнови моды/загрузчик и повтори запуск.".into());
    }

    // Если есть вторичная ошибка остановки сервера, не подменяем ею основную причину.
    if let Some(r) = root.as_ref() {
        if r.contains("NullPointerException") && cause.contains("serverlevel") {
            cause = r.clone();
        }
    }
    if details.is_empty() {
        if let Some(l) = last_line.as_ref() {
            details.push(truncate(l, 420));
        }
    }

    CrashReport {
        title,
        cause: truncate(&cause, 900),
        culprit,
        details,
        advice,
        report_path: report_path.map(|p| p.to_string_lossy().to_string()),
        log_path: log_path.map(|p| p.to_string_lossy().to_string()),
        exit_code,
        exit_line: last_line.map(|l| truncate(&l, 420)),
    }
}

/// Открывает (или фокусирует) маленькое окно с отчётом о вылете.
pub fn show_window(app: &tauri::AppHandle) {
    use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

    if let Some(win) = app.get_webview_window("crash-report") {
        let _ = win.show();
        let _ = win.set_focus();
        let _ = app.emit("crash-report-updated", last());
        return;
    }
    let _ = WebviewWindowBuilder::new(
        app,
        "crash-report",
        WebviewUrl::App("crash.html".into()),
    )
    .title("FR-Launcher — Отчёт о вылете")
    .inner_size(820.0, 600.0)
    .min_inner_size(560.0, 420.0)
    .center()
    .resizable(true)
    .build();
}
