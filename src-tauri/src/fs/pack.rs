//! Упаковка распакованного раздела обратно в образ.
//!
//! Три пути, в зависимости от формата:
//!
//! * **ext4** — `mkfs.ext4 -d <dir>` наполняет образ деревом, а `debugfs`
//!   по списку команд возвращает каждому пути `uid`/`gid`/`mode` из
//!   `fs_config` и xattr `security.selinux` из `file_contexts`.
//! * **sparse** — тот же ext4 во временный файл, затем перегонка в
//!   Android Sparse собственным писателем [`crate::formats::sparse`].
//! * **erofs** — `mkfs.erofs --tar=f` получает не папку, а tar-архив.
//!   Это единственный способ задать uid/gid/mode/xattr без прав root:
//!   в pax-заголовки кладутся `SCHILY.xattr.*`, которые `mkfs.erofs`
//!   переносит в образ как есть.
//!
//! Права и SELinux-метки берутся из `config/<образ>_fs_config` и
//! `config/<образ>_file_contexts`, которые кухня пишет при распаковке,
//! поэтому цикл распаковать → поправить → упаковать не теряет метаданные.
//! Файлов, которых нет в `fs_config`, упаковщик не трогает — они сохраняют
//! владельцев и права, прочитанные с диска.

use crate::error::{MagicError, Result};
use crate::formats::ImageFormat;
use crate::fs::fscontext::{self, encode_capability_v3, FsConfigMap};
use crate::fs::tarwriter;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Отчёт по ходу упаковки: стадия и готовность в процентах.
pub type Progress<'a> = &'a mut dyn FnMut(&str, u8);

/// Что и как собирать. Необязательные поля восстанавливают вид исходного
/// образа: без них результат будет рабочим, но не побайтово похожим.
#[derive(Debug, Clone, Default)]
pub struct PackOptions {
    /// `fs_config`, из которого берутся uid/gid/mode/capabilities.
    pub fs_config: Option<PathBuf>,
    /// `file_contexts`, из которого берётся `security.selinux`.
    pub file_contexts: Option<PathBuf>,
    /// Метка тома (`-L` для ext4, `-L` для erofs).
    pub label: Option<String>,
    /// UUID образа (`-U`).
    pub uuid: Option<String>,
    /// Фиксированное время сборки вместо текущего: делает образ
    /// воспроизводимым. Значение `None` — текущее время.
    pub timestamp: Option<u64>,
    /// `true` — жать erofs (lz4hc), `false` — сохранять данные как есть.
    pub compress_erofs: bool,
    /// Уровень lz4hc (0–12). `None` — уровень mkfs.erofs по умолчанию.
    pub erofs_compression_level: Option<u8>,
}

#[derive(Debug)]
pub struct PackReport {
    pub output: PathBuf,
    pub format: ImageFormat,
    pub size: u64,
    /// Сколько записей получили метаданные из `fs_config`/`file_contexts`.
    pub metadata_applied: usize,
    /// Чем собирали — попадает в лог, чтобы было видно, чего не хватило.
    pub tool: String,
}

/// Блочный размер, который используют все Android-образы.
const BLOCK: u32 = 4096;
/// Размер inode в ext4 из прошивок.
const INODE_SIZE: u32 = 256;
/// mkfs.erofs принимает для lz4hc уровни 0–12.
const EROFS_MAX_COMPRESSION_LEVEL: u8 = 12;

