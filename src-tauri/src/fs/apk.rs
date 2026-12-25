//! Работа с `.apk`: список файлов внутри архива и разбор dex в smali.
//!
//! Список содержимого берётся прямо из zip: apk — это zip, и ради того,
//! чтобы показать дерево файлов, декодировать ресурсы незачем. Smali же
//! достаётся внешним APKEditor: свой дизассемблер dex писать бессмысленно,
//! а APKEditor ещё и собирает обратно.
//!
//! Разбор кладёт дерево в `<проект>/.apk/<имя apk>/`: точка в имени
//! прячет папку от списка разделов проекта, который считает разделом
//! любую папку рядом с образами.

use crate::error::{MagicError, Result};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

/// Куда приложение разложило свои ресурсы: там лежит встроенный jar.
/// Ставится один раз при старте, [`crate::lib`] знает путь, а модуль
/// обхода — нет.
static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Имя jar среди ресурсов приложения (см. `bundle.resources`).
const BUNDLED_JAR: &str = "APKEditor.jar";

/// Куда складывается разобранный apk и чем он собирается обратно.
const WORK_DIR: &str = ".apk";

/// Папка, куда APKEditor кладёт smali каждого dex.
const SMALI_ROOT: &str = "smali";

/// Разобранная таблица ресурсов: APKEditor 1.4 кладёт её рядом с
/// ресурсами в json, и собирать apk он тоже должен в том же режиме —
/// иначе приложение соберёт таблицу заново и правки пропадут.
const TABLE_FILE: &str = "resources.arsc.json";

/// Сколько записей отдавать за раз. В apk бывает и десять тысяч файлов,
/// а список рисуется построчно.
const MAX_ENTRIES: usize = 5000;

/// Сколько результатов поиска по коду dex отдавать за раз.
const MAX_SEARCH_HITS: usize = 200;

/// Предел длины строки в результате поиска: в smali бывают длинные
/// строковые литералы, а список должен читаться.
const SEARCH_PREVIEW_CHARS: usize = 200;

/// Состояние файла на момент разбора/сборки: по нему видно, какие
/// smali правили. Лежит рядом с рабочей папкой, а не внутри неё, чтобы
/// APKEditor не принял служебный json за часть apk.
const BASELINE_DIR: &str = ".dex-baseline";

/// Карта путей APKEditor в XML-режиме: связывает исходное имя записи
/// архива с логическим путём ресурса (`res/...`) в дереве разбора.
const PATH_MAP_FILE: &str = "path-map.json";

/// Слепки XML-файлов после первого разбора: по ним видно, какие XML
/// правили, чтобы перенести только их в свежее дерево при сборке.
const XML_BASELINE_DIR: &str = ".xml-baseline";

/// Запись в списке содержимого apk.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApkEntry {
    /// Путь внутри архива, без ведущего `/`.
    pub path: String,
    /// Последний компонент пути: то, что показывается в списке.
    pub name: String,
    /// Что делать по клику: `open-dex` для dex, `open-arsc` для таблицы
    /// ресурсов, `open-xml` для XML манифеста и `res/`, `external` для
    /// остального.
    pub action: &'static str,
    pub kind: &'static str,
    pub size: u64,
    /// Разобран ли этот dex в smali (папка уже есть).
    pub smali: bool,
}

/// Один dex файла: имя в архиве, размер и папка со smali, если его
/// уже разбирали.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DexFile {
    pub name: String,
    pub size: u64,
    /// Абсолютный путь к папке со smali, если она есть.
    pub smali_dir: Option<String>,
}

/// Что получилось после разбора apk.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodeResult {
    /// Папка с разобранным apk.
    pub work_dir: String,
    /// Папки со smali по именам dex: `classes.dex` → `smali/classes`.
    pub smali_dirs: Vec<SmaliRoot>,
    /// Dex, которых в apk не оказалось: имена из запроса.
    pub missing: Vec<String>,
}

/// Папка со smali одного dex.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmaliRoot {
    pub dex: String,
    pub path: String,
}

/// Один класс внутри разобранного dex. `path` — путь файла относительно
/// корня smali этого dex (`com/example/Foo.smali`), по нему его и
/// открывает редактор.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DexClass {
    pub path: String,
    pub descriptor: String,
    pub package: String,
    pub name: String,
    pub size: u64,
}

/// Список классов dex с отметками изменённых файлов.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DexClasses {
    pub dex: String,
    pub smali_dir: String,
    pub classes: Vec<DexClass>,
    /// Классы, изменённые после разбора (или последней сборки).
    pub modified: Vec<String>,
}

/// Прочитанный smali-файл класса.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmaliFile {
    pub dex: String,
    pub class_path: String,
    pub descriptor: String,
    pub path: String,
    pub size: u64,
    pub content: String,
}

/// Найденная строка кода, класс или метод в dex.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DexSearchHit {
    pub class_path: String,
    pub descriptor: String,
    /// Что нашли: `code` (строка smali), `class` или `method`.
    pub kind: String,
    /// Простое имя класса/метода для поиска по именам; пусто для `code`.
    pub name: String,
    pub line: usize,
    pub text: String,
}

/// Результат поиска по smali текущего dex.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DexSearchResult {
    pub hits: Vec<DexSearchHit>,
    pub files_scanned: usize,
    pub truncated: bool,
}

/// Что получилось после сборки.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildResult {
    pub path: String,
    pub size: u64,
}

/// Разобранный XML-файл внутри apk: запись архива и путь к её
/// текстовой копии в XML-рабочей папке.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XmlEntry {
    pub entry: String,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: bool,
}

// ─── Список содержимого ─────────────────────────────────────────────────

/// Содержимое одной папки apk. `prefix` — путь внутри архива, пустая
/// строка означает корень.
pub fn list(apk: &Path, work: &Path, prefix: &str) -> Result<Vec<ApkEntry>> {
    if prefix.split('/').any(|part| part == "..") {
        return Err(MagicError::Io("Path is outside the apk".into()));
    }
    let prefix = clean_path(prefix);
    let file =
        fs::File::open(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;

    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Not a readable apk: {}", e)))?;

    // Каталоги в zip бывают и явными записями, и только implied — из
    // имён файлов. Собираем оба в один набор, иначе список depends от
    // того, как apk собрали.
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut files: Vec<ApkEntry> = Vec::new();

    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else {
            continue;
        };
        let name = entry.name().to_string();

        let Some(rest) = strip_inside(&name, &prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }

        if entry.is_dir() {
            if !rest.contains('/') {
                dirs.insert(rest.to_string());
            }
            continue;
        }

        let Some((head, _)) = rest.split_once('/') else {
            let full = join(&prefix, rest);
            files.push(ApkEntry {
                action: action_for(&full),
                kind: "file",
                size: entry.size(),
                smali: is_root_dex(&full) && smali_dir(work, rest).is_some(),
                name: leaf(rest),
                path: full,
            });
            continue;
        };

        // Вложенный файл: в этом списке интересует только его папка.
        if !head.contains('/') {
            dirs.insert(head.to_string());
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));

    let mut out: Vec<ApkEntry> = dirs
        .into_iter()
        .map(|dir| ApkEntry {
            action: "open",
            kind: "dir",
            name: leaf(&dir),
            path: join(&prefix, &dir),
            size: 0,
            smali: false,
        })
        .collect();

    out.extend(files);

    if out.len() > MAX_ENTRIES {
        tracing::warn!(
            "apk: {} entries in '{}', showing the first {}",
            out.len(),
            prefix,
            MAX_ENTRIES
        );
        out.truncate(MAX_ENTRIES);
    }

    Ok(out)
}

