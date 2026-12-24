//! Просмотр содержимого образа без распаковки.
//!
//! Нужен для поиска: в разделе на два гигабайта десятки тысяч файлов,
//! и чтобы найти один, не обязательно выгружать все. Каждая запись
//! отдаётся с путём внутри образа, размером и типом — этого хватает
//! и для списка в интерфейсе, и для отбора файлов на распаковку.

use crate::error::{MagicError, Result};
use crate::formats::{detect_format, ImageFormat};
use crate::fs::erofs_extract;
use crate::fs::ext4_extract;
use crate::fs::selection::{normalize, Selection};
use std::fs;
use std::path::{Path, PathBuf};

/// Одна запись в списке содержимого образа.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageFile {
    /// Путь внутри образа, без ведущего `/`.
    pub path: String,
    pub size: u64,
    /// `dir`, `file` или `link`.
    pub kind: &'static str,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Сколько записей возвращать за раз. Двадцать тысяч строк в модальном
/// окне браузеру не на что рисовать, а пользователю всё равно нужен
/// конкретный файл, а не весь список.
const DEFAULT_LIMIT: usize = 2000;

pub fn list_files(image: &Path, prefix: &str, limit: usize) -> Result<Vec<ImageFile>> {
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit };
    let prefix = normalize(prefix);

    let format = detect_format(image)?;
    let mut out = Vec::new();

    match format {
        ImageFormat::Ext4 => {
            ext4_extract::list_files(image, &prefix, limit, &mut out)?;
        }
        ImageFormat::Erofs => {
            erofs_extract::list_files(image, &prefix, limit, &mut out)?;
        }
        ImageFormat::Sparse => {
            // Спарс — это контейнер: чтобы заглянуть внутрь, его надо
            // сначала развернуть в обычный ext4.
            let (raw, _scratch) = unpack_sparse_to_temp(image)?;
            ext4_extract::list_files(&raw, &prefix, limit, &mut out)?;
        }
        other => {
            return Err(MagicError::UnsupportedFormat(format!(
                "cannot list contents of a {} image",
                other.name()
            )))
        }
    }

    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Разворачивает sparse-образ во временный ext4 и отдаёт его вместе с
/// временной папкой: вызывающий обязан её удалить.
fn unpack_sparse_to_temp(image: &Path) -> Result<(PathBuf, tempfile::TempDir)> {
    use crate::formats::sparse::SparseImage;
    use std::io::Write;

    let scratch = tempfile::Builder::new()
        .prefix("magickitchen-list-")
        .tempdir()?;
    let raw = scratch.path().join("raw.img");

    let sparse = SparseImage::from_file(image)?;
    let mut file = fs::File::create(&raw)?;
    sparse.unpack(&mut file)?;
    file.flush()?;

    Ok((raw, scratch))
}

/// Извлекает выбранные пути из образа. Пустой список означает «всё дерево».
///
/// Метаданные извлечённого кладутся в `<output>/config/` под именем самой
/// папки выгрузки. Записывать их в `config/<образ>_fs_config` нельзя:
/// там лежат метаданные всего раздела, и несколько выбранных файлов
/// затёрли бы их для всех остальных.
pub fn extract_files(
    image: &Path,
    output: &Path,
    paths: &[String],
) -> Result<ext4_extract::Extracted> {
    let selection = Selection::from_paths(paths);
    let format = detect_format(image)?;

    let result = match format {
        ImageFormat::Ext4 => {
            ext4_extract::extract_selected(image, output, image, &selection, false)?
        }
        ImageFormat::Erofs => erofs_extract::extract_selected(image, output, &selection, false)?,
        ImageFormat::Sparse => {
            let (raw, _scratch) = unpack_sparse_to_temp(image)?;
            ext4_extract::extract_selected(&raw, output, image, &selection, false)?
        }
        other => {
            return Err(MagicError::UnsupportedFormat(format!(
                "cannot extract files from a {} image",
                other.name()
            )))
        }
    };

    write_partial_sidecars(image, output, &result.entries)?;
    Ok(result)
}

