//! Локальный анализ метаданных модов внутри jar (fabric.mod.json / mods.toml):
//! дерево зависимостей и поиск проблем сборки. Порт логики Electron-версии.

use crate::services::{paths, store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read, Seek};
use std::path::Path;

const LOADER_IDS: &[&str] = &[
    "fabricloader",
    "fabric",
    "quiltloader",
    "forge",
    "neoforge",
    "minecraft",
    "java",
    "liteloader",
    "rift",
    "minecraft-forge",
    "forge-runtime",
    "mixinextras",
];

const MAX_META_BYTES: u64 = 8 * 1024 * 1024;

fn is_loader_id(id: &str) -> bool {
    LOADER_IDS.contains(&id.to_lowercase().as_str())
}

#[derive(Clone, Default)]
struct JarMeta {
    id: Option<String>,
    all_ids: Vec<String>,
    name: Option<String>,
    /// Обязательные зависимости (modId).
    deps: Vec<String>,
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    let s = s.trim().to_lowercase();
    if !s.is_empty() && !v.iter().any(|x| x == &s) {
        v.push(s);
    }
}

/// Мягкий разбор JSON: чистит управляющие символы внутри строк.
fn parse_json_loose(txt: &str) -> Option<Value> {
    let t = txt.trim_start_matches('\u{feff}');
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Some(v);
    }
    let mut out = String::with_capacity(t.len());
    let mut in_str = false;
    let mut esc = false;
    for ch in t.chars() {
        let code = ch as u32;
        if !in_str {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
            continue;
        }
        if esc {
            out.push(ch);
            esc = false;
            continue;
        }
        match ch {
            '\\' => {
                out.push(ch);
                esc = true;
            }
            '"' => {
                in_str = false;
                out.push(ch);
            }
            _ if code < 0x20 => out.push_str(&format!("\\u{:04x}", code)),
            _ => out.push(ch),
        }
    }
    serde_json::from_str(&out).ok()
}

fn read_entry<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<String> {
    let mut e = zip.by_name(name).ok()?;
    if e.size() > MAX_META_BYTES {
        return None;
    }
    let mut s = String::new();
    Read::read_to_string(&mut e, &mut s).ok()?;
    Some(s)
}

/// Все значения `key = "value"` из текста (toml).
fn toml_values(text: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(pos) = text[start..].find(key) {
        let abs = start + pos + key.len();
        let rest = &text[abs..];
        if let Some(eq) = rest.find('=') {
            let after = rest[eq + 1..].trim_start();
            if let Some(r) = after.strip_prefix('"') {
                if let Some(end) = r.find('"') {
                    out.push(r[..end].to_string());
                }
            }
        }
        start = abs;
    }
    out
}

fn meta_from_zip<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, loader: &str) -> Option<JarMeta> {
    let ld = loader.to_lowercase();
    let want_fabric = ld == "fabric" || ld == "quilt";

    if want_fabric {
        let txt = read_entry(zip, "fabric.mod.json")?;
        let j = parse_json_loose(&txt)?;
        let mut deps = Vec::new();
        if let Some(map) = j.get("depends").and_then(|v| v.as_object()) {
            for k in map.keys() {
                push_unique(&mut deps, k);
            }
        }
        let mut all = Vec::new();
        if let Some(id) = j.get("id").and_then(|v| v.as_str()) {
            push_unique(&mut all, id);
        }
        if let Some(arr) = j.get("provides").and_then(|v| v.as_array()) {
            for p in arr {
                let s = match p {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    _ => None,
                };
                if let Some(s) = s {
                    push_unique(&mut all, &s);
                }
            }
        }
        let id = all.first().cloned();
        let name = j
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| id.clone());
        return Some(JarMeta {
            id,
            all_ids: all,
            name,
            deps,
        });
    }

    for entry in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
        if let Some(txt) = read_entry(zip, entry) {
            let dep_start = txt.find("[[dependencies").unwrap_or(txt.len());
            let head = &txt[..dep_start];
            let mut own: Vec<String> = Vec::new();
            for v in toml_values(head, "modId") {
                push_unique(&mut own, &v);
            }
            let disp = toml_values(head, "displayName").into_iter().next();
            let mut deps = Vec::new();
            let mut idx = txt[dep_start..].find("[[dependencies");
            while let Some(i) = idx {
                let block_start = dep_start + i;
                let rest = &txt[block_start..];
                let next = rest[1..].find("[[dependencies").map(|p| block_start + 1 + p);
                let end = next.unwrap_or(txt.len());
                let block = &txt[block_start..end];
                if let Some(mid) = toml_values(block, "modId").into_iter().next() {
                    let required = block.contains("mandatory = true")
                        || block.contains("mandatory=true")
                        || block.contains("type = \"required\"")
                        || block.contains("type=\"required\"")
                        || block.contains("type = \"mandatory\"")
                        || block.contains("type=\"mandatory\"");
                    if required {
                        push_unique(&mut deps, &mid);
                    }
                }
                idx = next.map(|n| n - dep_start);
            }
            return Some(JarMeta {
                id: own.first().cloned(),
                all_ids: own,
                name: disp,
                deps,
            });
        }
    }
    None
}

