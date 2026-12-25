//! Система плагинов: библиотека zip-архивов, накладывающих файлы на
//! распакованные разделы проекта вместе с их `fs_config` и
//! `file_contexts`.
//!
//! Плагин — это обычный zip с папками разделов в корне (`odm/...`,
//! `vendor/...`) и необязательными sidecar-файлами
//! `<раздел>_fs_config` / `<раздел>_file_contexts` (в корне или в
//! `config/`). Пути внутри sidecar могут быть как от корня образа
//! (`odm/bin/...`), так и относительно раздела (`bin/...`): префикс
//! раздела снимается при слиянии. Дополнительно можно положить
//! `plugin.json` с полями `id`, `name`, `description`, `version`,
//! `author` и `delete`: массив путей вида `<раздел>/<путь>`, которые
//! переносятся в резервную копию при применении и возвращаются при
//! снятии плагина, а их записи вычищаются из sidecar.
//!
//! Библиотека лежит в `<кухня>/plugins` (`*.zip` + `plugins.json`),
//! встроенные плагины поставляются самостоятельными zip-архивами в
//! ресурсах приложения и подсеваются при первом запуске. Каждый
//! встроенный архив описывает себя через `plugin.json`, поэтому для
//! добавления плагина не нужно менять код или общий реестр. Применение
//! к проекту хранит резервные копии перезаписанных и удалённых путей, а
//! также исходных sidecar в `<проект>/config/.plugins/`, поэтому плагин
//! можно снять и вернуть проект к состоянию до установки.

use crate::error::{MagicError, Result};
use crate::fs::fscontext::{self, FsEntry};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const LIBRARY_DIR: &str = "plugins";
const REGISTRY_FILE: &str = "plugins.json";
const CONFIG_DIR: &str = "config";
const STATE_DIR: &str = ".plugins";
const STATE_FILE: &str = "state.json";
const BASE_DIR: &str = "base";
const BACKUPS_DIR: &str = "backups";

static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Папка ресурсов приложения: оттуда подсеваются встроенные примеры.
pub fn set_resource_dir(dir: PathBuf) {
    let _ = RESOURCE_DIR.set(dir);
}

// ─── Публичные типы для интерфейса ───────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub author: String,
    pub file: String,
    pub path: String,
    pub size: u64,
    pub bundled: bool,
    pub sections: Vec<String>,
    pub file_count: usize,
    pub delete_count: usize,
    pub total_bytes: u64,
    pub fs_config_entries: usize,
    pub file_context_entries: usize,
    pub applied: bool,
    pub applied_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginApplyResult {
    pub plugin_id: String,
    pub name: String,
    pub sections: Vec<String>,
    pub files_added: usize,
    pub files_replaced: usize,
    pub paths_deleted: usize,
    pub paths_missing: usize,
    pub fs_config_entries: usize,
    pub file_context_entries: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUnapplyResult {
    pub plugin_id: String,
    pub name: String,
    pub files_removed: usize,
    pub files_restored: usize,
    pub paths_restored: usize,
}

// ─── Библиотека плагинов ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluginMeta {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    file: String,
    #[serde(default)]
    bundled: bool,
    #[serde(default)]
    added_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PluginRegistry {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    plugins: Vec<PluginMeta>,
    #[serde(default)]
    dismissed: Vec<String>,
}

// ─── Разобранный архив плагина ───────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize)]
struct ZipManifest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    #[serde(default, alias = "deletes")]
    delete: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluginFsEntry {
    uid: u32,
    gid: u32,
    mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capabilities: Option<u64>,
}

#[derive(Debug)]
struct PluginFile {
    section: String,
    rel_path: String,
    data: Vec<u8>,
    unix_mode: Option<u32>,
}

#[derive(Debug, Clone)]
struct PluginDelete {
    section: String,
    rel_path: String,
}

#[derive(Debug, Default)]
struct ParsedPlugin {
    sections: BTreeSet<String>,
    files: Vec<PluginFile>,
    deletes: Vec<PluginDelete>,
    fs_config: BTreeMap<String, BTreeMap<String, PluginFsEntry>>,
    file_contexts: BTreeMap<String, BTreeMap<String, String>>,
    file_count: usize,
    total_bytes: u64,
    fs_config_entries: usize,
    file_context_entries: usize,
    manifest: Option<ZipManifest>,
}

// ─── Состояние установленных плагинов проекта ────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SidecarBackup {
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct InstallMetadata {
    #[serde(default)]
    fs_config: BTreeMap<String, BTreeMap<String, PluginFsEntry>>,
    #[serde(default)]
    file_contexts: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledFile {
    section: String,
    path: String,
    /// `added` — файла не было до плагина, `replaced` — лежит в backup.
    action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledDelete {
    section: String,
    path: String,
    /// Куда перенесён удалённый путь в `.plugins/backups`; `None` — пути
    /// не было в проекте на момент применения.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledPlugin {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    applied_at: String,
    #[serde(default)]
    sections: Vec<String>,
    #[serde(default)]
    files: Vec<InstalledFile>,
    #[serde(default)]
    deletes: Vec<InstalledDelete>,
    #[serde(default)]
    metadata: InstallMetadata,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProjectPluginState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    base_sidecars: BTreeMap<String, SidecarBackup>,
    #[serde(default)]
    installs: Vec<InstalledPlugin>,
}

// ─── Публичные операции ──────────────────────────────────────────────

pub(crate) fn list_plugins_in(
    kitchen: &Path,
    project_dir: Option<&Path>,
) -> Result<Vec<PluginInfo>> {
    let (dir, registry) = ensure_library(kitchen)?;
    let state = match project_dir {
        Some(project) => load_project_state(project)?,
        None => ProjectPluginState::default(),
    };

    let mut plugins = Vec::new();
    for meta in &registry.plugins {
        let path = dir.join(&meta.file);
        if !path.is_file() {
            continue;
        }
        let parsed = match read_plugin_zip(&path, false) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!("plugins: skipping '{}': {}", path.display(), err);
                continue;
            }
        };
        let applied_at = state
            .installs
            .iter()
            .find(|install| install.id == meta.id)
            .map(|install| install.applied_at.clone());
        plugins.push(build_plugin_info(&dir, meta, &parsed, applied_at));
    }

    Ok(plugins)
}

pub(crate) fn import_plugin_in(kitchen: &Path, source: &Path) -> Result<PluginInfo> {
    crate::cancel::check()?;
    if !source.is_file() {
        return Err(MagicError::Io(format!(
            "Plugin archive not found: {}",
            source.display()
        )));
    }

    let parsed = read_plugin_zip(source, false)?;
    crate::cancel::check()?;
    let (dir, mut registry) = ensure_library(kitchen)?;

    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugin".to_string());
    let (base_id, name, description, version, author) = manifest_metadata(&parsed, &stem);

    let (id, file) = unique_library_name(&dir, &registry, &base_id)?;
    let dest = dir.join(&file);
    if let Err(err) = crate::cancel::copy_file(source, &dest) {
        let _ = fs::remove_file(&dest);
        return Err(err);
    }

    let meta = PluginMeta {
        id,
        name,
        description,
        version,
        author,
        file,
        bundled: false,
        added_at: chrono::Utc::now().to_rfc3339(),
    };
    let info = build_plugin_info(&dir, &meta, &parsed, None);
    registry.plugins.push(meta);
    save_registry(&dir, &registry)?;
    Ok(info)
}

pub(crate) fn delete_plugin_in(kitchen: &Path, plugin_id: &str) -> Result<()> {
    crate::cancel::check()?;
    let (dir, mut registry) = ensure_library(kitchen)?;
    let Some(pos) = registry
        .plugins
        .iter()
        .position(|meta| meta.id == plugin_id)
    else {
        return Err(MagicError::ParseError(format!(
            "Plugin '{}' not found",
            plugin_id
        )));
    };
    if let Some(project) = applied_project_name(kitchen, plugin_id) {
        return Err(MagicError::WriteError(format!(
            "Plugin '{}' is applied to project '{}'; remove it from the project first",
            registry.plugins[pos].name, project
        )));
    }
    let meta = registry.plugins.remove(pos);
    let path = dir.join(&meta.file);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if meta.bundled && !registry.dismissed.iter().any(|id| id == &meta.id) {
        registry.dismissed.push(meta.id.clone());
    }
    save_registry(&dir, &registry)
}

/// Имя первого проекта кухни, к которому уже применён плагин: такой
/// архив нельзя удалять из библиотеки, пока проект не вернут к базе.
fn applied_project_name(kitchen: &Path, plugin_id: &str) -> Option<String> {
    let mut candidates: BTreeMap<String, PathBuf> = BTreeMap::new();

    if let Ok(text) = fs::read_to_string(kitchen.join("projects.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(locations) = value.get("locations").and_then(|v| v.as_object()) {
                for (name, path) in locations {
                    if let Some(path) = path.as_str() {
                        candidates.insert(name.clone(), PathBuf::from(path));
                    }
                }
            }
        }
    }

    if let Ok(entries) = fs::read_dir(kitchen) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name
                .to_str()
                .and_then(|name| name.strip_prefix("Magic_"))
            else {
                continue;
            };
            candidates
                .entry(name.to_string())
                .or_insert_with(|| entry.path());
        }
    }

    for (name, path) in candidates {
        if !path.is_dir() {
            continue;
        }
        if let Ok(state) = load_project_state(&path) {
            if state.installs.iter().any(|install| install.id == plugin_id) {
                return Some(name);
            }
        }
    }
    None
}

