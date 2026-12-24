use crate::error::{err, Result};
use crate::services::download::{
    is_native_library_name, library_allowed_os, library_artifact_path,
};
use crate::services::mojang;
use crate::services::paths::{cache_dir, libraries_dir, natives_dir, versions_dir};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct ResolvedLaunch {
    pub main_class: String,
    pub classpath: Vec<PathBuf>,
    pub version_id: String,
    /// JVM-аргументы верхнего профиля (плейсхолдеры не раскрыты).
    pub jvm_args: Vec<String>,
    /// Игровые аргументы профиля (плейсхолдеры не раскрыты).
    pub game_args: Vec<String>,
}

pub fn resolve_launch(version_id: &str) -> Result<ResolvedLaunch> {
    let chain = load_version_chain(version_id)?;

    ensure_libraries(&chain)?;
    mojang::ensure_assets(&chain)?;

    let top = &chain[0];
    let vanilla = chain.last().unwrap_or(top);
    let main_class = top["mainClass"]
        .as_str()
        .or_else(|| vanilla["mainClass"].as_str())
        .ok_or_else(|| err("mainClass missing"))?
        .to_string();

    let libs_dir = libraries_dir();
    let versions_root = versions_dir();
    let mut classpath: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Библиотеки: vanilla -> загрузчик. Одноимённые (group:artifact[:classifier])
    // заменяются версией загрузчика — как в Electron (Map по имени), иначе NeoForge/
    // Forge получают дубликаты jar в classpath и SecureJarHandler падает с
    // "Duplicate key ...".
    for path in merge_libraries(&chain, &libs_dir) {
        if path.exists() {
            push_unique_cp(&mut classpath, &mut seen, path);
        }
    }

    // client.jar: для vanilla/fabric/quilt — ванильный. Для Forge/NeoForge его НЕ
    // добавляем (конфликт модулей Minecraft; патченный клиент загрузчик находит сам
    // через --fml.* / libraryDirectory). Исключение — старый Forge на LaunchWrapper,
    // у которого патченный client.jar лежит в versions/<id>/<id>.jar.
    let forge_like = is_forge_like(version_id, &main_class);
    if forge_like {
        if main_class == "net.minecraft.launchwrapper.Launch" {
            let jar = versions_root
                .join(version_id)
                .join(format!("{version_id}.jar"));
            if jar.exists() {
                push_unique_cp(&mut classpath, &mut seen, jar);
            }
        }
    } else {
        let vanilla_id = vanilla["id"].as_str().unwrap_or(version_id);
        let client = versions_root
            .join(vanilla_id)
            .join(format!("{vanilla_id}.jar"));
        if client.exists() {
            push_unique_cp(&mut classpath, &mut seen, client);
        }
    }

    let jvm_args = collect_jvm_args(&chain);
    let game_args = collect_game_args(&chain);
    ensure_natives(version_id)?;

    Ok(ResolvedLaunch {
        main_class,
        classpath,
        version_id: version_id.to_string(),
        jvm_args,
        game_args,
    })
}

fn push_unique_cp(classpath: &mut Vec<PathBuf>, seen: &mut HashSet<String>, path: PathBuf) {
    let key = if cfg!(windows) {
        path.to_string_lossy().to_lowercase()
    } else {
        path.to_string_lossy().to_string()
    };
    if seen.insert(key) {
        classpath.push(path);
    }
}

fn is_forge_like(version_id: &str, main_class: &str) -> bool {
    let low = version_id.to_lowercase();
    low.contains("forge")
        || main_class.to_lowercase().contains("bootstraplauncher")
        || main_class.contains("ForgeBootstrap")
}

/// Идентификатор библиотеки без версии: group:artifact[:classifier].
fn library_key(name: &str) -> String {
    let base = name.split('@').next().unwrap_or(name);
    let parts: Vec<&str> = base.split(':').collect();
    if parts.len() >= 4 {
        format!("{}:{}:{}", parts[0], parts[1], parts[3])
    } else if parts.len() >= 2 {
        format!("{}:{}", parts[0], parts[1])
    } else {
        base.to_string()
    }
}

fn merge_libraries(chain: &[serde_json::Value], libs_dir: &Path) -> Vec<PathBuf> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, PathBuf> = HashMap::new();
    for json in chain.iter().rev() {
        let Some(libs) = json["libraries"].as_array() else {
            continue;
        };
        for lib in libs {
            let rules = lib["rules"].as_array().map(|a| {
                serde_json::from_value::<Vec<crate::services::mojang::LibraryRule>>(
                    serde_json::Value::Array(a.clone()),
                )
                .unwrap_or_default()
            });
            if !library_allowed_os(rules.as_ref()) {
                continue;
            }

            let name = lib["name"].as_str().unwrap_or("");
            if name.is_empty() || is_native_library_name(name) {
                continue;
            }

            let artifact_path = lib["downloads"]["artifact"]["path"].as_str();
            let path = library_artifact_path(libs_dir, name, artifact_path);
            let key = library_key(name);
            if !by_key.contains_key(&key) {
                order.push(key.clone());
            }
            by_key.insert(key, path);
        }
    }
    order
        .into_iter()
        .filter_map(|key| by_key.remove(&key))
        .collect()
}

