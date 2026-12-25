use crate::error::{MagicError, Result};
use crate::formats::{detect_format, supported_formats, ImageFormat};
use crate::payload;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub name: String,
    pub path: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageInfo {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub format: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectionResult {
    pub format: String,
    pub description: String,
    pub confidence: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportResult {
    pub imported: Vec<String>,
    pub failed: Vec<String>,
}

/// Прогресс упаковки: стадия и готовность в процентах.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProgressEvent {
    pub stage: String,
    pub percent: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// Запись встроенного файлового диалога: папка или подходящий по фильтру файл.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickerEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Быстрый переход в собственном окне выбора: домашняя папка, кухня,
/// проект или корень диска.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickerPlace {
    pub name: String,
    pub path: String,
    pub kind: String,
}

/// Реестр проектов: имя -> абсолютный путь к папке.
/// Хранится в `<кухня>/projects.json`, чтобы проекты могли
/// жить вне дефолтной директории.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProjectRegistry {
    #[serde(default)]
    locations: BTreeMap<String, String>,
}

/// Каталог считается корнем кухни, если в нём лежат обе части
/// приложения: `src-tauri` (Rust) и `frontend` (веб-интерфейс).
fn is_kitchen_root(dir: &Path) -> bool {
    dir.join("src-tauri").is_dir() && dir.join("frontend").is_dir()
}

/// Ищет корень кухни, поднимаясь вверх от `start`.
fn find_kitchen_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| is_kitchen_root(dir))
        .map(|d| d.to_path_buf())
}

/// Корень кухни: папка, в которой лежит приложение, а не домашняя папка.
/// Доступен из `fs`: там же ищется jar для разбора dex.
/// Приоритет: `$MAGICKITCHEN_HOME` → корень проекта относительно
/// исполняемого файла → корень проекта относительно рабочей папки →
/// рабочая папка.
pub(crate) fn kitchen_dir() -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os("MAGICKITCHEN_HOME") {
        let custom = PathBuf::from(custom);
        if !custom.as_os_str().is_empty() {
            let custom = absolutize(custom);
            fs::create_dir_all(&custom)?;
            return Ok(custom);
        }
    }

    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.to_path_buf())),
        std::env::current_dir().ok(),
    ];

    for start in candidates.iter().flatten() {
        if let Some(root) = find_kitchen_root(start) {
            return Ok(root);
        }
    }

    let fallback = candidates
        .iter()
        .flatten()
        .next()
        .cloned()
        .ok_or_else(|| MagicError::Io("Kitchen folder not found".to_string()))?;
    let fallback = absolutize(fallback);
    fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path,
    }
}

fn registry_path() -> Result<PathBuf> {
    Ok(kitchen_dir()?.join("projects.json"))
}

fn load_registry() -> Result<ProjectRegistry> {
    let path = registry_path()?;

    if !path.exists() {
        return Ok(ProjectRegistry::default());
    }

    let data = fs::read_to_string(&path)?;
    if data.trim().is_empty() {
        return Ok(ProjectRegistry::default());
    }

    serde_json::from_str(&data)
        .map_err(|e| MagicError::ParseError(format!("Corrupted projects registry: {}", e)))
}

fn save_registry(registry: &ProjectRegistry) -> Result<()> {
    let path = registry_path()?;
    let data = serde_json::to_string_pretty(registry)
        .map_err(|e| MagicError::WriteError(format!("Failed to serialize registry: {}", e)))?;
    fs::write(&path, data)?;
    Ok(())
}

fn default_project_path(name: &str) -> Result<PathBuf> {
    Ok(kitchen_dir()?.join(format!("Magic_{}", name)))
}

/// Актуальный путь проекта: приоритет у реестра, иначе дефолтная папка.
pub(crate) fn project_path(name: &str) -> Result<PathBuf> {
    let registry = load_registry()?;
    match registry.locations.get(name) {
        Some(path) => Ok(PathBuf::from(path)),
        None => default_project_path(name),
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    crate::cancel::check()?;
    fs::create_dir_all(dst)?;

    for entry in fs::read_dir(src)? {
        crate::cancel::check()?;
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());

        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            crate::cancel::copy_file(&src_path, &dst_path)?;
        }
    }

    Ok(())
}

#[tauri::command]
pub fn greet(name: &str) -> String {
    format!("Hello, {}!", name)
}

#[tauri::command]
pub fn kitchen_folder() -> Result<String> {
    Ok(kitchen_dir()?.to_string_lossy().to_string())
}

#[tauri::command]
pub fn list_projects() -> Result<Vec<ProjectInfo>> {
    let dir = kitchen_dir()?;
    let registry = load_registry()?;
    let mut projects = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    // Проекты, перенесённые за пределы дефолтной папки.
    for (name, path) in &registry.locations {
        let path = PathBuf::from(path);

        if !path.is_dir() {
            continue;
        }

        seen.insert(name.clone());
        projects.push(ProjectInfo {
            name: name.clone(),
            path: path.to_string_lossy().to_string(),
            created_at: String::new(),
        });
    }

    // Проекты, остающиеся в дефолтной папке.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }

            let dir_name = entry.file_name().to_string_lossy().to_string();
            let Some(project_name) = dir_name.strip_prefix("Magic_") else {
                continue;
            };

            if seen.contains(project_name) {
                continue;
            }

            projects.push(ProjectInfo {
                name: project_name.to_string(),
                path: entry.path().to_string_lossy().to_string(),
                created_at: String::new(),
            });
        }
    }

    projects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(projects)
}

#[tauri::command]
pub fn create_project(name: String) -> Result<ProjectInfo> {
    if name.trim().is_empty() {
        return Err(MagicError::ParseError(
            "Project name cannot be empty".into(),
        ));
    }

    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return Err(MagicError::ParseError("Invalid project name".into()));
    }

    // Новый проект всегда создаётся в кухне, даже если раньше проект с
    // таким именем переносили в другую папку.
    if let Some(moved) = load_registry()?.locations.get(&name) {
        if PathBuf::from(moved).is_dir() {
            return Err(MagicError::ParseError(format!(
                "Project '{}' already exists",
                name
            )));
        }
    }

    let path = default_project_path(&name)?;

    if path.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' already exists",
            name
        )));
    }

    fs::create_dir_all(&path)?;

    Ok(ProjectInfo {
        name: name.clone(),
        path: path.to_string_lossy().to_string(),
        created_at: String::new(),
    })
}

#[tauri::command]
pub fn open_project(name: String) -> Result<ProjectInfo> {
    let path = project_path(&name)?;

    if !path.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            name
        )));
    }

    Ok(ProjectInfo {
        name: name.clone(),
        path: path.to_string_lossy().to_string(),
        created_at: String::new(),
    })
}

#[tauri::command]
pub async fn delete_project(name: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || delete_project_blocking(name))
        .await
        .map_err(|e| MagicError::Io(format!("Delete task failed: {}", e)))?
}

fn delete_project_blocking(name: String) -> Result<()> {
    let path = project_path(&name)?;

    if !path.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            name
        )));
    }

    fs::remove_dir_all(&path)?;

    let mut registry = load_registry()?;
    if registry.locations.remove(&name).is_some() {
        save_registry(&registry)?;
    }

    Ok(())
}

