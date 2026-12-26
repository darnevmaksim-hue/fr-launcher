//! Авто‑обновление через GitHub Releases (порт из Electron‑версии).
//! Проверка наличия более новой версии, скачивание asset (zip или exe)
//! и установка (для zip — распаковка поверх каталога приложения; для exe — перезапуск.

use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use reqwest::Client;
use zip::ZipArchive;

pub const UPDATE_REPO_OWNER: &str = "darnevmaksim-hue";
pub const UPDATE_REPO: &str = "ballisticys-site";
const UPDATE_CHECK_URL: &str =
    "https://api.github.com/repos/darnevmaksim-hue/ballisticys-site/releases/latest";

fn skip_file() -> std::path::PathBuf {
    crate::services::paths::data_root().join("update-skip.txt")
}

pub fn skipped_version() -> Option<String> {
    std::fs::read_to_string(skip_file())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn set_skipped_version(version: Option<String>) {
    let path = skip_file();
    if let Some(v) = version {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
        let _ = std::fs::write(path, v);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
    body: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub changelog: String,
    pub download_url: String,
    pub portable: bool,
}

fn parse_version(v: &str) -> Option<semver::Version> {
    let v = v.trim().trim_start_matches('v');
    semver::Version::parse(v).ok()
}

fn version_gt(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(va), Some(vb)) => va > vb,
        _ => false,
    }
}

pub async fn check_for_update(
    current_version: &str,
) -> crate::error::Result<Option<UpdateInfo>> {
    let client = Client::new();
    let res = client
        .get(UPDATE_CHECK_URL)
        .header("User-Agent", "fr-launcher")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    if !res.status().is_success() {
        return Ok(None);
    }
    let release: GitHubRelease = res.json().await?;
    let remote_ver = release
        .tag_name
        .trim_start_matches("fr-launcher-")
        .trim_start_matches('v');
    if remote_ver.is_empty() || !version_gt(remote_ver, current_version) {
        return Ok(None);
    }
    // Предпочитаем exe-инсталлятор: он совместим и с новой Rust/Tauri-сборкой,
    // и со старым Electron-лаунчером (портативный zip без app.asar тот не примет).
    let exe_asset = release.assets.iter().find(|a| a.name.to_lowercase().ends_with(".exe"));
    let zip_asset = release.assets.iter().find(|a| a.name.to_lowercase().ends_with(".zip"));
    let asset = exe_asset.or(zip_asset);
    if let Some(asset) = asset {
        return Ok(Some(UpdateInfo {
            version: remote_ver.to_string(),
            changelog: release.body.clone().unwrap_or_default(),
            download_url: asset.browser_download_url.clone(),
            portable: exe_asset.is_none() && zip_asset.is_some(),
        }));
    }
    Ok(None)
}

/// Скачивает asset на dest. Возвращает true, если это zip (портативный).
pub async fn download_update(
    url: &str,
    dest: &Path,
) -> crate::error::Result<bool> {
    let client = Client::new();
    let res = client.get(url).send().await?;
    if !res.status().is_success() {
        return Err(crate::error::err(format!("HTTP {}", res.status())));
    }
    let bytes = res.bytes().await?;
    std::fs::write(dest, &bytes)?;
    let name = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(name.to_lowercase().ends_with(".zip"))
}

/// Устанавливает портативный апдейт (zip): распаковывает во временную папку,
/// затем отдельный процесс дожидается выхода текущего лаунчера, копирует файлы
/// поверх каталога приложения и перезапускает его.
pub fn install_update_zip(zip_path: &Path) -> crate::error::Result<()> {
    // Каталог приложения = каталог текущего exe.
    let current_exe = std::env::current_exe()
        .map_err(|e| crate::error::err(format!("current exe not found: {e}")))?;
    let app_dir = current_exe
        .parent()
        .ok_or_else(|| crate::error::err("current exe has no parent".to_string()))?
        .to_path_buf();

    let work = std::env::temp_dir().join(format!("fr-launcher-update-{}", std::process::id()));
    let staged = work.join("files");
    std::fs::create_dir_all(&staged)?;

    let file = std::fs::File::open(zip_path)?;
    let mut zip = ZipArchive::new(file)
        .map_err(|e| crate::error::err(format!("zip open error: {e}")))?;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| crate::error::err(format!("zip entry error: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().trim_start_matches("\\\\").trim_start_matches('/').replace('\\', "/");
        // Защита от path traversal.
        if name.contains("..") || name.starts_with('/') || name.contains(':') {
            continue;
        }
        let dest_path = staged.join(&name);
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        std::fs::write(&dest_path, buf)?;
    }

    let ps1 = work.join("apply.ps1");
    let pid = std::process::id();
    let script = format!(
        concat!(
            "$src = '{}'; $dst = '{}'; $exe = '{}';\n",
            "for ($i = 0; $i -lt 100; $i++) {{ Start-Sleep -Milliseconds 100; if (-not (Get-Process -Id {pid} -ErrorAction SilentlyContinue)) {{ break }} }}\n",
            "Get-ChildItem -Path $src -Recurse -File | ForEach-Object {{\n",
            "  $rel = $_.FullName.Substring($src.Length).TrimStart('\\');\n",
            "  $target = Join-Path $dst $rel;\n",
            "  $dir = Split-Path -Parent $target;\n",
            "  if (-not (Test-Path $dir)) {{ New-Item -ItemType Directory -Path $dir -Force | Out-Null }}\n",
            "  try {{ Copy-Item -LiteralPath $_.FullName -Destination $target -Force }} catch {{}}\n",
            "}}\n",
            "$launch = Join-Path $dst 'fr_launcher.exe';\n",
            "if (-not (Test-Path $launch)) {{ $launch = $exe }}\n",
            "Start-Process -FilePath $launch -WorkingDirectory $dst\n",
        ),
        staged.display(),
        app_dir.display(),
        current_exe.display(),
        pid = pid,
    );
    std::fs::write(&ps1, script)?;

    let mut cmd = std::process::Command::new("powershell");
    hide_console(&mut cmd);
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&ps1);
    cmd.spawn()
        .map_err(|e| crate::error::err(format!("Failed to spawn updater: {e}")))?;
    std::process::exit(0);
}

fn hide_console(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Устанавливает апдейт exe: запускает новый exe и завершает текущий процесс.
pub fn install_update_exe(exe_path: &Path) -> crate::error::Result<()> {
    let mut cmd = std::process::Command::new(exe_path);
    hide_console(&mut cmd);
    cmd.spawn()
        .map_err(|e| crate::error::err(format!("Failed to spawn updater: {e}")))?;
    std::process::exit(0);
}