fn scan_nested<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    parent: &str,
    loader: &str,
    depth: usize,
    metas: &mut Vec<(String, JarMeta)>,
    present: &mut BTreeMap<String, String>,
) -> usize {
    if depth > 2 {
        return 0;
    }
    let mut nested: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..zip.len() {
        let Ok(mut e) = zip.by_index(i) else { continue };
        let name = e.name().to_string();
        let low = name.to_lowercase();
        if !(low.starts_with("meta-inf/jarjar/") || low.starts_with("meta-inf/jars/"))
            || !low.ends_with(".jar")
        {
            continue;
        }
        if e.size() > 64 * 1024 * 1024 {
            continue;
        }
        let mut buf = Vec::new();
        if Read::read_to_end(&mut e, &mut buf).is_ok() {
            nested.push((name, buf));
        }
    }
    let mut count = 0;
    for (name, buf) in nested {
        let Ok(mut nz) = zip::ZipArchive::new(Cursor::new(buf)) else { continue };
        let short = name.rsplit('/').next().unwrap_or(&name).to_string();
        let label = format!("{parent} → {short}");
        if let Some(m) = meta_from_zip(&mut nz, loader) {
            if m.id.is_some() {
                count += 1;
                for id in &m.all_ids {
                    present.insert(id.clone(), m.name.clone().unwrap_or_else(|| id.clone()));
                }
                metas.push((label.clone(), m));
            }
        }
        count += scan_nested(&mut nz, &label, loader, depth + 1, metas, present);
    }
    count
}

#[derive(Default)]
struct LocalScan {
    metas: Vec<(String, JarMeta)>,
    no_meta: Vec<(String, String)>,
    issues: Vec<Value>,
    embedded: usize,
    present: BTreeMap<String, String>,
    loaded: usize,
}

