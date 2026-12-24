//! Отдельный файл `resources.arsc`: распаковка в JSON и сборка обратно.
//!
//! APKEditor умеет читать таблицу ресурсов только внутри zip-архива,
//! поэтому одиночный `.arsc` временно заворачивается в zip с записью
//! `resources.arsc`, а при сборке готовая таблица достаётся из
//! собранного архива. Рабочая папка лежит в `<проект>/.arsc/…` и не
//! попадает в образы разделов: папки с точкой проводник разделов
//! пропускает.
//!
//! Та же таблица внутри apk правится через сам apk (см. [`super::apk`]),
//! здесь же — самостоятельный бинарный файл, который можно положить в
//! раздел, импортировать в проект или открыть из проводника.

use crate::error::{MagicError, Result};
use crate::fs::apk::{self, BuildResult};
use serde::Serialize;
use std::cell::Cell;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Служебная папка разобранных `.arsc` в корне проекта.
const WORK_DIR: &str = ".arsc";

/// Имя JSON-таблицы, которое кладёт APKEditor в `resources/`.
const TABLE_FILE: &str = "resources.arsc.json";

/// Имя записи в zip-обёртке и в собранном архиве.
const ARSC_FILE: &str = "resources.arsc";

/// Результат распаковки одиночного `.arsc`: где лежит рабочая папка и
/// JSON таблицы, который открывает редактор.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpackResult {
    pub work_dir: String,
    pub table: String,
}

/// Папка разбора для одиночного файла: в проект кладётся путь файла
/// относительно корня проекта с `/`, заменёнными на `__`, чтобы
/// `vendor/resources.arsc` и `system/resources.arsc` не делили одну
/// рабочую папку.
pub fn work_dir(file: &Path, project: &Path) -> PathBuf {
    let relative = file.strip_prefix(project).unwrap_or(file);
    let name = relative.to_string_lossy().replace(['/', '\\'], "__");
    project.join(WORK_DIR).join(name)
}

/// Путь к JSON-таблице внутри рабочей папки.
pub fn table_path(work: &Path) -> PathBuf {
    work.join("resources").join(TABLE_FILE)
}

/// Заворачивает бинарный `.arsc` в zip: APKEditor иначе не считает его
/// таблицей ресурсов и отказывается разбирать.
fn wrap_arsc(arsc: &Path, zip_path: &Path) -> Result<()> {
    let bytes = fs::read(arsc)?;
    let file = fs::File::create(zip_path)?;
    let mut writer = zip::ZipWriter::new(file);
    let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    writer
        .start_file(ARSC_FILE, options)
        .map_err(|e| MagicError::WriteError(format!("Cannot create wrapper zip: {}", e)))?;
    writer.write_all(&bytes)?;
    writer
        .finish()
        .map_err(|e| MagicError::WriteError(format!("Cannot finish wrapper zip: {}", e)))?;
    Ok(())
}

/// Достаёт `resources.arsc` из собранного APKEditor архива.
fn read_packed_arsc(apk: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(apk)
        .map_err(|e| MagicError::Io(format!("Cannot open built archive: {}", e)))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MagicError::ParseError(format!("Built archive is not readable: {}", e)))?;
    let mut entry = archive
        .by_name(ARSC_FILE)
        .map_err(|_| MagicError::WriteError(format!("APKEditor did not produce {}", ARSC_FILE)))?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes)?;
    if bytes.len() < 12 {
        return Err(MagicError::WriteError(
            "APKEditor produced an empty resources.arsc".into(),
        ));
    }
    Ok(bytes)
}

/// Распаковывает одиночный `.arsc` в `output_dir` и возвращает путь к
/// JSON-таблице. Используется и для рабочей папки проекта, и для
/// отдельного каталога (например, в тестах).
pub fn unpack<F>(input: &Path, output_dir: &Path, progress: F) -> Result<UnpackResult>
where
    F: Fn(&str, u8),
{
    if !input.is_file() {
        return Err(MagicError::Io("resources.arsc not found".into()));
    }

    let jar = apk::jar_path()?;
    let scratch = tempfile::Builder::new()
        .prefix("magickitchen-arsc-wrap-")
        .tempdir()?;
    let wrapper = scratch.path().join("wrapper.apk");

    progress("Packing resources.arsc wrapper", 5);
    wrap_arsc(input, &wrapper)?;

    progress("Unpacking resources.arsc", 15);
    fs::create_dir_all(output_dir)?;

    let output = apk::run_jar(
        &jar,
        &[
            "d".to_string(),
            "-t".to_string(),
            "json".to_string(),
            "-i".to_string(),
            wrapper.to_string_lossy().into_owned(),
            "-o".to_string(),
            output_dir.to_string_lossy().into_owned(),
            "-f".to_string(),
        ],
    )?;
    if !output.ok {
        return Err(MagicError::ExtractError(output.message));
    }

    let table = table_path(output_dir);
    if !table.is_file() {
        return Err(MagicError::ExtractError(
            "APKEditor did not produce a resources table JSON".into(),
        ));
    }

    progress("Done", 100);
    Ok(UnpackResult {
        work_dir: output_dir.to_string_lossy().into_owned(),
        table: table.to_string_lossy().into_owned(),
    })
}