/// Переносит папку проекта в `new_parent_dir` и запоминает новое
/// расположение в реестре. Если новая папка совпадает с дефолтной,
/// запись из реестра удаляется.
#[tauri::command]
pub async fn set_project_location(name: String, new_parent_dir: String) -> Result<ProjectInfo> {
    tauri::async_runtime::spawn_blocking(move || {
        set_project_location_blocking(name, new_parent_dir)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Move task failed: {}", e)))?
}

fn set_project_location_blocking(name: String, new_parent_dir: String) -> Result<ProjectInfo> {
    let current = project_path(&name)?;

    if !current.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            name
        )));
    }

    let parent = PathBuf::from(&new_parent_dir);

    if !parent.is_dir() {
        return Err(MagicError::Io(format!(
            "Target folder not found: {}",
            new_parent_dir
        )));
    }

    let target = parent.join(format!("Magic_{}", name));

    if target == current {
        return Ok(ProjectInfo {
            name: name.clone(),
            path: current.to_string_lossy().to_string(),
            created_at: String::new(),
        });
    }

    if target.exists() {
        return Err(MagicError::ParseError(format!(
            "Target folder already exists: {}",
            target.to_string_lossy()
        )));
    }

    if target.starts_with(&current) {
        return Err(MagicError::ParseError(
            "Cannot move a project into its own subfolder".into(),
        ));
    }

    // rename не работает между разными томами/ФС, поэтому есть запасной путь.
    if fs::rename(&current, &target).is_err() {
        copy_dir_recursive(&current, &target)?;
        fs::remove_dir_all(&current)?;
    }

    let mut registry = load_registry()?;
    if target == default_project_path(&name)? {
        registry.locations.remove(&name);
    } else {
        registry
            .locations
            .insert(name.clone(), target.to_string_lossy().to_string());
    }
    save_registry(&registry)?;

    Ok(ProjectInfo {
        name,
        path: target.to_string_lossy().to_string(),
        created_at: String::new(),
    })
}

#[tauri::command]
pub async fn list_project_images(project_name: String) -> Result<Vec<ImageInfo>> {
    tauri::async_runtime::spawn_blocking(move || list_project_images_blocking(project_name))
        .await
        .map_err(|e| MagicError::Io(format!("Scan task failed: {}", e)))?
}

fn list_project_images_blocking(project_name: String) -> Result<Vec<ImageInfo>> {
    let path = project_path(&project_name)?;

    if !path.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }

    let mut images = Vec::new();

    if let Ok(entries) = fs::read_dir(&path) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                let file_name = entry.file_name().to_string_lossy().to_string();
                let is_img = file_name.ends_with(".img");
                let is_payload = file_name == "payload.bin"
                    || file_name.ends_with(".bin") && payload::is_payload(&entry.path());

                if is_img || is_payload {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    let format = detect_format(&entry.path())
                        .unwrap_or(ImageFormat::Unknown)
                        .name()
                        .to_string();

                    images.push(ImageInfo {
                        name: file_name,
                        path: entry.path().to_string_lossy().to_string(),
                        size,
                        format: format.clone(),
                        description: format!("{} image", format),
                    });
                }
            }
        }
    }

    images.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(images)
}

#[tauri::command]
pub fn detect_image(path: String) -> Result<DetectionResult> {
    let path = PathBuf::from(&path);

    if !path.exists() {
        return Err(MagicError::Io("File not found".to_string()));
    }

    let size = fs::metadata(&path)?.len();
    let format = detect_format(&path)?;

    let (description, confidence) = match format {
        ImageFormat::Sparse => ("Android Sparse image".to_string(), "high".to_string()),
        ImageFormat::Super => ("Android Super image".to_string(), "high".to_string()),
        ImageFormat::Ext4 => ("EXT4 filesystem".to_string(), "high".to_string()),
        ImageFormat::Erofs => ("EROFS filesystem".to_string(), "high".to_string()),
        ImageFormat::Raw => ("Raw disk image".to_string(), "high".to_string()),
        ImageFormat::Payload => ("Android OTA payload.bin".to_string(), "high".to_string()),
        ImageFormat::Arcs => ("ARCS resources container".to_string(), "high".to_string()),
        _ => ("Unknown format".to_string(), "low".to_string()),
    };

    Ok(DetectionResult {
        format: format.name().to_string(),
        description,
        confidence,
        size,
    })
}

#[tauri::command]
pub async fn unpack_image(path: String, output_dir: String, task_id: Option<u64>) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || unpack_image_blocking(path, output_dir))
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Unpack task failed: {}", e)))?
}

fn unpack_image_blocking(path: String, output_dir: String) -> Result<()> {
    let input = PathBuf::from(&path);
    let output = PathBuf::from(&output_dir);

    if !input.exists() {
        return Err(MagicError::Io("Input image not found".to_string()));
    }

    let output_existed = output.exists();
    fs::create_dir_all(&output)?;

    if let Err(err) = crate::fs::extract::extract_image(&input, &output) {
        if !output_existed && output.exists() {
            let _ = fs::remove_dir_all(&output);
        }
        return Err(err);
    }

    Ok(())
}

/// Распакованный раздел в папке проекта: `vendor.img` → `vendor/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionInfo {
    /// Имя папки, совпадает с именем образа без `.img`.
    pub name: String,
    pub path: String,
    /// Сколько всего файлов внутри.
    pub files: usize,
    /// Суммарный размер файлов.
    pub size: u64,
    /// Образ-источник, из которого папка была распакована (если он есть).
    pub source_image: Option<String>,
    /// Формат образа-источника: подсказка, в что собирать по умолчанию.
    pub source_format: Option<String>,
    /// Найден ли `config/<name>_fs_config`.
    pub has_fs_config: bool,
    pub has_file_contexts: bool,
}

/// Что удалось вытащить и чего в образе не нашлось.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExtractResult {
    pub extracted: usize,
    pub dirs: usize,
    /// Запрошенные пути, которых в образе нет.
    pub missing: Vec<String>,
}

/// Содержимое образа: список файлов для поиска и отбора.
/// `prefix` сужает обход одним поддеревом, `limit` ограничивает размер.
#[tauri::command]
pub async fn list_image_files(
    path: String,
    prefix: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<crate::fs::browse::ImageFile>> {
    tauri::async_runtime::spawn_blocking(move || {
        let image = PathBuf::from(&path);
        if !image.is_file() {
            return Err(MagicError::Io("Image not found".to_string()));
        }
        crate::fs::browse::list_files(&image, prefix.as_deref().unwrap_or(""), limit.unwrap_or(0))
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("List task failed: {}", e)))?
}

/// Выборочная распаковка: достаёт из образа только перечисленные пути.
/// Пустой `paths` равен полной распаковке.
#[tauri::command]
pub async fn extract_image_files(
    app: tauri::AppHandle,
    path: String,
    output_dir: String,
    paths: Vec<String>,
    task_id: Option<u64>,
) -> Result<FileExtractResult> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let image = PathBuf::from(&path);
            let output = PathBuf::from(&output_dir);

            if !image.is_file() {
                return Err(MagicError::Io("Image not found".to_string()));
            }

            fs::create_dir_all(&output)?;

            let selected = paths.len();
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "pack-progress",
                    PackProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            progress("Reading image", 5);
            let result = crate::fs::browse::extract_files(&image, &output, &paths)?;
            progress("Done", 100);

            tracing::info!(
                "extracted {} of {} requested paths from {} ({} missing)",
                result.files,
                selected,
                image.display(),
                result.missing.len()
            );

            Ok(FileExtractResult {
                extracted: result.files,
                dirs: result.dirs,
                missing: result.missing,
            })
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Extract task failed: {}", e)))?
}