/// Содержимое одного файла из apk: нужно, чтобы убедиться, что правка
/// smali действительно попала в собранный dex.
pub fn read_file(apk: &Path, name: &str) -> Result<Vec<u8>> {
    use std::io::Read;

    let file =
        fs::File::open(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Not a readable apk: {}", e)))?;

    let mut entry = archive
        .by_name(name)
        .map_err(|_| MagicError::Io(format!("{} not found in the apk", name)))?;

    let mut buf = Vec::new();
    entry.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Читает запись apk для HEX-редактора. Размер ограничивается до
/// распаковки в память: сжатая запись может развернуться в гигабайты.
pub fn read_hex(apk: &Path, name: &str) -> Result<crate::fs::explore::HexFile> {
    use std::io::Read;

    let file =
        fs::File::open(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Not a readable apk: {}", e)))?;

    let entry = archive
        .by_name(name)
        .map_err(|_| MagicError::Io(format!("{} not found in the apk", name)))?;

    if entry.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }

    let declared = entry.size();
    if declared > crate::fs::explore::MAX_HEX_BYTES {
        return Err(crate::fs::explore::hex_size_error(declared));
    }

    // `take` на один байт больше лимита страхует и от вранья в заголовке
    // записи: helper вернёт ошибку, но память не разрастётся.
    let mut buf = Vec::with_capacity(declared.min(crate::fs::explore::MAX_HEX_BYTES) as usize);
    entry
        .take(crate::fs::explore::MAX_HEX_BYTES + 1)
        .read_to_end(&mut buf)?;

    crate::fs::explore::hex_file_from_bytes(
        leaf(name),
        apk.to_string_lossy().into_owned(),
        Some(name.to_string()),
        buf,
    )
}

/// Перезаписывает одну запись apk, сохраняя остальные без перепаковки:
/// `raw_copy_file` переносит сжатые данные как есть, а исходный файл
/// заменяется атомарно через временный архив рядом.
pub fn write_entry_bytes(apk: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let meta = fs::metadata(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;
    let source =
        fs::File::open(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;
    let mut archive = zip::ZipArchive::new(source)
        .map_err(|e| MagicError::ParseError(format!("Not a readable apk: {}", e)))?;
    let index = archive
        .index_for_name(name)
        .ok_or_else(|| MagicError::Io(format!("{} not found in the apk", name)))?;

    let comment = archive.comment().to_vec();
    let parent = apk
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| MagicError::WriteError(format!("Cannot create temporary apk: {}", e)))?;

    {
        let mut writer = zip::ZipWriter::new(tmp.as_file_mut());
        for i in 0..archive.len() {
            let entry = archive
                .by_index_raw(i)
                .map_err(|e| MagicError::ParseError(format!("Cannot read apk entry: {}", e)))?;
            if i == index {
                if entry.is_dir() {
                    return Err(MagicError::Io(format!("{} is a folder", name)));
                }
                let options = entry.options();
                drop(entry);
                writer.start_file(name, options).map_err(|e| {
                    MagicError::WriteError(format!("Cannot rewrite {}: {}", name, e))
                })?;
                writer
                    .write_all(bytes)
                    .map_err(|e| MagicError::WriteError(format!("Cannot write {}: {}", name, e)))?;
            } else {
                writer
                    .raw_copy_file(entry)
                    .map_err(|e| MagicError::ParseError(format!("Cannot copy apk entry: {}", e)))?;
            }
        }
        writer.set_raw_comment(comment.into_boxed_slice());
        writer
            .finish()
            .map_err(|e| MagicError::WriteError(format!("Cannot finish apk: {}", e)))?;
    }

    tmp.as_file().sync_all().ok();
    fs::set_permissions(tmp.path(), meta.permissions())?;
    tmp.persist(apk).map_err(|e| {
        MagicError::WriteError(format!("Cannot replace {}: {}", apk.display(), e.error))
    })?;

    tracing::info!(
        "apk: wrote {} bytes into {} entry {}",
        bytes.len(),
        apk.display(),
        name
    );
    Ok(())
}

/// Все dex файла в корне архива.
pub fn dex_files(apk: &Path, work: &Path) -> Result<Vec<DexFile>> {
    let file =
        fs::File::open(apk).map_err(|e| MagicError::Io(format!("Cannot open apk: {}", e)))?;

    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Not a readable apk: {}", e)))?;

    let mut out = Vec::new();

    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else {
            continue;
        };
        let name = entry.name().to_string();

        // Dex лежат в корне архива; вложенные одноимённые файлы — это уже
        // не dex.
        if !is_dex(&name) || name.contains('/') {
            continue;
        }

        out.push(DexFile {
            smali_dir: smali_dir(work, &name).map(|p| p.to_string_lossy().into_owned()),
            size: entry.size(),
            name,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn action_for(name: &str) -> &'static str {
    // Только корневые dex и таблица ресурсов: вложенные `assets/foo.dex`
    // не входят в apk-сборку dex, и открывать по ним редактор нечего.
    if is_root_dex(name) {
        return "open-dex";
    }
    if name.eq_ignore_ascii_case("resources.arsc") {
        return "open-arsc";
    }
    if is_xml_entry(name) {
        return "open-xml";
    }
    "external"
}

/// XML-записи, которые APKEditor разбирает в XML-режиме: манифест и
/// ресурсы `res/`. Обычные XML в `assets/` остаются корневыми файлами
/// и не обязаны быть текстом.
fn is_xml_entry(name: &str) -> bool {
    if name.contains('\\') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xml") && (lower == "androidmanifest.xml" || lower.starts_with("res/"))
}

/// Последний компонент пути внутри архива.
fn leaf(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn is_dex(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".dex")
}

fn is_root_dex(name: &str) -> bool {
    !name.contains('/') && is_dex(name)
}

// ─── Разбор в smali ─────────────────────────────────────────────────────

/// Папка, куда APKEditor раскладывает разобранный apk: всегда в корне
/// проекта, а не рядом с apk.
///
/// Рядом с apk нельзя: разделы лежат в тех же папках, что и образы, и
/// разобранный apk (`smali/`, `resources.arsc.json`, `.cache/`) уехал бы
/// в собираемый образ. Имя apk не уникально — `vendor/app.apk` и
/// `system/app.apk` встречаются в одном проекте, — поэтому в папку
/// кладётся весь путь от корня проекта.
pub fn work_dir(apk: &Path, project: &Path) -> PathBuf {
    let relative = apk.strip_prefix(project).unwrap_or(apk);
    let name = relative.to_string_lossy().replace('/', "__");

    project.join(WORK_DIR).join(name)
}

/// Папка со smali для одного dex: APKEditor раскладывает `classes.dex`
/// в `smali/classes`, `classes2.dex` — в `smali/classes2`.
pub fn smali_dir(work: &Path, dex: &str) -> Option<PathBuf> {
    let stem = Path::new(dex).file_stem()?.to_string_lossy().into_owned();
    let dir = work.join(SMALI_ROOT).join(stem);
    dir.is_dir().then_some(dir)
}

// ─── XML внутри apk ────────────────────────────────────────────────────

/// Рабочая папка XML-режима лежит рядом с JSON-разбором: в JSON-режиме
/// APKEditor держит smali и таблицу ресурсов, а в XML — текстовые XML
/// и сырой dex. Держать их в одной папке нельзя: у режимов разные
/// форматы одних и тех же файлов.
pub fn xml_work_dir(apk: &Path, project: &Path) -> PathBuf {
    xml_work_from(&work_dir(apk, project))
}

fn xml_work_from(work: &Path) -> PathBuf {
    let name = work
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "work".to_string());
    work.with_file_name(format!("{}.xml", name))
}

fn xml_baseline_path(xml_work: &Path) -> PathBuf {
    let dir = xml_work
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(XML_BASELINE_DIR);
    let name = xml_work
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "work".to_string());
    dir.join(format!("{}.json", name))
}

fn load_xml_baseline(xml_work: &Path) -> Option<BTreeMap<String, FileStamp>> {
    fs::read(xml_baseline_path(xml_work))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn write_xml_baseline(xml_work: &Path, stamps: &BTreeMap<String, FileStamp>) -> Result<()> {
    let target = xml_baseline_path(xml_work);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(stamps)
        .map_err(|e| MagicError::Io(format!("Cannot serialize XML baseline: {}", e)))?;
    fs::write(target, bytes)?;
    Ok(())
}

fn is_xml_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("xml"))
        .unwrap_or(false)
}

/// Все XML-файлы рабочей папки устойчиво отсортированы по пути внутри
/// неё. Служебные `signatures/` не трогаем: там бинарные подписи, а не
/// текст, и под расширение `.xml` они не попадают.
fn xml_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut files: Vec<(String, PathBuf)> = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file() && is_xml_file(entry.path()))
        .filter_map(|entry| {
            let path = entry.into_path();
            let key = relative_to(root, &path)?;
            Some((key, path))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// Запоминает исходные XML после разбора: дальше изменённые файлы
/// отличаются от этого слепка и переносятся в свежее дерево при сборке.
fn snapshot_xml_baselines(xml_work: &Path) -> Result<()> {
    let mut stamps: BTreeMap<String, FileStamp> = BTreeMap::new();
    for (key, path) in xml_files(xml_work) {
        crate::cancel::check()?;
        if let Some(stamp) = file_stamp(&path) {
            stamps.insert(key, stamp);
        }
    }
    write_xml_baseline(xml_work, &stamps)
}

/// Изменённые XML-файлы XML-рабочей папки. Если слепка нет, считаем
/// изменёнными все: лучше перенести лишнее, чем потерять правку.
pub fn xml_modified_files(xml_work: &Path) -> Vec<String> {
    let baseline = load_xml_baseline(xml_work);
    let mut modified = Vec::new();
    for (key, path) in xml_files(xml_work) {
        let changed = match (&baseline, file_stamp(&path)) {
            (Some(stamps), Some(stamp)) => stamps.get(&key) != Some(&stamp),
            _ => true,
        };
        if changed {
            modified.push(key);
        }
    }
    modified
}

#[derive(Debug, Deserialize)]
struct PathMapItem {
    name: String,
    alias: String,
}

fn load_path_map(xml_work: &Path) -> Vec<PathMapItem> {
    fs::read(xml_work.join(PATH_MAP_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Относительный путь внутри рабочего дерева без выхода наружу.
fn safe_relative_path(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        parts.push(part);
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn package_dirs(xml_work: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(xml_work.join("resources")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("package_") {
                let path = entry.path();
                if path.is_dir() {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

/// Находит текстовый XML-файл записи архива в дереве XML-разбора.
/// Обычные пути лежат в `resources/package_N/res/...`, переименованные
/// для обфускации — за `path-map.json`, а корневые копии — в `root/`.
fn resolve_xml_file(xml_work: &Path, entry: &str) -> Result<(PathBuf, String)> {
    let entry =
        safe_relative_path(entry).ok_or_else(|| MagicError::Io("Invalid apk entry path".into()))?;
    if !is_xml_entry(&entry) {
        return Err(MagicError::UnsupportedFormat(format!(
            "{} is not an editable XML entry",
            entry
        )));
    }

    let root = xml_work
        .canonicalize()
        .map_err(|e| MagicError::Io(format!("XML work folder is missing: {}", e)))?;
    let packages = package_dirs(&root);
    let mut candidates: Vec<PathBuf> = Vec::new();

    if entry.eq_ignore_ascii_case("AndroidManifest.xml") {
        candidates.push(root.join("AndroidManifest.xml"));
    }

    let path_map = load_path_map(&root);
    let mapped = path_map
        .iter()
        .find(|item| item.name == entry)
        .and_then(|item| safe_relative_path(&item.alias));

    if let Some(alias) = mapped {
        if let Some(rest) = alias.strip_prefix("res/") {
            for package in &packages {
                candidates.push(package.join("res").join(rest));
            }
        } else if alias != "res" {
            candidates.push(root.join("root").join(alias));
        }
    }

    if let Some(rest) = entry.strip_prefix("res/") {
        for package in &packages {
            candidates.push(package.join("res").join(rest));
        }
    }

    if !entry.eq_ignore_ascii_case("AndroidManifest.xml") {
        candidates.push(root.join("root").join(&entry));
    }

    for candidate in candidates {
        if let Ok(real) = candidate.canonicalize() {
            if real.starts_with(&root) && real.is_file() {
                let key = relative_to(&root, &real).unwrap_or_else(|| entry.replace('/', "__"));
                return Ok((real, key));
            }
        }
    }

    Err(MagicError::Io(format!(
        "XML entry was not decoded: {}",
        entry
    )))
}

/// Разбирает apk в XML-режиме с сохранением dex как есть (`-dex`):
/// иначе сборка заново скомпилирует dex и потеряет нетронутый код.
fn decode_xml_tree(jar: &Path, apk: &Path, target: &Path) -> Result<()> {
    let _ = fs::remove_dir_all(target);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    let output = match run_jar(
        jar,
        &[
            "d".to_string(),
            "-t".to_string(),
            "xml".to_string(),
            "-dex".to_string(),
            "-no-cache".to_string(),
            "-i".to_string(),
            apk.to_string_lossy().into_owned(),
            "-o".to_string(),
            target.to_string_lossy().into_owned(),
            "-f".to_string(),
        ],
    ) {
        Ok(output) => output,
        Err(err) => {
            let _ = fs::remove_dir_all(target);
            return Err(err);
        }
    };
    if !output.ok {
        let _ = fs::remove_dir_all(target);
        return Err(MagicError::ExtractError(output.message));
    }
    Ok(())
}

/// Описывает XML-запись по её файлу в рабочем дереве.
fn xml_entry_info(xml_work: &Path, entry: &str, file: &Path, key: &str) -> Result<XmlEntry> {
    let meta =
        fs::metadata(file).map_err(|e| MagicError::Io(format!("Cannot open XML file: {}", e)))?;
    let modified = match (load_xml_baseline(xml_work), file_stamp(file)) {
        (Some(stamps), Some(stamp)) => stamps.get(key) != Some(&stamp),
        _ => true,
    };
    Ok(XmlEntry {
        entry: entry.to_string(),
        path: file.to_string_lossy().into_owned(),
        name: leaf(entry),
        size: meta.len(),
        modified,
    })
}

/// Открывает XML-запись apk: при первом обращении разбирает apk в
/// отдельную XML-папку, затем возвращает путь к текстовому файлу.
pub fn open_xml<F>(apk: &Path, work: &Path, entry: &str, progress: F) -> Result<XmlEntry>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let entry =
        safe_relative_path(entry).ok_or_else(|| MagicError::Io("Invalid apk entry path".into()))?;
    let xml_work = xml_work_from(work);

    if !xml_work.is_dir() {
        let jar = jar_path()?;
        progress("Decoding XML", 10);
        if let Some(parent) = work.parent() {
            fs::create_dir_all(parent)?;
        }
        decode_xml_tree(&jar, apk, &xml_work)?;
        snapshot_xml_baselines(&xml_work)?;
    }

    let (file, key) = resolve_xml_file(&xml_work, &entry)?;
    let info = xml_entry_info(&xml_work, &entry, &file, &key)?;
    progress("Done", 100);
    Ok(info)
}

/// Возвращает XML-запись к состоянию из apk, заново разобрав его во
/// временную папку. Остальные XML-правки при этом не затрагиваются.
pub fn reset_xml<F>(apk: &Path, work: &Path, entry: &str, progress: F) -> Result<XmlEntry>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let entry =
        safe_relative_path(entry).ok_or_else(|| MagicError::Io("Invalid apk entry path".into()))?;
    let xml_work = xml_work_from(work);
    if !xml_work.is_dir() {
        return open_xml(apk, work, &entry, progress);
    }

    let jar = jar_path()?;
    let name = xml_work
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "work.xml".to_string());
    let fresh = xml_work.with_file_name(format!("{}.reset", name));
    let _ = fs::remove_dir_all(&fresh);

    progress("Restoring XML", 10);
    let outcome = (|| -> Result<XmlEntry> {
        decode_xml_tree(&jar, apk, &fresh)?;
        let (fresh_file, fresh_key) = resolve_xml_file(&fresh, &entry)?;
        let target = xml_work.join(&fresh_key);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        crate::cancel::copy_file(&fresh_file, &target)?;

        let stamp = file_stamp(&target);
        let mut baseline = load_xml_baseline(&xml_work);
        if let (Some(stamps), Some(stamp)) = (baseline.as_mut(), stamp.clone()) {
            stamps.insert(fresh_key.clone(), stamp);
            write_xml_baseline(&xml_work, stamps)?;
        } else if let Some(stamp) = stamp {
            // Слепка нет: считаем остальные XML изменёнными, но сброшенную
            // запись всё же помечаем чистой, иначе Reset XML ничего не
            // меняет в том, что попадёт в следующую сборку.
            let mut stamps = BTreeMap::new();
            for (key, path) in xml_files(&xml_work) {
                if key == fresh_key {
                    stamps.insert(key, stamp.clone());
                } else if let Some(mut other) = file_stamp(&path) {
                    other.size = other.size.wrapping_add(1);
                    stamps.insert(key, other);
                }
            }
            write_xml_baseline(&xml_work, &stamps)?;
        }

        let info = xml_entry_info(&xml_work, &entry, &target, &fresh_key)?;
        Ok(info)
    })();

    let _ = fs::remove_dir_all(&fresh);
    match outcome {
        Ok(info) => {
            progress("Done", 100);
            Ok(info)
        }
        Err(err) => Err(err),
    }
}

// ─── Редактор классов dex ─────────────────────────────────────────────

/// Слепок файла smali, чтобы отличать правки от исходного разбора.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    size: u64,
    modified: Option<u64>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64);
    Some(FileStamp {
        size: meta.len(),
        modified,
    })
}

/// `smali/classes/com/foo/Bar.smali` относительно корня разбора (work).
fn relative_to(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn baseline_path(work: &Path) -> PathBuf {
    let dir = work
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(BASELINE_DIR);
    let name = work
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "work".to_string());
    dir.join(format!("{}.json", name))
}

fn load_baseline(work: &Path) -> BTreeMap<String, FileStamp> {
    fs::read(baseline_path(work))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Запоминает текущее состояние всех smali после разбора или сборки:
/// с этого момента файлы считаются чистыми.
fn snapshot_baselines(work: &Path) -> Result<()> {
    let root = work.join(SMALI_ROOT);
    let mut stamps: BTreeMap<String, FileStamp> = BTreeMap::new();

    if root.is_dir() {
        for entry in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            crate::cancel::check()?;
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.path().extension().and_then(|ext| ext.to_str()) != Some("smali") {
                continue;
            }
            let Some(key) = relative_to(work, entry.path()) else {
                continue;
            };
            if let Some(stamp) = file_stamp(entry.path()) {
                stamps.insert(key, stamp);
            }
        }
    }

    let target = baseline_path(work);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(&stamps)
        .map_err(|e| MagicError::Io(format!("Cannot serialize dex baseline: {}", e)))?;
    fs::write(target, bytes)?;
    Ok(())
}

fn ensure_dex_name(dex: &str) -> Result<()> {
    if dex.is_empty()
        || dex.contains('/')
        || dex.contains('\\')
        || dex == "."
        || dex == ".."
        || Path::new(dex).file_name().is_none()
    {
        return Err(MagicError::Io("Invalid dex name".into()));
    }
    Ok(())
}

fn decoded_smali_dir(work: &Path, dex: &str) -> Result<PathBuf> {
    ensure_dex_name(dex)?;
    smali_dir(work, dex).ok_or_else(|| MagicError::Io(format!("{} is not decoded yet", dex)))
}

/// Описание класса из относительного пути файла: `com/foo/Bar.smali`
/// превращается в `Lcom/foo/Bar;`.
fn descriptor_for(class_path: &str) -> Option<(String, String, String)> {
    let without_ext = class_path.strip_suffix(".smali")?;
    if without_ext.is_empty() {
        return None;
    }
    let (package, name) = match without_ext.rsplit_once('/') {
        Some((prefix, name)) => (prefix.replace('/', "."), name.to_string()),
        None => (String::new(), without_ext.to_string()),
    };
    Some((format!("L{};", without_ext), package, name))
}

/// Список классов одного dex. Классы берутся из имён файлов smali:
/// содержимое читать не нужно, поэтому даже большой dex перечисляется
/// быстро.
pub fn dex_classes(work: &Path, dex: &str) -> Result<DexClasses> {
    let root = decoded_smali_dir(work, dex)?;
    let baseline = load_baseline(work);
    let mut classes = Vec::new();
    let mut modified = Vec::new();

    for entry in walkdir::WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();

        if path.extension().and_then(|ext| ext.to_str()) != Some("smali") {
            continue;
        }
        let Some(class_path) = relative_to(&root, path) else {
            continue;
        };
        let Some((descriptor, package, name)) = descriptor_for(&class_path) else {
            continue;
        };

        if let Some(key) = relative_to(work, path) {
            if let Some(base) = baseline.get(&key) {
                if file_stamp(path).as_ref() != Some(base) {
                    modified.push(class_path.clone());
                }
            }
        }

        classes.push(DexClass {
            path: class_path,
            descriptor,
            package,
            name,
            size: entry.metadata().map(|meta| meta.len()).unwrap_or(0),
        });
    }

    classes.sort_by(|a, b| a.descriptor.cmp(&b.descriptor));
    modified.sort();

    Ok(DexClasses {
        dex: dex.to_string(),
        smali_dir: root.to_string_lossy().into_owned(),
        classes,
        modified,
    })
}

/// Проверяет, что путь класса не выходит из папки smali этого dex, и
/// возвращает сам файл.
fn resolve_class_file(work: &Path, dex: &str, class_path: &str) -> Result<(PathBuf, String)> {
    let root = decoded_smali_dir(work, dex)?;
    let class_path = class_path.trim();

    if class_path.is_empty()
        || !class_path.ends_with(".smali")
        || class_path.contains('\\')
        || class_path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(MagicError::Io("Invalid class path".into()));
    }

    let root_real = root
        .canonicalize()
        .map_err(|e| MagicError::Io(format!("Cannot open smali folder: {}", e)))?;
    let real = root
        .join(class_path)
        .canonicalize()
        .map_err(|_| MagicError::Io(format!("Class not found in {}: {}", dex, class_path)))?;

    if !real.starts_with(&root_real) || !real.is_file() {
        return Err(MagicError::Io(format!(
            "Class not found in {}: {}",
            dex, class_path
        )));
    }

    Ok((real, class_path.to_string()))
}

/// Читает smali-файл класса.
pub fn read_class(work: &Path, dex: &str, class_path: &str) -> Result<SmaliFile> {
    let (file, class_path) = resolve_class_file(work, dex, class_path)?;
    let text = crate::fs::explore::read_text(&file)?;
    let (descriptor, _, _) =
        descriptor_for(&class_path).ok_or_else(|| MagicError::Io("Invalid class path".into()))?;

    Ok(SmaliFile {
        dex: dex.to_string(),
        class_path,
        descriptor,
        path: file.to_string_lossy().into_owned(),
        size: text.size,
        content: text.content,
    })
}

/// Сохраняет smali-файл класса на месте. Сборка в apk запускается
/// отдельно, кнопкой Build apk.
pub fn write_class(work: &Path, dex: &str, class_path: &str, content: &str) -> Result<()> {
    let (file, _) = resolve_class_file(work, dex, class_path)?;
    crate::fs::explore::write_text(&file, content)
}

fn preview_text(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Все smali-файлы dex в устойчивом порядке путей: путь относительно
/// корня smali и абсолютный путь файла.
fn smali_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut files: Vec<(String, PathBuf)> = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|ext| ext.to_str()) == Some("smali")
        })
        .filter_map(|entry| {
            let key = relative_to(root, entry.path())?;
            Some((key, entry.into_path()))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// Поиск строки по всем smali-файлам одного dex. Нужен, чтобы найти
/// строку, метод или поле, не перебирая классы в списке по одному.
pub fn search(work: &Path, dex: &str, query: &str) -> Result<DexSearchResult> {
    let root = decoded_smali_dir(work, dex)?;
    let needle = query.trim().to_lowercase();

    if needle.is_empty() {
        return Ok(DexSearchResult {
            hits: Vec::new(),
            files_scanned: 0,
            truncated: false,
        });
    }

    let files = smali_files(&root);
    let mut hits = Vec::new();
    let mut files_scanned = 0usize;

    for (class_path, path) in &files {
        files_scanned += 1;
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let descriptor = descriptor_for(class_path)
            .map(|(descriptor, _, _)| descriptor)
            .unwrap_or_default();

        for (index, line) in content.lines().enumerate() {
            if !line.to_lowercase().contains(&needle) {
                continue;
            }

            hits.push(DexSearchHit {
                class_path: class_path.clone(),
                descriptor: descriptor.clone(),
                kind: "code".into(),
                name: String::new(),
                line: index + 1,
                text: preview_text(line, SEARCH_PREVIEW_CHARS),
            });

            if hits.len() >= MAX_SEARCH_HITS {
                return Ok(DexSearchResult {
                    hits,
                    files_scanned,
                    truncated: true,
                });
            }
        }
    }

    Ok(DexSearchResult {
        hits,
        files_scanned,
        truncated: false,
    })
}

/// Насколько имя подходит под запрос: 0 — точное совпадение имени,
/// 1 — имя начинается с запроса, 2 — запрос внутри имени,
/// 3 — запрос внутри пути или сигнатуры (пакет, параметры метода).
fn name_match_rank(needle: &str, name: &str, extra: &str) -> Option<u8> {
    if name == needle {
        Some(0)
    } else if name.starts_with(needle) {
        Some(1)
    } else if name.contains(needle) {
        Some(2)
    } else if extra.contains(needle) {
        Some(3)
    } else {
        None
    }
}

/// Имя метода из объявления после `.method`: `public static main(...)V`
/// → `main`. Возвращает `None`, если строку не разобрать.
fn method_name(declaration: &str) -> Option<&str> {
    let open = declaration.find('(')?;
    declaration[..open].split_whitespace().last()
}

/// Поиск по именам классов и методов dex. В отличие от [`search`] здесь
/// не ищутся вызовы и произвольные строки: результатом становятся сами
/// объявления `.class` и `.method`, чтобы сразу перейти к нужному месту.
pub fn search_names(work: &Path, dex: &str, query: &str) -> Result<DexSearchResult> {
    let root = decoded_smali_dir(work, dex)?;
    let needle = query.trim().to_lowercase();

    if needle.is_empty() {
        return Ok(DexSearchResult {
            hits: Vec::new(),
            files_scanned: 0,
            truncated: false,
        });
    }

    let files = smali_files(&root);
    // Точные совпадения идут раньше частичных, а внутри одного ранга
    // сохраняется порядок путей.
    let mut buckets: [Vec<DexSearchHit>; 4] = Default::default();
    let mut files_scanned = 0usize;
    let mut total_matches = 0usize;

    for (class_path, path) in &files {
        files_scanned += 1;
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let Some((descriptor, _package, class_name)) = descriptor_for(class_path) else {
            continue;
        };

        let stem = class_path.strip_suffix(".smali").unwrap_or(class_path);
        let class_extra = format!(
            "{} {} {}",
            descriptor.to_lowercase(),
            stem.to_lowercase(),
            stem.replace('/', ".").to_lowercase()
        );
        let class_rank = name_match_rank(&needle, &class_name.to_lowercase(), &class_extra);

        let mut class_line: Option<(usize, String)> = None;
        let mut methods: Vec<(u8, usize, String, String)> = Vec::new();

        for (index, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if class_line.is_none()
                && trimmed
                    .strip_prefix(".class")
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            {
                class_line = Some((index + 1, preview_text(trimmed, SEARCH_PREVIEW_CHARS)));
            }

            let Some(rest) = trimmed.strip_prefix(".method") else {
                continue;
            };
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            let declaration = rest.trim();
            let Some(name) = method_name(declaration) else {
                continue;
            };
            let declaration_lower = trimmed.to_lowercase();
            let Some(rank) = name_match_rank(&needle, &name.to_lowercase(), &declaration_lower)
            else {
                continue;
            };
            methods.push((
                rank,
                index + 1,
                name.to_string(),
                preview_text(trimmed, SEARCH_PREVIEW_CHARS),
            ));
        }

        if let Some(rank) = class_rank {
            let (line, text) = class_line.unwrap_or_else(|| {
                (
                    1,
                    preview_text(&format!(".class {}", descriptor), SEARCH_PREVIEW_CHARS),
                )
            });
            total_matches += 1;
            if buckets[rank as usize].len() < MAX_SEARCH_HITS {
                buckets[rank as usize].push(DexSearchHit {
                    class_path: class_path.clone(),
                    descriptor: descriptor.clone(),
                    kind: "class".into(),
                    name: class_name.clone(),
                    line,
                    text,
                });
            }
        }

        for (rank, line, name, text) in methods {
            total_matches += 1;
            if buckets[rank as usize].len() < MAX_SEARCH_HITS {
                buckets[rank as usize].push(DexSearchHit {
                    class_path: class_path.clone(),
                    descriptor: descriptor.clone(),
                    kind: "method".into(),
                    name,
                    line,
                    text,
                });
            }
        }
    }

    let mut hits: Vec<DexSearchHit> = Vec::new();
    for bucket in buckets {
        hits.extend(bucket);
    }
    hits.truncate(MAX_SEARCH_HITS);
    let truncated = total_matches > hits.len();

    Ok(DexSearchResult {
        hits,
        files_scanned,
        truncated,
    })
}

/// Разбирает apk в smali. Декодируется весь apk целиком — APKEditor не
/// умеет разбирать выбранные dex по одному, — но в ответе лежат только
/// те папки, которые просили.
pub fn disassemble<F>(
    apk: &Path,
    work: &Path,
    dexes: &[String],
    progress: F,
) -> Result<DecodeResult>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }
    if dexes.is_empty() {
        return Err(MagicError::Io("Select at least one dex file".into()));
    }

    let jar = jar_path()?;

    // Уже разобранный apk переразбираем только если smali нет: полный
    // decode большого apk занимает десятки секунд, а правки пользователя
    // лежат именно в папке smali.
    let missing_dirs: Vec<String> = dexes
        .iter()
        .filter(|dex| smali_dir(work, dex).is_none())
        .cloned()
        .collect();

    if !missing_dirs.is_empty() {
        progress("Decoding apk", 5);
        fs::create_dir_all(work.parent().unwrap_or(Path::new(".")))?;

        let output = run_jar(
            &jar,
            &[
                "d".to_string(),
                "-t".to_string(),
                "json".to_string(),
                "-i".to_string(),
                apk.to_string_lossy().into_owned(),
                "-o".to_string(),
                work.to_string_lossy().into_owned(),
                "-f".to_string(),
            ],
        )?;

        if !output.ok {
            return Err(MagicError::ExtractError(output.message));
        }

        // Запоминаем исходные smali как чистые: дальше по разнице с
        // этим слепком редактор показывает изменённые классы.
        let _ = snapshot_baselines(work);
    }

    let mut smali_dirs = Vec::new();
    let mut missing = Vec::new();

    for dex in dexes {
        match smali_dir(work, dex) {
            Some(dir) => smali_dirs.push(SmaliRoot {
                dex: dex.clone(),
                path: dir.to_string_lossy().into_owned(),
            }),
            None => missing.push(dex.clone()),
        }
    }

    progress("Done", 100);

    Ok(DecodeResult {
        work_dir: work.to_string_lossy().into_owned(),
        smali_dirs,
        missing,
    })
}

/// Был ли apk разобран в обычной (JSON) рабочей папке.
fn is_decoded(work: &Path) -> bool {
    work.join("AndroidManifest.xml.json").is_file()
        || work.join("AndroidManifest.xml").is_file()
        || work.join("resources").join(TABLE_FILE).is_file()
        || work.join("res-json").is_dir()
        || work.join(SMALI_ROOT).is_dir()
}

/// Собирает apk обратно и заменяет исходный файл. Сборка идёт во
/// временный файл рядом: упавший build не должен оставить после себя
/// битый apk.
pub fn build<F>(apk: &Path, work: &Path, progress: F) -> Result<BuildResult>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let decoded = is_decoded(work);
    let xml_work = xml_work_from(work);
    let xml_edits = if xml_work.is_dir() {
        xml_modified_files(&xml_work)
    } else {
        Vec::new()
    };

    if !decoded && xml_edits.is_empty() {
        return Err(MagicError::Io(
            "This apk was never decoded — there is nothing to build".into(),
        ));
    }

    let jar = jar_path()?;
    if xml_edits.is_empty() {
        return build_only(apk, work, &jar, progress);
    }
    build_with_xml(apk, work, &xml_work, &xml_edits, decoded, &jar, progress)
}

/// Обычная сборка: smali и таблица ресурсов из JSON-режима.
fn build_only<F>(apk: &Path, work: &Path, jar: &Path, progress: F) -> Result<BuildResult>
where
    F: Fn(&str, u8),
{
    let scratch = work.parent().unwrap_or(Path::new(".")).join(format!(
        "{}.rebuild.apk",
        work.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));

    // APKEditor печатает стадии сборки в stdout; читаем их по мере
    // появления, чтобы полоса прогресса двигалась, а не стояла на 10%.
    let last = Cell::new(0u8);
    let report = |stage: &str, percent: u8| {
        let percent = percent.min(100).max(last.get());
        last.set(percent);
        progress(stage, percent);
    };

    report("Preparing build", 2);
    let args = build_args(work, &scratch);
    let output = match run_jar_streaming(jar, &args, |line| {
        if let Some((stage, percent)) = build_stage(line) {
            report(stage, percent);
        }
    }) {
        Ok(output) => output,
        Err(err) => {
            let _ = fs::remove_file(&scratch);
            return Err(err);
        }
    };

    if !output.ok {
        let _ = fs::remove_file(&scratch);
        return Err(MagicError::WriteError(output.message));
    }

    report("Saving apk", 98);
    // Перенос через rename: исходный файл заменяется целиком, и
    // читатели apk не увидят его наполовину переписанным.
    fs::rename(&scratch, apk)?;

    // Внесённые правки теперь внутри apk: для редактора они больше не
    // «изменённые», иначе после сборки список врал бы.
    let _ = snapshot_baselines(work);
    let size = fs::metadata(apk).map(|m| m.len()).unwrap_or(0);
    report("Done", 100);

    tracing::info!("apk rebuilt: {} ({} bytes)", apk.display(), size);
    Ok(BuildResult {
        path: apk.to_string_lossy().into_owned(),
        size,
    })
}

/// Сборка с XML-правками: сначала собирается JSON-дерево (smali и
/// ресурсы), затем из промежуточного apk заново разбирается свежее
/// XML-дерево, в него переносятся только изменённые XML, и уже оно
/// собирается в итоговый apk. Так правки XML не затирают smali и
/// таблицу ресурсов и наоборот.
fn build_with_xml<F>(
    apk: &Path,
    work: &Path,
    xml_work: &Path,
    xml_edits: &[String],
    decoded: bool,
    jar: &Path,
    progress: F,
) -> Result<BuildResult>
where
    F: Fn(&str, u8),
{
    let parent = work.parent().unwrap_or(Path::new("."));
    let name = work
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let scratch = parent.join(format!("{}.rebuild.apk", name));
    let intermediate = parent.join(format!("{}.merge-base.apk", name));
    let fresh_xml = parent.join(format!("{}.merge-xml", name));
    let _ = fs::remove_file(&intermediate);
    let _ = fs::remove_dir_all(&fresh_xml);

    let last = Cell::new(0u8);
    let report = |stage: &str, percent: u8| {
        let percent = percent.min(100).max(last.get());
        last.set(percent);
        progress(stage, percent);
    };

    let outcome: Result<()> = (|| {
        let base_apk = if decoded {
            report("Building resources and dex", 2);
            let args = build_args(work, &intermediate);
            let output = run_jar_streaming(jar, &args, |line| {
                if let Some((stage, percent)) = build_stage(line) {
                    let mapped = 2 + (percent.min(97) as u16 * 42 / 100) as u8;
                    report(stage, mapped);
                }
            })?;
            if !output.ok {
                return Err(MagicError::WriteError(output.message));
            }
            intermediate.as_path()
        } else {
            apk
        };

        report("Decoding XML tree", 46);
        decode_xml_tree(jar, base_apk, &fresh_xml)?;

        for relative in xml_edits {
            crate::cancel::check()?;
            let source = xml_work.join(relative);
            if !source.is_file() {
                continue;
            }
            let target = fresh_xml.join(relative);
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir)?;
            }
            crate::cancel::copy_file(&source, &target)?;
        }

        report("Building apk from XML", 52);
        let args = vec![
            "b".to_string(),
            "-t".to_string(),
            "xml".to_string(),
            "-i".to_string(),
            fresh_xml.to_string_lossy().into_owned(),
            "-o".to_string(),
            scratch.to_string_lossy().into_owned(),
            "-f".to_string(),
        ];
        let output = run_jar_streaming(jar, &args, |line| {
            if let Some((stage, percent)) = build_stage(line) {
                let clamped = percent.clamp(4, 97) as u16;
                let mapped = 52 + ((clamped - 4) * 45 / 93) as u8;
                report(stage, mapped);
            }
        })?;
        if !output.ok {
            return Err(MagicError::WriteError(output.message));
        }

        report("Saving apk", 98);
        fs::rename(&scratch, apk)?;
        if decoded {
            let _ = snapshot_baselines(work);
        }
        Ok(())
    })();

    let _ = fs::remove_file(&intermediate);
    let _ = fs::remove_dir_all(&fresh_xml);
    if let Err(err) = outcome {
        let _ = fs::remove_file(&scratch);
        return Err(err);
    }

    let size = fs::metadata(apk).map(|m| m.len()).unwrap_or(0);
    report("Done", 100);
    tracing::info!(
        "apk rebuilt with XML edits: {} ({} bytes)",
        apk.display(),
        size
    );
    Ok(BuildResult {
        path: apk.to_string_lossy().into_owned(),
        size,
    })
}