pub(crate) fn apply_plugin_in(
    kitchen: &Path,
    project: &Path,
    project_name: &str,
    plugin_id: &str,
) -> Result<PluginApplyResult> {
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }

    let (dir, registry) = ensure_library(kitchen)?;
    let Some(meta) = registry
        .plugins
        .iter()
        .find(|meta| meta.id == plugin_id)
        .cloned()
    else {
        return Err(MagicError::ParseError(format!(
            "Plugin '{}' not found",
            plugin_id
        )));
    };
    let zip_path = dir.join(&meta.file);
    if !zip_path.is_file() {
        return Err(MagicError::Io(format!(
            "Plugin archive not found: {}",
            zip_path.display()
        )));
    }

    let parsed = read_plugin_zip(&zip_path, true)?;
    crate::cancel::check()?;
    let mut state = load_project_state(project)?;
    if state.installs.iter().any(|install| install.id == meta.id) {
        return Err(MagicError::WriteError(format!(
            "Plugin '{}' is already applied to this project",
            meta.name
        )));
    }

    let missing: Vec<String> = parsed
        .sections
        .iter()
        .filter(|section| !project.join(section).is_dir())
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(MagicError::WriteError(format!(
            "Project '{}' has no unpacked section{}: {}. Unpack the matching image first.",
            project_name,
            if missing.len() == 1 { "" } else { "s" },
            missing.join(", ")
        )));
    }

    let active_files: BTreeSet<(String, String)> = state
        .installs
        .iter()
        .flat_map(|install| {
            install
                .files
                .iter()
                .map(|file| (file.section.clone(), file.path.clone()))
        })
        .collect();
    let active_deletes: BTreeSet<(String, String)> = state
        .installs
        .iter()
        .flat_map(|install| {
            install
                .deletes
                .iter()
                .map(|delete| (delete.section.clone(), delete.path.clone()))
        })
        .collect();

    // Проверяем все цели до любых изменений: путь не должен проходить
    // через файл/симлинк, перезаписывать каталог или чужой плагин.
    for file in &parsed.files {
        crate::cancel::check()?;
        let key = (file.section.clone(), file.rel_path.clone());
        if active_files.contains(&key) {
            return Err(MagicError::WriteError(format!(
                "{} is already modified by another applied plugin",
                project_target_display(&file.section, &file.rel_path)
            )));
        }
        if active_deletes
            .iter()
            .any(|(section, path)| section == &file.section && paths_overlap(path, &file.rel_path))
        {
            return Err(MagicError::WriteError(format!(
                "{} is inside a path deleted by another applied plugin",
                project_target_display(&file.section, &file.rel_path)
            )));
        }
        validate_plugin_target(&project.join(&file.section), &file.rel_path)?;
    }
    for delete in &parsed.deletes {
        crate::cancel::check()?;
        let display = project_target_display(&delete.section, &delete.rel_path);
        if active_files.iter().any(|(section, path)| {
            section == &delete.section && paths_overlap(path, &delete.rel_path)
        }) {
            return Err(MagicError::WriteError(format!(
                "{} would delete a file modified by another applied plugin",
                display
            )));
        }
        if active_deletes.iter().any(|(section, path)| {
            section == &delete.section && paths_overlap(path, &delete.rel_path)
        }) {
            return Err(MagicError::WriteError(format!(
                "{} is already deleted by another applied plugin",
                display
            )));
        }
        validate_plugin_delete_target(&project.join(&delete.section), &delete.rel_path)?;
    }

    let config_dir = project.join(CONFIG_DIR);
    let state_dir = project_state_dir(project);
    let state_file = state_dir.join(STATE_FILE);
    let old_state_bytes = fs::read(&state_file).ok();
    let backup_name = backup_folder_name(&meta.id);
    let backup_dir = state_dir.join(BACKUPS_DIR).join(&backup_name);

    // Снимаем текущие sidecar в память: при сбое посередине применения
    // файлов/метаданных вернём их побайтово.
    let mut meta_sections = BTreeSet::new();
    meta_sections.extend(parsed.fs_config.keys().cloned());
    meta_sections.extend(parsed.file_contexts.keys().cloned());
    meta_sections.extend(parsed.deletes.iter().map(|delete| delete.section.clone()));

    let mut sidecar_snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for section in &meta_sections {
        for filename in [
            format!("{}_fs_config", section),
            format!("{}_file_contexts", section),
        ] {
            let path = config_dir.join(&filename);
            let bytes = fs::read(&path).ok();
            sidecar_snapshots.push((path, bytes));
        }
    }
    let mut new_base_files: Vec<PathBuf> = Vec::new();

    let mut installed_files: Vec<InstalledFile> = Vec::new();
    let mut installed_deletes: Vec<InstalledDelete> = Vec::new();
    let mut files_added = 0usize;
    let mut files_replaced = 0usize;
    let mut paths_deleted = 0usize;
    let mut paths_missing = 0usize;

    let apply_result = (|| -> Result<()> {
        // 1. Резервные копии исходных sidecar для затронутых разделов.
        for section in &meta_sections {
            crate::cancel::check()?;
            for filename in [
                format!("{}_fs_config", section),
                format!("{}_file_contexts", section),
            ] {
                if state.base_sidecars.contains_key(&filename) {
                    continue;
                }
                let src = config_dir.join(&filename);
                let existed = src.is_file();
                let backup_rel = if existed {
                    let rel = format!("{}/{}", BASE_DIR, filename);
                    let dst = state_dir.join(&rel);
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if let Err(err) = crate::cancel::copy_file(&src, &dst) {
                        let _ = fs::remove_file(&dst);
                        return Err(err);
                    }
                    new_base_files.push(dst);
                    Some(rel)
                } else {
                    None
                };
                state.base_sidecars.insert(
                    filename,
                    SidecarBackup {
                        existed,
                        backup: backup_rel,
                    },
                );
            }
        }

        // 2. Копируем/заменяем файлы разделов, сохраняя бэкапы заменённых.
        for file in &parsed.files {
            crate::cancel::check()?;
            let section_dir = project.join(&file.section);
            let target = section_dir.join(&file.rel_path);
            let existed = validate_plugin_target(&section_dir, &file.rel_path)?;

            let backup_rel = if existed {
                let rel = format!(
                    "{}/{}/{}/{}",
                    BACKUPS_DIR, backup_name, file.section, file.rel_path
                );
                let dst = state_dir.join(&rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                crate::cancel::copy_file(&target, &dst)?;
                Some(rel)
            } else {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                None
            };

            let action = if existed { "replaced" } else { "added" };
            installed_files.push(InstalledFile {
                section: file.section.clone(),
                path: file.rel_path.clone(),
                action: action.to_string(),
                backup: backup_rel,
                size: file.data.len() as u64,
            });

            fs::write(&target, &file.data)?;
            let mode = parsed
                .fs_config
                .get(&file.section)
                .and_then(|entries| entries.get(&file.rel_path))
                .map(|entry| entry.mode)
                .or(file.unix_mode)
                .unwrap_or(0o644);
            set_unix_mode(&target, mode);

            if existed {
                files_replaced += 1;
            } else {
                files_added += 1;
            }
        }

        // 3. Удаляем перечисленные в plugin.json пути: переносим их в
        //    резервную копию, чтобы «Remove from project» вернул всё как было.
        for delete in &parsed.deletes {
            crate::cancel::check()?;
            let section_dir = project.join(&delete.section);
            let target = section_dir.join(&delete.rel_path);
            let exists = validate_plugin_delete_target(&section_dir, &delete.rel_path)?;
            let backup_rel = if exists {
                let rel = format!(
                    "{}/{}/{}/{}",
                    BACKUPS_DIR, backup_name, delete.section, delete.rel_path
                );
                let dst = state_dir.join(&rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&target, &dst)?;
                paths_deleted += 1;
                Some(rel)
            } else {
                paths_missing += 1;
                None
            };
            installed_deletes.push(InstalledDelete {
                section: delete.section.clone(),
                path: delete.rel_path.clone(),
                backup: backup_rel,
            });
        }

        // 4. Добавляем запись об установке и пересобираем sidecar из
        //    базового слоя и всех активных плагинов по порядку.
        state.installs.push(InstalledPlugin {
            id: meta.id.clone(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            applied_at: chrono::Utc::now().to_rfc3339(),
            sections: parsed.sections.iter().cloned().collect(),
            files: installed_files.clone(),
            deletes: installed_deletes.clone(),
            metadata: InstallMetadata {
                fs_config: parsed.fs_config.clone(),
                file_contexts: parsed.file_contexts.clone(),
            },
        });
        state.version = 1;
        write_project_sidecars(project, &state)?;
        save_project_state(project, &state)?;
        tracing::info!(
            "plugin '{}' applied to '{}': {} added, {} replaced, {} deleted",
            meta.name,
            project_name,
            files_added,
            files_replaced,
            paths_deleted
        );
        Ok(())
    })();

    if let Err(err) = apply_result {
        // Откат: файлы, бэкапы, sidecar и состояние возвращаются как были.
        rollback_applied_files(project, &state_dir, &installed_files, &installed_deletes);
        let _ = fs::remove_dir_all(&backup_dir);
        for path in &new_base_files {
            let _ = fs::remove_file(path);
        }
        for (path, bytes) in &sidecar_snapshots {
            if let Some(bytes) = bytes {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(path, bytes);
            } else {
                let _ = fs::remove_file(path);
            }
        }
        match &old_state_bytes {
            Some(bytes) => {
                let _ = fs::write(&state_file, bytes);
            }
            None => {
                let _ = fs::remove_file(&state_file);
            }
        }
        return Err(err);
    }

    let fs_config_entries = parsed.fs_config.values().map(BTreeMap::len).sum();
    let file_context_entries = parsed.file_contexts.values().map(BTreeMap::len).sum();
    Ok(PluginApplyResult {
        plugin_id: meta.id,
        name: meta.name,
        sections: parsed.sections.into_iter().collect(),
        files_added,
        files_replaced,
        paths_deleted,
        paths_missing,
        fs_config_entries,
        file_context_entries,
    })
}

pub(crate) fn unapply_plugin_in(project: &Path, plugin_id: &str) -> Result<PluginUnapplyResult> {
    crate::cancel::check()?;
    let mut state = load_project_state(project)?;
    let Some(index) = state
        .installs
        .iter()
        .position(|install| install.id == plugin_id)
    else {
        return Err(MagicError::ParseError(format!(
            "Plugin '{}' is not applied to this project",
            plugin_id
        )));
    };

    let state_dir = project_state_dir(project);
    let install = state.installs.remove(index);
    let mut files_removed = 0usize;
    let mut files_restored = 0usize;
    let mut paths_restored = 0usize;

    for file in install.files.iter().rev() {
        crate::cancel::check()?;
        let target = project.join(&file.section).join(&file.path);
        if file.action == "replaced" {
            if let Some(backup_rel) = &file.backup {
                let backup = state_dir.join(backup_rel);
                if backup.is_file() {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let _ = fs::remove_file(&target);
                    if let Err(err) = crate::cancel::copy_file(&backup, &target) {
                        let _ = fs::remove_file(&target);
                        return Err(err);
                    }
                }
            }
            files_restored += 1;
        } else {
            match fs::remove_file(&target) {
                Ok(()) => files_removed += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            cleanup_empty_parents(project, &file.section, &file.path);
        }
    }

    // Возвращаем удалённые плагином файлы и каталоги из резервной копии.
    for delete in install.deletes.iter().rev() {
        crate::cancel::check()?;
        let Some(backup_rel) = &delete.backup else {
            continue;
        };
        let backup = state_dir.join(backup_rel);
        if fs::symlink_metadata(&backup).is_err() {
            continue;
        }
        let target = project.join(&delete.section).join(&delete.path);
        if fs::symlink_metadata(&target).is_ok() {
            return Err(MagicError::WriteError(format!(
                "Cannot restore {}: path already exists",
                project_target_display(&delete.section, &delete.path)
            )));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&backup, &target)?;
        paths_restored += 1;
    }

    crate::cancel::check()?;
    let backup_dir = state_dir
        .join(BACKUPS_DIR)
        .join(backup_folder_name(&install.id));
    let _ = fs::remove_dir_all(&backup_dir);

    if state.installs.is_empty() {
        restore_all_base_sidecars(&state, &state_dir)?;
        if state_dir.exists() {
            fs::remove_dir_all(&state_dir)?;
        }
    } else {
        cleanup_unused_sidecars(project, &mut state, &state_dir)?;
        write_project_sidecars(project, &state)?;
        save_project_state(project, &state)?;
    }

    Ok(PluginUnapplyResult {
        plugin_id: install.id,
        name: install.name,
        files_removed,
        files_restored,
        paths_restored,
    })
}

/// Убирает следы удалённого раздела из состояния плагинов: записи
/// установленных файлов, их бэкапы, метаданные и базовые sidecar этого
/// раздела. Sidecar удалённого раздела не восстанавливается — раздел
/// удаляется целиком, а установки без оставшихся файлов и метаданных
/// снимаются.
pub(crate) fn on_section_deleted(project: &Path, section: &str) -> Result<()> {
    let state_dir = project_state_dir(project);
    if !state_dir.is_dir() {
        return Ok(());
    }
    let mut state = load_project_state(project)?;
    if state.installs.is_empty() && state.base_sidecars.is_empty() {
        return Ok(());
    }

    let section_backup = |plugin_id: &str| {
        state_dir
            .join(BACKUPS_DIR)
            .join(backup_folder_name(plugin_id))
            .join(section)
    };

    for install in &mut state.installs {
        let mut kept = Vec::new();
        for file in install.files.drain(..) {
            if file.section == section {
                if let Some(rel) = &file.backup {
                    let _ = fs::remove_file(state_dir.join(rel));
                }
            } else {
                kept.push(file);
            }
        }
        install.files = kept;
        install.deletes.retain(|delete| delete.section != section);
        install.metadata.fs_config.remove(section);
        install.metadata.file_contexts.remove(section);
        install.sections.retain(|name| name != section);
        let _ = fs::remove_dir_all(section_backup(&install.id));
    }

    let mut kept_installs = Vec::new();
    for install in state.installs.drain(..) {
        if install.files.is_empty()
            && install.deletes.is_empty()
            && install.metadata.fs_config.is_empty()
            && install.metadata.file_contexts.is_empty()
        {
            let _ = fs::remove_dir_all(
                state_dir
                    .join(BACKUPS_DIR)
                    .join(backup_folder_name(&install.id)),
            );
        } else {
            kept_installs.push(install);
        }
    }
    state.installs = kept_installs;

    for filename in [
        format!("{}_fs_config", section),
        format!("{}_file_contexts", section),
    ] {
        if let Some(backup) = state.base_sidecars.remove(&filename) {
            if let Some(rel) = &backup.backup {
                let _ = fs::remove_file(state_dir.join(rel));
            }
        }
    }

    if state.installs.is_empty() {
        restore_all_base_sidecars(&state, &state_dir)?;
        if state_dir.exists() {
            fs::remove_dir_all(&state_dir)?;
        }
    } else {
        cleanup_unused_sidecars(project, &mut state, &state_dir)?;
        write_project_sidecars(project, &state)?;
        save_project_state(project, &state)?;
    }

    Ok(())
}

// ─── Библиотека: загрузка, подсев примеров, импорт ───────────────────

fn ensure_library(kitchen: &Path) -> Result<(PathBuf, PluginRegistry)> {
    let dir = kitchen.join(LIBRARY_DIR);
    fs::create_dir_all(&dir)?;
    let mut registry = load_registry(&dir)?;
    let mut dirty = false;

    // Встроенные плагины — самостоятельные zip-архивы в ресурсах
    // приложения (или в `src-tauri/resources/plugins` исходников при
    // dev-запуске). Каждый архив описывает себя через `plugin.json`,
    // поэтому новый плагин достаточно положить в папку ресурсов — без
    // правок кода и общего реестра.
    let mut seed_dirs: Vec<PathBuf> = Vec::new();
    if let Some(resource) = RESOURCE_DIR.get() {
        seed_dirs.push(resource.join(LIBRARY_DIR));
    }
    seed_dirs.push(
        kitchen
            .join("src-tauri")
            .join("resources")
            .join(LIBRARY_DIR),
    );
    let mut seen_seed_dirs: Vec<PathBuf> = Vec::new();
    for seed_dir in seed_dirs {
        if !seed_dir.is_dir() || same_dir(&seed_dir, &dir) {
            continue;
        }
        if seen_seed_dirs.iter().any(|seen| same_dir(seen, &seed_dir)) {
            continue;
        }
        seen_seed_dirs.push(seed_dir.clone());
        for file in list_zip_files(&seed_dir)? {
            crate::cancel::check()?;
            let src = seed_dir.join(&file);
            let parsed = match read_plugin_zip(&src, false) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!("plugins: skipping bundled '{}': {}", src.display(), err);
                    continue;
                }
            };
            let (id, name, description, version, author) =
                manifest_metadata(&parsed, zip_stem(&file));
            let existing_by_file = registry.plugins.iter().position(|meta| meta.file == file);
            let dismissed_id = existing_by_file
                .map(|index| registry.plugins[index].id.clone())
                .unwrap_or_else(|| id.clone());
            if registry
                .dismissed
                .iter()
                .any(|dismissed| dismissed == &dismissed_id)
            {
                continue;
            }
            if existing_by_file.is_none() && registry.plugins.iter().any(|meta| meta.id == id) {
                continue;
            }
            let dst = dir.join(&file);
            if !dst.exists() && !same_dir(&seed_dir, &dir) {
                if let Err(err) = crate::cancel::copy_file(&src, &dst) {
                    let _ = fs::remove_file(&dst);
                    return Err(err);
                }
                dirty = true;
            }
            if !dst.is_file() {
                continue;
            }
            if let Some(index) = existing_by_file {
                let meta = &mut registry.plugins[index];
                if !meta.bundled {
                    meta.bundled = true;
                    dirty = true;
                }
                if parsed.manifest.is_some()
                    && sync_manifest_metadata(meta, name, description, version, author)
                {
                    dirty = true;
                }
            } else {
                registry.plugins.push(PluginMeta {
                    id,
                    name,
                    description,
                    version,
                    author,
                    file,
                    bundled: true,
                    added_at: String::new(),
                });
                dirty = true;
            }
        }
    }

    // Zip-файлы, положенные в папку плагинов вручную, тоже попадают в
    // библиотеку — с именем из plugin.json или из имени файла.
    let mut known_files: BTreeSet<String> = registry
        .plugins
        .iter()
        .map(|meta| meta.file.clone())
        .collect();
    for file in list_zip_files(&dir)? {
        crate::cancel::check()?;
        if known_files.contains(&file) {
            continue;
        }
        let path = dir.join(&file);
        let parsed = match read_plugin_zip(&path, false) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!("plugins: skipping '{}': {}", path.display(), err);
                continue;
            }
        };
        let (base_id, name, description, version, author) =
            manifest_metadata(&parsed, zip_stem(&file));
        if registry
            .dismissed
            .iter()
            .any(|dismissed| dismissed == &base_id)
        {
            continue;
        }
        let id = unique_plugin_id(&registry, &base_id);
        registry.plugins.push(PluginMeta {
            id,
            name,
            description,
            version,
            author,
            file: file.clone(),
            bundled: false,
            added_at: chrono::Utc::now().to_rfc3339(),
        });
        known_files.insert(file);
        dirty = true;
    }

    if dirty {
        save_registry(&dir, &registry)?;
    }
    Ok((dir, registry))
}