/// Содержимое папки внутри распакованного раздела — один уровень,
/// как в проводнике. `sub_path` пуст для корня раздела.
#[tauri::command]
pub async fn list_section_dir(
    section_path: String,
    sub_path: Option<String>,
) -> Result<Vec<crate::fs::explore::DirEntry>> {
    tauri::async_runtime::spawn_blocking(move || {
        let section = PathBuf::from(&section_path);
        if !section.is_dir() {
            return Err(MagicError::Io("Unpacked section not found".into()));
        }
        crate::fs::explore::list_dir(&section, sub_path.as_deref().unwrap_or(""))
    })
    .await
    .map_err(|e| MagicError::Io(format!("List task failed: {}", e)))?
}

/// Каталоги и файлы для собственного файлового диалога: системные
/// окна не используются, а фильтр по расширениям применяется на бэкенде.
#[tauri::command]
pub async fn list_picker_entries(
    path: String,
    extensions: Option<Vec<String>>,
    folders_only: Option<bool>,
) -> Result<(String, Vec<PickerEntry>)> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = PathBuf::from(&path);
        if !dir.is_dir() {
            return Err(MagicError::Io("Folder not found".into()));
        }
        let folders_only = folders_only.unwrap_or(false);

        let allowed: Option<BTreeSet<String>> = extensions.map(|list| {
            list.into_iter()
                .map(|ext| ext.trim_start_matches('.').to_lowercase())
                .filter(|ext| !ext.is_empty())
                .collect()
        });

        let parent = dir.parent().unwrap_or(&dir).to_string_lossy().into_owned();
        let mut entries = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = entry.path();
            if file_type.is_dir() {
                entries.push(PickerEntry {
                    name,
                    path: child.to_string_lossy().into_owned(),
                    is_dir: true,
                    size: 0,
                });
            } else if file_type.is_file() && !folders_only {
                if let Some(allowed) = &allowed {
                    let ext = child
                        .extension()
                        .and_then(|value| value.to_str())
                        .map(|value| value.to_lowercase())
                        .unwrap_or_default();
                    if !allowed.contains(&ext) {
                        continue;
                    }
                }
                entries.push(PickerEntry {
                    name,
                    path: child.to_string_lossy().into_owned(),
                    is_dir: false,
                    size: entry.metadata().map(|m| m.len()).unwrap_or(0),
                });
            }
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok((parent, entries))
    })
    .await
    .map_err(|e| MagicError::Io(format!("Picker list task failed: {}", e)))?
}

fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
        (Some(drive), Some(path)) if !drive.is_empty() && !path.is_empty() => {
            let mut combined = PathBuf::from(drive);
            combined.push(PathBuf::from(path));
            Some(combined)
        }
        _ => None,
    }
}

/// Быстрые места для собственного окна выбора файлов и папок.
#[tauri::command]
pub async fn picker_places(project_name: Option<String>) -> Result<Vec<PickerPlace>> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut places = Vec::new();
        let mut seen = BTreeSet::new();
        let mut push = |name: String, path: PathBuf, kind: &str| {
            if !path.is_dir() {
                return;
            }
            let path = path.to_string_lossy().into_owned();
            if seen.insert(path.clone()) {
                places.push(PickerPlace {
                    name,
                    path,
                    kind: kind.to_string(),
                });
            }
        };

        if let Some(home) = home_dir() {
            push("Home".into(), home, "home");
        }
        if let Ok(kitchen) = kitchen_dir() {
            push("Kitchen".into(), kitchen.clone(), "kitchen");
            if let Some(name) = project_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                if let Ok(project) = project_path(name) {
                    push("Project".into(), project, "project");
                }
            }
            if let Some(root) = kitchen.ancestors().last() {
                push("Root".into(), root.to_path_buf(), "root");
            }
        }
        Ok(places)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Picker places task failed: {}", e)))?
}

/// Открывает текстовый файл во встроенном редакторе.
#[tauri::command]
pub async fn read_text_file(path: String) -> Result<crate::fs::explore::TextFile> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::explore::read_text(&PathBuf::from(path))
    })
    .await
    .map_err(|e| MagicError::Io(format!("Read task failed: {}", e)))?
}

/// Сохраняет файл из редактора на месте, сохраняя его права.
#[tauri::command]
pub async fn write_text_file(path: String, content: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::explore::write_text(&PathBuf::from(&path), &content)
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Save task failed: {}", e)))?
}

/// Читает файл для HEX-редактора: байты в base64, без проверок на текст.
#[tauri::command]
pub async fn read_hex_file(path: String) -> Result<crate::fs::explore::HexFile> {
    tauri::async_runtime::spawn_blocking(move || crate::fs::explore::read_hex(&PathBuf::from(path)))
        .await
        .map_err(|e| MagicError::Io(format!("Read task failed: {}", e)))?
}

/// Сохраняет байты из HEX-редактора на месте, не меняя права файла.
#[tauri::command]
pub async fn write_hex_file(path: String, data_base64: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::explore::write_hex(&PathBuf::from(&path), &data_base64)
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Save task failed: {}", e)))?
}

/// Читает запись внутри apk для HEX-редактора.
#[tauri::command]
pub async fn apk_read_hex(path: String, entry: String) -> Result<crate::fs::explore::HexFile> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::apk::read_hex(&PathBuf::from(path), &entry)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Read task failed: {}", e)))?
}

/// Перезаписывает запись внутри apk, сохраняя остальные записи архива.
#[tauri::command]
pub async fn apk_write_hex(path: String, entry: String, data_base64: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = crate::fs::explore::decode_hex_data(&data_base64)?;
        crate::fs::apk::write_entry_bytes(&PathBuf::from(&path), &entry, &bytes)
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Save task failed: {}", e)))?
}

/// Читает JSON-таблицу ресурсов без лимита обычного текстового редактора:
/// у больших apk она заметно больше 4 МиБ.
#[tauri::command]
pub async fn read_resource_table(path: String) -> Result<crate::fs::explore::TextFile> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::explore::read_table_json(&PathBuf::from(path))
    })
    .await
    .map_err(|e| MagicError::Io(format!("Read table task failed: {}", e)))?
}

/// Сохраняет JSON-таблицу ресурсов: пишет через временный файл, чтобы
/// не оставить битый JSON, если запись прервётся.
#[tauri::command]
pub async fn write_resource_table(path: String, content: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::fs::explore::write_table_json(&PathBuf::from(&path), &content)
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Save table task failed: {}", e)))?
}