/// Аргументы сборки. Режим json нужен только если разбор был в json:
/// apk, разобранный старой версией в xml, собирается как есть.
fn build_args(work: &Path, scratch: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec!["b".into()];

    if work.join("resources").join(TABLE_FILE).is_file()
        || work.join("res-json").is_dir()
        || work.join("AndroidManifest.xml.json").is_file()
    {
        args.push("-t".into());
        args.push("json".into());
    }

    args.push("-i".into());
    args.push(work.to_string_lossy().into_owned());
    args.push("-o".into());
    args.push(scratch.to_string_lossy().into_owned());
    args.push("-f".into());
    args
}

/// Где лежит разобранная таблица ресурсов. Разбор при этом запускается,
/// если apk ещё не открывали: без него править таблицу нечем.
pub fn resources_table<F>(apk: &Path, work: &Path, progress: F) -> Result<PathBuf>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let table = work.join("resources").join(TABLE_FILE);

    if table.is_file() {
        return Ok(table);
    }

    let jar = jar_path()?;
    let had_smali = work.join(SMALI_ROOT).is_dir();
    progress("Decoding resources", 10);
    fs::create_dir_all(work.parent().unwrap_or(Path::new(".")))?;

    let output = run_jar(
        &jar,
        &[
            "d".to_string(),
            "-t".to_string(),
            "json".to_string(),
            "-i".to_string(),
            apk.to_string_lossy().into_owned(),
            "-o".to_string(),
            work.to_string_lossy().into_owned(),
            "-f".to_string(),
        ],
    )?;

    if !output.ok {
        return Err(MagicError::ExtractError(output.message));
    }

    if !had_smali {
        let _ = snapshot_baselines(work);
    }

    if !table.is_file() {
        return Err(MagicError::Io(
            "This apk has no resources table to edit".into(),
        ));
    }

    progress("Done", 100);
    Ok(table)
}