fn scan_local(mods_dir: &Path, files: &[Value], loader: &str) -> LocalScan {
    let mut out = LocalScan::default();
    let ldn = loader.to_lowercase();
    let want_fabric = ldn == "fabric" || ldn == "quilt";

    for f in files {
        let file = f.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let rel = f.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        if file.is_empty() || size < 1024 {
            continue;
        }
        let path = if rel.is_empty() {
            mods_dir.join(file)
        } else {
            Path::new(rel).to_path_buf()
        };
        let Ok(fh) = std::fs::File::open(&path) else { continue };
        let Ok(mut zip) = zip::ZipArchive::new(fh) else { continue };
        let names: HashSet<String> = zip.file_names().map(|s| s.to_string()).collect();

        match meta_from_zip(&mut zip, loader) {
            Some(meta) => {
                out.loaded += 1;
                for id in &meta.all_ids {
                    out.present
                        .insert(id.clone(), meta.name.clone().unwrap_or_else(|| id.clone()));
                }
                out.metas.push((file.to_string(), meta));
            }
            None => {
                let has_f = names.contains("fabric.mod.json");
                let has_t = names.contains("META-INF/neoforge.mods.toml")
                    || names.contains("META-INF/mods.toml");
                let wrong = (!want_fabric && has_f && !has_t) || (want_fabric && has_t && !has_f);
                if wrong {
                    out.issues.push(json!({
                        "type": "wrong-loader",
                        "file": file,
                        "title": format!("«{}» — мод не для этого лоадера (инстанс: {}), он не загрузится", file, if ldn.is_empty() { "?" } else { ldn.as_str() })
                    }));
                }
                out.no_meta.push((
                    file.to_string(),
                    if wrong { "loader".to_string() } else { "bundle".to_string() },
                ));
            }
        }

        out.embedded +=
            scan_nested(&mut zip, file, loader, 1, &mut out.metas, &mut out.present);
    }

    let mut seen = HashSet::new();
    let metas_snapshot: Vec<(String, JarMeta)> = out.metas.clone();
    for (file, meta) in &metas_snapshot {
        for d in &meta.deps {
            if is_loader_id(d) {
                continue;
            }
            if meta.id.as_deref() == Some(d.as_str()) {
                continue;
            }
            if meta.all_ids.iter().any(|x| x == d) {
                continue;
            }
            if out.present.contains_key(d) {
                continue;
            }
            let key = format!("{}>{}", meta.id.clone().unwrap_or_default(), d);
            if !seen.insert(key) {
                continue;
            }
            out.issues.push(json!({
                "type": "missing-mod",
                "dep": d,
                "parent": meta.id,
                "parentTitle": meta.name,
                "parentFile": file,
                "title": format!("«{}» требует мод «{}», а его нет — это может ломать игру",
                    meta.name.clone().or(meta.id.clone()).unwrap_or_else(|| file.clone()), d)
            }));
        }
    }
    out
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn build_tree(scan: &LocalScan) -> Value {
    let mut local_present: HashMap<String, String> = HashMap::new();
    let mut file_of_id: HashMap<String, String> = HashMap::new();
    let mut root_ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut local_deps: HashMap<String, Vec<String>> = HashMap::new();

    for (file, m) in &scan.metas {
        if file.contains('→') {
            continue;
        }
        for id in &m.all_ids {
            local_present.insert(id.clone(), m.name.clone().unwrap_or_else(|| id.clone()));
            file_of_id.insert(id.clone(), file.clone());
        }
        let mut ids = m.all_ids.clone();
        if let Some(id) = &m.id {
            ids.push(id.clone());
        }
        ids.sort();
        ids.dedup();
        root_ids.insert(file.clone(), ids);
        local_deps.insert(file.clone(), m.deps.clone());
    }

    let mut norm_key: HashMap<String, String> = HashMap::new();
    for id in local_present.keys() {
        norm_key.entry(norm(id)).or_insert(id.clone());
    }
    let resolve = |slug: &str| -> Option<String> {
        if slug.is_empty() || is_loader_id(slug) {
            return None;
        }
        if local_present.contains_key(slug) {
            return Some(slug.to_string());
        }
        norm_key.get(&norm(slug)).cloned()
    };

    let mut dependents: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (file, deps) in &local_deps {
        let own: HashSet<&String> = root_ids
            .get(file)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        for d in deps {
            if is_loader_id(d) || own.contains(d) {
                continue;
            }
            if let Some(k) = resolve(d) {
                let arr = dependents.entry(k).or_default();
                if !arr.iter().any(|(f, _)| f == file) {
                    arr.push((file.clone(), file.clone()));
                }
            }
        }
    }

    let mut in_path: HashSet<String> = HashSet::new();
    let mut files_in_tree: HashSet<String> = HashSet::new();

    fn make_node(
        file: &str,
        depth: usize,
        dependents: &HashMap<String, Vec<(String, String)>>,
        root_ids: &HashMap<String, Vec<String>>,
        local_present: &HashMap<String, String>,
        in_path: &mut HashSet<String>,
        files_in_tree: &mut HashSet<String>,
    ) -> Value {
        files_in_tree.insert(file.to_string());
        in_path.insert(file.to_string());
        let mut children: Vec<Value> = Vec::new();
        if depth < 4 {
            if let Some(ids) = root_ids.get(file) {
                for id in ids {
                    if let Some(deps) = dependents.get(id) {
                        for (dfile, _) in deps {
                            if in_path.contains(dfile) {
                                continue;
                            }
                            if children.iter().any(|c| {
                                c.get("file").and_then(|v| v.as_str()) == Some(dfile.as_str())
                            }) {
                                continue;
                            }
                            children.push(make_node(
                                dfile,
                                depth + 1,
                                dependents,
                                root_ids,
                                local_present,
                                in_path,
                                files_in_tree,
                            ));
                        }
                    }
                }
            }
        }
        in_path.remove(file);
        let title = root_ids
            .get(file)
            .and_then(|ids| ids.iter().find_map(|id| local_present.get(id)))
            .cloned()
            .unwrap_or_else(|| file.to_string());
        json!({ "slug": file, "file": file, "title": title, "children": children })
    }

    let mut child_files: HashSet<String> = HashSet::new();
    for arr in dependents.values() {
        for (f, _) in arr {
            child_files.insert(f.clone());
        }
    }

    let mut roots: Vec<Value> = Vec::new();
    for key in dependents.keys() {
        if let Some(file) = file_of_id.get(key) {
            if child_files.contains(file) {
                continue;
            }
            roots.push(make_node(
                file,
                0,
                &dependents,
                &root_ids,
                &local_present,
                &mut in_path,
                &mut files_in_tree,
            ));
        }
    }
    roots.sort_by(|a, b| {
        let ca = a
            .get("children")
            .and_then(|v| v.as_array())
            .map(|v| v.len())
            .unwrap_or(0);
        let cb = b
            .get("children")
            .and_then(|v| v.as_array())
            .map(|v| v.len())
            .unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            a.get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .cmp(b.get("title").and_then(|v| v.as_str()).unwrap_or(""))
        })
    });

    let mut idle: Vec<Value> = Vec::new();
    for (file, m) in &scan.metas {
        if file.contains('→') || files_in_tree.contains(file) {
            continue;
        }
        idle.push(json!({
            "title": m.name.clone().or(m.id.clone()).unwrap_or_else(|| file.clone()),
            "file": file
        }));
    }
    for (file, why) in &scan.no_meta {
        idle.push(json!({
            "title": file,
            "file": file,
            "note": if why == "loader" { "собран под другой загрузчик" } else { "метаданные мода в jar не найдены" }
        }));
    }
    idle.sort_by(|a, b| {
        a.get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("title").and_then(|v| v.as_str()).unwrap_or(""))
    });

    let top_metas = scan.metas.iter().filter(|(f, _)| !f.contains('→')).count();
    json!({
        "roots": roots,
        "noDepsCount": idle.len(),
        "idle": idle,
        "totalCount": top_metas + scan.no_meta.len(),
        "shownCount": files_in_tree.len(),
    })
}