/// Пишет `fs_config`/`file_contexts` для выборочной выгрузки.
fn write_partial_sidecars(
    image: &Path,
    output: &Path,
    entries: &[crate::fs::fscontext::FsEntry],
) -> Result<()> {
    use crate::fs::fscontext::{ensure_config_dir, write_file_contexts, write_fs_config};

    let Some(stem) = output.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Ok(());
    };

    // Совпадение с именем образа означало бы, что мы пишем поверх его
    // собственных метаданных. Молча пропускаем: перезапись хуже, чем
    // отсутствие файла.
    let image_stem = image.file_stem().map(|s| s.to_string_lossy().into_owned());
    if image_stem.as_deref() == Some(stem.as_str()) {
        tracing::warn!(
            "selective extract: folder '{}' matches the image name, sidecar metadata skipped",
            stem
        );
        return Ok(());
    }

    let config = ensure_config_dir(output)?;
    let name_source = Path::new(&stem);
    write_fs_config(entries, &config.join(format!("{}_fs_config", stem)))?;
    write_file_contexts(entries, &config.join(format!("{}_file_contexts", stem)))?;
    let _ = name_source;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Выборочная выгрузка не должна затирать `config` исходного раздела.
    /// На настоящем разделе это означало бы потерю метаданных для всех
    /// файлов, кроме выбранных, — и последующая упаковка собрала бы образ
    /// с чужими правами.
    #[test]
    fn selective_extract_keeps_original_sidecars() {
        if !crate::fs::pack::has_tool("mkfs.ext4") {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let section = project.path().join("section");
        fs::create_dir_all(section.join("lib")).unwrap();
        for i in 0..20 {
            fs::write(section.join(format!("lib/f{}.so", i)), "x").unwrap();
        }

        let image = project.path().join("section.img");
        let status = std::process::Command::new("mkfs.ext4")
            .args(["-q", "-F", "-b", "4096", "-I", "256", "-O"])
            .arg("^has_journal,^metadata_csum_seed")
            .arg("-d")
            .arg(&section)
            .arg(&image)
            .arg("4096")
            .status()
            .unwrap();
        assert!(status.success());

        // Полная распаковка пишет метаданные всего дерева.
        crate::fs::ext4_extract::extract(&image, &section).unwrap();
        let config = project.path().join("config");
        let fs_config = config.join("section_fs_config");
        let before = fs::read_to_string(&fs_config).unwrap();
        assert!(before.lines().count() > 20, "{}", before.lines().count());

        // Выборочная выгрузка в отдельную папку.
        let out = project.path().join("grabbed");
        extract_files(
            &image,
            &out,
            &["lib/f3.so".to_string(), "lib/f7.so".to_string()],
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&fs_config).unwrap(),
            before,
            "selective extraction overwrote the section's fs_config"
        );
        // А свои метаданные пишет рядом с папкой выгрузки.
        assert!(out.join("config/grabbed_fs_config").is_file());
    }

    /// Если папка выгрузки названа так же, как образ, писать некуда —
    /// и мы не трогаем существующий файл.
    #[test]
    fn selective_extract_does_not_clobber_on_name_clash() {
        if !crate::fs::pack::has_tool("mkfs.ext4") {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let section = project.path().join("system");
        fs::create_dir_all(section.join("bin")).unwrap();
        fs::write(section.join("bin/sh"), "x").unwrap();

        let image = project.path().join("system.img");
        let status = std::process::Command::new("mkfs.ext4")
            .args(["-q", "-F", "-b", "4096", "-I", "256", "-O"])
            .arg("^has_journal,^metadata_csum_seed")
            .arg("-d")
            .arg(&section)
            .arg(&image)
            .arg("4096")
            .status()
            .unwrap();
        assert!(status.success());

        crate::fs::ext4_extract::extract(&image, &section).unwrap();
        let fs_config = project.path().join("config/system_fs_config");
        let before = fs::read_to_string(&fs_config).unwrap();

        // Выгружаем прямо в папку с тем же именем, что и образ.
        extract_files(&image, &section, &["bin/sh".to_string()]).unwrap();

        assert_eq!(fs::read_to_string(&fs_config).unwrap(), before);
        assert!(section.join("bin/sh").is_file());
    }
}