/// Восстанавливает только JSON-таблицу из исходного apk. Это нужно, если
/// старый редактор сохранил повреждённый entry: декодирование идёт в
/// отдельную временную папку, поэтому уже изменённый smali не затирается.
pub fn reset_resources_table<F>(apk: &Path, work: &Path, progress: F) -> Result<PathBuf>
where
    F: Fn(&str, u8),
{
    if !apk.is_file() {
        return Err(MagicError::Io("Apk not found".into()));
    }

    let jar = jar_path()?;
    let reset = work.parent().unwrap_or(Path::new(".")).join(format!(
        "{}.resources-reset",
        work.file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default(),
    ));
    let _ = fs::remove_dir_all(&reset);
    progress("Restoring resources", 10);

    let output = match run_jar(
        &jar,
        &[
            "d".to_string(),
            "-t".to_string(),
            "json".to_string(),
            "-i".to_string(),
            apk.to_string_lossy().into_owned(),
            "-o".to_string(),
            reset.to_string_lossy().into_owned(),
            "-f".to_string(),
        ],
    ) {
        Ok(output) => output,
        Err(err) => {
            let _ = fs::remove_dir_all(&reset);
            return Err(err);
        }
    };
    if !output.ok {
        let _ = fs::remove_dir_all(&reset);
        return Err(MagicError::ExtractError(output.message));
    }

    let fresh = reset.join("resources").join(TABLE_FILE);
    if !fresh.is_file() {
        let _ = fs::remove_dir_all(&reset);
        return Err(MagicError::Io(
            "This apk has no resources table to restore".into(),
        ));
    }

    let table = work.join("resources").join(TABLE_FILE);
    fs::create_dir_all(table.parent().unwrap_or(work))?;
    crate::cancel::copy_file(&fresh, &table)?;
    let _ = fs::remove_dir_all(&reset);
    progress("Done", 100);
    Ok(table)
}