/// «Дерево зависимостей»: ok + дерево + проблемы.
pub fn analyze(instance_id: &str, mc_version: &str, loader: &str) -> Value {
    let inst = store::get(instance_id);
    let loader = if loader.is_empty() {
        inst.as_ref().map(|i| i.loader.clone()).unwrap_or_default()
    } else {
        loader.to_string()
    };
    let mc = if mc_version.is_empty() {
        inst.as_ref().map(|i| i.mc_version.clone()).unwrap_or_default()
    } else {
        mc_version.to_string()
    };

    let files = store::mod_files(instance_id);
    let scan = scan_local(&paths::mods_dir(instance_id), &files, &loader);
    let mut out = build_tree(&scan);

    let problems: Vec<Value> = scan
        .issues
        .iter()
        .filter(|it| it.get("type").and_then(|v| v.as_str()) == Some("missing-mod"))
        .map(|it| {
            json!({
                "kind": "missing-required",
                "dep": it.get("dep").cloned().unwrap_or(Value::Null),
                "parent": it.get("parent").cloned().unwrap_or(Value::Null),
                "title": it.get("dep").cloned().unwrap_or(Value::Null)
            })
        })
        .collect();

    if let Some(o) = out.as_object_mut() {
        o.insert("ok".into(), json!(true));
        o.insert("mcVersion".into(), json!(mc));
        o.insert("loader".into(), json!(loader));
        o.insert("installed".into(), json!(scan.loaded));
        o.insert(
            "local".into(),
            json!({ "scanned": scan.loaded, "embedded": scan.embedded, "missing": problems.len() }),
        );
        o.insert("problems".into(), json!(problems));
    }
    out
}

/// «Проверить и исправить»: битые jar, дубликаты, недостающие зависимости.
pub fn scan(instance_id: &str) -> Value {
    let inst = store::get(instance_id);
    let loader = inst.as_ref().map(|i| i.loader.clone()).unwrap_or_default();
    let files = store::mod_files(instance_id);
    let mut issues: Vec<Value> = Vec::new();

    for f in &files {
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        if size < 1024 {
            let file = f.get("file").and_then(|v| v.as_str()).unwrap_or("");
            issues.push(json!({
                "type": "broken",
                "file": file,
                "slug": f.get("slug").cloned().unwrap_or(Value::Null),
                "size": size,
                "fixFiles": [file],
                "title": format!("Битый файл: {} ({} Б)", file, size)
            }));
        }
    }

    let mut by_slug: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for f in &files {
        let slug = f.get("slug").and_then(|v| v.as_str()).unwrap_or("").to_string();
        by_slug.entry(slug).or_default().push(f);
    }
    for (slug, group) in by_slug {
        if group.len() < 2 {
            continue;
        }
        let mut sorted = group.clone();
        sorted.sort_by_key(|f| std::cmp::Reverse(f.get("size").and_then(|v| v.as_u64()).unwrap_or(0)));
        let keep = sorted[0]
            .get("file")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let fix: Vec<String> = sorted[1..]
            .iter()
            .filter_map(|f| f.get("file").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let names: Vec<String> = sorted
            .iter()
            .filter_map(|f| f.get("file").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        issues.push(json!({
            "type": "duplicate",
            "slug": slug,
            "keep": keep,
            "fixFiles": fix,
            "title": format!("Дубликат мода «{}»: {}", slug, names.join(", "))
        }));
    }

    let local = scan_local(&paths::mods_dir(instance_id), &files, &loader);
    for it in &local.issues {
        match it.get("type").and_then(|v| v.as_str()) {
            Some("wrong-loader") => issues.push(it.clone()),
            Some("missing-mod") => {
                if issues.iter().any(|x| x.get("dep") == it.get("dep")) {
                    continue;
                }
                issues.push(it.clone());
            }
            _ => {}
        }
    }

    json!({ "ok": true, "issues": issues, "modCount": files.len() })
}