/// Папки разделов в проекте, которые можно упаковать обратно.
#[tauri::command]
pub async fn list_project_sections(project_name: String) -> Result<Vec<SectionInfo>> {
    tauri::async_runtime::spawn_blocking(move || list_project_sections_blocking(project_name))
        .await
        .map_err(|e| MagicError::Io(format!("Scan task failed: {}", e)))?
}

fn list_project_sections_blocking(project_name: String) -> Result<Vec<SectionInfo>> {
    let project = project_path(&project_name)?;

    if !project.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }

    let mut sections = Vec::new();

    for entry in fs::read_dir(&project)?.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Папка с метаданными — не раздел, а служебная.
        if name == crate::fs::fscontext::CONFIG_DIR || name.starts_with('.') {
            continue;
        }

        let dir = entry.path();
        let mut files = 0usize;
        let mut size = 0u64;
        for item in walkdir::WalkDir::new(&dir)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if item.file_type().is_file() {
                files += 1;
                size += item.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        if files == 0 {
            continue;
        }

        // Образ, из которого распаковали: то же имя с `.img`.
        let image_path = project.join(format!("{}.img", name));
        let (source_image, source_format) = if image_path.is_file() {
            let format = detect_format(&image_path)
                .unwrap_or(ImageFormat::Unknown)
                .name()
                .to_string();
            (
                Some(image_path.to_string_lossy().into_owned()),
                Some(format),
            )
        } else {
            (None, None)
        };

        let (fs_config, file_contexts) = crate::fs::fscontext::find_sidecars(&project, &name);

        sections.push(SectionInfo {
            name,
            path: dir.to_string_lossy().into_owned(),
            files,
            size,
            source_image,
            source_format,
            has_fs_config: fs_config.is_some(),
            has_file_contexts: file_contexts.is_some(),
        });
    }

    sections.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sections)
}

#[tauri::command]
/// `output_name` — имя файла образа, а не полный путь: результат всегда
/// кладётся рядом с папкой раздела, где склеивать пути надёжнее, чем на
/// стороне интерфейса.
pub async fn pack_section(
    app: tauri::AppHandle,
    input_dir: String,
    output_name: String,
    format: String,
    compression_level: Option<u8>,
    task_id: Option<u64>,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            pack_section_blocking(
                &app,
                input_dir,
                output_name,
                format,
                compression_level,
                task_id,
            )
        })
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Pack task failed: {}", e)))?
}

fn pack_section_blocking(
    app: &tauri::AppHandle,
    input_dir: String,
    output_name: String,
    format: String,
    compression_level: Option<u8>,
    task_id: Option<u64>,
) -> Result<()> {
    let input = PathBuf::from(&input_dir);

    if !input.is_dir() {
        return Err(MagicError::Io("Unpacked section folder not found".into()));
    }

    let output_name = output_name.trim();
    if output_name.is_empty() {
        return Err(MagicError::Io("Output image name is empty".into()));
    }

    // Имя раздела уже совпадает с именем образа, поэтому чаще всего
    // `output_name` просто повторяет его.
    let output = input.parent().unwrap_or(Path::new(".")).join(output_name);

    let format = ImageFormat::from_name(&format)
        .ok_or_else(|| MagicError::UnsupportedFormat(format.clone()))?;

    // Метаданные лежат в `config` рядом с разделом и называются по образу,
    // из которого этот раздел распаковали.
    let section_name = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let project = input.parent().unwrap_or(&input);
    let (fs_config, file_contexts) = crate::fs::fscontext::find_sidecars(project, &section_name);

    let opts = crate::fs::pack::PackOptions {
        fs_config,
        file_contexts,
        label: None,
        uuid: None,
        // Фиксированное время: два прогона дают побайтово одинаковый образ.
        timestamp: Some(0),
        erofs_compression_level: compression_level,
    };

    let handle = app.clone();
    let mut progress = move |stage: &str, percent: u8| {
        use tauri::Emitter;
        let _ = handle.emit(
            "pack-progress",
            PackProgressEvent {
                stage: stage.to_string(),
                percent,
                task_id,
            },
        );
    };

    let report = crate::fs::pack::pack_directory(&input, &output, format, &opts, &mut progress)?;

    tracing::info!(
        "packed {} -> {} ({} bytes, {} metadata entries, {})",
        input.display(),
        report.output.display(),
        report.size,
        report.metadata_applied,
        report.tool
    );
    Ok(())
}

/// Apk в проекте: сам файл и его dex со ссылкой на уже разобранный smali.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApkSummary {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub dexes: Vec<crate::fs::apk::DexFile>,
}

/// Одиночный `.arsc` в корне проекта: открывается редактором таблицы
/// ресурсов так же, как `resources.arsc` внутри apk.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArscSummary {
    pub name: String,
    pub path: String,
    pub size: u64,
}

/// Apk в папке проекта. Проводник показывает их рядом с разделами: и
/// там, и там лежат файлы, которые хочется посмотреть и поредактировать.
#[tauri::command]
pub async fn list_project_apks(project_name: String) -> Result<Vec<ApkSummary>> {
    tauri::async_runtime::spawn_blocking(move || {
        let project = project_path(&project_name)?;

        if !project.exists() {
            return Err(MagicError::ParseError(format!(
                "Project '{}' not found",
                project_name
            )));
        }

        let mut out = Vec::new();

        for entry in fs::read_dir(&project)?.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }

            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.to_ascii_lowercase().ends_with(".apk") {
                continue;
            }

            let path = entry.path();
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            // Не apk или apk, который не читается, — просто пропускаем:
            // список не должен падать из-за одного битого файла.
            let work = crate::fs::apk::work_dir(&path, &project);
            let dexes = crate::fs::apk::dex_files(&path, &work).unwrap_or_default();

            out.push(ApkSummary {
                name,
                path: path.to_string_lossy().into_owned(),
                size,
                dexes,
            });
        }

        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Scan task failed: {}", e)))?
}

/// Самостоятельные `.arsc` в корне проекта: проводник показывает их
/// как отдельные источники и открывает редактор таблицы ресурсов.
#[tauri::command]
pub async fn list_project_arsc(project_name: String) -> Result<Vec<ArscSummary>> {
    tauri::async_runtime::spawn_blocking(move || {
        let project = project_path(&project_name)?;

        if !project.exists() {
            return Err(MagicError::ParseError(format!(
                "Project '{}' not found",
                project_name
            )));
        }

        let mut out = Vec::new();

        for entry in fs::read_dir(&project)?.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }

            let name = entry.file_name().to_string_lossy().into_owned();
            let is_arsc = Path::new(&name)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("arsc"))
                .unwrap_or(false);
            if !is_arsc {
                continue;
            }

            let path = entry.path();
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(ArscSummary {
                name,
                path: path.to_string_lossy().into_owned(),
                size,
            });
        }

        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Scan task failed: {}", e)))?
}

/// Ход работы с apk: стадия и готовность в процентах.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApkProgressEvent {
    pub stage: String,
    pub percent: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// Ход проверки SELinux в формате события тасклиста.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelinuxProgressEvent {
    pub stage: String,
    pub message: String,
    pub percent: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// Где лежит APKEditor и найден ли он.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApkTool {
    pub path: Option<String>,
    pub available: bool,
}