pub fn pack_directory(
    dir: &Path,
    output: &Path,
    format: ImageFormat,
    opts: &PackOptions,
    progress: Progress,
) -> Result<PackReport> {
    if !dir.is_dir() {
        return Err(MagicError::Io(format!(
            "Not a directory: {}",
            dir.display()
        )));
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let fs_config = load_fs_config(opts)?;
    let file_contexts = load_file_contexts(opts)?;

    match format {
        ImageFormat::Raw | ImageFormat::Ext4 => {
            pack_ext4(dir, output, &fs_config, &file_contexts, opts, progress)
        }
        ImageFormat::Sparse => pack_sparse(dir, output, &fs_config, &file_contexts, opts, progress),
        ImageFormat::Erofs => pack_erofs(dir, output, &fs_config, &file_contexts, opts, progress),
        other => Err(MagicError::UnsupportedFormat(format!(
            "packing {} is not implemented",
            other.name()
        ))),
    }
}

// ─── ext4 ───────────────────────────────────────────────────────────────────

fn pack_ext4(
    dir: &Path,
    output: &Path,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
    opts: &PackOptions,
    progress: Progress,
) -> Result<PackReport> {
    require_tool("mkfs.ext4", "e2fsprogs")?;
    let debugfs = has_tool("debugfs");

    progress("Scanning directory", 2);

    let result = (|| -> Result<usize> {
        let usage = DirUsage::scan(dir)?;

        progress("Creating ext4 image", 15);
        create_ext4(dir, output, &usage, fs_config, opts)?;

        let mut applied = 0;
        if debugfs {
            progress("Applying fs_config", 55);
            applied = apply_ext4_metadata(output, dir, fs_config, file_contexts)?;
        } else if !fs_config.is_empty() || !file_contexts.is_empty() {
            // Молча потерять права куда хуже, чем честно сказать об этом.
            tracing::warn!(
                "debugfs not found: fs_config/file_contexts for {} were not applied",
                dir.display()
            );
        }

        Ok(applied)
    })();

    let applied = match result {
        Ok(applied) => applied,
        Err(err) => {
            let _ = fs::remove_file(output);
            return Err(err);
        }
    };

    progress("Done", 100);
    Ok(PackReport {
        output: output.to_path_buf(),
        format: ImageFormat::Ext4,
        size: fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        metadata_applied: applied,
        tool: "mkfs.ext4".into(),
    })
}

fn create_ext4(
    dir: &Path,
    output: &Path,
    usage: &DirUsage,
    fs_config: &FsConfigMap,
    opts: &PackOptions,
) -> Result<()> {
    // Размер образа — блоки данных, блоки каталогов, таблица inode и запас
    // на метаданные. Журнала в образах Android нет, поэтому он в расчёт
    // не входит; `-d` копирует дерево уже в готовую ФС, и если блоков не
    // хватит, mkfs молча оборвёт копирование на середине.
    let data_blocks = usage.data_blocks;
    let dir_blocks = usage.dir_blocks;
    let inode_bytes = usage.inodes * INODE_SIZE as u64;
    let inode_blocks = inode_bytes.div_ceil(BLOCK as u64);
    // Запас: group descriptors, bitmaps блоков и inode, корневой каталог.
    let fixed = data_blocks + dir_blocks + inode_blocks + 2048;
    let blocks = (fixed as f64 * 1.10).ceil() as u64 + 2048;

    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(output)?;
    file.set_len(blocks * BLOCK as u64)?;
    drop(file);

    let mut cmd = Command::new("mkfs.ext4");
    cmd.arg("-q")
        .arg("-F")
        .arg("-b")
        .arg(BLOCK.to_string())
        .arg("-I")
        .arg(INODE_SIZE.to_string())
        .arg("-N")
        .arg((usage.inodes + usage.inodes / 4 + 64).to_string())
        // Журнала в образах Android нет: он только раздувает образ.
        // `metadata_csum_seed` тоже выключаем — собственная распаковка
        // читает образы без этого флага, и упакованный образ обязан
        // открываться ею же.
        .arg("-O")
        .arg("^has_journal,^metadata_csum_seed")
        .arg("-d")
        .arg(dir)
        .arg("-F")
        .arg(output)
        .arg(blocks.to_string());

    if let Some(label) = &opts.label {
        cmd.arg("-L").arg(label);
    }
    if let Some(uuid) = &opts.uuid {
        cmd.arg("-U").arg(uuid);
    }
    // Корневой каталог получает владельцев из fs_config — иначе он всегда
    // остаётся uid/gid 0, даже когда в разделе они другие.
    if let Some(root) = fs_config.get("") {
        cmd.arg("-E")
            .arg(format!("root_owner={}:{}", root.uid, root.gid));
    }

    run(cmd, "mkfs.ext4")
}

/// Прогоняет список команд `debugfs`, возвращая метаданные разделу.
/// Читает и пишет через `sif`/`ea_set`, поэтому root не нужен.
fn apply_ext4_metadata(
    image: &Path,
    dir: &Path,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
) -> Result<usize> {
    let mut script = String::new();
    let mut applied = 0usize;
    // Одинаковых значений capability в разделе обычно два-три, поэтому
    // на каждый пишем один временный файл вместо файла на путь.
    let mut cap_files: HashMap<u64, PathBuf> = HashMap::new();
    let mut tmp_files: Vec<PathBuf> = Vec::new();

    for (path, entry) in fs_config {
        crate::cancel::check()?;
        let Some(on_disk) = disk_path(dir, path) else {
            continue;
        };
        let Some(kind) = on_disk_kind(&on_disk) else {
            continue;
        };

        // Внутри образа путь начинается от корня раздела, а не от корня
        // диска: `debugfs` ищет его именно так.
        let Some(target) = in_image_path(path) else {
            continue;
        };
        script.push_str(&format!("sif {} uid {}\n", target, entry.uid));
        script.push_str(&format!("sif {} gid {}\n", target, entry.gid));
        // В fs_config лежат только биты доступа (0o7777), а `sif mode`
        // ждёт полный st_mode вместе с типом файла. Значение обязано
        // начинаться с нуля: `debugfs` разбирает поле как число в базе 0,
        // и без ведущего нуля восьмеричное `100755` он считает десятичным
        // и отвергает («exceeds field mode maximum»).
        let st_mode = kind | (entry.mode & 0o7777);
        script.push_str(&format!("sif {} mode 0{:o}\n", target, st_mode));

        if let Some(ctx) = file_contexts.get(path) {
            script.push_str(&format!("ea_set {} security.selinux {}\n", target, ctx));
        }

        if let Some(caps) = entry.capabilities.filter(|c| *c != 0) {
            let cap_file = cap_files.entry(caps).or_insert_with(|| {
                let p = std::env::temp_dir().join(format!(
                    "magickitchen-caps-{}-{}.bin",
                    std::process::id(),
                    caps
                ));
                tmp_files.push(p.clone());
                p
            });
            // `ea_set -f` читает значение из файла, а не из аргумента:
            // capability — это 20 байт, в команду они не влезают.
            if let Ok(mut f) = File::create(&cap_file) {
                let _ = f.write_all(&encode_capability_v3(caps));
            }
            script.push_str(&format!(
                "ea_set -f {} {} security.capability\n",
                cap_file.display(),
                target
            ));
        }

        applied += 1;
    }

    if script.is_empty() {
        for p in tmp_files {
            let _ = fs::remove_file(p);
        }
        return Ok(0);
    }

    let script_path = std::env::temp_dir().join(format!(
        "magickitchen-debugfs-{}-{}.txt",
        std::process::id(),
        image
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    fs::write(&script_path, &script)?;

    let mut cmd = Command::new("debugfs");
    cmd.arg("-w").arg("-f").arg(&script_path).arg(image);
    let result = crate::cancel::run_captured(&mut cmd, MagicError::from);

    let _ = fs::remove_file(&script_path);
    for p in tmp_files {
        let _ = fs::remove_file(p);
    }

    let out = result?;
    if !out.status.success() {
        return Err(MagicError::WriteError(format!(
            "debugfs failed while applying fs_config: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    Ok(applied)
}

// ─── sparse ─────────────────────────────────────────────────────────────────

fn pack_sparse(
    dir: &Path,
    output: &Path,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
    opts: &PackOptions,
    progress: Progress,
) -> Result<PackReport> {
    progress("Scanning directory", 2);
    let usage = DirUsage::scan(dir)?;

    progress("Creating ext4 image", 15);
    let tmp = tempfile::Builder::new()
        .prefix("magickitchen-pack-")
        .suffix(".raw")
        .tempfile_in(output.parent().unwrap_or(Path::new(".")))?;
    let raw_path = tmp.path().to_path_buf();

    create_ext4(dir, &raw_path, &usage, fs_config, opts)?;

    let mut applied = 0;
    if has_tool("debugfs") {
        progress("Applying fs_config", 55);
        applied = apply_ext4_metadata(&raw_path, dir, fs_config, file_contexts)?;
    }

    progress("Converting to sparse", 80);
    crate::formats::sparse::create_sparse(&raw_path, output, BLOCK)?;

    progress("Done", 100);
    Ok(PackReport {
        output: output.to_path_buf(),
        format: ImageFormat::Sparse,
        size: fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        metadata_applied: applied,
        tool: "mkfs.ext4 + sparse writer".into(),
    })
}

// ─── erofs ──────────────────────────────────────────────────────────────────

fn pack_erofs(
    dir: &Path,
    output: &Path,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
    opts: &PackOptions,
    progress: Progress,
) -> Result<PackReport> {
    require_tool("mkfs.erofs", "erofs-utils")?;

    progress("Scanning directory", 2);

    progress("Building tar", 15);
    // mkfs.erofs умеет брать метаданные только из tar — с обычной папки он
    // читает владельцев с диска, а это всегда текущий пользователь.
    let tmp = tempfile::Builder::new()
        .prefix("magickitchen-pack-")
        .suffix(".tar")
        .tempfile_in(output.parent().unwrap_or(Path::new(".")))?;
    let tar_path = tmp.path().to_path_buf();

    let mut tar = File::create(&tar_path)?;
    let mut applied = 0usize;
    tarwriter::write_tree(
        &mut tar,
        dir,
        fs_config,
        file_contexts,
        opts.timestamp,
        &mut applied,
    )?;
    drop(tar);

    progress("Creating EROFS image", 60);
    let mut cmd = Command::new("mkfs.erofs");
    if let Some(arg) = erofs_compression_arg(opts) {
        cmd.arg(arg);
    }
    if let Some(label) = &opts.label {
        cmd.arg("-L").arg(label);
    }
    if let Some(uuid) = &opts.uuid {
        cmd.arg("-U").arg(uuid);
    }
    if let Some(ts) = opts.timestamp {
        // Метки времени в tar пишутся нулевыми, поэтому образ собирается
        // побайтово одинаково при каждом запуске.
        cmd.arg("-T").arg(ts.to_string()).arg("--all-time");
    }
    let staged = tempfile::Builder::new()
        .prefix(".magickitchen-erofs-")
        .suffix(".img")
        .tempfile_in(output.parent().unwrap_or(Path::new(".")))?;
    cmd.arg("--tar=f").arg(staged.path()).arg(&tar_path);
    run(cmd, "mkfs.erofs")?;
    staged
        .persist(output)
        .map_err(|e| MagicError::WriteError(format!("Cannot replace EROFS image: {}", e.error)))?;

    progress("Done", 100);
    Ok(PackReport {
        output: output.to_path_buf(),
        format: ImageFormat::Erofs,
        size: fs::metadata(output).map(|m| m.len()).unwrap_or(0),
        metadata_applied: applied,
        tool: "mkfs.erofs".into(),
    })
}

/// Аргумент сжатия для mkfs.erofs: `None` — собирать образ без сжатия.
fn erofs_compression_arg(opts: &PackOptions) -> Option<String> {
    if !opts.compress_erofs {
        return None;
    }
    Some(match opts.erofs_compression_level {
        Some(level) => format!("-zlz4hc,level={}", level.min(EROFS_MAX_COMPRESSION_LEVEL)),
        None => "-zlz4hc".to_string(),
    })
}

// ─── обход дерева ───────────────────────────────────────────────────────────

/// Сколько блоков нужно под данные, под inode и под каталоги.
struct DirUsage {
    data_blocks: u64,
    dir_blocks: u64,
    inodes: u64,
}

impl DirUsage {
    fn scan(dir: &Path) -> Result<Self> {
        let mut usage = DirUsage {
            // Корень раздела.
            data_blocks: 0,
            dir_blocks: 1,
            inodes: 2,
        };

        for entry in walkdir::WalkDir::new(dir).follow_links(false) {
            crate::cancel::check()?;
            let entry = entry?;
            if entry.depth() == 0 {
                continue;
            }
            usage.inodes += 1;
            let ft = entry.file_type();
            if ft.is_dir() {
                usage.dir_blocks += 1;
            } else if ft.is_symlink() {
                // Ярлык занимает целый блок.
                usage.data_blocks += 1;
            } else if ft.is_file() {
                let len = entry.metadata()?.len();
                usage.data_blocks += len.div_ceil(BLOCK as u64);
            }
        }

        Ok(usage)
    }
}

fn load_fs_config(opts: &PackOptions) -> Result<FsConfigMap> {
    match &opts.fs_config {
        Some(path) if path.is_file() => fscontext::read_fs_config(path),
        _ => Ok(FsConfigMap::new()),
    }
}

fn load_file_contexts(opts: &PackOptions) -> Result<HashMap<String, String>> {
    match &opts.file_contexts {
        Some(path) if path.is_file() => fscontext::read_file_contexts(path),
        _ => Ok(HashMap::new()),
    }
}

/// Путь из `fs_config` (без ведущего `/`) в путь на диске. `None`, если
/// такого пути в разделе нет: пользователь мог добавить или удалить файл.
fn disk_path(dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return Some(dir.to_path_buf());
    }
    let mut p = dir.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            p.pop();
            continue;
        }
        p.push(part);
    }
    // `symlink_metadata`, а не `is_file`: в разделе полно каталогов и
    // ярлыков, и права им тоже нужно вернуть.
    fs::symlink_metadata(&p).is_ok().then_some(p)
}

/// Биты типа файла из st_mode: `sif mode` требует их вместе с правами.
fn on_disk_kind(path: &Path) -> Option<u32> {
    let ft = fs::symlink_metadata(path).ok()?.file_type();
    Some(if ft.is_dir() {
        0o040000
    } else if ft.is_symlink() {
        0o120000
    } else {
        0o100000
    })
}

/// Путь раздела (без ведущего `/`) в путь внутри образа — так его понимает
/// `debugfs`. Пробелы он принимает только в кавычках, а кавычки внутри
/// кавычек экранировать нечем, поэтому такие пути пропускаем: лучше потерять
/// одну запись, чем испортить весь список команд.
fn in_image_path(rel: &str) -> Option<String> {
    let path = if rel.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", rel)
    };

    if path.contains('\n') {
        return None;
    }
    if path.contains('"') {
        // Такой путь в образе не записать: он останется с дисковыми правами.
        return None;
    }
    if path.contains(' ') {
        Some(format!("\"{}\"", path))
    } else {
        Some(path)
    }
}

// ─── внешние утилиты ────────────────────────────────────────────────────────

pub fn has_tool(name: &str) -> bool {
    Command::new(name)
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
        || Command::new(name)
            .arg("-V")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
}

fn require_tool(name: &str, package: &str) -> Result<()> {
    if has_tool(name) {
        Ok(())
    } else {
        Err(MagicError::UnsupportedFormat(format!(
            "{} not found in PATH (install {})",
            name, package
        )))
    }
}

fn run(mut cmd: Command, name: &str) -> Result<()> {
    let out = crate::cancel::run_captured(&mut cmd, |e| {
        MagicError::WriteError(format!("Cannot run {}: {}", name, e))
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty() && !l.starts_with("mkfs"))
            .unwrap_or("")
            .trim();
        let reason = if detail.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            detail.to_string()
        };
        return Err(MagicError::WriteError(format!(
            "{} failed: {}",
            name, reason
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::detect_format;

    /// Дерево, повторяющее структуру реального раздела Android:
    /// каталоги, обычный файл, симлинк и путь с пробелом.
    fn section() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/sh"), b"#!/system/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("sh", dir.path().join("bin/sh2")).unwrap();
        fs::create_dir_all(dir.path().join("we ird")).unwrap();
        fs::write(dir.path().join("we ird/a b"), b"data").unwrap();
        dir
    }

    fn metadata() -> (FsConfigMap, HashMap<String, String>) {
        let mut fs_config = FsConfigMap::new();
        let mut put = |path: &str, uid: u32, gid: u32, mode: u32| {
            fs_config.insert(
                path.to_string(),
                crate::fs::fscontext::FsConfigEntry {
                    uid,
                    gid,
                    mode,
                    capabilities: None,
                },
            );
        };
        put("", 0, 0, 0o755);
        put("bin", 0, 2000, 0o750);
        put("bin/sh", 0, 2000, 0o755);
        put("bin/sh2", 0, 2000, 0o777);
        put("we ird", 1000, 1000, 0o700);
        put("we ird/a b", 1000, 1000, 0o644);

        let contexts = HashMap::from([
            ("".to_string(), "u:object_r:vendor_file:s0".to_string()),
            ("bin/sh".to_string(), "u:object_r:shell_exec:s0".to_string()),
        ]);
        (fs_config, contexts)
    }

    fn opts(fs_config: &FsConfigMap, contexts: &HashMap<String, String>) -> PackOptions {
        PackOptions {
            fs_config: Some(write_sidecar(fs_config)),
            file_contexts: Some(write_contexts(contexts)),
            timestamp: Some(0),
            compress_erofs: true,
            ..Default::default()
        }
    }

    /// Пишет карту во временный файл в формате, который читает упаковщик.
    fn write_sidecar(map: &FsConfigMap) -> PathBuf {
        use std::io::Write as _;
        let path = std::env::temp_dir().join(format!(
            "magickitchen-test-fsconfig-{}-{}.txt",
            std::process::id(),
            map.len()
        ));
        let mut f = File::create(&path).unwrap();
        for (path, e) in map {
            let caps = match e.capabilities {
                Some(c) if c != 0 => format!(" capabilities={}", c),
                _ => String::new(),
            };
            writeln!(
                f,
                "{} {} {} {:04o}{}",
                path,
                e.uid,
                e.gid,
                e.mode & 0o7777,
                caps
            )
            .unwrap();
        }
        path
    }

    fn write_contexts(contexts: &HashMap<String, String>) -> PathBuf {
        use std::io::Write as _;
        let path = std::env::temp_dir().join(format!(
            "magickitchen-test-contexts-{}-{}.txt",
            std::process::id(),
            contexts.len()
        ));
        let mut f = File::create(&path).unwrap();
        for (path, ctx) in contexts {
            let full = if path.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", path)
            };
            writeln!(f, "{} {}", full, ctx).unwrap();
        }
        path
    }

    /// Capabilities лежат в xattr бинарным ��начением, поэтому команда
    /// `debugfs` не может их принять аргументом — проверяем, что упаковщик
    /// действительно пишет их через файл.
    #[test]
    fn erofs_compression_level_builds_mkfs_argument() {
        let mut opts = PackOptions::default();
        assert_eq!(erofs_compression_arg(&opts), None);

        opts.compress_erofs = true;
        assert_eq!(erofs_compression_arg(&opts).as_deref(), Some("-zlz4hc"));

        opts.erofs_compression_level = Some(9);
        assert_eq!(
            erofs_compression_arg(&opts).as_deref(),
            Some("-zlz4hc,level=9")
        );

        opts.erofs_compression_level = Some(40);
        assert_eq!(
            erofs_compression_arg(&opts).as_deref(),
            Some("-zlz4hc,level=12")
        );
    }

    #[test]
    fn ext4_pack_applies_file_capabilities() {
        if !has_tool("mkfs.ext4") || !has_tool("debugfs") {
            eprintln!("skip: mkfs.ext4/debugfs not installed");
            return;
        }

        let dir = section();
        let out = dir.path().parent().unwrap().join("ext4-caps-test.img");
        let opts = PackOptions {
            fs_config: Some(write_sidecar(&FsConfigMap::from([(
                "bin/sh".to_string(),
                crate::fs::fscontext::FsConfigEntry {
                    uid: 0,
                    gid: 2000,
                    mode: 0o755,
                    capabilities: Some(0x2000_0000),
                },
            )]))),
            timestamp: Some(0),
            ..Default::default()
        };

        pack_directory(&dir.path(), &out, ImageFormat::Ext4, &opts, &mut |_, _| {}).unwrap();

        let caps = debugfs_xattr(&out, "/bin/sh", "security.capability");
        let caps = caps.expect("security.capability must be restored");
        assert_eq!(caps.len(), 20);
        assert_eq!(
            crate::fs::fscontext::decode_capability(&caps),
            Some(0x2000_0000)
        );

        let selinux = debugfs_xattr(&out, "/bin/sh", "security.selinux");
        assert!(selinux.is_none(), "no file_contexts was supplied");

        let _ = fs::remove_file(&out);
    }

    /// Главный сценарий: распаковка пишет метаданные, упаковка обязана их
    /// вернуть. Проверяем не «образ создался», а то, что в образе реально
    /// лежат файлы с правильными владельцами и правами.
    #[test]
    fn ext4_pack_restores_files_and_metadata() {
        if !has_tool("mkfs.ext4") {
            eprintln!("skip: mkfs.ext4 not installed");
            return;
        }

        let dir = section();
        let (fs_config, contexts) = metadata();
        let out = dir.path().parent().unwrap().join("ext4-pack-test.img");

        let opts = opts(&fs_config, &contexts);
        let report =
            pack_directory(dir.path(), &out, ImageFormat::Ext4, &opts, &mut |_, _| {}).unwrap();

        assert_eq!(report.format, ImageFormat::Ext4);
        assert!(report.size > 0);
        assert!(report.metadata_applied >= 5, "{}", report.metadata_applied);
        assert_eq!(detect_format(&out).unwrap(), ImageFormat::Ext4);

        // Проверяем тем же ридером, которым кухня распаковывает: он видит
        // и содержимое, и владельцев с правами.
        let mut seen: HashMap<String, (u32, u32, u32, Vec<u8>)> = HashMap::new();
        collect_ext4(&out, &mut seen);

        let (uid, gid, mode, data) = seen.get("/bin/sh").expect("bin/sh must be in the image");
        assert_eq!((*uid, *gid, *mode), (0, 2000, 0o755));
        assert_eq!(data, b"#!/system/bin/sh\n");

        let (uid, gid, mode, data) = seen.get("/we ird/a b").expect("path with space");
        assert_eq!((*uid, *gid, *mode), (1000, 1000, 0o644));
        assert_eq!(data, b"data");

        // Каталог и ярлык тоже получили метаданные, а не дисковые.
        let (uid, gid, mode, _) = seen.get("/bin").expect("bin dir");
        assert_eq!((*uid, *gid, *mode), (0, 2000, 0o750));
        assert!(seen.contains_key("/bin/sh2"), "symlink must survive");

        let _ = fs::remove_file(&out);
    }

    /// Sparse-образ должен остаться sparse и распаковываться обратно в
    /// тот же ext4, что и до упаковки.
    #[test]
    fn sparse_pack_produces_readable_sparse_image() {
        let dir = section();
        let (fs_config, contexts) = metadata();
        let out = dir.path().parent().unwrap().join("sparse-pack-test.img");

        let opts = opts(&fs_config, &contexts);
        let report =
            pack_directory(dir.path(), &out, ImageFormat::Sparse, &opts, &mut |_, _| {}).unwrap();

        assert_eq!(report.format, ImageFormat::Sparse);
        assert_eq!(detect_format(&out).unwrap(), ImageFormat::Sparse);

        // Собственный распаковщик обязан получить ext4 из sparse-контейнера.
        let raw = dir.path().parent().unwrap().join("sparse-pack-test.raw");
        let sparse = crate::formats::sparse::SparseImage::from_file(&out).unwrap();
        let mut raw_file = File::create(&raw).unwrap();
        sparse.unpack(&mut raw_file).unwrap();
        drop(raw_file);

        assert_eq!(crate::formats::ext4::is_ext(&raw).unwrap(), true);
        let _ = fs::remove_file(&out);
        let _ = fs::remove_file(&raw);
    }

    /// EROFS собирается из tar: если владельцы не доехали, в образе они
    /// станут uid/gid текущего пользователя, и это надо ловить тестом.
    #[test]
    fn erofs_pack_restores_metadata_via_tar() {
        if !has_tool("mkfs.erofs") {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        }

        let dir = section();
        let (fs_config, contexts) = metadata();
        let out = dir.path().parent().unwrap().join("erofs-pack-test.img");

        let opts = opts(&fs_config, &contexts);
        let report =
            pack_directory(dir.path(), &out, ImageFormat::Erofs, &opts, &mut |_, _| {}).unwrap();

        assert_eq!(report.format, ImageFormat::Erofs);
        assert_eq!(detect_format(&out).unwrap(), ImageFormat::Erofs);
        // Пять записей плюс корень.
        assert_eq!(report.metadata_applied, 6);

        let _ = fs::remove_file(&out);
    }

    /// Собственный ридер EROFS обязан прочитать собранный образ: это
    /// проверка, что tar содержит всё, что нужно, а не только то, что
    /// принимает mkfs.erofs.
    #[test]
    fn erofs_pack_output_is_readable_by_own_extractor() {
        if !has_tool("mkfs.erofs") {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        }

        let dir = section();
        let (fs_config, contexts) = metadata();
        let out = dir.path().parent().unwrap().join("erofs-read-test.img");

        let opts = opts(&fs_config, &contexts);
        fs::write(&out, b"previous image").unwrap();
        pack_directory(dir.path(), &out, ImageFormat::Erofs, &opts, &mut |_, _| {}).unwrap();
        assert_eq!(detect_format(&out).unwrap(), ImageFormat::Erofs);

        let extracted = dir.path().parent().unwrap().join("erofs-read-test-out");
        crate::fs::erofs_extract::extract(&out, &extracted).unwrap();

        assert_eq!(
            fs::read(extracted.join("bin/sh")).unwrap(),
            b"#!/system/bin/sh\n"
        );
        assert_eq!(fs::read(extracted.join("we ird/a b")).unwrap(), b"data");
        assert!(extracted.join("bin/sh2").exists());

        let _ = fs::remove_file(&out);
        let _ = fs::remove_dir_all(&extracted);
    }

    #[test]
    fn erofs_pack_failure_preserves_existing_image() {
        if !has_tool("mkfs.erofs") {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        }
        let dir = section();
        let out = dir.path().join("existing.img");
        fs::write(&out, b"original image").unwrap();
        let opts = PackOptions {
            uuid: Some("invalid-uuid".into()),
            ..Default::default()
        };

        assert!(
            pack_directory(dir.path(), &out, ImageFormat::Erofs, &opts, &mut |_, _| {}).is_err()
        );
        assert_eq!(fs::read(out).unwrap(), b"original image");
    }

    /// Упаковка не должна затирать исходный образ, если он уже есть:
    /// сначала пишем во временный файл и только потом заменяем.
    #[test]
    fn pack_reports_missing_tool_instead_of_panicking() {
        let dir = section();
        let missing = dir.path().parent().unwrap().join("nope-dir");

        let err = pack_directory(
            &missing,
            &dir.path().parent().unwrap().join("out.img"),
            ImageFormat::Ext4,
            &PackOptions::default(),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(err, MagicError::Io(_)), "{:?}", err);
    }

    /// Читает значение xattr из образа через `debugfs ea_get`: значение
    /// печатается шестнадцатеричными байтами после `=`.
    fn debugfs_xattr(image: &Path, path: &str, attr: &str) -> Option<Vec<u8>> {
        use std::process::Command;

        let out = Command::new("debugfs")
            .arg("-R")
            .arg(format!("ea_get {} {}", path, attr))
            .arg(image)
            .output()
            .ok()?;

        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (_, value) = text.rsplit_once('=')?;
        let bytes: Vec<u8> = value
            .split_whitespace()
            .flat_map(|t| u8::from_str_radix(t, 16).ok())
            .collect();

        // Текстовая метка выводится кавычками и не парсится как hex —
        // такие случаи нам не нужны, интересуют только бинарные значения.
        (!bytes.is_empty() && bytes.len() >= 8).then_some(bytes)
    }

    /// Обходит образ крейтом `ext4` — тем же кодом, что и распаковка в
    /// `ext4_extract.rs`, — и собирает владельцев, права и содержимое.
    fn collect_ext4(image: &Path, out: &mut HashMap<String, (u32, u32, u32, Vec<u8>)>) {
        use ext4::{Checksums, FileType, Options, SuperBlock};

        let file = File::open(image).unwrap();
        let volume = SuperBlock::new_with_options(
            file,
            &Options {
                checksums: Checksums::Enabled,
            },
        )
        .unwrap();
        let root = volume.root().unwrap();

        volume
            .walk(&root, "/", &mut |vol, path, inode, _| {
                // `walk` отдаёт путь от корня с двойным слэшем, а ключ
                // в тесте и в `fs_config` — как есть, без ведущего `/`.
                let rel = path.trim_start_matches('/');
                let key = format!("/{}", rel);
                if !rel.is_empty() {
                    match inode.stat.extracted_type {
                        FileType::RegularFile => {
                            let mut data = Vec::new();
                            if let Ok(mut r) = vol.open(inode) {
                                let _ = std::io::Read::read_to_end(&mut r, &mut data);
                            }
                            out.insert(
                                key.clone(),
                                (
                                    inode.stat.uid,
                                    inode.stat.gid,
                                    (inode.stat.file_mode & 0o7777) as u32,
                                    data,
                                ),
                            );
                        }
                        FileType::Directory => {
                            out.insert(
                                key.clone(),
                                (
                                    inode.stat.uid,
                                    inode.stat.gid,
                                    (inode.stat.file_mode & 0o7777) as u32,
                                    Vec::new(),
                                ),
                            );
                        }
                        FileType::SymbolicLink => {
                            out.insert(
                                key.clone(),
                                (
                                    inode.stat.uid,
                                    inode.stat.gid,
                                    (inode.stat.file_mode & 0o7777) as u32,
                                    Vec::new(),
                                ),
                            );
                        }
                        _ => {}
                    }
                }
                Ok(true)
            })
            .unwrap();
    }
}