/// Возвращает уже разобранную таблицу из рабочей папки или разбирает
/// `.arsc` туда при первом открытии.
pub fn unpack_to_work<F>(input: &Path, work: &Path, progress: F) -> Result<UnpackResult>
where
    F: Fn(&str, u8),
{
    if !input.is_file() {
        return Err(MagicError::Io("resources.arsc not found".into()));
    }

    let table = table_path(work);
    if table.is_file() {
        return Ok(UnpackResult {
            work_dir: work.to_string_lossy().into_owned(),
            table: table.to_string_lossy().into_owned(),
        });
    }

    unpack(input, work, progress)
}

/// Собирает JSON-таблицу из рабочей папки в бинарный `resources.arsc`
/// и атомарно заменяет файл назначения. Сборка идёт через временный
/// архив, поэтому ошибка APKEditor не портит исходный `.arsc`.
pub fn pack_dir<F>(work: &Path, output: &Path, progress: F) -> Result<BuildResult>
where
    F: Fn(&str, u8),
{
    let table = table_path(work);
    if !table.is_file() {
        return Err(MagicError::Io(
            "This resources.arsc was not unpacked — there is no JSON table to pack".into(),
        ));
    }

    let jar = apk::jar_path()?;
    let scratch = tempfile::Builder::new()
        .prefix("magickitchen-arsc-build-")
        .tempdir()?;
    let built_apk = scratch.path().join("built.apk");

    // Сборка .arsc идёт тем же APKEditor build, что и сборка apk, и
    // печатает те же этапы: читаем их на лету, чтобы полоса не стояла
    // на одном проценте, пока Java собирает таблицу.
    let last = Cell::new(0u8);
    let report = |stage: &str, percent: u8| {
        let percent = percent.min(100).max(last.get());
        last.set(percent);
        progress(stage, percent);
    };
    report("Packing resources.arsc", 2);
    let status = apk::run_jar_streaming(
        &jar,
        &[
            "b".to_string(),
            "-t".to_string(),
            "json".to_string(),
            "-i".to_string(),
            work.to_string_lossy().into_owned(),
            "-o".to_string(),
            built_apk.to_string_lossy().into_owned(),
            "-f".to_string(),
        ],
        |line| {
            if let Some((stage, percent)) = apk::build_stage(line) {
                report(stage, percent);
            }
        },
    )?;
    if !status.ok {
        return Err(MagicError::WriteError(status.message));
    }

    report("Reading resources.arsc", 98);
    let bytes = read_packed_arsc(&built_apk)?;
    let size = bytes.len() as u64;

    let parent = output
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all().ok();
    tmp.persist(output).map_err(|e| {
        MagicError::WriteError(format!("Cannot replace {}: {}", output.display(), e.error))
    })?;

    progress("Done", 100);
    tracing::info!(
        "resources.arsc packed: {} ({} bytes)",
        output.display(),
        size
    );

    Ok(BuildResult {
        path: output.to_string_lossy().into_owned(),
        size,
    })
}

/// Собирает рабочую папку одиночного `.arsc` обратно в исходный файл.
pub fn pack_standalone<F>(file: &Path, work: &Path, progress: F) -> Result<BuildResult>
where
    F: Fn(&str, u8),
{
    pack_dir(work, file, progress)
}

/// Заново разбирает исходный `.arsc`, не затирая остальные файлы
/// рабочей папки: нужно, если JSON таблицы повредили правкой.
pub fn reset_table<F>(input: &Path, work: &Path, progress: F) -> Result<PathBuf>
where
    F: Fn(&str, u8),
{
    if !input.is_file() {
        return Err(MagicError::Io("resources.arsc not found".into()));
    }

    // Разбираем исходник во временную папку рядом: если APKEditor упадёт,
    // рабочая таблица останется цела, а временная папка уберётся сама.
    let parent = work
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let scratch = tempfile::Builder::new()
        .prefix("magickitchen-arsc-reset-")
        .tempdir_in(parent)?;

    progress("Restoring resources.arsc", 5);
    let unpacked = unpack(input, scratch.path(), |stage, percent| {
        progress(stage, percent.min(90))
    })?;

    let fresh = PathBuf::from(&unpacked.table);
    let table = table_path(work);
    if let Some(parent) = table.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::cancel::copy_file(&fresh, &table)?;

    progress("Done", 100);
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_dir_encodes_relative_path() {
        let project = Path::new("/project");
        let file = Path::new("/project/vendor/resources.arsc");
        assert_eq!(
            work_dir(file, project),
            project.join(".arsc/vendor__resources.arsc")
        );
        assert_eq!(
            work_dir(Path::new("/elsewhere/resources.arsc"), project),
            project.join(".arsc/__elsewhere__resources.arsc")
        );
    }

    #[test]
    fn wraps_arsc_in_zip_entry() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("resources.arsc");
        let bytes = b"\x02\x00\x0c\x00test table bytes";
        fs::write(&source, bytes).unwrap();

        let wrapper = dir.path().join("wrapper.zip");
        wrap_arsc(&source, &wrapper).unwrap();

        let file = fs::File::open(&wrapper).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name("resources.arsc").unwrap();
        let mut got = Vec::new();
        entry.read_to_end(&mut got).unwrap();
        assert_eq!(got, bytes);
    }
}