// ─── APKEditor ──────────────────────────────────────────────────────────

/// Папка с ресурсами приложения: jar лежит рядом с программой после
/// установки и в папке сборки при запуске из исходников.
pub fn set_resource_dir(dir: PathBuf) {
    let _ = RESOURCE_DIR.set(dir);
}

/// Путь к jar с APKEditor. Встроенный в приложение берётся по умолчанию,
/// а всё, что переопределяет его, проверяется раньше: переменная
/// окружения и файл, выбранный пользователем, нужны для того, чтобы
/// обновить jar без пересборки.
pub fn jar_path() -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(custom) = std::env::var_os("MAGICKITCHEN_APKEDITOR") {
        candidates.push(PathBuf::from(custom));
    }
    candidates.push(saved_jar_path());

    if let Some(dir) = RESOURCE_DIR.get() {
        candidates.push(dir.join(BUNDLED_JAR));
    }
    if let Some(tools) = kitchen_tools_dir() {
        candidates.push(tools.join(BUNDLED_JAR));
    }

    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Ok(found);
    }

    Err(MagicError::Io(
        "APKEditor.jar not found. Set MAGICKITCHEN_APKEDITOR or pick the jar in the dialog.".into(),
    ))
}

/// Есть ли jar: интерфейс спрашивает это до того, как показывать кнопки.
pub fn jar_available() -> Option<PathBuf> {
    jar_path().ok()
}