fn list_zip_files(dir: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    if !dir.is_dir() {
        return Ok(files);
    }
    for entry in fs::read_dir(dir)? {
        crate::cancel::check()?;
        let entry = entry?;
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".zip") {
            continue;
        }
        files.push(name);
    }
    files.sort();
    Ok(files)
}

fn zip_stem(file: &str) -> &str {
    if file.len() >= 4 && file[file.len() - 4..].eq_ignore_ascii_case(".zip") {
        &file[..file.len() - 4]
    } else {
        file
    }
}

/// Метаданные архива: значения из `plugin.json`, а без него — имя файла
/// и автоматическое описание по составу архива.
fn manifest_metadata(
    parsed: &ParsedPlugin,
    fallback_stem: &str,
) -> (String, String, String, String, String) {
    let manifest = parsed.manifest.as_ref();
    let raw_id = manifest
        .map(|m| m.id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or(fallback_stem);
    let name = manifest
        .map(|m| m.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback_stem.to_string());
    let description = manifest
        .map(|m| m.description.trim())
        .filter(|desc| !desc.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| auto_description(parsed));
    let version = manifest
        .map(|m| m.version.trim().to_string())
        .unwrap_or_default();
    let author = manifest
        .map(|m| m.author.trim().to_string())
        .unwrap_or_default();
    (make_plugin_id(raw_id), name, description, version, author)
}

fn sync_manifest_metadata(
    meta: &mut PluginMeta,
    name: String,
    description: String,
    version: String,
    author: String,
) -> bool {
    let mut changed = false;
    if meta.name != name {
        meta.name = name;
        changed = true;
    }
    if meta.description != description {
        meta.description = description;
        changed = true;
    }
    if meta.version != version {
        meta.version = version;
        changed = true;
    }
    if meta.author != author {
        meta.author = author;
        changed = true;
    }
    changed
}

fn load_registry(dir: &Path) -> Result<PluginRegistry> {
    let path = dir.join(REGISTRY_FILE);
    if !path.is_file() {
        return Ok(PluginRegistry::default());
    }
    let data = fs::read_to_string(&path)?;
    if data.trim().is_empty() {
        return Ok(PluginRegistry::default());
    }
    serde_json::from_str(&data)
        .map_err(|e| MagicError::ParseError(format!("Corrupted plugins registry: {}", e)))
}

fn save_registry(dir: &Path, registry: &PluginRegistry) -> Result<()> {
    fs::create_dir_all(dir)?;
    let data = serde_json::to_string_pretty(registry)
        .map_err(|e| MagicError::WriteError(format!("Failed to serialize plugins: {}", e)))?;
    fs::write(dir.join(REGISTRY_FILE), data)?;
    Ok(())
}

fn unique_plugin_id(registry: &PluginRegistry, base: &str) -> String {
    if !registry.plugins.iter().any(|meta| meta.id == base) {
        return base.to_string();
    }
    let mut counter = 2usize;
    loop {
        let candidate = format!("{}-{}", base, counter);
        if !registry.plugins.iter().any(|meta| meta.id == candidate) {
            return candidate;
        }
        counter += 1;
    }
}

fn unique_library_name(
    dir: &Path,
    registry: &PluginRegistry,
    base_id: &str,
) -> Result<(String, String)> {
    let mut counter = 1usize;
    loop {
        let candidate = if counter == 1 {
            base_id.to_string()
        } else {
            format!("{}-{}", base_id, counter)
        };
        let file = format!("{}.zip", candidate);
        let in_registry = registry
            .plugins
            .iter()
            .any(|meta| meta.id == candidate || meta.file == file);
        if !in_registry && !dir.join(&file).exists() {
            return Ok((candidate, file));
        }
        counter += 1;
    }
}

fn build_plugin_info(
    dir: &Path,
    meta: &PluginMeta,
    parsed: &ParsedPlugin,
    applied_at: Option<String>,
) -> PluginInfo {
    let path = dir.join(&meta.file);
    PluginInfo {
        id: meta.id.clone(),
        name: meta.name.clone(),
        description: meta.description.clone(),
        version: meta.version.clone(),
        author: meta.author.clone(),
        file: meta.file.clone(),
        size: fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        path: path.to_string_lossy().into_owned(),
        bundled: meta.bundled,
        sections: parsed.sections.iter().cloned().collect(),
        file_count: parsed.file_count,
        delete_count: parsed.deletes.len(),
        total_bytes: parsed.total_bytes,
        fs_config_entries: parsed.fs_config.values().map(BTreeMap::len).sum(),
        file_context_entries: parsed.file_contexts.values().map(BTreeMap::len).sum(),
        applied: applied_at.is_some(),
        applied_at,
    }
}

fn auto_description(parsed: &ParsedPlugin) -> String {
    if parsed.sections.is_empty() {
        "Plugin archive".to_string()
    } else {
        format!(
            "Overlay for {}.",
            parsed
                .sections
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

// ─── Разбор zip-архива плагина ───────────────────────────────────────

fn read_plugin_zip(path: &Path, load_data: bool) -> Result<ParsedPlugin> {
    let file = File::open(path)
        .map_err(|e| MagicError::Io(format!("Cannot open plugin archive: {}", e)))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Invalid plugin archive: {}", e)))?;

    let mut parsed = ParsedPlugin::default();
    let mut seen_files: BTreeSet<(String, String)> = BTreeSet::new();

    for index in 0..archive.len() {
        crate::cancel::check()?;
        let mut entry = archive
            .by_index(index)
            .map_err(|e| MagicError::ParseError(format!("Invalid plugin archive: {}", e)))?;
        let raw_name = entry.name().to_string();
        let is_dir = entry.is_dir();

        if raw_name.is_empty()
            || raw_name == "."
            || raw_name == "./"
            || raw_name == "/"
            || raw_name.starts_with("__MACOSX/")
            || raw_name == "__MACOSX"
            || raw_name == ".DS_Store"
            || raw_name.ends_with("/.DS_Store")
        {
            continue;
        }

        if let Some(mode) = entry.unix_mode() {
            if mode & 0o170000 == 0o120000 {
                return Err(MagicError::ParseError(format!(
                    "Plugin contains an unsupported symlink: {}",
                    raw_name
                )));
            }
        }

        let parts = normalize_zip_path(&raw_name).map_err(|reason| {
            MagicError::ParseError(format!("Unsafe path '{}': {}", raw_name, reason))
        })?;
        if parts.is_empty() {
            continue;
        }

        if !is_dir && parts.len() == 1 && parts[0] == "plugin.json" {
            let text = read_entry_string(&mut entry, &raw_name)?;
            let manifest: ZipManifest = serde_json::from_str(&text).map_err(|e| {
                MagicError::ParseError(format!("Invalid plugin.json in archive: {}", e))
            })?;
            parsed.manifest = Some(manifest);
            continue;
        }

        if !is_dir {
            let sidecar_name = if parts.len() == 1 && is_sidecar_file(&parts[0]) {
                Some(parts[0].clone())
            } else if parts.len() == 2 && parts[0] == CONFIG_DIR && is_sidecar_file(&parts[1]) {
                Some(parts[1].clone())
            } else {
                None
            };

            if let Some(filename) = sidecar_name {
                let text = read_entry_string(&mut entry, &raw_name)?;
                if let Some(section) = filename.strip_suffix("_fs_config") {
                    validate_section_name(section)?;
                    let entries = fscontext::parse_fs_config(&text);
                    let mut normalized = BTreeMap::new();
                    for (entry_path, entry) in entries {
                        normalized.insert(
                            strip_section_prefix(&entry_path, section),
                            PluginFsEntry {
                                uid: entry.uid,
                                gid: entry.gid,
                                mode: entry.mode,
                                capabilities: entry.capabilities,
                            },
                        );
                    }
                    if !normalized.is_empty() {
                        parsed.sections.insert(section.to_string());
                        parsed.fs_config.insert(section.to_string(), normalized);
                    }
                } else if let Some(section) = filename.strip_suffix("_file_contexts") {
                    validate_section_name(section)?;
                    let entries = fscontext::parse_file_contexts(&text);
                    let mut normalized = BTreeMap::new();
                    for (entry_path, context) in entries {
                        normalized.insert(strip_section_prefix(&entry_path, section), context);
                    }
                    if !normalized.is_empty() {
                        parsed.sections.insert(section.to_string());
                        parsed.file_contexts.insert(section.to_string(), normalized);
                    }
                }
                continue;
            }
        }

        if parts.len() == 1 {
            if is_dir {
                continue;
            }
            return Err(MagicError::ParseError(format!(
                "Unexpected file at plugin root: {}",
                raw_name
            )));
        }

        let section = parts[0].clone();
        validate_section_name(&section)?;
        if is_dir {
            continue;
        }

        let rel_path = parts[1..].join("/");
        if !seen_files.insert((section.clone(), rel_path.clone())) {
            return Err(MagicError::ParseError(format!(
                "Duplicate file in plugin archive: {}",
                raw_name
            )));
        }

        parsed.sections.insert(section.clone());
        parsed.file_count += 1;
        parsed.total_bytes += entry.size();
        let unix_mode = entry.unix_mode().map(|mode| mode & 0o777);
        let data = if load_data {
            read_entry_bytes(&mut entry, &raw_name)?
        } else {
            Vec::new()
        };
        parsed.files.push(PluginFile {
            section,
            rel_path,
            data,
            unix_mode,
        });
    }

    let delete_specs = parsed
        .manifest
        .as_ref()
        .map(|manifest| manifest.delete.clone())
        .unwrap_or_default();
    let mut seen_deletes: BTreeSet<(String, String)> = BTreeSet::new();
    for raw in &delete_specs {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let parts = normalize_zip_path(raw).map_err(|reason| {
            MagicError::ParseError(format!("Unsafe delete path '{}': {}", raw, reason))
        })?;
        if parts.len() < 2 {
            return Err(MagicError::ParseError(format!(
                "Invalid delete path '{}': expected <section>/<path>",
                raw
            )));
        }
        let section = parts[0].clone();
        validate_section_name(&section)?;
        let rel_path = parts[1..].join("/");
        if !seen_deletes.insert((section.clone(), rel_path.clone())) {
            return Err(MagicError::ParseError(format!(
                "Duplicate delete path in plugin: {}",
                raw
            )));
        }
        parsed.deletes.push(PluginDelete { section, rel_path });
    }
    for (index, delete) in parsed.deletes.iter().enumerate() {
        for other in &parsed.deletes[index + 1..] {
            if delete.section == other.section && paths_overlap(&delete.rel_path, &other.rel_path) {
                return Err(MagicError::ParseError(format!(
                    "Overlapping delete paths in plugin: {} and {}",
                    project_target_display(&delete.section, &delete.rel_path),
                    project_target_display(&other.section, &other.rel_path)
                )));
            }
        }
        for file in &parsed.files {
            if delete.section == file.section && paths_overlap(&delete.rel_path, &file.rel_path) {
                return Err(MagicError::ParseError(format!(
                    "Plugin both writes and deletes {}",
                    project_target_display(&delete.section, &delete.rel_path)
                )));
            }
        }
        let overlaps_metadata = parsed
            .fs_config
            .get(&delete.section)
            .map(|entries| {
                entries
                    .keys()
                    .any(|path| !path.is_empty() && paths_overlap(path, &delete.rel_path))
            })
            .unwrap_or(false)
            || parsed
                .file_contexts
                .get(&delete.section)
                .map(|entries| {
                    entries
                        .keys()
                        .any(|path| !path.is_empty() && paths_overlap(path, &delete.rel_path))
                })
                .unwrap_or(false);
        if overlaps_metadata {
            return Err(MagicError::ParseError(format!(
                "Plugin both sets metadata and deletes {}",
                project_target_display(&delete.section, &delete.rel_path)
            )));
        }
        parsed.sections.insert(delete.section.clone());
    }

    parsed.fs_config_entries = parsed.fs_config.values().map(BTreeMap::len).sum();
    parsed.file_context_entries = parsed.file_contexts.values().map(BTreeMap::len).sum();

    if parsed.files.is_empty()
        && parsed.deletes.is_empty()
        && parsed.fs_config.is_empty()
        && parsed.file_contexts.is_empty()
    {
        return Err(MagicError::ParseError(
            "Plugin archive has no section files, delete paths or metadata".into(),
        ));
    }

    Ok(parsed)
}

fn read_entry_bytes<R: Read>(entry: &mut R, name: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    crate::cancel::copy_stream(entry, &mut bytes).map_err(|err| match err {
        MagicError::Cancelled(_) => err,
        other => MagicError::Io(format!("Cannot read '{}' from plugin: {}", name, other)),
    })?;
    Ok(bytes)
}

fn read_entry_string<R: Read>(entry: &mut R, name: &str) -> Result<String> {
    let bytes = read_entry_bytes(entry, name)?;
    String::from_utf8(bytes)
        .map_err(|e| MagicError::ParseError(format!("Cannot read '{}' from plugin: {}", name, e)))
}

/// Приводит путь записи zip к компонентам и заодно отсекает побег из
/// папки проекта (`..`, абсолютные пути, буквы дисков).
fn normalize_zip_path(raw: &str) -> std::result::Result<Vec<String>, &'static str> {
    let replaced = raw.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err("absolute path");
    }
    let mut parts = Vec::new();
    for part in replaced.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err("parent directory component");
        }
        if part.contains(':') || part.contains('\0') {
            return Err("invalid character");
        }
        parts.push(part.to_string());
    }
    Ok(parts)
}

