//! Распаковка ext4 на чистом Rust, без внешних утилит.
//!
//! Раньше здесь вызывался `debugfs` из e2fsprogs, которого нет в Windows.
//! Теперь образ читается напрямую крейтом `ext4`, поэтому распаковка
//! работает одинаково на Windows и Linux.
//!
//! Обход каталогов сделан здесь, а не через `SuperBlock::walk`: в крейте
//! 0.9 хвостовая запись каталога (контрольная сумма блока, `inode = 0`)
//! считается концом списка, из-за чего каталог размером больше блока
//! читается примерно наполовину. На разделе `vendor` это 4664 потерянных
//! файла из 6929. Нам нужен только доступ к байтам inode (`open`) —
//! их и разбирает [`read_dirents`].

use super::fscontext::{decode_capability, project_dir_of, FsEntry};
use super::selection::Selection;
use crate::error::{MagicError, Result};
use ext4::{Checksums, Enhanced, FileType, Inode, Options, SuperBlock};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Символы, запрещённые в именах файлов на Windows.
const ILLEGAL: &[char] = &[':', '*', '?', '"', '<', '>', '|', '\\', '\u{0}'];

/// Сколько чего получилось при извлечении.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Extracted {
    pub dirs: usize,
    pub files: usize,
    /// Пути из запроса, которых в образе нет.
    pub missing: Vec<String>,
    /// Метаданные извлечённых записей — вызывающий сам решает, куда их
    /// положить. При полной распаковке это `config/<образ>_fs_config`
    /// рядом с разделом, а при выборочной перезаписывать его нельзя:
    /// там лежат метаданные всего дерева.
    #[serde(skip)]
    pub entries: Vec<FsEntry>,
}

pub fn extract(image: &Path, output: &Path) -> Result<()> {
    extract_selected(image, output, image, &Selection::All, true).map(|_| ())
}

/// Как [`extract`], но `*_fs_config` / `*_file_contexts` в папке `config`
/// называются по `name_source`. Нужно для sparse-разделов: сырой образ
/// лежит во временном файле, и без этого все разделы затирали бы общий
/// `config/raw_fs_config`.
pub fn extract_named(image: &Path, output: &Path, name_source: &Path) -> Result<()> {
    extract_selected(image, output, name_source, &Selection::All, true).map(|_| ())
}