/// Содержимое папки внутри apk — один уровень, как в проводнике.
#[tauri::command]
pub async fn apk_list(
    project_name: String,
    path: String,
    prefix: Option<String>,
) -> Result<Vec<crate::fs::apk::ApkEntry>> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        crate::fs::apk::list(&apk, &work, prefix.as_deref().unwrap_or(""))
    })
    .await
    .map_err(|e| MagicError::Io(format!("List task failed: {}", e)))?
}

/// Dex файлы apk с отметкой, разобран ли он уже в smali.
#[tauri::command]
pub async fn apk_dex_list(
    project_name: String,
    path: String,
) -> Result<Vec<crate::fs::apk::DexFile>> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        crate::fs::apk::dex_files(&apk, &work)
    })
    .await
    .map_err(|e| MagicError::Io(format!("List task failed: {}", e)))?
}

/// Классы одного dex для дерева редактора. Файлы ещё не читаются:
/// список строится по именам smali-файлов.
#[tauri::command]
pub async fn apk_dex_classes(
    project_name: String,
    path: String,
    dex: String,
) -> Result<crate::fs::apk::DexClasses> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        crate::fs::apk::dex_classes(&work, &dex)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Dex classes task failed: {}", e)))?
}

/// Читает smali выбранного класса.
#[tauri::command]
pub async fn apk_dex_class_read(
    project_name: String,
    path: String,
    dex: String,
    class_path: String,
) -> Result<crate::fs::apk::SmaliFile> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        crate::fs::apk::read_class(&work, &dex, &class_path)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Read class task failed: {}", e)))?
}

/// Сохраняет smali выбранного класса на месте. В apk он попадёт после
/// сборки.
#[tauri::command]
pub async fn apk_dex_class_write(
    project_name: String,
    path: String,
    dex: String,
    class_path: String,
    content: String,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        crate::fs::apk::write_class(&work, &dex, &class_path, &content)
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Write class task failed: {}", e)))?
}

/// Поиск по smali dex: `mode = "names"` ищет объявления классов и
/// методов по именам, остальное — поиск строки по коду.
#[tauri::command]
pub async fn apk_dex_search(
    project_name: String,
    path: String,
    dex: String,
    query: String,
    mode: Option<String>,
) -> Result<crate::fs::apk::DexSearchResult> {
    tauri::async_runtime::spawn_blocking(move || {
        let apk = PathBuf::from(&path);
        if !apk.is_file() {
            return Err(MagicError::Io("Apk not found".to_string()));
        }
        let project = project_path(&project_name)?;
        let work = crate::fs::apk::work_dir(&apk, &project);
        if mode.as_deref() == Some("names") {
            crate::fs::apk::search_names(&work, &dex, &query)
        } else {
            crate::fs::apk::search(&work, &dex, &query)
        }
    })
    .await
    .map_err(|e| MagicError::Io(format!("Search task failed: {}", e)))?
}

/// Разбирает выбранные dex в smali. Повторный вызов не трогает уже
/// разобранные dex: их правки лежат в папке smali.
#[tauri::command]
pub async fn apk_disassemble(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    dexes: Vec<String>,
    task_id: Option<u64>,
) -> Result<crate::fs::apk::DecodeResult> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::apk::disassemble(&apk, &work, &dexes, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Decode task failed: {}", e)))?
}

/// Возвращает путь к разобранной таблице ресурсов, при необходимости
/// запуская разбор. Дальше её правит обычный текстовый редактор, а
/// пересобирается таблица вместе с apk.
#[tauri::command]
pub async fn apk_resources_table(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::apk::resources_table(&apk, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Decode task failed: {}", e)))?
    .map(|table| table.to_string_lossy().into_owned())
}

/// Заново извлекает только resources.arsc JSON из исходного apk.
#[tauri::command]
pub async fn apk_reset_resources_table(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };
            crate::fs::apk::reset_resources_table(&apk, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Reset task failed: {}", e)))?
    .map(|table| table.to_string_lossy().into_owned())
}

/// Открывает XML-запись внутри apk: при первом обращении разбирает apk
/// в XML-рабочую папку с сохранением dex и возвращает путь к текстовому
/// XML для встроенного редактора.
#[tauri::command]
pub async fn apk_xml_open(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    entry: String,
    task_id: Option<u64>,
) -> Result<crate::fs::apk::XmlEntry> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };
            crate::fs::apk::open_xml(&apk, &work, &entry, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Open XML task failed: {}", e)))?
}

/// Возвращает одну XML-запись к состоянию из apk, не затрагивая
/// остальные XML-правки в рабочей папке.
#[tauri::command]
pub async fn apk_xml_reset(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    entry: String,
    task_id: Option<u64>,
) -> Result<crate::fs::apk::XmlEntry> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };
            crate::fs::apk::reset_xml(&apk, &work, &entry, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Reset XML task failed: {}", e)))?
}

/// Разбирает самостоятельный `.arsc` в `<проект>/.arsc/…` и возвращает
/// путь к JSON таблицы для редактора. Уже разобранная таблица
/// переиспользуется, чтобы не затирать правки при повторном открытии.
#[tauri::command]
pub async fn arsc_unpack(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<crate::fs::arsc::UnpackResult> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let arsc = PathBuf::from(&path);
            let project = project_path(&project_name)?;
            let work = crate::fs::arsc::work_dir(&arsc, &project);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::arsc::unpack_to_work(&arsc, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Unpack arsc task failed: {}", e)))?
}

/// Заново извлекает JSON таблицы из исходного самостоятельного `.arsc`.
#[tauri::command]
pub async fn arsc_reset_table(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let arsc = PathBuf::from(&path);
            let project = project_path(&project_name)?;
            let work = crate::fs::arsc::work_dir(&arsc, &project);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::arsc::reset_table(&arsc, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Reset arsc task failed: {}", e)))?
    .map(|table| table.to_string_lossy().into_owned())
}

/// Собирает правленую JSON таблицу обратно в самостоятельный `.arsc`
/// и заменяет исходный файл.
#[tauri::command]
pub async fn arsc_pack(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<crate::fs::apk::BuildResult> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let arsc = PathBuf::from(&path);
            let project = project_path(&project_name)?;
            let work = crate::fs::arsc::work_dir(&arsc, &project);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::arsc::pack_standalone(&arsc, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Pack arsc task failed: {}", e)))?
}

/// Собирает apk обратно из разобранной папки и заменяет исходный файл.
#[tauri::command]
pub async fn apk_build(
    app: tauri::AppHandle,
    project_name: String,
    path: String,
    task_id: Option<u64>,
) -> Result<crate::fs::apk::BuildResult> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let apk = PathBuf::from(&path);
            let work = crate::fs::apk::work_dir(&apk, &project_path(&project_name)?);
            let progress_handle = handle.clone();
            let progress = move |stage: &str, percent: u8| {
                use tauri::Emitter;
                let _ = progress_handle.emit(
                    "apk-progress",
                    ApkProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };

            crate::fs::apk::build(&apk, &work, progress)
        })
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Build task failed: {}", e)))?
}

/// Где искать APKEditor: окружение, выбранный файл или `tools/`.
#[tauri::command]
pub fn apk_tool() -> ApkTool {
    match crate::fs::apk::jar_available() {
        Some(path) => ApkTool {
            available: true,
            path: Some(path.to_string_lossy().into_owned()),
        },
        None => ApkTool {
            available: false,
            path: None,
        },
    }
}

/// Запоминает jar, выбранный пользователем: держать его в переменной
/// окружения неудобно, а искать каждый раз — тоже.
#[tauri::command]
pub fn apk_set_tool(path: String) -> Result<()> {
    crate::fs::apk::remember_jar(&PathBuf::from(path))
}

#[tauri::command]
pub fn open_image(path: String) -> Result<()> {
    let path = PathBuf::from(&path);

    if !path.exists() {
        return Err(MagicError::Io("File not found".to_string()));
    }

    open::that(&path)?;
    Ok(())
}

#[tauri::command]
pub async fn delete_image(path: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || delete_image_blocking(path))
        .await
        .map_err(|e| MagicError::Io(format!("Delete task failed: {}", e)))?
}