fn load_version_chain(version_id: &str) -> Result<Vec<serde_json::Value>> {
    let mut chain = Vec::new();
    let mut current = version_id.to_string();
    let mut seen = HashSet::new();
    let versions_root = versions_dir();

    while !seen.contains(&current) {
        seen.insert(current.clone());
        let json_path = versions_root.join(&current).join(format!("{current}.json"));
        if !json_path.exists() {
            break;
        }
        let raw = std::fs::read_to_string(&json_path)?;
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        current = value
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        chain.push(value);
        if current.is_empty() {
            break;
        }
    }

    if chain.is_empty() {
        return Err(err("Version json not found"));
    }
    Ok(chain)
}

/// JVM-аргументы берём только из верхнего профиля (как Electron: `profile.arguments.jvm`).
/// У vanilla-профиля там уже есть `-cp ${classpath}` и `-Djava.library.path`; у Fabric —
/// только `-DFabricMcEmu`; у NeoForge/Forge — `-p`, `--add-modules`, `-DignoreList` и т.д.
fn collect_jvm_args(chain: &[serde_json::Value]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(jvm) = chain[0]["arguments"]["jvm"].as_array() {
        push_version_arguments(jvm, &mut args);
    }
    args
}

/// Игровые аргументы профиля. Если профиль их не задаёт (Fabric) — базовый набор,
/// как в Electron; без них Forge/NeoForge не получают `--fml.* --launchTarget`.
fn collect_game_args(chain: &[serde_json::Value]) -> Vec<String> {
    let top = &chain[0];
    let mut args = Vec::new();
    if let Some(game) = top["arguments"]["game"].as_array() {
        push_version_arguments(game, &mut args);
    } else if let Some(mc_args) = top["minecraftArguments"].as_str() {
        for part in mc_args.split_whitespace() {
            args.push(part.to_string());
        }
    }
    if !args.iter().any(|a| a == "--username") {
        for item in [
            "--username",
            "${auth_player_name}",
            "--version",
            "${version_name}",
            "--gameDir",
            "${game_directory}",
            "--assetsDir",
            "${assets_root}",
            "--assetIndex",
            "${assets_index_name}",
            "--uuid",
            "${auth_uuid}",
            "--accessToken",
            "${auth_access_token}",
            "--userType",
            "${user_type}",
            "--versionType",
            "release",
        ] {
            args.push(item.to_string());
        }
    }
    args
}

fn push_version_arguments(entries: &[serde_json::Value], out: &mut Vec<String>) {
    for entry in entries {
        if entry.is_string() {
            let value = entry.as_str().unwrap_or("").trim();
            if !value.is_empty() {
                out.push(value.to_string());
            }
            continue;
        }

        if !argument_rules_allow(entry.get("rules")) {
            continue;
        }

        match entry.get("value") {
            Some(serde_json::Value::String(value)) => {
                let value = value.trim();
                if !value.is_empty() {
                    out.push(value.to_string());
                }
            }
            Some(serde_json::Value::Array(values)) => {
                for value in values {
                    if let Some(text) = value.as_str() {
                        let text = text.trim();
                        if !text.is_empty() {
                            out.push(text.to_string());
                        }
                    }
                }
            }
            Some(_) | None => {}
        }
    }
}

/// Правила аргументов как в Electron (`shouldUseRule`): features все false
/// (демо/кастомное разрешение/quick play не включаем), os/arch проверяем по текущей ОС.
fn argument_rules_allow(rules: Option<&serde_json::Value>) -> bool {
    let Some(rules) = rules.and_then(|v| v.as_array()) else {
        return true;
    };
    if rules.is_empty() {
        return true;
    }

    rules.iter().any(|rule| {
        let action = rule["action"].as_str().unwrap_or("allow");
        let os = &rule["os"];
        let os_match = if os.is_object() {
            let name_ok = match os["name"].as_str() {
                Some("windows") => cfg!(windows),
                Some("osx") => cfg!(target_os = "macos"),
                Some("linux") => cfg!(target_os = "linux"),
                Some(_) => false,
                None => true,
            };
            let arch_ok = match os["arch"].as_str() {
                Some("x86") => cfg!(target_arch = "x86"),
                Some("x64") => cfg!(target_arch = "x86_64"),
                Some("arm64") => cfg!(target_arch = "aarch64"),
                Some(_) => false,
                None => true,
            };
            // В Electron правило с os.version никогда не срабатывает.
            let version_ok = os.get("version").map_or(true, |v| v.is_null());
            name_ok && arch_ok && version_ok
        } else {
            true
        };
        let features_match = match rule["features"].as_object() {
            Some(features) => features.values().all(|v| !v.as_bool().unwrap_or(false)),
            None => true,
        };
        let matched = os_match && features_match;
        if action == "allow" {
            matched
        } else {
            !matched
        }
    })
}