/// Помнит путь, выбранный пользователем: окружение у него не настроено,
/// а каждый раз искать jar в файловом диалоге — тоже работа.
pub fn remember_jar(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Err(MagicError::Io("File not found".into()));
    }

    let target = jar_settings_path()?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    fs::write(&target, path.to_string_lossy().as_bytes())?;
    tracing::info!("apkeditor: using {}", path.display());
    Ok(())
}

fn saved_jar_path() -> PathBuf {
    jar_settings_path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| PathBuf::from(s.trim()))
        .unwrap_or_default()
}

fn jar_settings_path() -> Result<PathBuf> {
    Ok(crate::commands::kitchen_dir()?.join("apkeditor.json"))
}

fn kitchen_tools_dir() -> Option<PathBuf> {
    Some(crate::commands::kitchen_dir().ok()?.join("tools"))
}

/// Запуск jar: `java -jar <jar> <args>`. Jar сам пишет ход работы в
/// stdout, поэтому его вывод и становится сообщением об ошибке.
pub(crate) fn run_jar(jar: &Path, args: &[String]) -> Result<JarOutput> {
    let mut cmd = Command::new("java");
    cmd.arg("-jar").arg(jar).args(args);
    let output = crate::cancel::run_captured(&mut cmd, |e| {
        MagicError::Io(format!(
            "Cannot run java ({}). Install a JRE to edit dex files.",
            e
        ))
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(jar_output(output.status, &stdout, &stderr, args))
}

/// Запускает jar и отдаёт каждую строку лога (`stderr`, куда APKEditor
/// пишет этапы `[BUILD] ...`) в `on_line` по мере появления. Без чтения
/// на лету полоса прогресса стояла бы до конца процесса.
pub(crate) fn run_jar_streaming<F>(jar: &Path, args: &[String], mut on_line: F) -> Result<JarOutput>
where
    F: FnMut(&str),
{
    let token = crate::cancel::current_token();
    if let Some(token) = &token {
        token.check()?;
    }
    let mut child = Command::new("java")
        .arg("-jar")
        .arg(jar)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            MagicError::Io(format!(
                "Cannot run java ({}). Install a JRE to edit dex files.",
                e
            ))
        })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // stdout вычитывается отдельным потоком: иначе заполненная труба
    // заблокирует Java. stderr тоже читается в потоке и шлёт строки
    // через канал, чтобы текущий поток мог опрашивать отмену, даже
    // когда Java молчит.
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let stderr_reader = std::thread::spawn(move || {
        if let Some(pipe) = stderr {
            for chunk in BufReader::new(pipe).split(b'\n') {
                let Ok(bytes) = chunk else { break };
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim_end_matches('\r').to_string();
                if line_tx.send(text).is_err() {
                    break;
                }
            }
        }
    });

    let mut stderr_lines = Vec::new();
    let mut stderr_closed = false;
    let status = loop {
        if let Some(token) = &token {
            if token.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                drop(line_rx);
                let _ = stderr_reader.join();
                let _ = stdout_reader.join();
                return Err(crate::cancel::cancelled());
            }
        }
        if !stderr_closed {
            match line_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(line) => {
                    on_line(&line);
                    stderr_lines.push(line);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => stderr_closed = true,
            }
        }
        if stderr_closed {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stderr_reader.join();
                    let _ = stdout_reader.join();
                    return Err(MagicError::Io(format!("Cannot wait for java ({}).", e)));
                }
            }
        }
    };
    let _ = stderr_reader.join();
    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = stderr_lines.join("\n");
    Ok(jar_output(status, &stdout, &stderr, args))
}

/// Разбирает вывод APKEditor в результат запуска: ошибки показываем
/// последними содержательными строками без кадров Java-стека.
fn jar_output(status: ExitStatus, stdout: &str, stderr: &str, args: &[String]) -> JarOutput {
    let ok = status.success();
    let message = if ok {
        String::new()
    } else {
        // APKEditor печатает ошибку и след Java-стека в stderr. След
        // занимает больше места, чем сама причина, поэтому в сообщение
        // попадают только строки без `\tat ` — иначе пользователь увидит
        // последние кадры стека и не поймёт, что сломалось.
        let tail: Vec<String> = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .filter(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with("\tat ")
            })
            .take(6)
            .map(|line| line.trim().to_string())
            .collect();

        if tail.is_empty() {
            format!("APKEditor exited with {}", status)
        } else {
            tail.into_iter().rev().collect::<Vec<String>>().join("\n")
        }
    };

    tracing::info!(
        "apkeditor {} -> {}{}",
        args.first().map(String::as_str).unwrap_or("?"),
        if ok { "ok" } else { "failed" },
        if ok {
            String::new()
        } else {
            format!(": {}", message)
        }
    );

    JarOutput { ok, message }
}

