//! Авто‑обновление через GitHub Releases (порт из Electron‑версии).
//! Проверка наличия более новой версии, скачивание asset (zip или exe)
//! и установка (для zip — распаковка поверх каталога приложения; для exe — перезапуск.

use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use reqwest::Client;
use zip::ZipArchive;

const UPDATE_CHECK_URL: &str =
    "https://api.github.com/repos/darnevmaksim-hue/ballisticys-site/releases/latest";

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
    // Ищем asset: сначала zip (портативный), иначе exe (инсталлятор).
    let zip_asset = release.assets.iter().find(|a| a.name.to_lowercase().ends_with(".zip"));
    let exe_asset = release.assets.iter().find(|a| a.name.to_lowercase().ends_with(".exe"));
    let asset = zip_asset.or(exe_asset);
    if let Some(asset) = asset {
        return Ok(Some(UpdateInfo {
            version: remote_ver.to_string(),
            changelog: release.body.clone().unwrap_or_default(),
            download_url: asset.browser_download_url.clone(),
            portable: zip_asset.is_some(),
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

/// Устанавливает портативный апдейт (zip): извлекает файлы поверх каталога приложения.
pub fn install_update_zip(zip_path: &Path) -> crate::error::Result<()> {
    // Каталог приложения = каталог текущего exe.
    let app_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .ok_or_else(|| crate::error::err("current exe not found".to_string()))?;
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
        let name = entry.name().trim_start_matches("\\\\").replace('\\', "/");
        // Защита от path traversal.
        if name.contains("..") || name.starts_with('/') {
            continue;
        }
        let dest_path = app_dir.join(&name);
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        std::fs::write(&dest_path, buf)?;
    }
    Ok(())
}

/// Устанавливает апдейт exe: запускает новый exe и завершает текущий процесс.
pub fn install_update_exe(exe_path: &Path) -> crate::error::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new(exe_path);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
            .map_err(|e| crate::error::err(format!("Failed to spawn updater: {e}")))?;
    }
    std::process::exit(0);
}