pub fn ensure_libraries(chain: &[serde_json::Value]) -> Result<()> {
    let libs_dir = libraries_dir();

    for json in chain {
        if let Some(libs) = json["libraries"].as_array() {
            for lib in libs {
                let rules = lib["rules"].as_array().map(|a| {
                    serde_json::from_value::<Vec<crate::services::mojang::LibraryRule>>(
                        serde_json::Value::Array(a.clone()),
                    )
                    .unwrap_or_default()
                });
                if !library_allowed_os(rules.as_ref()) {
                    continue;
                }

                let name = lib["name"].as_str().unwrap_or("");
                if name.is_empty() {
                    continue;
                }

                let artifact_path = lib["downloads"]["artifact"]["path"].as_str();
                let dest = library_artifact_path(&libs_dir, name, artifact_path);
                if dest.exists() {
                    continue;
                }

                let url = if let Some(url) = lib["downloads"]["artifact"]["url"].as_str() {
                    url.to_string()
                } else if let Some(base_url) = lib["url"].as_str() {
                    fabric_library_url(base_url, name)?
                } else {
                    continue;
                };

                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let bytes = download_blocking(&url)?;
                std::fs::write(&dest, bytes)?;
            }
        }
    }

    Ok(())
}

fn fabric_library_url(base_url: &str, name: &str) -> Result<String> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return Err(err(format!("Invalid library name: {name}")));
    }
    let (group, artifact, version) = (parts[0], parts[1], parts[2]);
    Ok(format!(
        "{}/{}/{}/{}/{}-{}.jar",
        base_url.trim_end_matches('/'),
        group.replace('.', "/"),
        artifact,
        version,
        artifact,
        version
    ))
}

pub fn ensure_natives(version_id: &str) -> Result<PathBuf> {
    let natives_root = natives_dir(version_id);
    std::fs::create_dir_all(&natives_root)?;

    let chain = load_version_chain(version_id)?;
    for json in &chain {
        extract_natives_from_json(json, &natives_root)?;
    }

    Ok(natives_root)
}

fn extract_natives_from_json(json: &serde_json::Value, natives_dir: &Path) -> Result<()> {
    let libs_dir = libraries_dir();
    if let Some(libs) = json["libraries"].as_array() {
        for lib in libs {
            let rules = lib["rules"].as_array().map(|a| {
                serde_json::from_value::<Vec<crate::services::mojang::LibraryRule>>(
                    serde_json::Value::Array(a.clone()),
                )
                .unwrap_or_default()
            });
            if !library_allowed_os(rules.as_ref()) {
                continue;
            }

            let name = lib["name"].as_str().unwrap_or("");

            if is_native_library_name(name) {
                let artifact_path = lib["downloads"]["artifact"]["path"].as_str();
                let jar_path = library_artifact_path(&libs_dir, name, artifact_path);
                if !jar_path.exists() {
                    if let Some(url) = lib["downloads"]["artifact"]["url"].as_str() {
                        if let Some(parent) = jar_path.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        let bytes = download_blocking(url)?;
                        std::fs::write(&jar_path, bytes)?;
                    }
                }
                if jar_path.exists() {
                    extract_zip_to(&jar_path, natives_dir)?;
                }
                continue;
            }

            if let Some(classifiers) = lib["downloads"]["classifiers"].as_object() {
                let native_key = if cfg!(windows) {
                    "natives-windows"
                } else if cfg!(target_os = "macos") {
                    "natives-macos"
                } else {
                    "natives-linux"
                };
                if let Some(native) = classifiers.get(native_key) {
                    if let Some(url) = native["url"].as_str() {
                        let bytes = download_blocking(url)?;
                        let tmp = cache_dir().join("native-tmp.zip");
                        std::fs::create_dir_all(cache_dir())?;
                        std::fs::write(&tmp, bytes)?;
                        extract_zip_to(&tmp, natives_dir)?;
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
        }
    }
    Ok(())
}

fn download_blocking(url: &str) -> Result<Vec<u8>> {
    crate::services::download::download_bytes_blocking(url)
}

fn extract_zip_to(zip_path: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let dest = dest
        .canonicalize()
        .map_err(|e| err(format!("Invalid extract path: {e}")))?;
    let file = std::fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| err(e.to_string()))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| err(e.to_string()))?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let out = dest.join(rel);
        if !out.starts_with(&dest) {
            continue;
        }
        // Уже извлечено прошлым запуском — не перезаписываем: работающая игра
        // держит нативные DLL открытыми, и перезапись падает с os error 32.
        if let Ok(meta) = std::fs::metadata(&out) {
            if meta.is_file() && meta.len() == entry.size() {
                continue;
            }
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out_file = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut out_file)?;
    }
    Ok(())
}