fn path_is_within(path: &str, ancestor: &str) -> bool {
    path == ancestor
        || (path.len() > ancestor.len()
            && path.starts_with(ancestor)
            && path.as_bytes().get(ancestor.len()) == Some(&b'/'))
}

fn paths_overlap(a: &str, b: &str) -> bool {
    path_is_within(a, b) || path_is_within(b, a)
}

fn is_sidecar_file(name: &str) -> bool {
    name.strip_suffix("_fs_config")
        .map(|section| !section.is_empty())
        .unwrap_or(false)
        || name
            .strip_suffix("_file_contexts")
            .map(|section| !section.is_empty())
            .unwrap_or(false)
}

fn validate_section_name(section: &str) -> Result<()> {
    if section.is_empty()
        || section == "."
        || section == ".."
        || section.starts_with('.')
        || section == CONFIG_DIR
        || section.contains('/')
        || section.contains('\\')
    {
        return Err(MagicError::ParseError(format!(
            "Invalid section name in plugin: '{}'",
            section
        )));
    }
    Ok(())
}

/// Sidecar плагинов пишется от корня образа (`odm/bin/...`), а кухня
/// хранит пути в `config/<раздел>_fs_config` относительно раздела.
fn strip_section_prefix(path: &str, section: &str) -> String {
    let trimmed = path.trim_start_matches('/');
    if trimmed == section {
        return String::new();
    }
    let prefix = format!("{}/", section);
    if let Some(rest) = trimmed.strip_prefix(&prefix) {
        return rest.to_string();
    }
    trimmed.to_string()
}

