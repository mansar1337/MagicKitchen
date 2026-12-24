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
//! `author`.
//!
//! Библиотека лежит в `<кухня>/plugins` (`*.zip` + `plugins.json`),
//! примеры поставляются ресурсами приложения и подсеваются при первом
//! запуске. Применение к проекту хранит резервные копии перезаписанных
//! файлов и исходных sidecar в `<проект>/config/.plugins/`, поэтому
//! плагин можно снять и вернуть проект к состоянию до установки.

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

#[derive(Debug, Default)]
struct ParsedPlugin {
    sections: BTreeSet<String>,
    files: Vec<PluginFile>,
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
    let manifest = parsed.manifest.as_ref();
    let raw_id = manifest
        .map(|m| m.id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or(&stem);
    let base_id = make_plugin_id(raw_id);

    let (id, file) = unique_library_name(&dir, &registry, &base_id)?;
    let dest = dir.join(&file);
    if let Err(err) = crate::cancel::copy_file(source, &dest) {
        let _ = fs::remove_file(&dest);
        return Err(err);
    }

    let name = manifest
        .map(|m| m.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| stem.clone());
    let description = manifest
        .map(|m| m.description.trim())
        .filter(|desc| !desc.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| auto_description(&parsed));

    let meta = PluginMeta {
        id,
        name,
        description,
        version: manifest
            .map(|m| m.version.trim().to_string())
            .unwrap_or_default(),
        author: manifest
            .map(|m| m.author.trim().to_string())
            .unwrap_or_default(),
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
        validate_plugin_target(&project.join(&file.section), &file.rel_path)?;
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
    let mut files_added = 0usize;
    let mut files_replaced = 0usize;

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

        // 3. Добавляем запись об установке и пересобираем sidecar из
        //    базового слоя и всех активных плагинов по порядку.
        state.installs.push(InstalledPlugin {
            id: meta.id.clone(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            applied_at: chrono::Utc::now().to_rfc3339(),
            sections: parsed.sections.iter().cloned().collect(),
            files: installed_files.clone(),
            metadata: InstallMetadata {
                fs_config: parsed.fs_config.clone(),
                file_contexts: parsed.file_contexts.clone(),
            },
        });
        state.version = 1;
        write_project_sidecars(project, &state)?;
        save_project_state(project, &state)?;
        tracing::info!(
            "plugin '{}' applied to '{}': {} added, {} replaced",
            meta.name,
            project_name,
            files_added,
            files_replaced
        );
        Ok(())
    })();

    if let Err(err) = apply_result {
        // Откат: файлы, бэкапы, sidecar и состояние возвращаются как были.
        rollback_applied_files(project, &state_dir, &installed_files);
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
        install.metadata.fs_config.remove(section);
        install.metadata.file_contexts.remove(section);
        install.sections.retain(|name| name != section);
        let _ = fs::remove_dir_all(section_backup(&install.id));
    }

    let mut kept_installs = Vec::new();
    for install in state.installs.drain(..) {
        if install.files.is_empty()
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

    // Встроенные примеры копируются из ресурсов приложения, а в
    // dev-запуске — из `src-tauri/resources/plugins` исходников, если
    // их ещё нет в библиотеке и пользователь их не удалял.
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
        let seed_registry = load_registry(&seed_dir).unwrap_or_default();
        for seed_meta in seed_registry.plugins {
            crate::cancel::check()?;
            if registry.dismissed.iter().any(|id| id == &seed_meta.id) {
                continue;
            }
            let dst = dir.join(&seed_meta.file);
            let src = seed_dir.join(&seed_meta.file);
            if !dst.exists() && src.is_file() {
                if let Err(err) = crate::cancel::copy_file(&src, &dst) {
                    let _ = fs::remove_file(&dst);
                    return Err(err);
                }
                dirty = true;
            }
            if !registry.plugins.iter().any(|meta| meta.id == seed_meta.id) && dst.is_file() {
                let mut meta = seed_meta;
                meta.bundled = true;
                registry.plugins.push(meta);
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
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut files: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                if !entry.file_type().ok()?.is_file() {
                    return None;
                }
                let name = entry.file_name().into_string().ok()?;
                if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".zip") {
                    return None;
                }
                Some(name)
            })
            .collect();
        files.sort();
        for file in files {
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
            let stem = file
                .strip_suffix(".zip")
                .or_else(|| file.strip_suffix(".ZIP"))
                .unwrap_or(&file);
            let manifest = parsed.manifest.as_ref();
            let raw_id = manifest
                .map(|m| m.id.trim())
                .filter(|id| !id.is_empty())
                .unwrap_or(stem);
            let id = unique_plugin_id(&registry, &make_plugin_id(raw_id));
            if registry.dismissed.iter().any(|dismissed| dismissed == &id) {
                continue;
            }
            let name = manifest
                .map(|m| m.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| stem.to_string());
            let description = manifest
                .map(|m| m.description.trim())
                .filter(|desc| !desc.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| auto_description(&parsed));
            registry.plugins.push(PluginMeta {
                id,
                name,
                description,
                version: manifest
                    .map(|m| m.version.trim().to_string())
                    .unwrap_or_default(),
                author: manifest
                    .map(|m| m.author.trim().to_string())
                    .unwrap_or_default(),
                file: file.clone(),
                bundled: false,
                added_at: chrono::Utc::now().to_rfc3339(),
            });
            known_files.insert(file);
            dirty = true;
        }
    }