/// Извлекает из образа только то, что попадает в `selection`. Каталоги,
/// внутри которых ничего не выбрано, не обходятся вовсе.
///
/// `write_sidecars` — писать ли `config/<name_source>_fs_config` самому.
/// Выборочная выгрузка передаёт `false` и раскладывает метаданные сама:
/// иначе несколько выбранных файлов затёрли бы запись для всего раздела.
pub fn extract_selected(
    image: &Path,
    output: &Path,
    name_source: &Path,
    selection: &Selection,
    write_sidecars: bool,
) -> Result<Extracted> {
    let file = fs::File::open(image)?;

    // `Enabled` вместо `Required`: у образов, вытащенных из прошивок,
    // контрольные суммы часто битые, и строгая проверка их отвергает.
    let options = Options {
        checksums: Checksums::Enabled,
    };

    let volume = SuperBlock::new_with_options(file, &options)
        .map_err(|e| MagicError::ParseError(format!("Not a readable ext4 image: {}", e)))?;

    let root = volume
        .root()
        .map_err(|e| MagicError::ParseError(format!("Cannot read ext4 root: {}", e)))?;

    fs::create_dir_all(output)?;
    let mut used = PathMap::default();
    let mut entries: Vec<FsEntry> = vec![fs_entry(&root.stat, String::new())];
    let mut result = Extracted::default();
    let mut skipped: Vec<String> = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();

    walk(
        &volume,
        &root,
        output,
        selection,
        &mut used,
        &mut entries,
        &mut result,
        &mut skipped,
        &mut seen,
    )
    .map_err(|e| {
        if crate::cancel::is_cancelled() {
            crate::cancel::cancelled()
        } else {
            MagicError::ExtractError(format!("ext4 extraction failed: {}", e))
        }
    })?;

    crate::cancel::check()?;

    if !skipped.is_empty() {
        tracing::warn!(
            "ext4: skipped {} entries ({} shown)",
            skipped.len(),
            skipped.len().min(10)
        );
        for entry in skipped.iter().take(10) {
            tracing::warn!("ext4: skipped {}", entry);
        }
    }

    // Отчё для интерфейса: какие из запрошенных путей в образе есть.
    if let Selection::Only(wanted) = selection {
        result.missing = wanted
            .iter()
            .filter(|p| !seen.contains_key(*p))
            .cloned()
            .collect();
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    if write_sidecars {
        super::fscontext::write_sidecars(&entries, name_source, &project_dir_of(output))?;
    }
    result.entries = entries;
    Ok(result)
}

/// Файл, поставленный в очередь на копирование после обхода дерева.
struct CopyJob {
    inode: Inode,
    dest: PathBuf,
    rel: String,
}

/// Итеративный обход дерева: рекурсия на каталогах вроде `/system/bin`
/// съедала бы стек на глубоких деревьях.
///
/// Обход и создание каталогов идут последовательно (так проще сохранить
/// разрешение коллизий имён), а содержимое файлов копируется после него
/// параллельно через общий пул rayon.
#[allow(clippy::too_many_arguments)]
fn walk(
    volume: &SuperBlock<fs::File>,
    root: &Inode,
    output: &Path,
    selection: &Selection,
    used: &mut PathMap,
    entries: &mut Vec<FsEntry>,
    result: &mut Extracted,
    skipped: &mut Vec<String>,
    seen: &mut HashMap<String, ()>,
) -> anyhow::Result<()> {
    let mut stack = vec![(None, String::new())];
    let mut jobs: Vec<CopyJob> = Vec::new();
    // Каталог создаётся один раз: без этого `create_dir_all` вызывался
    // для каждого файла и делал лишние системные вызовы на тысячах записей.
    let mut created_dirs: HashSet<PathBuf> = HashSet::new();
    created_dirs.insert(output.to_path_buf());

    while let Some((inode, rel)) = stack.pop() {
        crate::cancel::check()?;
        // `None` — это корень: он уже на диске и в `entries`.
        let dirents = match &inode {
            Some(inode) => read_dirents(volume, inode)?,
            None => read_dirents(volume, root)?,
        };

        for dirent in dirents {
            crate::cancel::check()?;
            if dirent.name == "." || dirent.name == ".." {
                continue;
            }

            let child_rel = if rel.is_empty() {
                dirent.name.clone()
            } else {
                format!("{}/{}", rel, dirent.name)
            };

            let child_inode = match volume.load_inode(dirent.inode) {
                Ok(inode) => inode,
                Err(e) => {
                    skipped.push(format!("{}: {}", child_rel, e));
                    continue;
                }
            };
            let is_dir = child_inode.stat.extracted_type == FileType::Directory;

            // Каталог без выбранных внутри путей не обходим: в образе на
            // два гигабайта это экономит больше всего остального.
            if is_dir && !selection.may_contain(&child_rel) {
                continue;
            }

            let dest = map_path(output, &child_rel, used);
            let want = selection.wants(&child_rel);

            match child_inode.stat.extracted_type {
                FileType::Directory => {
                    entries.push(fs_entry(&child_inode.stat, child_rel.clone()));
                    let Some(dest) = dest else { continue };

                    if want {
                        ensure_dir(&mut created_dirs, &dest)?;
                        result.dirs += 1;
                    }
                    stack.push((Some(child_inode), child_rel));
                }
                FileType::RegularFile | FileType::SymbolicLink => {
                    if !want {
                        continue;
                    }
                    seen.insert(child_rel.clone(), ());
                    entries.push(fs_entry(&child_inode.stat, child_rel.clone()));

                    let Some(dest) = dest else { continue };
                    if let Some(parent) = dest.parent() {
                        if !parent.as_os_str().is_empty() {
                            ensure_dir(&mut created_dirs, parent)?;
                        }
                    }

                    match child_inode.stat.extracted_type {
                        FileType::RegularFile => jobs.push(CopyJob {
                            inode: child_inode,
                            dest,
                            rel: child_rel,
                        }),
                        _ => {
                            let target = match volume.enhance(&child_inode)? {
                                Enhanced::SymbolicLink(target) => target,
                                _ => String::new(),
                            };
                            write_symlink(&dest, &target)?;
                        }
                    }
                    result.files += 1;
                }
                // Устройства, сокеты и fifo в образе прошивки не нужны.
                _ => {}
            }
        }
    }

    if !jobs.is_empty() {
        crate::cancel::check()?;
        copy_regular_files(volume, &jobs)?;
    }

    Ok(())
}

/// Создаёт каталог, если он ещё не создан в этой распаковке.
fn ensure_dir(created: &mut HashSet<PathBuf>, dir: &Path) -> io::Result<()> {
    if created.insert(dir.to_path_buf()) {
        if let Err(err) = fs::create_dir_all(dir) {
            created.remove(dir);
            return Err(err);
        }
    }
    Ok(())
}

/// Параллельно копирует содержимое файлов, используя общий пул rayon.
///
/// `SuperBlock<File>` читает через позиционные чтения (`pread`), поэтому
/// его можно безопасно делить между потоками. Буфер у каждого воркера свой
/// и переиспользуется между файлами.
fn copy_regular_files(volume: &SuperBlock<fs::File>, jobs: &[CopyJob]) -> anyhow::Result<()> {
    use rayon::prelude::*;

    let token = crate::cancel::current_token();
    jobs.par_iter().try_for_each_init(
        || vec![0u8; 256 * 1024],
        |buf, job| {
            let mut copy = || -> anyhow::Result<()> {
                crate::cancel::check()?;
                let mut reader = volume
                    .open(&job.inode)
                    .map_err(|e| anyhow::anyhow!("{}: {}", job.rel, e))?;
                let mut out = fs::File::create(&job.dest)?;
                loop {
                    crate::cancel::check()?;
                    let n = reader.read(buf.as_mut_slice())?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                }
                Ok(())
            };

            match &token {
                Some(token) => crate::cancel::with_token(token.clone(), copy),
                None => copy(),
            }
        },
    )
}

/// Одна запись каталога ext4: номер inode и имя.
struct Dirent {
    inode: u32,
    name: String,
}

/// Разбирает блоки каталога. Своим кодом, потому что крейт обрывается на
/// первой хвостовой записи — см. комментарий в начале модуля.
fn read_dirents(volume: &SuperBlock<fs::File>, inode: &Inode) -> anyhow::Result<Vec<Dirent>> {
    let size = usize::try_from(inode.stat.size)?;
    if size == 0 {
        return Ok(Vec::new());
    }

    let mut reader = volume.open(inode)?;
    let mut data = vec![0u8; size];
    io::Read::read_exact(&mut reader, &mut data)?;

    let mut out = Vec::new();
    let mut offset = 0usize;

    while offset + 8 <= data.len() {
        crate::cancel::check()?;
        let child_inode = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
        let rec_len = u16::from_le_bytes(data[offset + 4..offset + 6].try_into().unwrap()) as usize;
        let name_len = data[offset + 6] as usize;

        if rec_len < 8 || offset + rec_len > data.len() {
            // Битая запись: дальше идти бессмысленно.
            break;
        }

        if child_inode == 0 {
            // Хвост блока с контрольной суммой. Он всегда последний в своём
            // блоке, поэтому шаг на `rec_len` попадает точно в начало
            // следующего блока — размер блока знать не требуется.
            offset += rec_len;
            continue;
        }

        let name_end = (offset + 8 + name_len).min(data.len());
        if let Ok(name) = std::str::from_utf8(&data[offset + 8..name_end]) {
            out.push(Dirent {
                inode: child_inode,
                name: name.to_string(),
            });
        }

        offset += rec_len;
    }

    Ok(out)
}

/// Метаданные для `<image>_fs_config` / `<image>_file_contexts`.
fn fs_entry(stat: &ext4::Stat, path: String) -> FsEntry {
    let selinux = stat.xattrs.get("security.selinux").map(|v| {
        let end = v.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
        String::from_utf8_lossy(&v[..end]).into_owned()
    });
    let capabilities = stat
        .xattrs
        .get("security.capability")
        .and_then(|v| decode_capability(v));
    FsEntry {
        path,
        uid: stat.uid,
        gid: stat.gid,
        mode: (stat.file_mode & 0o7777) as u32,
        capabilities,
        selinux,
    }
}

/// Уже выданные пути на диске и соответствие "путь в образе → путь на диске".
/// Соответствие нужно, чтобы вложенные файлы попадали в тот же каталог, что
/// был создан для родителя, а не в его переименованную копию `dir_1`.
#[derive(Default)]
struct PathMap {
    taken: HashSet<PathBuf>,
    mapped: HashMap<String, PathBuf>,
}

/// Переводит путь внутри образа (`/system/bin/sh`) в путь на диске,
/// подставляя недопустимые для Windows символы и разрешая коллизии имён.
fn map_path(output: &Path, entry_path: &str, used: &mut PathMap) -> Option<PathBuf> {
    let mut dest = output.to_path_buf();
    let mut prefix = String::new();

    for part in entry_path.trim_start_matches('/').split('/') {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        prefix.push('/');
        prefix.push_str(part);

        if let Some(known) = used.mapped.get(&prefix) {
            dest = known.clone();
            continue;
        }

        let mut name: String = part
            .chars()
            .map(|c| if ILLEGAL.contains(&c) { '_' } else { c })
            .collect();

        // Windows не различает регистр и не любит конечные точки/пробелы.
        if cfg!(windows) {
            name = name.trim_end_matches(['.', ' ']).to_string();
        }

        if name.is_empty() {
            name = "_".to_string();
        }

        let mut candidate = dest.join(&name);
        let mut counter = 1;
        while used.taken.contains(&normalize(&candidate)) {
            candidate = dest.join(format!("{}_{}", name, counter));
            counter += 1;
        }

        used.taken.insert(normalize(&candidate));
        used.mapped.insert(prefix.clone(), candidate.clone());
        dest = candidate;
    }

    if dest == output {
        None
    } else {
        Some(dest)
    }
}

fn normalize(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn write_symlink(dest: &Path, target: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dest)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        // Создание симлинков на Windows требует Developer Mode или прав
        // администратора, поэтому при отказе сохраняем цель текстом.
        let attempt = if target.chars().any(|c| c == '/') || target.contains('\\') {
            symlink_dir(target, dest)
        } else {
            symlink_file(target, dest)
        };

        attempt.or_else(|_| fs::write(dest, target))
    }
}