fn make_plugin_id(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if !slug.is_empty() {
        return slug;
    }

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hasher.finalize();
    format!("plugin-{}", hex::encode(&digest[..4]))
}

// ─── Состояние плагинов проекта ──────────────────────────────────────

fn project_state_dir(project: &Path) -> PathBuf {
    project.join(CONFIG_DIR).join(STATE_DIR)
}

fn load_project_state(project: &Path) -> Result<ProjectPluginState> {
    let path = project_state_dir(project).join(STATE_FILE);
    if !path.is_file() {
        return Ok(ProjectPluginState::default());
    }
    let data = fs::read_to_string(&path)?;
    if data.trim().is_empty() {
        return Ok(ProjectPluginState::default());
    }
    serde_json::from_str(&data)
        .map_err(|e| MagicError::ParseError(format!("Corrupted project plugin state: {}", e)))
}

fn save_project_state(project: &Path, state: &ProjectPluginState) -> Result<()> {
    let dir = project_state_dir(project);
    fs::create_dir_all(&dir)?;
    let data = serde_json::to_string_pretty(state)
        .map_err(|e| MagicError::WriteError(format!("Failed to serialize plugin state: {}", e)))?;
    fs::write(dir.join(STATE_FILE), data)?;
    Ok(())
}

fn backup_folder_name(plugin_id: &str) -> String {
    if !plugin_id.is_empty()
        && plugin_id != "."
        && plugin_id != ".."
        && plugin_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        return plugin_id.to_string();
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(plugin_id.as_bytes());
    let digest = hasher.finalize();
    format!("plugin-{}", hex::encode(&digest[..6]))
}

fn project_target_display(section: &str, rel_path: &str) -> String {
    format!("{}/{}", section, rel_path)
}

fn validate_plugin_target(section_dir: &Path, rel_path: &str) -> Result<bool> {
    let components: Vec<&str> = rel_path.split('/').collect();
    if components.is_empty() || components.iter().any(|part| part.is_empty()) {
        return Err(MagicError::ParseError(format!(
            "Invalid file path in plugin: '{}'",
            rel_path
        )));
    }

    let mut cursor = section_dir.to_path_buf();
    for component in &components[..components.len() - 1] {
        cursor.push(component);
        if let Ok(meta) = fs::symlink_metadata(&cursor) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(MagicError::WriteError(format!(
                    "Cannot write through non-directory path: {}",
                    cursor.display()
                )));
            }
        }
    }
    cursor.push(components[components.len() - 1]);

    match fs::symlink_metadata(&cursor) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MagicError::WriteError(format!(
                    "Cannot overwrite symlink: {}",
                    cursor.display()
                )));
            }
            if meta.is_dir() {
                return Err(MagicError::WriteError(format!(
                    "Cannot overwrite directory with file: {}",
                    cursor.display()
                )));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(MagicError::Io(err.to_string())),
    }
}

fn validate_plugin_delete_target(section_dir: &Path, rel_path: &str) -> Result<bool> {
    let components: Vec<&str> = rel_path.split('/').collect();
    if components.is_empty() || components.iter().any(|part| part.is_empty()) {
        return Err(MagicError::ParseError(format!(
            "Invalid delete path in plugin: '{}'",
            rel_path
        )));
    }

    let mut cursor = section_dir.to_path_buf();
    for component in &components[..components.len() - 1] {
        cursor.push(component);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(MagicError::WriteError(format!(
                        "Cannot delete through non-directory path: {}",
                        cursor.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(MagicError::Io(err.to_string())),
        }
    }
    cursor.push(components[components.len() - 1]);

    match fs::symlink_metadata(&cursor) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(MagicError::Io(err.to_string())),
    }
}

fn set_unix_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if mode != 0 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

fn cleanup_empty_parents(project: &Path, section: &str, rel_path: &str) {
    let components: Vec<&str> = rel_path.split('/').collect();
    if components.len() <= 1 {
        return;
    }
    let section_root = project.join(section);
    for depth in (1..components.len()).rev() {
        let dir = section_root.join(components[..depth].join("/"));
        if fs::remove_dir(&dir).is_err() {
            break;
        }
    }
}

fn rollback_applied_files(
    project: &Path,
    state_dir: &Path,
    files: &[InstalledFile],
    deletes: &[InstalledDelete],
) {
    for delete in deletes.iter().rev() {
        let Some(backup_rel) = &delete.backup else {
            continue;
        };
        let backup = state_dir.join(backup_rel);
        if fs::symlink_metadata(&backup).is_err() {
            continue;
        }
        let target = project.join(&delete.section).join(&delete.path);
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(err) = fs::rename(&backup, &target) {
            tracing::error!(
                "plugins: failed to roll back deleted {}: {}",
                target.display(),
                err
            );
        }
    }
    for file in files.iter().rev() {
        let target = project.join(&file.section).join(&file.path);
        if file.action == "replaced" {
            if let Some(backup_rel) = &file.backup {
                let backup = state_dir.join(backup_rel);
                if backup.is_file() {
                    let _ = fs::copy(&backup, &target);
                }
            }
        } else {
            let _ = fs::remove_file(&target);
            cleanup_empty_parents(project, &file.section, &file.path);
        }
    }
}

// ─── Слияние sidecar и восстановление ────────────────────────────────

/// Пересобирает `config/<раздел>_fs_config` и `config/<раздел>_file_contexts`
/// для разделов, затронутых активными плагинами: базовый слой из бэкапа
/// + записи каждого плагина в порядке установки.
fn write_project_sidecars(project: &Path, state: &ProjectPluginState) -> Result<()> {
    let config_dir = project.join(CONFIG_DIR);
    let state_dir = project_state_dir(project);
    fs::create_dir_all(&config_dir)?;

    let mut sections: BTreeSet<String> = BTreeSet::new();
    for install in &state.installs {
        sections.extend(install.metadata.fs_config.keys().cloned());
        sections.extend(install.metadata.file_contexts.keys().cloned());
        sections.extend(install.deletes.iter().map(|delete| delete.section.clone()));
    }

    for section in sections {
        // fs_config
        let fs_name = format!("{}_fs_config", section);
        let fs_base = state.base_sidecars.get(&fs_name);
        let fs_base_existed = fs_base
            .map(|entry| entry.existed)
            .unwrap_or_else(|| config_dir.join(&fs_name).is_file());
        let mut fs_map: BTreeMap<String, PluginFsEntry> = BTreeMap::new();
        if let Some(base) = fs_base {
            if base.existed {
                if let Some(rel) = &base.backup {
                    let backup = state_dir.join(rel);
                    if backup.is_file() {
                        let text = fs::read_to_string(&backup)?;
                        for (path, entry) in fscontext::parse_fs_config(&text) {
                            fs_map.insert(
                                path,
                                PluginFsEntry {
                                    uid: entry.uid,
                                    gid: entry.gid,
                                    mode: entry.mode,
                                    capabilities: entry.capabilities,
                                },
                            );
                        }
                    }
                }
            }
        }
        for install in &state.installs {
            if let Some(entries) = install.metadata.fs_config.get(&section) {
                for (path, entry) in entries {
                    fs_map.insert(path.clone(), entry.clone());
                }
            }
            for delete in &install.deletes {
                if delete.section == section {
                    fs_map.retain(|path, _| !path_is_within(path, &delete.path));
                }
            }
        }
        let fs_path = config_dir.join(&fs_name);
        if fs_map.is_empty() && !fs_base_existed {
            if fs_path.exists() {
                fs::remove_file(&fs_path)?;
            }
        } else {
            let entries: Vec<FsEntry> = fs_map
                .iter()
                .map(|(path, entry)| FsEntry {
                    path: path.clone(),
                    uid: entry.uid,
                    gid: entry.gid,
                    mode: entry.mode,
                    capabilities: entry.capabilities,
                    selinux: None,
                })
                .collect();
            fscontext::write_fs_config(&entries, &fs_path)?;
        }

        // file_contexts
        let fc_name = format!("{}_file_contexts", section);
        let fc_base = state.base_sidecars.get(&fc_name);
        let fc_base_existed = fc_base
            .map(|entry| entry.existed)
            .unwrap_or_else(|| config_dir.join(&fc_name).is_file());
        let mut fc_map: BTreeMap<String, String> = BTreeMap::new();
        if let Some(base) = fc_base {
            if base.existed {
                if let Some(rel) = &base.backup {
                    let backup = state_dir.join(rel);
                    if backup.is_file() {
                        let text = fs::read_to_string(&backup)?;
                        for (path, context) in fscontext::parse_file_contexts(&text) {
                            fc_map.insert(path, context);
                        }
                    }
                }
            }
        }
        for install in &state.installs {
            if let Some(entries) = install.metadata.file_contexts.get(&section) {
                for (path, context) in entries {
                    fc_map.insert(path.clone(), context.clone());
                }
            }
            for delete in &install.deletes {
                if delete.section == section {
                    fc_map.retain(|path, _| !path_is_within(path, &delete.path));
                }
            }
        }
        let fc_path = config_dir.join(&fc_name);
        if fc_map.is_empty() && !fc_base_existed {
            if fc_path.exists() {
                fs::remove_file(&fc_path)?;
            }
        } else {
            let entries: Vec<FsEntry> = fc_map
                .iter()
                .map(|(path, context)| FsEntry {
                    path: path.clone(),
                    uid: 0,
                    gid: 0,
                    mode: 0,
                    capabilities: None,
                    selinux: Some(context.clone()),
                })
                .collect();
            fscontext::write_file_contexts(&entries, &fc_path)?;
        }
    }

    Ok(())
}

/// Возвращает sidecar разделам, которые больше не затронуты ни одним
/// активным плагином.
fn cleanup_unused_sidecars(
    project: &Path,
    state: &mut ProjectPluginState,
    state_dir: &Path,
) -> Result<()> {
    let config_dir = project.join(CONFIG_DIR);
    let mut needed_sections: BTreeSet<String> = BTreeSet::new();
    for install in &state.installs {
        needed_sections.extend(install.metadata.fs_config.keys().cloned());
        needed_sections.extend(install.metadata.file_contexts.keys().cloned());
        needed_sections.extend(install.deletes.iter().map(|delete| delete.section.clone()));
    }

    let keys: Vec<String> = state.base_sidecars.keys().cloned().collect();
    for filename in keys {
        let Some(section) = sidecar_section(&filename) else {
            continue;
        };
        if needed_sections.contains(section) {
            continue;
        }
        if let Some(backup) = state.base_sidecars.remove(&filename) {
            restore_sidecar(&config_dir, state_dir, &filename, &backup)?;
        }
    }
    Ok(())
}

fn restore_all_base_sidecars(state: &ProjectPluginState, state_dir: &Path) -> Result<()> {
    let config_dir = state_dir
        .parent()
        .map(|dir| dir.to_path_buf())
        .unwrap_or_else(|| state_dir.to_path_buf());
    for (filename, backup) in &state.base_sidecars {
        restore_sidecar(&config_dir, state_dir, filename, backup)?;
    }
    Ok(())
}

fn restore_sidecar(
    config_dir: &Path,
    state_dir: &Path,
    filename: &str,
    backup: &SidecarBackup,
) -> Result<()> {
    let target = config_dir.join(filename);
    if let Some(rel) = &backup.backup {
        let backup_path = state_dir.join(rel);
        if backup_path.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if let Err(err) = crate::cancel::copy_file(&backup_path, &target) {
                let _ = fs::remove_file(&target);
                return Err(err);
            }
        }
        let _ = fs::remove_file(&backup_path);
    } else if !backup.existed && target.exists() {
        fs::remove_file(&target)?;
    }
    Ok(())
}