/// Этап сборки apk по строке лога APKEditor. Своего числового прогресса
/// APKEditor не отдаёт, но печатает этапы по порядку; сопоставляем их с
/// процентами полосы. Незнакомые строки пропускаем — они не должны
/// двигать прогресс назад.
pub(crate) fn build_stage(line: &str) -> Option<(&'static str, u8)> {
    let message = line.split_once("[BUILD] ")?.1.trim();

    let stage = match message {
        m if m.starts_with("Scanning JSON directory")
            || m.starts_with("Scanning XML directory") =>
        {
            ("Preparing build", 4)
        }
        m if m.starts_with("Scanning:") => ("Scanning decoded files", 6),
        m if m.starts_with("Building as single json") => ("Reading resource table", 8),
        m if m.starts_with("Initializing android framework")
            || m.starts_with("Loading android framework") =>
        {
            ("Loading Android framework", 10)
        }
        m if m.starts_with("Initialized framework") => ("Android framework ready", 13),
        m if m.starts_with("Set main package id")
            || m.starts_with("Main package id initialized") =>
        {
            ("Resolving package", 15)
        }
        m if m.starts_with("Encoding attrs") => ("Encoding attributes", 17),
        m if m.starts_with("Encoding values") => ("Encoding resources", 20),
        m if m.starts_with("Scan:") => ("Scanning resource files", 24),
        m if m.starts_with("Scanned ") => ("Scanned resource files", 28),
        m if m.starts_with("Add manifest") => ("Adding manifest", 31),
        m if m.starts_with("Building dex") => ("Building dex", 34),
        m if m.starts_with('(') => {
            return dex_build_stage(m).map(|percent| ("Building dex", percent));
        }
        m if m.starts_with("Scanning root directory") => ("Scanning files", 58),
        m if m.starts_with("Restoring original file paths") => ("Restoring file paths", 62),
        m if m.starts_with("Loading signatures") => ("Loading signatures", 65),
        m if m.starts_with("Sorting files") => ("Sorting files", 68),
        m if m.starts_with("Refreshing resource table") => ("Rebuilding resource table", 72),
        m if m.starts_with("TableBlock:") => ("Resource table ready", 78),
        m if m.starts_with("Applying:") => ("Applying build settings", 79),
        m if m.starts_with("Writing apk") => ("Writing apk", 82),
        m if m.starts_with("Buffering compress changed files") => ("Compressing files", 86),
        m if m.starts_with("Writing files") => ("Writing files", 91),
        m if m.starts_with("Writing signature block") => ("Signing apk", 95),
        m if m.starts_with("Saved to") => ("Finalizing apk", 97),
        _ => return None,
    };
    Some(stage)
}

/// `(1/3) Smali<INTERNAL>: classes.dex` — APKEditor сообщает, какой dex
/// собирается. Кэшированный dex уже готов, поэтому его доля сразу
/// засчитывается; компилируемый только начинается.
fn dex_build_stage(message: &str) -> Option<u8> {
    let inner = message.strip_prefix('(')?;
    let (fraction, rest) = inner.split_once(") ")?;
    let (index, total) = fraction.split_once('/')?;
    let index: u32 = index.parse().ok()?;
    let total: u32 = total.parse().ok()?;
    if total == 0 || index == 0 || index > total {
        return None;
    }

    let completed = if rest.contains("Cached:") {
        index
    } else {
        index - 1
    };
    // 34% — начало сборки dex, 56% — её конец; дальше идёт обход
    // корня архива (58%).
    let percent = 34 + (22 * completed) / total;
    Some(percent as u8)
}

pub(crate) struct JarOutput {
    pub(crate) ok: bool,
    pub(crate) message: String,
}

// ─── Пути ───────────────────────────────────────────────────────────────

/// Путь внутри архива: у корня нет ведущего слэша, у вложенного есть.
fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", prefix, name)
    }
}

/// Путь внутри архива без ведущих и повторных слэшей. `..` не чистится,
/// а отвергается вызывающим: из apk нельзя выйти наружу, и молча
/// показать вместо этого корень архива было бы худшей подменой.
fn clean_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());

    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(part);
    }

    out
}