/// Собирает список файлов образа без копирования. `prefix` ограничивает
/// обход одним поддеревом, `limit` не даёт вывалить в интерфейс десятки
/// тысяч строк.
pub fn list_files(
    image: &Path,
    prefix: &str,
    limit: usize,
    out: &mut Vec<super::browse::ImageFile>,
) -> Result<()> {
    let file = fs::File::open(image)?;
    let volume = SuperBlock::new_with_options(
        file,
        &Options {
            checksums: Checksums::Enabled,
        },
    )
    .map_err(|e| MagicError::ParseError(format!("Not a readable ext4 image: {}", e)))?;

    let root = volume
        .root()
        .map_err(|e| MagicError::ParseError(format!("Cannot read ext4 root: {}", e)))?;

    let filter = Selection::from_paths([prefix]);
    let mut stack = vec![(root, String::new())];
    let mut truncated = false;

    'outer: while let Some((inode, rel)) = stack.pop() {
        for dirent in read_dirents(&volume, &inode)? {
            if dirent.name == "." || dirent.name == ".." {
                continue;
            }

            let child_rel = if rel.is_empty() {
                dirent.name.clone()
            } else {
                format!("{}/{}", rel, dirent.name)
            };

            // Обход: внутрь каталога заходим, только если там может
            // лежать что-то из префикса. Родителей префикса пропускать
            // нельзя — иначе поиск по `system/bin` вернёт пустоту.
            if !filter.may_contain(&child_rel) {
                continue;
            }

            // В выдачу попадает только сам префикс и всё под ним:
            // родители нужны для обхода, но не для результата.
            let under_prefix = prefix.is_empty()
                || child_rel == prefix
                || child_rel.starts_with(&format!("{}/", prefix));

            let Ok(child) = volume.load_inode(dirent.inode) else {
                continue;
            };

            let kind = match child.stat.extracted_type {
                FileType::Directory => "dir",
                FileType::RegularFile => "file",
                FileType::SymbolicLink => "link",
                _ => continue,
            };

            if under_prefix {
                out.push(super::browse::ImageFile {
                    path: child_rel.clone(),
                    size: child.stat.size,
                    kind,
                    mode: (child.stat.file_mode & 0o7777) as u32,
                    uid: child.stat.uid,
                    gid: child.stat.gid,
                });
            }

            if out.len() >= limit {
                truncated = true;
                break 'outer;
            }

            if kind == "dir" {
                stack.push((child, child_rel));
            }
        }
    }

    if truncated {
        tracing::info!(
            "ext4: listing stopped at {} entries; narrow the search prefix",
            out.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::selection::Selection;

    /// Много файлов в одном каталоге: именно этот случай крейт `ext4`
    /// читал наполовину, обрываясь на хвостовой записи блока.
    fn section(file_count: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("lib");
        fs::create_dir_all(&big).unwrap();
        for i in 0..file_count {
            fs::write(big.join(format!("lib{:04}.so", i)), format!("{}", i)).unwrap();
        }
        dir
    }

    /// Собирает ext4-образ из папки. Образ кладём рядом, но не внутрь:
    /// иначе `-d` начал бы копировать сам себя.
    fn image(dir: &Path) -> PathBuf {
        let img = dir.with_extension("img");
        let status = std::process::Command::new("mkfs.ext4")
            .arg("-q")
            .arg("-F")
            .arg("-b")
            .arg("4096")
            .arg("-I")
            .arg("256")
            .arg("-O")
            .arg("^has_journal,^metadata_csum_seed")
            .arg("-d")
            .arg(dir)
            .arg("-F")
            .arg(&img)
            .arg("8192")
            .status()
            .unwrap();
        assert!(status.success(), "mkfs.ext4 failed");
        img
    }

    fn mkfs_available() -> bool {
        std::process::Command::new("mkfs.ext4")
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    /// Каталог больше одного блока читается целиком — 1200 файлов это
    /// примерно восемь блоков, и раньше доставалось только 253.
    #[test]
    fn big_directory_is_read_completely() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(1200);
        let img = image(dir.path());
        let out = img.with_extension("all");

        let result = extract_selected(&img, &out, &img, &Selection::All, true).unwrap();
        assert_eq!(result.files, 1200);
        assert_eq!(
            fs::read(out.join("lib/lib1199.so")).unwrap(),
            b"1199".to_vec()
        );
    }

    /// Выборочная распаковка достаёт ровно то, что попросили, и не
    /// заглядывает в остальные ветки.
    #[test]
    fn selection_extracts_only_requested_paths() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(500);
        let img = image(dir.path());
        let out = img.with_extension("picked");

        let wanted = vec!["lib/lib0007.so".to_string(), "lib/lib0499.so".to_string()];
        let result =
            extract_selected(&img, &out, &img, &Selection::from_paths(&wanted), true).unwrap();

        assert_eq!(result.files, 2);
        assert!(result.missing.is_empty());
        assert_eq!(fs::read(out.join("lib/lib0007.so")).unwrap(), b"7".to_vec());
        assert!(!out.join("lib/lib0100.so").exists());
    }

    /// Каталог целиком: берём всё его содержимое, а не сам каталог.
    #[test]
    fn selection_accepts_directory() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(300);
        let img = image(dir.path());
        let out = img.with_extension("subtree");

        let result =
            extract_selected(&img, &out, &img, &Selection::from_paths(["lib"]), true).unwrap();
        assert_eq!(result.files, 300);
    }

    /// Несуществующий путь попадает в отчёт, а не роняет распаковку.
    #[test]
    fn missing_paths_are_reported() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(50);
        let img = image(dir.path());
        let out = img.with_extension("missing");

        let wanted = vec!["lib/lib0001.so".to_string(), "lib/nope.so".to_string()];
        let result =
            extract_selected(&img, &out, &img, &Selection::from_paths(&wanted), true).unwrap();

        assert_eq!(result.files, 1);
        assert_eq!(result.missing, vec!["lib/nope.so".to_string()]);
    }

    /// Поиск по образу: префикс сужает обход, лимит не даёт вывалить всё.
    #[test]
    fn list_files_filters_and_limits() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(400);
        let img = image(dir.path());

        let mut all = Vec::new();
        list_files(&img, "", 10_000, &mut all).unwrap();
        assert!(all.len() >= 400, "{}", all.len());
        assert!(all.iter().any(|f| f.path == "lib/lib0399.so"));

        let mut limited = Vec::new();
        list_files(&img, "", 10, &mut limited).unwrap();
        assert_eq!(limited.len(), 10);

        let mut scoped = Vec::new();
        list_files(&img, "lib", 10_000, &mut scoped).unwrap();
        assert!(!scoped.is_empty());
        // В выдачу попадает сам каталог-префикс и всё под ним, но не его
        // родители: они нужны только для обхода.
        assert!(scoped.iter().any(|f| f.path == "lib"));
        assert!(scoped
            .iter()
            .all(|f| f.path == "lib" || f.path.starts_with("lib/")));

        // Вложенный префикс: родитель нужен, чтобы дойти, но в выдачу
        // не попадает.
        let mut nested = Vec::new();
        list_files(&img, "lib/lib0100.so", 10_000, &mut nested).unwrap();
        assert!(nested.iter().all(|f| f.path == "lib/lib0100.so"));
    }

    fn pattern(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push(((state >> 24) as u8).wrapping_add((i % 251) as u8));
        }
        out
    }

    /// Параллельное копирование файлов не путает содержимое и создаёт
    /// вложенные каталоги, даже если выбраны только отдельные файлы.
    #[test]
    fn parallel_extract_preserves_nested_contents() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("many")).unwrap();

        let big = pattern(1_000_000, 1);
        let nested = pattern(350_000, 2);
        fs::write(root.join("big.bin"), &big).unwrap();
        fs::write(root.join("a/b/nested.bin"), &nested).unwrap();
        for i in 0..200u64 {
            fs::write(
                root.join(format!("many/f{:03}.bin", i)),
                pattern(2_000 + i as usize, i + 3),
            )
            .unwrap();
        }

        let img = image(root);
        let out = img.with_extension("parallel");
        let result = extract_selected(&img, &out, &img, &Selection::All, true).unwrap();
        assert_eq!(result.files, 202);
        assert_eq!(fs::read(out.join("big.bin")).unwrap(), big);
        assert_eq!(fs::read(out.join("a/b/nested.bin")).unwrap(), nested);
        for i in 0..200u64 {
            let rel = format!("many/f{:03}.bin", i);
            assert_eq!(
                fs::read(out.join(&rel)).unwrap(),
                pattern(2_000 + i as usize, i + 3),
                "{} mismatch",
                rel
            );
        }

        // Выбор только вложенного файла: родительские каталоги создаются
        // по требованию, остальные файлы не копируются.
        let picked = img.with_extension("picked-nested");
        let selection = Selection::from_paths(["a/b/nested.bin"]);
        let result = extract_selected(&img, &picked, &img, &selection, true).unwrap();
        assert_eq!(result.files, 1);
        assert_eq!(fs::read(picked.join("a/b/nested.bin")).unwrap(), nested);
        assert!(!picked.join("big.bin").exists());
    }

    #[test]
    fn cancelled_task_stops_extract() {
        if !mkfs_available() {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section(200);
        let img = image(dir.path());
        let out = img.with_extension("cancelled");
        let id = 930_001;
        assert!(crate::cancel::cancel_task(id));
        let result = crate::cancel::with_task(Some(id), || {
            extract_selected(&img, &out, &img, &Selection::All, true)
        });
        assert!(matches!(result, Err(MagicError::Cancelled(_))));
    }
}