fn delete_image_blocking(path: String) -> Result<()> {
    let path = PathBuf::from(&path);

    if !path.exists() {
        return Err(MagicError::Io("File not found".to_string()));
    }

    fs::remove_file(&path)?;
    Ok(())
}

#[tauri::command]
pub fn get_supported_formats() -> Vec<String> {
    supported_formats()
        .into_iter()
        .map(|s| s.to_string())
        .collect()
}

#[tauri::command]
pub async fn import_images(
    project_name: String,
    sources: Vec<String>,
    task_id: Option<u64>,
) -> Result<ImportResult> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || import_images_blocking(project_name, sources))
    })
    .await
    .map_err(|e| MagicError::Io(format!("Import task failed: {}", e)))?
}

fn import_images_blocking(project_name: String, sources: Vec<String>) -> Result<ImportResult> {
    let dest_dir = project_path(&project_name)?;

    if !dest_dir.exists() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }

    let mut imported = Vec::new();
    let mut failed = Vec::new();

    for source in sources {
        crate::cancel::check()?;
        let src = PathBuf::from(&source);
        if !src.exists() {
            failed.push(source);
            continue;
        }

        let file_name = src
            .file_name()
            .ok_or_else(|| MagicError::ParseError("Invalid file name".into()))?
            .to_string_lossy()
            .to_string();

        let dest = dest_dir.join(&file_name);

        let copy_result = if src.is_dir() {
            let created_dest = !dest.exists();
            let result = if created_dest {
                let staging = tempfile::Builder::new()
                    .prefix(".magickitchen-import-")
                    .tempdir_in(&dest_dir)?;
                let staged = staging.path().join("content");
                copy_dir_recursive(&src, &staged).and_then(|()| {
                    fs::rename(&staged, &dest).or_else(|_| copy_dir_recursive(&staged, &dest))
                })
            } else {
                copy_dir_recursive(&src, &dest)
            };
            if result.is_err() && created_dest && dest.exists() {
                let _ = fs::remove_dir_all(&dest);
            }
            result
        } else {
            let copy_result = (|| -> Result<()> {
                let mut input = fs::File::open(&src)?;
                let mut temp = tempfile::Builder::new()
                    .prefix(".magickitchen-import-")
                    .tempfile_in(&dest_dir)?;
                crate::cancel::copy_stream(&mut input, temp.as_file_mut())?;
                temp.persist(&dest)
                    .map_err(|e| MagicError::Io(e.error.to_string()))?;
                Ok(())
            })();
            copy_result
        };

        match copy_result {
            Ok(_) => imported.push(file_name),
            Err(e) if crate::cancel::is_cancelled() || matches!(e, MagicError::Cancelled(_)) => {
                return Err(e);
            }
            Err(e) => {
                eprintln!("Failed to copy {}: {}", source, e);
                failed.push(source);
            }
        }
    }

    Ok(ImportResult { imported, failed })
}

#[tauri::command]
pub async fn list_payload_partitions(path: String) -> Result<Vec<payload::PartitionInfo>> {
    let path = PathBuf::from(&path);
    if !path.exists() {
        return Err(MagicError::Io("File not found".to_string()));
    }
    if !payload::is_payload(&path) {
        return Err(MagicError::InvalidSignature(
            "Not a payload.bin file (missing CrAU magic)".into(),
        ));
    }
    payload::list_partitions(&path).await
}

#[tauri::command]
pub async fn extract_payload(
    app: tauri::AppHandle,
    path: String,
    partitions: Vec<String>,
    output_dir: String,
    partition_task_ids: Option<std::collections::HashMap<String, u64>>,
    delete_payload: Option<bool>,
) -> Result<()> {
    let input = PathBuf::from(&path);
    let output = PathBuf::from(&output_dir);

    if !input.exists() {
        return Err(MagicError::Io("payload.bin not found".to_string()));
    }
    if !payload::is_payload(&input) {
        return Err(MagicError::InvalidSignature(
            "Not a payload.bin file (missing CrAU magic)".into(),
        ));
    }

    payload::extract_partitions(app, &input, &partitions, &output, partition_task_ids).await?;

    if delete_payload.unwrap_or(false) {
        fs::remove_file(&input).map_err(|err| {
            MagicError::Io(format!(
                "Partitions extracted, but failed to delete payload.bin {}: {}",
                input.display(),
                err
            ))
        })?;
    }

    Ok(())
}

#[tauri::command]
pub async fn list_super_partitions(path: String) -> Result<crate::superimg::SuperMetadata> {
    tauri::async_runtime::spawn_blocking(move || {
        let image = PathBuf::from(&path);
        if !image.is_file() {
            return Err(MagicError::Io(format!(
                "Super image not found: {}",
                image.display()
            )));
        }
        if !crate::superimg::is_super(&image) {
            return Err(MagicError::InvalidSignature(
                "Not an Android Super image (missing liblp geometry)".into(),
            ));
        }
        crate::superimg::read_metadata(&image)
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("Super metadata task failed: {}", e)))?
}

#[tauri::command]
pub async fn extract_super_partitions(
    app: tauri::AppHandle,
    path: String,
    partitions: Vec<String>,
    output_dir: String,
    task_id: Option<u64>,
) -> Result<crate::superimg::SuperMetadata> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            use tauri::Emitter;

            let input = PathBuf::from(&path);
            let output = PathBuf::from(&output_dir);
            let handle = app.clone();
            let mut progress = move |stage: &str, percent: u8| {
                let _ = handle.emit(
                    "super-progress",
                    PackProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };
            crate::superimg::extract_partitions(&input, &partitions, &output, &mut progress)
        })
    })
    .await
    .map_err(|e| MagicError::ExtractError(format!("Super extract task failed: {}", e)))?
}

#[tauri::command]
pub async fn dump_super_info(path: String) -> Result<crate::superimg::SuperInfoDump> {
    tauri::async_runtime::spawn_blocking(move || {
        let image = PathBuf::from(&path);
        if !image.is_file() {
            return Err(MagicError::Io(format!(
                "Super image not found: {}",
                image.display()
            )));
        }
        if !crate::superimg::is_super(&image) {
            return Err(MagicError::InvalidSignature(
                "Not an Android Super image (missing liblp geometry)".into(),
            ));
        }
        crate::superimg::dump_info(&image)
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("Super info task failed: {}", e)))?
}