fn sidecar_section(filename: &str) -> Option<&str> {
    filename
        .strip_suffix("_fs_config")
        .or_else(|| filename.strip_suffix("_file_contexts"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        for (name, data) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, options).unwrap();
            } else {
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
        }
        writer.finish().unwrap();
    }

    fn setup_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        fs::create_dir_all(project.join("odm/bin/hw")).unwrap();
        fs::create_dir_all(project.join("config")).unwrap();
        fs::write(project.join("odm/bin/hw/existing"), b"old").unwrap();
        fs::write(
            project.join("config/odm_fs_config"),
            "bin 0 0 0755\nbin/hw 0 0 0755\nbin/hw/existing 0 2000 0755\n",
        )
        .unwrap();
        fs::write(
            project.join("config/odm_file_contexts"),
            "/ u:object_r:vendor_file:s0\n/bin u:object_r:vendor_file:s0\n/bin/hw/existing u:object_r:vendor_file:s0\n",
        )
        .unwrap();
        dir
    }

    fn seed_bundled_resources(kitchen: &Path) {
        let seed = kitchen.join("src-tauri/resources/plugins");
        fs::create_dir_all(&seed).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/plugins");
        for entry in fs::read_dir(&source).unwrap() {
            let entry = entry.unwrap();
            if !entry.file_type().unwrap().is_file() {
                continue;
            }
            fs::copy(entry.path(), seed.join(entry.file_name())).unwrap();
        }
    }

    fn write_plugin(kitchen: &Path, id: &str, entries: &[(&str, &[u8])]) {
        let dir = kitchen.join(LIBRARY_DIR);
        fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join(format!("{}.zip", id));
        write_zip(&zip_path, entries);
        let mut registry = load_registry(&dir).unwrap();
        registry.plugins.push(PluginMeta {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            version: String::new(),
            author: String::new(),
            file: format!("{}.zip", id),
            bundled: false,
            added_at: String::new(),
        });
        save_registry(&dir, &registry).unwrap();
    }

    #[test]
    fn apply_and_unapply_roundtrip_restores_files_and_sidecars() {
        let project = setup_project();
        let kitchen = tempfile::tempdir().unwrap();
        write_plugin(
            kitchen.path(),
            "hal",
            &[
                ("odm/", b""),
                ("odm/bin/", b""),
                ("odm/bin/hw/existing", b"new"),
                ("odm/bin/hw/added", b"binary"),
                ("odm_fs_config", b"odm/bin/hw/existing 0 0 0750\nodm/bin/hw/added 0 2000 0755\n"),
                (
                    "odm_file_contexts",
                    b"/odm/bin/hw/existing u:object_r:hal_exec:s0\n/odm/bin/hw/added u:object_r:hal_exec:s0\n",
                ),
            ],
        );

        let list = list_plugins_in(kitchen.path(), Some(project.path())).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "hal");
        assert_eq!(list[0].sections, vec!["odm"]);
        assert_eq!(list[0].file_count, 2);
        assert!(!list[0].applied);

        let result = apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "hal").unwrap();
        assert_eq!(result.files_added, 1);
        assert_eq!(result.files_replaced, 1);
        assert_eq!(
            fs::read(project.path().join("odm/bin/hw/existing")).unwrap(),
            b"new"
        );
        assert_eq!(
            fs::read(project.path().join("odm/bin/hw/added")).unwrap(),
            b"binary"
        );

        let fs_config =
            fscontext::read_fs_config(&project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(fs_config["bin/hw/existing"].mode, 0o750);
        assert_eq!(fs_config["bin/hw/added"].gid, 2000);
        // Исходные записи, которых не было в плагине, сохранились.
        assert!(fs_config.contains_key("bin/hw"));

        let contexts =
            fscontext::read_file_contexts(&project.path().join("config/odm_file_contexts"))
                .unwrap();
        assert_eq!(contexts["bin/hw/added"], "u:object_r:hal_exec:s0");
        assert_eq!(contexts[""], "u:object_r:vendor_file:s0");

        let list = list_plugins_in(kitchen.path(), Some(project.path())).unwrap();
        assert!(list[0].applied);
        assert!(list[0].applied_at.is_some());

        let result = unapply_plugin_in(project.path(), "hal").unwrap();
        assert_eq!(result.files_removed, 1);
        assert_eq!(result.files_restored, 1);
        assert_eq!(
            fs::read(project.path().join("odm/bin/hw/existing")).unwrap(),
            b"old"
        );
        assert!(!project.path().join("odm/bin/hw/added").exists());
        assert!(!project.path().join("config/.plugins").exists());

        let restored_fs = fs::read_to_string(project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            restored_fs,
            "bin 0 0 0755\nbin/hw 0 0 0755\nbin/hw/existing 0 2000 0755\n"
        );
        let restored_fc =
            fs::read_to_string(project.path().join("config/odm_file_contexts")).unwrap();
        assert_eq!(
            restored_fc,
            "/ u:object_r:vendor_file:s0\n/bin u:object_r:vendor_file:s0\n/bin/hw/existing u:object_r:vendor_file:s0\n"
        );
    }

    #[test]
    fn stacked_plugins_keep_metadata_layers_when_removing_earlier_one() {
        let project = setup_project();
        let kitchen = tempfile::tempdir().unwrap();
        write_plugin(
            kitchen.path(),
            "first",
            &[
                ("odm/bin/one", b"1"),
                ("odm_fs_config", b"odm/bin/one 0 0 0644\n"),
                ("odm_file_contexts", b"/odm/bin/one u:object_r:one:s0\n"),
            ],
        );
        write_plugin(
            kitchen.path(),
            "second",
            &[
                ("odm/bin/two", b"2"),
                (
                    "odm_fs_config",
                    b"odm/bin/two 0 0 0644\nodm/bin/one 0 0 0755\n",
                ),
                (
                    "odm_file_contexts",
                    b"/odm/bin/two u:object_r:two:s0\n/odm/bin/one u:object_r:two:s0\n",
                ),
            ],
        );

        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "first").unwrap();
        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "second").unwrap();

        let contexts =
            fscontext::read_file_contexts(&project.path().join("config/odm_file_contexts"))
                .unwrap();
        assert_eq!(contexts["bin/one"], "u:object_r:two:s0");
        assert_eq!(contexts["bin/two"], "u:object_r:two:s0");

        // Снимаем нижний плагин: верхний слой и его переопределение живы.
        unapply_plugin_in(project.path(), "first").unwrap();
        assert!(!project.path().join("odm/bin/one").exists());
        assert!(project.path().join("odm/bin/two").exists());

        let fs_config =
            fscontext::read_fs_config(&project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(fs_config["bin/two"].mode, 0o644);
        let contexts =
            fscontext::read_file_contexts(&project.path().join("config/odm_file_contexts"))
                .unwrap();
        assert_eq!(contexts["bin/one"], "u:object_r:two:s0");
        assert_eq!(contexts["bin/hw/existing"], "u:object_r:vendor_file:s0");

        unapply_plugin_in(project.path(), "second").unwrap();
        let restored_fs = fs::read_to_string(project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            restored_fs,
            "bin 0 0 0755\nbin/hw 0 0 0755\nbin/hw/existing 0 2000 0755\n"
        );
        assert!(!project.path().join("config/.plugins").exists());
    }

    #[test]
    fn bundled_plugins_are_self_describing_and_apply_generically() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/plugins");
        let mut archives = Vec::new();
        for entry in fs::read_dir(&source).unwrap() {
            let entry = entry.unwrap();
            if !entry.file_type().unwrap().is_file() {
                continue;
            }
            let name = entry.file_name().into_string().unwrap();
            if !name.to_ascii_lowercase().ends_with(".zip") {
                continue;
            }
            archives.push(name);
        }
        archives.sort();
        assert!(!archives.is_empty(), "bundled plugin directory is empty");

        let kitchen = tempfile::tempdir().unwrap();
        seed_bundled_resources(kitchen.path());

        let listed = list_plugins_in(kitchen.path(), None).unwrap();
        assert_eq!(listed.len(), archives.len());
        for file in &archives {
            let src = source.join(file);
            let parsed = read_plugin_zip(&src, true).unwrap();
            let manifest = parsed
                .manifest
                .as_ref()
                .unwrap_or_else(|| panic!("{} has no plugin.json", file));
            assert!(!manifest.id.trim().is_empty(), "{} has no id", file);
            assert!(!manifest.name.trim().is_empty(), "{} has no name", file);
            let id = make_plugin_id(manifest.id.trim());

            let info = listed
                .iter()
                .find(|plugin| plugin.id == id)
                .unwrap_or_else(|| panic!("{} was not discovered", file));
            assert_eq!(info.name, manifest.name.trim());
            assert_eq!(info.description, manifest.description.trim());
            assert_eq!(info.version, manifest.version.trim());
            assert_eq!(info.author, manifest.author.trim());
            assert!(info.bundled);
            assert_eq!(info.file, *file);
            assert_eq!(
                info.sections,
                parsed.sections.iter().cloned().collect::<Vec<_>>()
            );
            assert_eq!(info.file_count, parsed.file_count);
            assert_eq!(info.delete_count, parsed.deletes.len());
            assert_eq!(info.fs_config_entries, parsed.fs_config_entries);
            assert_eq!(info.file_context_entries, parsed.file_context_entries);
            assert!(kitchen.path().join("plugins").join(file).is_file());

            // Apply to a fresh project that has every section the plugin touches.
            let project = tempfile::tempdir().unwrap();
            let root = project.path();
            fs::create_dir_all(root.join("config")).unwrap();
            let keep = "__magickitchen_plugin_test_keep__";
            for section in &parsed.sections {
                fs::create_dir_all(root.join(section)).unwrap();
                fs::write(root.join(section).join(keep), b"keep").unwrap();
                fs::write(
                    root.join("config").join(format!("{}_fs_config", section)),
                    format!("{} 0 0 0644\n", keep),
                )
                .unwrap();
                fs::write(
                    root.join("config")
                        .join(format!("{}_file_contexts", section)),
                    format!("/{} u:object_r:vendor_file:s0\n", keep),
                )
                .unwrap();
            }

            let result = apply_plugin_in(kitchen.path(), root, "Magic_test", &id).unwrap();
            assert_eq!(result.plugin_id, id);
            assert_eq!(
                result.sections,
                parsed.sections.iter().cloned().collect::<Vec<_>>()
            );
            assert_eq!(result.files_added, parsed.file_count);
            assert_eq!(result.files_replaced, 0);
            assert_eq!(result.paths_deleted, 0);
            assert_eq!(result.paths_missing, parsed.deletes.len());
            assert_eq!(result.fs_config_entries, parsed.fs_config_entries);
            assert_eq!(result.file_context_entries, parsed.file_context_entries);

            for file_entry in &parsed.files {
                let target = root.join(&file_entry.section).join(&file_entry.rel_path);
                assert_eq!(
                    fs::read(&target).unwrap(),
                    file_entry.data,
                    "{}",
                    target.display()
                );
                #[cfg(unix)]
                if let Some(entry) = parsed
                    .fs_config
                    .get(&file_entry.section)
                    .and_then(|entries| entries.get(&file_entry.rel_path))
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                        entry.mode & 0o777
                    );
                }
            }
            for (section, entries) in &parsed.fs_config {
                let actual = fscontext::read_fs_config(
                    &root.join("config").join(format!("{}_fs_config", section)),
                )
                .unwrap();
                for (path, expected) in entries {
                    let got = actual
                        .get(path)
                        .unwrap_or_else(|| panic!("missing fs_config {} {}", section, path));
                    assert_eq!(
                        (got.uid, got.gid, got.mode, got.capabilities),
                        (
                            expected.uid,
                            expected.gid,
                            expected.mode,
                            expected.capabilities
                        )
                    );
                }
                assert!(actual.contains_key(keep));
            }
            for (section, entries) in &parsed.file_contexts {
                let actual = fscontext::read_file_contexts(
                    &root
                        .join("config")
                        .join(format!("{}_file_contexts", section)),
                )
                .unwrap();
                for (path, expected) in entries {
                    assert_eq!(
                        actual.get(path),
                        Some(expected),
                        "file_context {} {}",
                        section,
                        path
                    );
                }
                assert!(actual.contains_key(keep));
            }

            let unapply = unapply_plugin_in(root, &id).unwrap();
            assert_eq!(unapply.files_removed, parsed.file_count);
            assert_eq!(unapply.files_restored, 0);
            assert_eq!(unapply.paths_restored, 0);
            for file_entry in &parsed.files {
                assert!(!root
                    .join(&file_entry.section)
                    .join(&file_entry.rel_path)
                    .exists());
            }
            for section in &parsed.sections {
                assert!(root.join(section).join(keep).is_file());
                assert_eq!(
                    fs::read_to_string(root.join("config").join(format!("{}_fs_config", section)))
                        .unwrap(),
                    format!("{} 0 0 0644\n", keep)
                );
                assert_eq!(
                    fs::read_to_string(
                        root.join("config")
                            .join(format!("{}_file_contexts", section))
                    )
                    .unwrap(),
                    format!("/{} u:object_r:vendor_file:s0\n", keep)
                );
            }
            assert!(!root.join("config/.plugins").exists());
        }
    }

    #[test]
    fn bundled_plugin_is_seeded_from_manifest_without_registry() {
        let kitchen = tempfile::tempdir().unwrap();
        let seed = kitchen.path().join("src-tauri/resources/plugins");
        fs::create_dir_all(&seed).unwrap();
        write_zip(
            &seed.join("drop-in.zip"),
            &[
                (
                    "plugin.json",
                    br#"{"id":"drop-in","name":"Drop In","description":"Self-describing","version":"2","author":"Tester"}"#,
                ),
                ("odm/bin/tool", b"payload"),
            ],
        );

        let listed = list_plugins_in(kitchen.path(), None).unwrap();
        assert_eq!(listed.len(), 1);
        let plugin = &listed[0];
        assert_eq!(plugin.id, "drop-in");
        assert_eq!(plugin.name, "Drop In");
        assert_eq!(plugin.description, "Self-describing");
        assert_eq!(plugin.version, "2");
        assert_eq!(plugin.author, "Tester");
        assert!(plugin.bundled);
        assert_eq!(plugin.file_count, 1);
        assert!(kitchen.path().join("plugins/drop-in.zip").is_file());
        assert!(kitchen.path().join("plugins/plugins.json").is_file());
    }

    #[test]
    fn rejects_missing_section_and_overlapping_plugin_file() {
        let project = setup_project();
        let kitchen = tempfile::tempdir().unwrap();
        write_plugin(
            kitchen.path(),
            "wrong-section",
            &[("vendor/lib/x.so", b"x")],
        );
        let err = apply_plugin_in(
            kitchen.path(),
            project.path(),
            "Magic_test",
            "wrong-section",
        )
        .unwrap_err();
        assert!(err.to_string().contains("no unpacked section"));

        write_plugin(kitchen.path(), "a", &[("odm/bin/shared", b"a")]);
        write_plugin(kitchen.path(), "b", &[("odm/bin/shared", b"b")]);
        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "a").unwrap();
        let err = apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "b").unwrap_err();
        assert!(err.to_string().contains("already modified"));
    }

    #[test]
    fn refuses_to_delete_plugin_applied_to_a_project() {
        let kitchen = tempfile::tempdir().unwrap();
        let project = kitchen.path().join("Magic_demo");
        fs::create_dir_all(project.join("odm/bin")).unwrap();
        write_plugin(kitchen.path(), "used", &[("odm/bin/tool", b"data")]);

        apply_plugin_in(kitchen.path(), &project, "demo", "used").unwrap();
        let err = delete_plugin_in(kitchen.path(), "used").unwrap_err();
        assert!(err.to_string().contains("demo"));

        unapply_plugin_in(&project, "used").unwrap();
        delete_plugin_in(kitchen.path(), "used").unwrap();
        assert!(list_plugins_in(kitchen.path(), None).unwrap().is_empty());
    }

    #[test]
    fn rejects_path_traversal_and_supports_import_delete() {
        let kitchen = tempfile::tempdir().unwrap();
        let bad = tempfile::Builder::new()
            .suffix(".zip")
            .tempfile_in(kitchen.path())
            .unwrap();
        write_zip(bad.path(), &[("../evil", b"x")]);
        assert!(import_plugin_in(kitchen.path(), bad.path()).is_err());

        let src = tempfile::Builder::new()
            .suffix(".zip")
            .tempfile_in(kitchen.path())
            .unwrap();
        write_zip(
            src.path(),
            &[
                ("plugin.json", br#"{"name":"My Zip","description":"desc"}"#),
                ("odm/bin/hw/service", b"data"),
                ("odm_fs_config", b"odm/bin/hw/service 0 2000 0755\n"),
            ],
        );
        let info = import_plugin_in(kitchen.path(), src.path()).unwrap();
        assert_eq!(info.name, "My Zip");
        assert_eq!(info.description, "desc");
        assert_eq!(info.file_count, 1);
        assert!(info.path.ends_with(".zip"));

        let listed = list_plugins_in(kitchen.path(), None).unwrap();
        assert_eq!(listed.len(), 1);
        delete_plugin_in(kitchen.path(), &info.id).unwrap();
        assert!(list_plugins_in(kitchen.path(), None).unwrap().is_empty());
    }

    #[test]
    fn section_deletion_cleans_only_that_sections_plugin_state() {
        let project = setup_project();
        fs::create_dir_all(project.path().join("vendor/bin")).unwrap();
        let kitchen = tempfile::tempdir().unwrap();
        write_plugin(
            kitchen.path(),
            "multi",
            &[
                ("odm/bin/hw/existing", b"new"),
                ("vendor/bin/added", b"vendor"),
                ("odm_fs_config", b"odm/bin/hw/existing 0 0 0750\n"),
                ("vendor_fs_config", b"vendor/bin/added 0 2000 0750\n"),
                (
                    "odm_file_contexts",
                    b"/odm/bin/hw/existing u:object_r:hal_exec:s0\n",
                ),
                (
                    "vendor_file_contexts",
                    b"/vendor/bin/added u:object_r:hal_exec:s0\n",
                ),
            ],
        );
        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "multi").unwrap();

        // Удаляем odm: его файлы и бэкапы уходят, vendor-слой остаётся.
        on_section_deleted(project.path(), "odm").unwrap();
        fs::remove_dir_all(project.path().join("odm")).unwrap();
        fs::remove_file(project.path().join("config/odm_fs_config")).unwrap();
        fs::remove_file(project.path().join("config/odm_file_contexts")).unwrap();

        let state = load_project_state(project.path()).unwrap();
        assert_eq!(state.installs.len(), 1);
        assert_eq!(state.installs[0].files.len(), 1);
        assert_eq!(state.installs[0].files[0].section, "vendor");
        assert!(!state.installs[0].metadata.fs_config.contains_key("odm"));
        assert!(state.installs[0].metadata.fs_config.contains_key("vendor"));
        assert!(project.path().join("vendor/bin/added").is_file());
        assert!(!project
            .path()
            .join("config/.plugins/backups/multi/odm")
            .exists());
        let vendor_fs =
            fscontext::read_fs_config(&project.path().join("config/vendor_fs_config")).unwrap();
        assert_eq!(vendor_fs["bin/added"].gid, 2000);

        // Удаляем последний раздел: состояние плагинов полностью исчезает.
        on_section_deleted(project.path(), "vendor").unwrap();
        fs::remove_dir_all(project.path().join("vendor")).unwrap();
        fs::remove_file(project.path().join("config/vendor_fs_config")).unwrap();
        fs::remove_file(project.path().join("config/vendor_file_contexts")).unwrap();
        assert!(!project.path().join("config/.plugins").exists());
        assert!(!project.path().join("config/vendor_fs_config").exists());
    }

    #[test]
    fn delete_paths_roundtrip_restores_trees_and_filters_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        fs::create_dir_all(project.join("product/custom/3rd-party/apk")).unwrap();
        fs::create_dir_all(project.join("product/custom/empty")).unwrap();
        fs::write(project.join("product/custom/3rd-party/apk/app.apk"), b"apk").unwrap();
        fs::write(project.join("product/keep.txt"), b"keep").unwrap();
        fs::create_dir_all(project.join("system/system/app/AppCenter/oat")).unwrap();
        fs::write(
            project.join("system/system/app/AppCenter/AppCenter.apk"),
            b"app",
        )
        .unwrap();
        fs::create_dir_all(project.join("system/system/app/Keep")).unwrap();
        fs::write(project.join("system/system/app/Keep/Keep.apk"), b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("3rd-party/apk/app.apk", project.join("product/custom/link"))
            .unwrap();
        fs::create_dir_all(project.join("config")).unwrap();

        let product_fs = " 0 0 0755\ncustom 0 0 0755\ncustom/3rd-party 0 0 0755\ncustom/3rd-party/apk 0 0 0755\ncustom/3rd-party/apk/app.apk 0 0 0644\nkeep.txt 0 0 0644\n";
        let product_fc = "/ u:object_r:system_file:s0\n/custom u:object_r:system_file:s0\n/custom/3rd-party u:object_r:system_file:s0\n/custom/3rd-party/apk/app\\.apk u:object_r:system_file:s0\n/keep.txt u:object_r:system_file:s0\n";
        let system_fs = "system/app/AppCenter 0 0 0755\nsystem/app/AppCenter/AppCenter.apk 0 0 0644\nsystem/app/Keep 0 0 0755\nsystem/app/Keep/Keep.apk 0 0 0644\n";
        let system_fc = "/system/app/AppCenter u:object_r:system_file:s0\n/system/app/AppCenter/AppCenter\\.apk u:object_r:system_file:s0\n/system/app/Keep u:object_r:system_file:s0\n/system/app/Keep/Keep\\.apk u:object_r:system_file:s0\n";
        fs::write(project.join("config/product_fs_config"), product_fs).unwrap();
        fs::write(project.join("config/product_file_contexts"), product_fc).unwrap();
        fs::write(project.join("config/system_fs_config"), system_fs).unwrap();
        fs::write(project.join("config/system_file_contexts"), system_fc).unwrap();

        let kitchen = tempfile::tempdir().unwrap();
        write_plugin(
            kitchen.path(),
            "flyme-debloat",
            &[(
                "plugin.json",
                br#"{"id":"flyme-debloat","name":"Flyme 12.7 Debloat","delete":["product/custom","system/system/app/AppCenter","system/system/app/Missing"]}"#,
            )],
        );

        let list = list_plugins_in(kitchen.path(), Some(project)).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].delete_count, 3);
        assert_eq!(list[0].file_count, 0);
        assert_eq!(list[0].sections, vec!["product", "system"]);

        let result =
            apply_plugin_in(kitchen.path(), project, "Magic_test", "flyme-debloat").unwrap();
        assert_eq!(result.files_added, 0);
        assert_eq!(result.files_replaced, 0);
        assert_eq!(result.paths_deleted, 2);
        assert_eq!(result.paths_missing, 1);
        assert!(!project.join("product/custom").exists());
        assert!(!project.join("system/system/app/AppCenter").exists());
        assert!(project.join("product/keep.txt").is_file());
        assert!(project.join("system/system/app/Keep/Keep.apk").is_file());
        assert!(project
            .join("config/.plugins/backups/flyme-debloat/product/custom/3rd-party/apk/app.apk")
            .is_file());

        let product_fs_map =
            fscontext::read_fs_config(&project.join("config/product_fs_config")).unwrap();
        assert!(product_fs_map.contains_key("keep.txt"));
        assert!(!product_fs_map.keys().any(|path| path.starts_with("custom")));
        let product_fc_map =
            fscontext::read_file_contexts(&project.join("config/product_file_contexts")).unwrap();
        assert!(product_fc_map.contains_key("keep.txt"));
        assert!(!product_fc_map.keys().any(|path| path.starts_with("custom")));
        let system_fs_map =
            fscontext::read_fs_config(&project.join("config/system_fs_config")).unwrap();
        assert!(system_fs_map.contains_key("system/app/Keep/Keep.apk"));
        assert!(!system_fs_map
            .keys()
            .any(|path| path.starts_with("system/app/AppCenter")));
        let system_fc_map =
            fscontext::read_file_contexts(&project.join("config/system_file_contexts")).unwrap();
        assert!(system_fc_map.contains_key("system/app/Keep/Keep.apk"));
        assert!(!system_fc_map
            .keys()
            .any(|path| path.starts_with("system/app/AppCenter")));

        let result = unapply_plugin_in(project, "flyme-debloat").unwrap();
        assert_eq!(result.files_removed, 0);
        assert_eq!(result.files_restored, 0);
        assert_eq!(result.paths_restored, 2);
        assert_eq!(
            fs::read(project.join("product/custom/3rd-party/apk/app.apk")).unwrap(),
            b"apk"
        );
        assert!(project.join("product/custom/empty").is_dir());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(project.join("product/custom/link"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read(project.join("system/system/app/AppCenter/AppCenter.apk")).unwrap(),
            b"app"
        );
        assert_eq!(
            fs::read_to_string(project.join("config/product_fs_config")).unwrap(),
            product_fs
        );
        assert_eq!(
            fs::read_to_string(project.join("config/product_file_contexts")).unwrap(),
            product_fc
        );
        assert_eq!(
            fs::read_to_string(project.join("config/system_fs_config")).unwrap(),
            system_fs
        );
        assert_eq!(
            fs::read_to_string(project.join("config/system_file_contexts")).unwrap(),
            system_fc
        );
        assert!(!project.join("config/.plugins").exists());
    }

    #[test]
    fn delete_plugin_rejects_invalid_and_conflicting_targets() {
        let kitchen = tempfile::tempdir().unwrap();
        for manifest in [
            r#"{"delete":["../evil"]}"#,
            r#"{"delete":["odm"]}"#,
            r#"{"delete":["odm/bin","odm/bin/child"]}"#,
            r#"{"delete":["odm/bin/tool"]}"#,
        ] {
            let entries: Vec<(&str, &[u8])> = if manifest.contains("odm/bin/tool") {
                vec![
                    ("plugin.json", manifest.as_bytes()),
                    ("odm/bin/tool", b"file"),
                ]
            } else {
                vec![("plugin.json", manifest.as_bytes())]
            };
            let src = tempfile::Builder::new()
                .suffix(".zip")
                .tempfile_in(kitchen.path())
                .unwrap();
            write_zip(src.path(), &entries);
            assert!(
                import_plugin_in(kitchen.path(), src.path()).is_err(),
                "manifest should be rejected: {}",
                manifest
            );
        }

        let project = setup_project();
        write_plugin(
            kitchen.path(),
            "overlay",
            &[
                ("plugin.json", br#"{"id":"overlay"}"#),
                ("odm/bin/tool", b"x"),
            ],
        );
        write_plugin(
            kitchen.path(),
            "debloat",
            &[("plugin.json", br#"{"id":"debloat","delete":["odm/bin"]}"#)],
        );

        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "overlay").unwrap();
        let err =
            apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "debloat").unwrap_err();
        assert!(err
            .to_string()
            .contains("modified by another applied plugin"));
        unapply_plugin_in(project.path(), "overlay").unwrap();

        apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "debloat").unwrap();
        let err =
            apply_plugin_in(kitchen.path(), project.path(), "Magic_test", "overlay").unwrap_err();
        assert!(err
            .to_string()
            .contains("deleted by another applied plugin"));
    }

    #[test]
    fn rollback_restores_moved_delete_targets() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        fs::create_dir_all(project.join("product/custom/3rd-party")).unwrap();
        fs::write(project.join("product/custom/3rd-party/app.apk"), b"apk").unwrap();
        let state_dir = project_state_dir(project);
        let backup_rel = "backups/debloat/product/custom";
        let backup = state_dir.join(backup_rel);
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::rename(project.join("product/custom"), &backup).unwrap();

        let deletes = vec![InstalledDelete {
            section: "product".to_string(),
            path: "custom".to_string(),
            backup: Some(backup_rel.to_string()),
        }];
        rollback_applied_files(project, &state_dir, &[], &deletes);

        assert_eq!(
            fs::read(project.join("product/custom/3rd-party/app.apk")).unwrap(),
            b"apk"
        );
        assert!(!backup.exists());
    }
}