    if dirty {
        save_registry(&dir, &registry)?;
    }
    Ok((dir, registry))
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

    parsed.fs_config_entries = parsed.fs_config.values().map(BTreeMap::len).sum();
    parsed.file_context_entries = parsed.file_contexts.values().map(BTreeMap::len).sum();

    if parsed.files.is_empty() && parsed.fs_config.is_empty() && parsed.file_contexts.is_empty() {
        return Err(MagicError::ParseError(
            "Plugin archive has no section files or metadata".into(),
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

fn rollback_applied_files(project: &Path, state_dir: &Path, files: &[InstalledFile]) {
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
    fn bundled_example_plugins_apply_and_stack_with_real_metadata() {
        let project = setup_project();
        fs::create_dir_all(project.path().join("vendor/lib")).unwrap();
        fs::write(project.path().join("vendor/lib/keep.so"), b"keep").unwrap();

        let kitchen = tempfile::tempdir().unwrap();
        let seed = kitchen.path().join("src-tauri/resources/plugins");
        fs::create_dir_all(&seed).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/plugins");
        for file in [
            "plugins.json",
            "coloros16-hals.zip",
            "coloros17-engineer-hal.zip",
        ] {
            fs::copy(source.join(file), seed.join(file)).unwrap();
        }

        let list = list_plugins_in(kitchen.path(), Some(project.path())).unwrap();
        assert_eq!(list.len(), 2);
        let coloros = list
            .iter()
            .find(|plugin| plugin.id == "coloros16-hals")
            .expect("coloros example");
        assert_eq!(coloros.name, "ColorOS 16/17 Hals");
        assert_eq!(coloros.sections, vec!["odm", "vendor"]);
        assert_eq!(coloros.file_count, 129);
        assert!(coloros.bundled);
        let engineer = list
            .iter()
            .find(|plugin| plugin.id == "coloros17-engineer-hal")
            .expect("engineer example");
        assert_eq!(engineer.name, "ColorOS 17 Engineer Hal");
        assert_eq!(engineer.sections, vec!["odm"]);
        assert_eq!(engineer.file_count, 3);
        assert!(kitchen.path().join("plugins/coloros16-hals.zip").is_file());

        let first = apply_plugin_in(
            kitchen.path(),
            project.path(),
            "Magic_test",
            "coloros16-hals",
        )
        .unwrap();
        assert_eq!(first.files_added, 129);
        assert_eq!(first.files_replaced, 0);
        assert_eq!(first.sections, vec!["odm", "vendor"]);
        assert!(project
            .path()
            .join("odm/bin/hw/vendor.oplus.hardware.charger-V3-service")
            .is_file());
        assert!(project
            .path()
            .join("vendor/lib/vendor.oplus.hardware.osense.client-V1-ndk_platform.so")
            .is_file());

        let fs_config =
            fscontext::read_fs_config(&project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            fs_config["bin/hw/vendor.oplus.hardware.charger-V3-service"].gid,
            2000
        );
        assert_eq!(
            fs_config["bin/hw/vendor.oplus.hardware.charger-V3-service"].mode,
            0o755
        );
        // Базовая запись сохранилась вместе с записями плагина.
        assert_eq!(fs_config["bin/hw/existing"].gid, 2000);
        let contexts =
            fscontext::read_file_contexts(&project.path().join("config/odm_file_contexts"))
                .unwrap();
        assert_eq!(
            contexts["bin/hw/vendor.oplus.hardware.charger-V3-service"],
            "u:object_r:hal_allocator_default_exec:s0"
        );
        let vendor_contexts =
            fscontext::read_file_contexts(&project.path().join("config/vendor_file_contexts"))
                .unwrap();
        assert_eq!(
            vendor_contexts["lib/vendor.oplus.hardware.osense.client-V1-ndk_platform.so"],
            "u:object_r:same_process_hal_file:s0"
        );

        let second = apply_plugin_in(
            kitchen.path(),
            project.path(),
            "Magic_test",
            "coloros17-engineer-hal",
        )
        .unwrap();
        assert_eq!(second.files_added, 3);
        assert_eq!(second.files_replaced, 0);
        assert_eq!(second.fs_config_entries, 3);
        assert_eq!(second.file_context_entries, 3);
        let service = project
            .path()
            .join("odm/bin/hw/vendor.oplus.hardware.engineer-V1-service");
        assert!(fs::metadata(&service).unwrap().len() > 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&service).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        let fs_config =
            fscontext::read_fs_config(&project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            fs_config["bin/hw/vendor.oplus.hardware.engineer-V1-service"].mode,
            0o755
        );
        // Записи первого плагина никуда не делись после второго.
        assert!(fs_config.contains_key("bin/hw/vendor.oplus.hardware.charger-V3-service"));
        let contexts =
            fscontext::read_file_contexts(&project.path().join("config/odm_file_contexts"))
                .unwrap();
        assert_eq!(
            contexts["bin/hw/vendor.oplus.hardware.engineer-V1-service"],
            "u:object_r:hal_allocator_default_exec:s0"
        );
        assert!(contexts.contains_key("bin/hw/vendor.oplus.hardware.charger-V3-service"));

        // Снимаем нижний плагин: верхний остаётся вместе со своими
        // метаданными, а coloros-файлы и его sidecar-записи исчезают.
        let uncovered = unapply_plugin_in(project.path(), "coloros16-hals").unwrap();
        assert_eq!(uncovered.files_removed, 129);
        assert_eq!(uncovered.files_restored, 0);
        assert!(!project
            .path()
            .join("odm/bin/hw/vendor.oplus.hardware.charger-V3-service")
            .exists());
        assert!(service.is_file());
        assert!(!project.path().join("config/vendor_fs_config").exists());
        assert!(!project.path().join("config/vendor_file_contexts").exists());
        let fs_config =
            fscontext::read_fs_config(&project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            fs_config["bin/hw/vendor.oplus.hardware.engineer-V1-service"].gid,
            2000
        );
        assert!(!fs_config.contains_key("bin/hw/vendor.oplus.hardware.charger-V3-service"));
        assert_eq!(fs_config["bin/hw/existing"].gid, 2000);

        unapply_plugin_in(project.path(), "coloros17-engineer-hal").unwrap();
        assert!(!service.exists());
        assert!(!project.path().join("config/.plugins").exists());
        let restored_fs = fs::read_to_string(project.path().join("config/odm_fs_config")).unwrap();
        assert_eq!(
            restored_fs,
            "bin 0 0 0755\nbin/hw 0 0 0755\nbin/hw/existing 0 2000 0755\n"
        );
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
}