#[tauri::command]
pub fn load_super_metadata(project_name: String) -> Result<Option<crate::superimg::SuperMetadata>> {
    let project = project_path(&project_name)?;
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }
    crate::superimg::load_metadata(&project)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn pack_super(
    app: tauri::AppHandle,
    project_name: String,
    output_name: String,
    size: u64,
    layout: String,
    partition_type: String,
    group_name: String,
    partitions: Vec<String>,
    sparse: bool,
    task_id: Option<u64>,
) -> Result<crate::superimg::SuperMetadata> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            use tauri::Emitter;

            let project = project_path(&project_name)?;
            let options = crate::superimg::SuperPackOptions {
                output_name,
                size,
                layout,
                partition_type,
                group_name,
                partitions,
                sparse,
            };
            let handle = app.clone();
            let mut progress = move |stage: &str, percent: u8| {
                let _ = handle.emit(
                    "pack-progress",
                    PackProgressEvent {
                        stage: stage.to_string(),
                        percent,
                        task_id,
                    },
                );
            };
            crate::superimg::pack_super(&project, &options, &mut progress)
        })
    })
    .await
    .map_err(|e| MagicError::WriteError(format!("Super pack task failed: {}", e)))?
}

// ─── SELinux Checker ──────────────────────────────────────────────────
//
// Тонкая обёртка над крейтом `selinux_checker`: строит карту корней
// разделов из папки проекта, запускает синхронную проверку в
// `spawn_blocking` и пересылает прогресс в окно событиями
// `selinux-progress`. Правки планируются и применяются только по явной
// команде пользователя, с резервной копией в `<проект>/.selinux_backups`.

const SELINUX_SETTINGS_FILE: &str = "selinux_checker.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SelinuxSettings {
    #[serde(default)]
    pub strict_neverallow: bool,
    #[serde(default)]
    pub allow_plat_edits: bool,
    #[serde(default)]
    pub check_labels: bool,
    #[serde(default)]
    pub tool_dir: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelinuxPartition {
    pub name: String,
    pub path: String,
    pub has_selinux: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelinuxApplyResult {
    pub applied: Vec<selinux_checker::Change>,
    pub backup_dir: Option<String>,
}

fn selinux_settings_path() -> Result<PathBuf> {
    Ok(kitchen_dir()?.join(SELINUX_SETTINGS_FILE))
}

#[tauri::command]
pub fn selinux_get_settings() -> Result<SelinuxSettings> {
    let path = selinux_settings_path()?;
    if !path.is_file() {
        return Ok(SelinuxSettings::default());
    }
    let data = fs::read_to_string(&path)?;
    if data.trim().is_empty() {
        return Ok(SelinuxSettings::default());
    }
    serde_json::from_str(&data)
        .map_err(|e| MagicError::ParseError(format!("Corrupted SELinux settings: {}", e)))
}

#[tauri::command]
pub fn selinux_set_settings(mut settings: SelinuxSettings) -> Result<()> {
    settings.tool_dir = settings.tool_dir.trim().to_string();
    if !settings.tool_dir.is_empty() && !Path::new(&settings.tool_dir).is_dir() {
        return Err(MagicError::Io(format!(
            "Tools folder not found: {}",
            settings.tool_dir
        )));
    }
    let path = selinux_settings_path()?;
    let data = serde_json::to_string_pretty(&settings)
        .map_err(|e| MagicError::WriteError(format!("Failed to serialize settings: {}", e)))?;
    fs::write(&path, data)?;
    Ok(())
}

#[tauri::command]
pub fn selinux_list_partitions(project_name: String) -> Result<Vec<SelinuxPartition>> {
    let project = project_path(&project_name)?;
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&project)?.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == crate::fs::fscontext::CONFIG_DIR {
            continue;
        }
        let root = entry.path();
        let has_selinux = root.join("etc/selinux").is_dir();
        out.push(SelinuxPartition {
            path: root.to_string_lossy().into_owned(),
            name,
            has_selinux,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn selinux_roots(
    project_name: &str,
    partitions: &[String],
) -> Result<BTreeMap<selinux_checker::Part, PathBuf>> {
    let project = project_path(project_name)?;
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }
    if partitions.is_empty() {
        return Err(MagicError::ParseError(
            "No partitions selected for the SELinux check".into(),
        ));
    }
    let mut roots = BTreeMap::new();
    for name in partitions {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            return Err(MagicError::ParseError(format!(
                "Invalid partition name: {}",
                name
            )));
        }
        let root = project.join(name);
        if !root.is_dir() {
            return Err(MagicError::Io(format!(
                "Partition folder not found: {}",
                root.display()
            )));
        }
        roots.insert(selinux_checker::Part::new(name.clone()), root);
    }
    Ok(roots)
}

fn selinux_tool_dir(settings: &SelinuxSettings) -> Option<PathBuf> {
    let configured = settings.tool_dir.trim();
    if !configured.is_empty() {
        return Some(PathBuf::from(configured));
    }
    std::env::var_os("SELINUX_CHECKER_TOOLS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn selinux_tools(settings: &SelinuxSettings) -> selinux_checker::Tools {
    selinux_checker::Tools::from_env(selinux_tool_dir(settings).as_deref())
}

fn selinux_options(settings: &SelinuxSettings) -> selinux_checker::Options {
    selinux_checker::Options {
        policy_ver: None,
        strict_neverallow: settings.strict_neverallow,
        check_labels: settings.check_labels,
    }
}

#[tauri::command]
pub async fn selinux_check(
    app: tauri::AppHandle,
    project_name: String,
    partitions: Vec<String>,
    options: SelinuxSettings,
    task_id: Option<u64>,
) -> Result<selinux_checker::Report> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            use tauri::Emitter;

            let roots = selinux_roots(&project_name, &partitions)?;
            let ps = selinux_checker::discover(roots);
            let tools = selinux_tools(&options);
            let opts = selinux_options(&options);

            let (tx, rx) = std::sync::mpsc::channel::<selinux_checker::Event>();
            let emit_handle = app.clone();
            let bridge = std::thread::spawn(move || {
                while let Ok(event) = rx.recv() {
                    let _ = emit_handle.emit(
                        "selinux-progress",
                        SelinuxProgressEvent {
                            stage: event.stage,
                            message: event.message,
                            percent: event.percent,
                            task_id,
                        },
                    );
                }
            });

            let result = match crate::cancel::current_flag() {
                Some(flag) => selinux_checker::with_cancel_flag(flag, || {
                    selinux_checker::check(&ps, &tools, &opts, Some(tx))
                }),
                None => selinux_checker::check(&ps, &tools, &opts, Some(tx)),
            };
            let _ = bridge.join();

            result.map_err(|e| {
                if crate::cancel::is_cancelled() {
                    crate::cancel::cancelled()
                } else {
                    MagicError::ParseError(format!("SELinux check failed: {}", e))
                }
            })
        })
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("SELinux task failed: {}", e)))?
}