/// Остаток имени записи внутри папки архива. Разделитель отрезается
/// вместе с префиксом: иначе остаток начинался бы со `/`, и первая же
/// папка называлась бы `/values`.
fn strip_inside<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return Some(name);
    }

    let rest = name.strip_prefix(prefix)?;
    rest.strip_prefix('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Минимальный apk: zip с парой файлов и одним dex. Настоящий dex не
    /// нужен — проверяем только чтение архива.
    fn test_apk() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let apk = dir.path().join("app.apk");

        let mut zip = zip::ZipWriter::new(fs::File::create(&apk).unwrap());
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();

        for name in [
            "AndroidManifest.xml",
            "classes.dex",
            "classes2.dex",
            "res/values/strings.xml",
            "res/drawable/icon.png",
            "lib/arm64-v8a/libapp.so",
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(b"x").unwrap();
        }
        zip.add_directory("res/empty/", options).unwrap();
        zip.set_raw_comment(b"test apk comment".to_vec().into_boxed_slice());
        zip.finish().unwrap();

        (dir, apk)
    }

    /// В корне видны файлы и папки, вложенные файлы не поднимаются в
    /// верхний уровень.
    #[test]
    fn lists_root_of_apk() {
        let (_dir, apk) = test_apk();
        let project = apk.parent().unwrap().to_path_buf();
        let work = work_dir(&apk, &project);

        let entries = list(&apk, &work, "").unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();

        assert_eq!(
            names,
            vec![
                "lib",
                "res",
                "AndroidManifest.xml",
                "classes.dex",
                "classes2.dex",
            ]
        );
        let root_res = entries.clone();
        assert_eq!(entries[0].kind, "dir");

        // Без имён список apk был бы полем иконок без подписей.
        for entry in &entries {
            assert_eq!(
                entry.name,
                entry.path.rsplit('/').next().unwrap(),
                "{}",
                entry.path
            );
        }

        let dex = entries.iter().find(|e| e.path == "classes.dex").unwrap();
        assert_eq!(dex.action, "open-dex", "по клику на dex открываем smali");
        assert_eq!(dex.name, "classes.dex");

        // Таблица ресурсов открывается разбором, а не системной программой.
        if let Some(arsc) = root_res.iter().find(|e| e.path == "resources.arsc") {
            assert_eq!(arsc.action, "open-arsc");
        }
        assert!(!dex.smali, "ещё не разобран");

        let xml = entries
            .iter()
            .find(|e| e.path == "AndroidManifest.xml")
            .unwrap();
        assert_eq!(xml.action, "open-xml");
    }

    /// XML-записи манифеста и `res/` открываются редактором, а XML из
    /// `assets/` не обязан быть текстом и остаётся внешним файлом.
    #[test]
    fn marks_xml_entries_for_editor() {
        assert!(is_xml_entry("AndroidManifest.xml"));
        assert!(is_xml_entry("res/layout/main.xml"));
        assert!(is_xml_entry("res/values/strings.xml"));
        assert!(!is_xml_entry("assets/foo.xml"));
        assert!(!is_xml_entry("res/drawable/icon.png"));
        assert!(!is_xml_entry("res\\layout\\main.xml"));

        assert_eq!(action_for("classes.dex"), "open-dex");
        assert_eq!(action_for("resources.arsc"), "open-arsc");
        assert_eq!(action_for("AndroidManifest.xml"), "open-xml");
        assert_eq!(action_for("res/xml/config.xml"), "open-xml");
        assert_eq!(action_for("assets/foo.xml"), "external");
    }

    /// Исходные имена XML-записей ищутся через path-map и пакеты
    /// ресурсов, а выход за рабочую папку отклоняется.
    #[test]
    fn maps_xml_entries_through_path_map_and_packages() {
        let dir = tempfile::tempdir().unwrap();
        let xml = dir.path().join("app.apk.xml");
        fs::create_dir_all(xml.join("resources/package_1/res/layout")).unwrap();
        fs::create_dir_all(xml.join("resources/package_1/res/color")).unwrap();
        fs::create_dir_all(xml.join("root/assets")).unwrap();
        fs::write(xml.join("AndroidManifest.xml"), "<manifest/>").unwrap();
        fs::write(
            xml.join("resources/package_1/res/layout/abc.xml"),
            "<layout/>",
        )
        .unwrap();
        fs::write(
            xml.join("resources/package_1/res/color/direct.xml"),
            "<color/>",
        )
        .unwrap();
        fs::write(xml.join("root/assets/raw.xml"), "<raw/>").unwrap();
        fs::write(
            xml.join("path-map.json"),
            r#"[{"name":"res/aa.xml","alias":"res/layout/abc.xml"}]"#,
        )
        .unwrap();

        let (manifest, manifest_key) = resolve_xml_file(&xml, "AndroidManifest.xml").unwrap();
        assert!(manifest.is_file());
        assert_eq!(manifest_key, "AndroidManifest.xml");

        let (mapped, mapped_key) = resolve_xml_file(&xml, "res/aa.xml").unwrap();
        assert!(mapped.is_file());
        assert_eq!(mapped_key, "resources/package_1/res/layout/abc.xml");

        let (direct, direct_key) = resolve_xml_file(&xml, "res/color/direct.xml").unwrap();
        assert!(direct.is_file());
        assert_eq!(direct_key, "resources/package_1/res/color/direct.xml");

        assert!(resolve_xml_file(&xml, "res/layout/missing.xml").is_err());
        assert!(resolve_xml_file(&xml, "../escape.xml").is_err());
        assert!(resolve_xml_file(&xml, "assets/raw.xml").is_err());
    }

    /// Слепок XML отличает правленый файл от остальных и позволяет
    /// собрать только изменённые файлы.
    #[test]
    fn tracks_modified_xml_against_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let xml = dir.path().join("app.apk.xml");
        fs::create_dir_all(xml.join("resources/package_1/res/values")).unwrap();
        fs::write(xml.join("AndroidManifest.xml"), "<manifest/>").unwrap();
        let strings = xml.join("resources/package_1/res/values/strings.xml");
        fs::write(
            &strings,
            "<resources><string name=\"a\">A</string></resources>",
        )
        .unwrap();

        snapshot_xml_baselines(&xml).unwrap();
        assert!(xml_modified_files(&xml).is_empty());

        fs::write(
            &strings,
            "<resources><string name=\"a\">Edited</string></resources>",
        )
        .unwrap();
        assert_eq!(
            xml_modified_files(&xml),
            vec!["resources/package_1/res/values/strings.xml"]
        );
    }

    /// Папки, которых нет явной записью, тоже попадают в список: иначе
    /// содержимое apk зависит от того, как его собрали.
    #[test]
    fn lists_implicit_folders() {
        let (_dir, apk) = test_apk();
        let project = apk.parent().unwrap().to_path_buf();
        let work = work_dir(&apk, &project);

        let entries = list(&apk, &work, "res").unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();

        assert_eq!(names, vec!["res/drawable", "res/values"]);
    }

    /// Dex файлы собираются из корня архива и не теряют уже разобранные.
    #[test]
    fn lists_dex_files() {
        let (dir, apk) = test_apk();
        let work = work_dir(&apk, apk.parent().unwrap());
        let dexes = dex_files(&apk, &work).unwrap();
        assert_eq!(dexes.len(), 2);
        assert_eq!(dexes[0].name, "classes.dex");
        assert_eq!(dexes[1].name, "classes2.dex");
        assert!(dexes[0].smali_dir.is_none());

        // Появилась папка smali — dex считается разобранным.
        fs::create_dir_all(work.join("smali/classes")).unwrap();
        assert!(dex_files(&apk, &work).unwrap()[0].smali_dir.is_some());

        // Папка разбора всегда в корне проекта: иначе smali уехал бы в образ.
        assert_eq!(work, dir.path().join(".apk/app.apk"));
    }

    /// Из архива нельзя выйти вверх: иначе в списке появятся папки,
    /// которых в apk нет.
    #[test]
    fn refuses_to_escape_the_archive() {
        let (_dir, apk) = test_apk();
        let project = apk.parent().unwrap().to_path_buf();
        let work = work_dir(&apk, &project);

        for attempt in ["..", "res/../..", "../../etc"] {
            let err = list(&apk, &work, attempt).unwrap_err();
            assert!(err.to_string().contains("outside"), "{attempt} -> {}", err);
        }

        // Внутри архива такой папки просто нет — это пустой список,
        // а не ошибка.
        assert!(list(&apk, &work, "etc").unwrap().is_empty());
        assert!(list(&apk, &work, "/etc").unwrap().is_empty());
    }

    /// Встроенный jar должен находиться без всякой настройки: иначе
    /// после установки приложения разбор dex не работал бы из коробки.
    #[test]
    fn finds_bundled_jar_without_configuration() {
        if saved_jar_path().is_file() || std::env::var_os("MAGICKITCHEN_APKEDITOR").is_some() {
            eprintln!("skip: на этой машине настроен свой jar");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(BUNDLED_JAR),
            b"stand-in for the bundled jar",
        )
        .unwrap();
        set_resource_dir(dir.path().to_path_buf());

        assert_eq!(jar_path().unwrap(), dir.path().join(BUNDLED_JAR));
    }

    /// Путь внутри архива собирается без ведущего слэша: иначе в
    /// интерфейсе первая же папка показалась бы как `/res`.
    #[test]
    fn builds_archive_paths() {
        assert_eq!(join("", "classes.dex"), "classes.dex");
        assert_eq!(join("res", "values"), "res/values");
        assert_eq!(clean_path("/res//values/"), "res/values");

        assert_eq!(
            strip_inside("res/values/strings.xml", "res"),
            Some("values/strings.xml")
        );
        assert_eq!(strip_inside("res2/x", "res"), None);
        assert_eq!(strip_inside("res", "res"), None);
        assert_eq!(strip_inside("classes.dex", ""), Some("classes.dex"));
    }

    /// Этапы сборки APKEditor превращаются в растущий прогресс без
    /// откатов: и в json-режиме, и в xml-режиме.
    #[test]
    fn maps_build_log_lines_to_progress() {
        let json = [
            "00.008 I: [BUILD] Scanning JSON directory ...",
            "00.018 I: [BUILD] Scanning: app",
            "00.052 I: [BUILD] Building as single json",
            "00.061 I: [BUILD] Building dex ...",
            "00.180 I: [BUILD] (1/2) Cached: classes.dex",
            "00.181 I: [BUILD] Scanning root directory ...",
            "00.183 I: [BUILD] Restoring original file paths ...",
            "00.184 I: [BUILD] Loading signatures ...",
            "00.189 I: [BUILD] Sorting files ...",
            "00.198 I: [BUILD] Refreshing resource table ...",
            "00.597 I: [BUILD] TableBlock: packages = 1",
            "00.599 I: [BUILD] Writing apk...",
            "00.614 I: [BUILD] Buffering compress changed files ...",
            "01.610 I: [BUILD] Writing files: 1292",
            "01.625 I: [BUILD] Writing signature block ...",
            "01.633 I: [BUILD] Saved to: /tmp/app.apk",
        ];
        let mut last = 0;
        for line in json {
            if let Some((stage, percent)) = build_stage(line) {
                assert!(!stage.is_empty());
                assert!(percent > last, "{} -> {} ({})", line, percent, stage);
                last = percent;
            }
        }
        assert_eq!(last, 97);
        assert_eq!(
            build_stage("00.180 I: [BUILD] (1/2) Cached: classes.dex"),
            Some(("Building dex", 45))
        );
        assert_eq!(
            build_stage("00.180 I: [BUILD] (2/2) Smali<INTERNAL>: classes2.dex"),
            Some(("Building dex", 45))
        );
        assert_eq!(build_stage("[BUILD] (bad) line"), None);
        assert_eq!(build_stage("nothing about build"), None);

        // xml-режим начинается с framework и кодирования ресурсов, но
        // проценты идут в том же порядке.
        let xml = [
            "00.008 I: [BUILD] Scanning XML directory ...",
            "00.031 I: [BUILD] Scanning: work",
            "00.138 I: [BUILD] Initializing android framework ...",
            "00.222 I: [BUILD] Initialized framework: android-35 (15)",
            "00.224 I: [BUILD] Main package id initialized: id = 0x7f",
            "00.224 I: [BUILD] Encoding attrs ...",
            "00.281 I: [BUILD] Encoding values ...",
            "00.662 I: [BUILD] Scan: package_1/res",
            "00.685 I: [BUILD] Scanned 1202 files: package_1/res",
            "00.780 I: [BUILD] Add manifest: AndroidManifest.xml",
            "00.781 I: [BUILD] Building dex ...",
            "00.855 I: [BUILD] Refreshing resource table ...",
            "00.888 I: [BUILD] Writing apk...",
        ];
        let mut last = 0;
        for line in xml {
            if let Some((stage, percent)) = build_stage(line) {
                assert!(!stage.is_empty());
                assert!(percent > last, "{} -> {} ({})", line, percent, stage);
                last = percent;
            }
        }
        assert!(last > 80);
    }

    /// HEX-редактор читает запись apk и перезаписывает только её:
    /// остальные файлы, папки и права самого архива остаются на месте.
    #[test]
    fn reads_and_rewrites_one_apk_entry_for_hex() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, apk) = test_apk();
        fs::set_permissions(&apk, fs::Permissions::from_mode(0o640)).unwrap();

        let original_manifest = read_file(&apk, "AndroidManifest.xml").unwrap();
        let replacement = b"\x00\x01\x02replaced bytes\xff";
        write_entry_bytes(&apk, "res/drawable/icon.png", replacement).unwrap();

        assert_eq!(
            read_file(&apk, "res/drawable/icon.png").unwrap(),
            replacement
        );
        assert_eq!(
            read_file(&apk, "AndroidManifest.xml").unwrap(),
            original_manifest
        );
        assert_eq!(
            fs::metadata(&apk).unwrap().permissions().mode() & 0o777,
            0o640,
            "замена архива сбросила его права"
        );
        let file = fs::File::open(&apk).unwrap();
        let archive = zip::ZipArchive::new(file).unwrap();
        assert_eq!(archive.comment(), b"test apk comment");
        drop(archive);

        // Архив по-прежнему читается как apk: папки и dex на месте.
        let project = apk.parent().unwrap().to_path_buf();
        let work = work_dir(&apk, &project);
        let entries = list(&apk, &work, "").unwrap();
        assert!(entries.iter().any(|e| e.path == "res"));
        assert!(entries.iter().any(|e| e.path == "classes.dex"));

        let hex = read_hex(&apk, "res/drawable/icon.png").unwrap();
        assert_eq!(hex.name, "icon.png");
        assert_eq!(hex.path, apk.to_string_lossy());
        assert_eq!(hex.entry.as_deref(), Some("res/drawable/icon.png"));
        assert_eq!(
            crate::fs::explore::decode_hex_data(&hex.data).unwrap(),
            replacement
        );

        assert!(write_entry_bytes(&apk, "missing.bin", b"x").is_err());
        assert!(read_hex(&apk, "missing.bin").is_err());
    }
}