#[tauri::command]
pub async fn selinux_plan(
    project_name: String,
    partitions: Vec<String>,
    options: SelinuxSettings,
    task_id: Option<u64>,
) -> Result<selinux_checker::Plan> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let roots = selinux_roots(&project_name, &partitions)?;
            let ps = selinux_checker::discover(roots);
            let tools = selinux_tools(&options);
            let opts = selinux_options(&options);
            let check_result = match crate::cancel::current_flag() {
                Some(flag) => selinux_checker::with_cancel_flag(flag, || {
                    selinux_checker::check(&ps, &tools, &opts, None)
                }),
                None => selinux_checker::check(&ps, &tools, &opts, None),
            };
            let report = check_result.map_err(|e| {
                if crate::cancel::is_cancelled() {
                    crate::cancel::cancelled()
                } else {
                    MagicError::ParseError(format!("SELinux check failed: {}", e))
                }
            })?;
            let plan_result = match crate::cancel::current_flag() {
                Some(flag) => selinux_checker::with_cancel_flag(flag, || {
                    selinux_checker::plan_fix(&report, &ps, options.allow_plat_edits)
                }),
                None => selinux_checker::plan_fix(&report, &ps, options.allow_plat_edits),
            };
            plan_result.map_err(|e| {
                if crate::cancel::is_cancelled() {
                    crate::cancel::cancelled()
                } else {
                    MagicError::ParseError(format!("SELinux plan failed: {}", e))
                }
            })
        })
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("SELinux task failed: {}", e)))?
}

fn unique_selinux_backup_dir(project: &Path) -> Result<PathBuf> {
    let base = project.join(".selinux_backups");
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut candidate = base.join(&stamp);
    let mut n = 1u32;
    while candidate.exists() {
        candidate = base.join(format!("{}-{}", stamp, n));
        n += 1;
    }
    Ok(candidate)
}

#[tauri::command]
pub async fn selinux_apply(
    project_name: String,
    partitions: Vec<String>,
    plan: selinux_checker::Plan,
    task_id: Option<u64>,
) -> Result<SelinuxApplyResult> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let roots = selinux_roots(&project_name, &partitions)?;
            if plan.changes.is_empty() {
                return Ok(SelinuxApplyResult {
                    applied: Vec::new(),
                    backup_dir: None,
                });
            }
            let project = project_path(&project_name)?;
            let backup_root = unique_selinux_backup_dir(&project)?;
            let ps = selinux_checker::PolicySet {
                roots,
                ..Default::default()
            };
            let apply_result = match crate::cancel::current_flag() {
                Some(flag) => selinux_checker::with_cancel_flag(flag, || {
                    selinux_checker::apply_fix(&plan, &ps, &backup_root)
                }),
                None => selinux_checker::apply_fix(&plan, &ps, &backup_root),
            };
            apply_result.map_err(|e| {
                if crate::cancel::is_cancelled() {
                    crate::cancel::cancelled()
                } else {
                    MagicError::WriteError(format!("SELinux apply failed: {}", e))
                }
            })?;
            Ok(SelinuxApplyResult {
                applied: plan.changes.clone(),
                backup_dir: Some(backup_root.to_string_lossy().into_owned()),
            })
        })
    })
    .await
    .map_err(|e| MagicError::ParseError(format!("SELinux task failed: {}", e)))?
}

// ─── Плагины ─────────────────────────────────────────────────────────

#[tauri::command]
pub async fn list_plugins(project_name: Option<String>) -> Result<Vec<crate::plugins::PluginInfo>> {
    tauri::async_runtime::spawn_blocking(move || {
        let kitchen = kitchen_dir()?;
        let project = match project_name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => {
                let dir = project_path(name)?;
                dir.is_dir().then_some(dir)
            }
            None => None,
        };
        crate::plugins::list_plugins_in(&kitchen, project.as_deref())
    })
    .await
    .map_err(|e| MagicError::Io(format!("Plugin task failed: {}", e)))?
}

#[tauri::command]
pub async fn import_plugin(
    path: String,
    task_id: Option<u64>,
) -> Result<crate::plugins::PluginInfo> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let kitchen = kitchen_dir()?;
            crate::plugins::import_plugin_in(&kitchen, Path::new(&path))
        })
    })
    .await
    .map_err(|e| MagicError::Io(format!("Plugin task failed: {}", e)))?
}

#[tauri::command]
pub async fn delete_plugin(plugin_id: String, task_id: Option<u64>) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let kitchen = kitchen_dir()?;
            crate::plugins::delete_plugin_in(&kitchen, &plugin_id)
        })
    })
    .await
    .map_err(|e| MagicError::Io(format!("Plugin task failed: {}", e)))?
}

#[tauri::command]
pub async fn apply_plugin(
    project_name: String,
    plugin_id: String,
    task_id: Option<u64>,
) -> Result<crate::plugins::PluginApplyResult> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let kitchen = kitchen_dir()?;
            let project = project_path(&project_name)?;
            crate::plugins::apply_plugin_in(&kitchen, &project, &project_name, &plugin_id)
        })
    })
    .await
    .map_err(|e| MagicError::Io(format!("Plugin task failed: {}", e)))?
}

#[tauri::command]
pub async fn unapply_plugin(
    project_name: String,
    plugin_id: String,
    task_id: Option<u64>,
) -> Result<crate::plugins::PluginUnapplyResult> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::cancel::with_task(task_id, || {
            let project = project_path(&project_name)?;
            crate::plugins::unapply_plugin_in(&project, &plugin_id)
        })
    })
    .await
    .map_err(|e| MagicError::Io(format!("Plugin task failed: {}", e)))?
}

#[tauri::command]
pub fn cancel_task(task_id: u64) -> bool {
    crate::cancel::cancel_task(task_id)
}

#[tauri::command]
pub async fn delete_section(project_name: String, section_name: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        delete_section_blocking(project_name, section_name)
    })
    .await
    .map_err(|e| MagicError::Io(format!("Delete task failed: {}", e)))?
}

fn delete_section_blocking(project_name: String, section_name: String) -> Result<()> {
    if section_name.is_empty()
        || section_name == "."
        || section_name == ".."
        || section_name.starts_with('.')
        || section_name == crate::fs::fscontext::CONFIG_DIR
        || section_name.contains('/')
        || section_name.contains('\\')
        || section_name.contains('\0')
    {
        return Err(MagicError::ParseError(format!(
            "Invalid section name: {}",
            section_name
        )));
    }

    let project = project_path(&project_name)?;
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project '{}' not found",
            project_name
        )));
    }

    let section_dir = project.join(&section_name);
    let meta = fs::symlink_metadata(&section_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MagicError::Io(format!("Section '{}' not found", section_name))
        } else {
            MagicError::from(e)
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(MagicError::Io(format!(
            "Section '{}' is not a directory",
            section_name
        )));
    }

    crate::plugins::on_section_deleted(&project, &section_name)?;
    fs::remove_dir_all(&section_dir)?;

    let config_dir = project.join(crate::fs::fscontext::CONFIG_DIR);
    for filename in [
        format!("{}_fs_config", section_name),
        format!("{}_file_contexts", section_name),
    ] {
        let sidecar = config_dir.join(filename);
        if sidecar.is_file() {
            fs::remove_file(&sidecar)?;
        }
    }

    Ok(())
}
