//! Распаковка EROFS на чистом Rust, без FUSE и внешних утилит.
//!
//! Реализованы плоские раскладки данных (`FLAT_PLAIN`, `FLAT_INLINE`),
//! `CHUNK_BASED`, а также сжатые раскладки `COMPRESSED_FULL` и
//! `COMPRESSED_COMPACT` с алгоритмом LZ4 (ровно то, что использует
//! стандартный `mkfs.erofs -zlz4`/`-zlz4hc` — основной случай для
//! system/vendor-образов Android). Поддержан tail-packing (ztailpacking)
//! сжатых данных. Не поддержаны: LZMA/DEFLATE/ZSTD, большие физические
//! кластеры (BIG_PCLUSTER) и общие фрагменты (FRAGMENT_PCLUSTER) — такие
//! файлы пропускаются с понятной ошибкой, не прерывая распаковку целиком.

use super::fscontext::{decode_capability, project_dir_of, FsEntry};
use super::selection::Selection;
use crate::error::{MagicError, Result};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Сколько чего получилось при извлечении.
pub type Extracted = super::ext4_extract::Extracted;

const EROFS_MAGIC: u32 = 0xE0F5E1E2;
const SUPER_OFFSET: u64 = 0x400;
const ISLOTBITS: u32 = 5;
const NULL_ADDR: u64 = u64::MAX;
const ADDR_MASK_48: u64 = (1 << 48) - 1;
const ADDR_MASK_32: u64 = 0xFFFF_FFFF;

const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;

const DATALAYOUT_FLAT_PLAIN: u16 = 0;
const DATALAYOUT_COMPRESSED_FULL: u16 = 1;
const DATALAYOUT_FLAT_INLINE: u16 = 2;
const DATALAYOUT_COMPRESSED_COMPACT: u16 = 3;
const DATALAYOUT_CHUNK_BASED: u16 = 4;

const CHUNK_FORMAT_BLKBITS_MASK: u16 = 0x001F;
const CHUNK_FORMAT_INDEXES: u16 = 0x0020;
const CHUNK_FORMAT_48BIT: u16 = 0x0040;
const CHUNK_FORMAT_ALL: u16 = CHUNK_FORMAT_BLKBITS_MASK | CHUNK_FORMAT_INDEXES | CHUNK_FORMAT_48BIT;

/// `EROFS_FEATURE_INCOMPAT_48BIT` — расширенные 48-битные номера.
const FEATURE_INCOMPAT_48BIT: u32 = 0x2;

const I_VERSION_BIT: u16 = 0;
const I_DATALAYOUT_BIT: u16 = 1;
const I_VERSION_MASK: u16 = 0x01;
const I_DATALAYOUT_MASK: u16 = 0x07;
const I_NLINK_1_BIT: u16 = 4;
const I_DOT_OMITTED_BIT: u16 = 4;
const I_FORMAT_ALL: u16 = 0x1F;

const DIRENT_SIZE: usize = 12;
const NAME_LEN_MAX: usize = 255;
const CHUNK_INDEX_SIZE: usize = 8;
const BLOCK_MAP_ENTRY_SIZE: usize = 4;

// --- Z_EROFS (сжатые раскладки): типы логических кластеров и советы ---
//
// Формат сверен построчно с fs/erofs/{zmap.c,erofs_fs.h} ядра Linux.
// Поддерживается только "классическая" (lcluster-index) схема с алгоритмом
// LZ4 и физическими кластерами размером ровно в один блок (без
// BIG_PCLUSTER); это покрывает подавляющее большинство прошивок Android,
// собранных стандартным mkfs.erofs. Не поддержаны: LZMA/DEFLATE/ZSTD,
// большие физические кластеры (BIG_PCLUSTER), общие фрагменты
// (FRAGMENT_PCLUSTER) и новая расширенная extent-схема (advise EXTENTS
// для COMPRESSED_FULL) — для них возвращается понятная ошибка, и файл
// пропускается без прерывания всей распаковки.
const Z_LCLUSTER_TYPE_PLAIN: u8 = 0;
// 1 — HEAD1 (сжатый HEAD с algtype0): от HEAD2 он отличается только
// таблицей алгоритмов, поэтому отдельной константы нет.
const Z_LCLUSTER_TYPE_NONHEAD: u8 = 2;
const Z_LCLUSTER_TYPE_HEAD2: u8 = 3;

const Z_LI_HOLE: u16 = 1 << 14;
const Z_LI_D0_CBLKCNT: u32 = 1 << 11;

const Z_ADVISE_COMPACTED_2B_OR_EXTENTS: u16 = 0x0001;
const Z_ADVISE_BIG_PCLUSTER_1: u16 = 0x0002;
const Z_ADVISE_BIG_PCLUSTER_2: u16 = 0x0004;
const Z_ADVISE_FRAGMENT_PCLUSTER: u16 = 0x0020;

const Z_COMPRESSION_LZ4: u8 = 0;

const Z_MAP_HEADER_SIZE: u64 = 8;
/// Между заголовком и массивом индексов "полной" (не compact) раскладки
/// есть дополнительный зазор в 8 байт — см. Z_EROFS_VLE_LEGACY_HEADER_PADDING.
const Z_FULL_HEADER_PADDING: u64 = 8;
const Z_FULL_INDEX_ENTRY_SIZE: u64 = 8;

/// Расположение физических данных одного экстента.
enum PclusterLoc {
    /// Обычный блок образа (физический адрес в блоках).
    Block(u64),
    /// Данные лежат "хвостом" сразу за метаданными инода (ztailpacking).
    Inline(u64),
    /// Дыра — логический диапазон, заполняемый нулями.
    Hole,
}

/// Одна запись логического кластера, считанная с диска.
struct LclusterRec {
    ltype: u8,
    /// Для HEAD/PLAIN — смещение начала данных внутри логического кластера.
    clusterofs: u16,
    loc: PclusterLoc,
    /// Позиция сразу за этой записью метаданных (нужна для ztailpacking).
    nextpackoff: u64,
}

fn round_down(v: u64, align: u64) -> u64 {
    v - (v % align)
}

fn round_up8(v: u64) -> u64 {
    (v + 7) & !7
}

/// Символы, запрещённые в именах файлов на Windows.
const ILLEGAL: &[char] = &[':', '*', '?', '"', '<', '>', '|', '\\', '\u{0}'];

struct Superblock {
    blksz: u64,
    blkszbits: u32,
    root_nid: u64,
    meta_blkaddr: u64,
    xattr_blkaddr: u64,
}

struct Inode {
    offset: u64,
    nid: u64,
    datalayout: u16,
    inode_isize: u64,
    xattr_isize: u64,
    mode: u16,
    size: u64,
    uid: u32,
    gid: u32,
    blkaddr: u64,
    chunkformat: u16,
    // Сжатые раскладки (COMPRESSED_FULL / COMPRESSED_COMPACT)
    lclusterbits: u32,
    advise: u16,
    algtype0: u8,
    algtype1: u8,
    idata_size: u64,
}

struct Dirent {
    nid: u64,
    name: Vec<u8>,
    ftype: u8,
}

/// Фрагмент данных, начинаяющийся с логического смещения `la`.
struct Map {
    /// Абсолютное смещение в образе, соответствующее `la`.
    offset: u64,
    /// Длина фрагмента от `la`.
    len: u64,
    /// Фрагмент является дыркой (нули).
    hole: bool,
}

struct Reader {
    file: File,
    sb: Superblock,
    len: u64,
}

/// Файл, поставленный в очередь на извлечение после обхода дерева.
struct CopyJob {
    inode: Inode,
    dest: PathBuf,
    path: String,
    rel: PathBuf,
}

/// Переиспользуемые буферы одного воркера: сырой сжатый блок, результат
/// декомпрессии, буфер обычного копирования и кэш индексов lcluster'ов.
struct ExtractScratch {
    copy_buf: Vec<u8>,
    raw: Vec<u8>,
    decoded: Vec<u8>,
    meta: LclusterCache,
}

impl Default for ExtractScratch {
    fn default() -> Self {
        Self {
            copy_buf: vec![0u8; 256 * 1024],
            raw: Vec::new(),
            decoded: Vec::new(),
            meta: LclusterCache::default(),
        }
    }
}

/// Кэш чтения индексов сжатых файлов: полные индексы читаются крупными
/// кусками, компактные — по одной группе, а не отдельным `pread` на каждый
/// логический кластер.
#[derive(Default)]
struct LclusterCache {
    full_first_lcn: Option<u64>,
    full_buf: Vec<u8>,
    compact_key: Option<(u64, u64)>,
    compact_buf: Vec<u8>,
}

impl LclusterCache {
    fn reset(&mut self) {
        self.full_first_lcn = None;
        self.compact_key = None;
    }
}

/// Позиционное чтение без изменения файлового курсора: `pread` на Unix и
/// `seek_read` на Windows. Раньше здесь делались `try_clone` + `seek` +
/// `read`, что на каждом мелком чтении открывало новый дескриптор.
fn read_file_at(file: &File, len: u64, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    if offset >= len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("offset {} beyond end of image", offset),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0usize;
        while done < buf.len() {
            match file.seek_read(&mut buf[done..], offset + done as u64) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("unexpected EOF at offset {}", offset + done as u64),
                    ));
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

pub fn extract(image: &Path, output: &Path) -> Result<()> {
    run(
        image,
        output,
        true,
        &project_dir_of(output),
        &Selection::All,
        true,
    )
    .map(|_| ())
}

/// Как [`extract`], но с отчётом: сколько файлов и каталогов вышло.
pub fn extract_counted(image: &Path, output: &Path) -> Result<Extracted> {
    run(
        image,
        output,
        true,
        &project_dir_of(output),
        &Selection::All,
        true,
    )
}

/// Только `<image>_fs_config` / `<image>_file_contexts`, без копирования
/// файлов — для случая, когда дерево уже распаковано внешним `erofsfuse`.
/// `project_dir` — папка проекта: контексты пишутся в неё/config, а не в
/// точку монтирования образа.
pub fn extract_metadata_only(image: &Path, project_dir: &Path) -> Result<()> {
    run(
        image,
        project_dir,
        false,
        project_dir,
        &Selection::All,
        true,
    )
    .map(|_| ())
}

/// Извлекает только выбранные пути. Каталоги, где ничего не выбрано, не
/// читаются вовсе — на сжатом разделе это заметно быстрее полного обхода.
pub fn extract_selected(
    image: &Path,
    output: &Path,
    selection: &Selection,
    write_sidecars: bool,
) -> Result<Extracted> {
    run(
        image,
        output,
        true,
        &project_dir_of(output),
        selection,
        write_sidecars,
    )
}

fn run(
    image: &Path,
    output: &Path,
    copy: bool,
    project_dir: &Path,
    selection: &Selection,
    write_sidecars: bool,
) -> Result<Extracted> {
    let reader = Reader::open(image)?;
    fs::create_dir_all(output)?;

    let root = reader.read_inode(reader.sb.root_nid)?;
    if root.mode & S_IFMT != S_IFDIR {
        return Err(MagicError::ParseError(
            "ERoFS root inode is not a directory".into(),
        ));
    }

    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut stack = vec![(reader.sb.root_nid, PathBuf::new())];
    let (mut dirs, mut files) = (0usize, 0usize);
    let mut skipped: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut entries: Vec<FsEntry> = vec![reader.fs_entry(&root, String::new())];
    let mut created_dirs: HashSet<PathBuf> = HashSet::new();
    created_dirs.insert(output.to_path_buf());
    let mut jobs: Vec<CopyJob> = Vec::new();

    while let Some((nid, rel)) = stack.pop() {
        crate::cancel::check()?;
        let inode = match reader.read_inode(nid) {
            Ok(inode) => inode,
            Err(e) => {
                if crate::cancel::is_cancelled() {
                    return Err(crate::cancel::cancelled());
                }
                skipped.push(format!("{}: {}", rel.display(), e));
                continue;
            }
        };

        if inode.mode & S_IFMT != S_IFDIR {
            continue;
        }

        let dirents = match reader.read_dirents(&inode) {
            Ok(dirents) => dirents,
            Err(e) => {
                if crate::cancel::is_cancelled() {
                    return Err(crate::cancel::cancelled());
                }
                skipped.push(format!("{}: {}", rel.display(), e));
                continue;
            }
        };

        for dirent in dirents {
            crate::cancel::check()?;
            if dirent.nid == nid {
                continue; // "." и ".."
            }
            if dirent.nid & (1 << 63) != 0 {
                continue; // metabox — не поддерживается
            }

            let Some(name) = sanitize(&dirent.name) else {
                continue;
            };

            let child_rel = rel.join(&name);
            let path = child_rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");

            let is_dir = dirent.ftype == 2;

            // Каталог, внутри которого ничего не выбрано, не читаем:
            // на разделе в два гигабайта это главная экономия времени.
            if is_dir && !selection.may_contain(&path) {
                continue;
            }

            let dest = dedupe(output, &child_rel, &mut used);

            if !is_dir && !selection.wants(&path) {
                continue;
            }
            let child = match reader.read_inode(dirent.nid) {
                Ok(child) => child,
                Err(e) => {
                    skipped.push(format!("{}: {}", child_rel.display(), e));
                    continue;
                }
            };

            if is_dir {
                entries.push(reader.fs_entry(&child, path.clone()));
                seen.insert(path.clone());
                if copy && selection.wants(&path) {
                    ensure_dir(&mut created_dirs, &dest).map_err(MagicError::from)?;
                    dirs += 1;
                }
                stack.push((dirent.nid, child_rel));
                continue;
            }

            if !copy {
                entries.push(reader.fs_entry(&child, path.clone()));
                seen.insert(path.clone());
                continue;
            }

            // Родительские каталоги создаём заранее и один раз, чтобы
            // воркеры не устраивали гонку `create_dir_all` на каждом файле.
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(e) = ensure_dir(&mut created_dirs, parent) {
                        skipped.push(format!("{}: {}", child_rel.display(), MagicError::from(e)));
                        continue;
                    }
                }
            }

            jobs.push(CopyJob {
                inode: child,
                dest,
                path,
                rel: child_rel,
            });
        }
    }

    if copy && !jobs.is_empty() {
        crate::cancel::check()?;
        let token = crate::cancel::current_token();
        use rayon::prelude::*;

        // Ошибка на отдельном файле не должна abort-ить всё извлечение:
        // результаты собираем по порядку и пропускаем неудачные записи.
        let outcomes: Vec<Result<FsEntry>> = jobs
            .par_iter()
            .map_init(ExtractScratch::default, |scratch, job| {
                let mut extract = || -> Result<FsEntry> {
                    extract_file_inner(&reader, &job.inode, &job.dest, scratch)?;
                    Ok(reader.fs_entry(&job.inode, job.path.clone()))
                };
                match &token {
                    Some(token) => crate::cancel::with_token(token.clone(), extract),
                    None => extract(),
                }
            })
            .collect();

        for (job, outcome) in jobs.iter().zip(outcomes) {
            match outcome {
                Ok(entry) => {
                    entries.push(entry);
                    seen.insert(job.path.clone());
                    files += 1;
                }
                Err(e) => {
                    if matches!(e, MagicError::Cancelled(_))
                        || token.as_ref().is_some_and(|t| t.is_cancelled())
                    {
                        return Err(crate::cancel::cancelled());
                    }
                    skipped.push(format!("{}: {}", job.rel.display(), e));
                }
            }
        }
    }

    if !skipped.is_empty() {
        tracing::warn!(
            "erofs: skipped {} entries ({} shown)",
            skipped.len(),
            skipped.len().min(10)
        );
        for entry in skipped.iter().take(10) {
            tracing::warn!("erofs: skipped {}", entry);
        }
    }

    tracing::info!(
        "erofs: {} dirs, {} files, {} skipped",
        dirs,
        files,
        skipped.len()
    );

    let missing = match selection {
        Selection::All => Vec::new(),
        Selection::Only(wanted) => wanted
            .iter()
            .filter(|p| !seen.contains(*p))
            .cloned()
            .collect(),
    };

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    crate::cancel::check()?;
    if write_sidecars {
        super::fscontext::write_sidecars(&entries, image, project_dir)?;
    }
    Ok(Extracted {
        dirs,
        files,
        missing,
        entries,
    })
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

#[cfg(test)]
fn extract_file(reader: &Reader, inode: &Inode, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut scratch = ExtractScratch::default();
    extract_file_inner(reader, inode, dest, &mut scratch)
}

fn extract_file_inner(
    reader: &Reader,
    inode: &Inode,
    dest: &Path,
    scratch: &mut ExtractScratch,
) -> Result<()> {
    match inode.mode & S_IFMT {
        S_IFREG => {
            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            // Пишем во временный файл и подменяем цель только после успеха:
            // ошибка или отмена не должны портить уже существующий файл.
            let mut staged = tempfile::Builder::new()
                .prefix(".magickitchen-extract-")
                .tempfile_in(parent)?;
            reader.copy_data(inode, &mut staged, scratch)?;
            if staged.as_file().metadata()?.len() != inode.size {
                return Err(MagicError::CorruptedData(format!(
                    "file size does not match EROFS inode {}",
                    inode.nid
                )));
            }
            staged.persist(dest).map_err(|e| {
                MagicError::WriteError(format!("Cannot publish extracted file: {}", e.error))
            })?;
        }
        S_IFLNK => {
            let target = reader.read_link(inode, scratch)?;
            write_symlink(dest, &target)?;
        }
        // Устройства, fifo и сокеты в образе прошивки не восстанавливаются.
        _ => {}
    }
    Ok(())
}

impl Reader {
    fn open(image: &Path) -> Result<Self> {
        let file = File::open(image)?;
        let len = file.metadata()?.len();

        // 144 байт покрывает базовый суперблок вместе с расширенными полями.
        let mut sb = [0u8; 144];
        read_file_at(&file, len, SUPER_OFFSET, &mut sb)
            .map_err(|e| MagicError::ParseError(format!("Short superblock: {}", e)))?;

        if u32::from_le_bytes(sb[0..4].try_into().unwrap()) != EROFS_MAGIC {
            return Err(MagicError::InvalidSignature(
                "Not an EROFS image (bad magic)".into(),
            ));
        }

        let blkszbits = sb[0x0C];
        if !(9..=16).contains(&blkszbits) {
            return Err(MagicError::ParseError(format!(
                "Unsupported block size shift: {}",
                blkszbits
            )));
        }

        let feature_incompat = u32::from_le_bytes(sb[0x50..0x54].try_into().unwrap());

        // 64-битный root nid используется только при feature 48BIT
        // (иначе это поле может быть занято расширением).
        let root_nid = if feature_incompat & FEATURE_INCOMPAT_48BIT != 0 {
            u64::from_le_bytes(sb[0x70..0x78].try_into().unwrap())
        } else {
            0
        };

        let root_nid = if root_nid != 0 {
            root_nid
        } else {
            u16::from_le_bytes(sb[0x0E..0x10].try_into().unwrap()) as u64
        };

        Ok(Reader {
            file,
            sb: Superblock {
                blksz: 1u64 << blkszbits,
                blkszbits: blkszbits as u32,
                root_nid,
                meta_blkaddr: u32::from_le_bytes(sb[0x28..0x2C].try_into().unwrap()) as u64,
                xattr_blkaddr: u32::from_le_bytes(sb[0x2C..0x30].try_into().unwrap()) as u64,
            },
            len,
        })
    }

    /// Аналог `erofs_iloc`: позиция инода в образе.
    fn inode_offset(&self, nid: u64) -> u64 {
        self.sb.meta_blkaddr * self.sb.blksz + (nid << ISLOTBITS)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_file_at(&self.file, self.len, offset, buf)
    }

    fn read_inode(&self, nid: u64) -> Result<Inode> {
        let offset = self.inode_offset(nid);
        let mut buf = [0u8; 32];

        self.read_at(offset, &mut buf)
            .map_err(|e| MagicError::ParseError(format!("Cannot read inode {}: {}", nid, e)))?;

        let ifmt = u16::from_le_bytes(buf[0..2].try_into().unwrap());
        if ifmt & !I_FORMAT_ALL != 0 {
            return Err(MagicError::ParseError(format!(
                "Unsupported inode format 0x{:04x} at nid {}",
                ifmt, nid
            )));
        }

        let datalayout = (ifmt >> I_DATALAYOUT_BIT) & I_DATALAYOUT_MASK;
        let version = (ifmt >> I_VERSION_BIT) & I_VERSION_MASK;

        let (inode_isize, xattr_icount) = if version == 1 {
            let mut ext = [0u8; 64];
            self.read_at(offset, &mut ext)
                .map_err(|e| MagicError::ParseError(format!("Cannot read inode {}: {}", nid, e)))?;
            buf.copy_from_slice(&ext[..32]);
            (64u64, u16::from_le_bytes(ext[2..4].try_into().unwrap()))
        } else {
            (32u64, u16::from_le_bytes(buf[2..4].try_into().unwrap()))
        };

        let mode = u16::from_le_bytes(buf[4..6].try_into().unwrap());
        let nb = u16::from_le_bytes(buf[6..8].try_into().unwrap());
        let size = if version == 1 {
            u64::from_le_bytes(buf[8..16].try_into().unwrap())
        } else {
            u32::from_le_bytes(buf[8..12].try_into().unwrap()) as u64
        };
        let iu = u32::from_le_bytes(buf[16..20].try_into().unwrap());

        // `i_uid`/`i_gid`: 4 байта в расширенном иноде, 2 байта в компактном
        // (оба варианта укладываются в уже прочитанные первые 32 байта).
        let (uid, gid) = if version == 1 {
            (
                u32::from_le_bytes(buf[24..28].try_into().unwrap()),
                u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            )
        } else {
            (
                u16::from_le_bytes(buf[24..26].try_into().unwrap()) as u32,
                u16::from_le_bytes(buf[26..28].try_into().unwrap()) as u32,
            )
        };

        // `erofs_xattr_ibody_size`: 12 байт заголовка + 4 на каждый доп. xattr.
        let xattr_isize = if xattr_icount == 0 {
            0
        } else {
            12 + 4 * (xattr_icount as u64 - 1)
        };

        let mut blkaddr = NULL_ADDR;
        let mut chunkformat = 0u16;

        let is_compressed = matches!(
            datalayout,
            DATALAYOUT_COMPRESSED_FULL | DATALAYOUT_COMPRESSED_COMPACT
        );

        match mode & S_IFMT {
            S_IFDIR | S_IFREG | S_IFLNK if !is_compressed => {
                // i_nb — это startblk_hi только если выставлен бит NLINK_1
                // и инод не является каталогом; иначе там лежит nlink.
                let (hi, mask) = if mode & S_IFMT != S_IFDIR && (ifmt >> I_NLINK_1_BIT) & 1 == 1 {
                    (nb as u64, ADDR_MASK_48)
                } else {
                    (0, ADDR_MASK_32)
                };

                blkaddr = (iu as u64 & mask) | (hi << 32);

                if datalayout == DATALAYOUT_FLAT_PLAIN && (blkaddr ^ NULL_ADDR) & mask == 0 {
                    blkaddr = NULL_ADDR;
                }
            }
            _ => {}
        }

        if datalayout == DATALAYOUT_CHUNK_BASED {
            chunkformat = u16::from_le_bytes(buf[16..18].try_into().unwrap());
            if chunkformat & !CHUNK_FORMAT_ALL != 0 {
                return Err(MagicError::UnsupportedFormat(format!(
                    "Unsupported chunk format 0x{:04x} at nid {}",
                    chunkformat, nid
                )));
            }
        }

        let _dot_omitted = mode & S_IFMT == S_IFDIR && (ifmt >> I_DOT_OMITTED_BIT) & 1 == 1;

        let mut lclusterbits = 0u32;
        let mut advise = 0u16;
        let mut algtype0 = 0u8;
        let mut algtype1 = 0u8;
        let mut idata_size = 0u64;

        if is_compressed && mode & S_IFMT == S_IFREG {
            // `struct z_erofs_map_header`: 8 байт сразу после инода и его
            // xattr-хвоста, выровненные по 8-байтной границе.
            let hdr_pos = round_up8(offset + inode_isize + xattr_isize);
            let mut hdr = [0u8; 8];
            self.read_at(hdr_pos, &mut hdr).map_err(|e| {
                MagicError::ParseError(format!(
                    "Cannot read z_erofs_map_header at nid {}: {}",
                    nid, e
                ))
            })?;

            idata_size = u16::from_le_bytes(hdr[2..4].try_into().unwrap()) as u64;
            advise = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
            algtype0 = hdr[6] & 0x0F;
            algtype1 = (hdr[6] >> 4) & 0x0F;
            lclusterbits = self.sb.blkszbits + (hdr[7] & 0x0F) as u32;

            if advise & Z_ADVISE_FRAGMENT_PCLUSTER != 0 {
                return Err(MagicError::UnsupportedFormat(
                    "EROFS fragment pclusters (shared tail dedup) are not supported".into(),
                ));
            }
            if advise & (Z_ADVISE_BIG_PCLUSTER_1 | Z_ADVISE_BIG_PCLUSTER_2) != 0 {
                return Err(MagicError::UnsupportedFormat(
                    "EROFS big physical clusters are not supported".into(),
                ));
            }
            if datalayout == DATALAYOUT_COMPRESSED_FULL
                && advise & Z_ADVISE_COMPACTED_2B_OR_EXTENTS != 0
            {
                return Err(MagicError::UnsupportedFormat(
                    "EROFS extent-metadata compression layout is not supported".into(),
                ));
            }
            if lclusterbits > 14 {
                return Err(MagicError::UnsupportedFormat(format!(
                    "Unsupported EROFS logical cluster size (2^{})",
                    lclusterbits
                )));
            }
        }

        Ok(Inode {
            offset,
            nid,
            datalayout,
            inode_isize,
            xattr_isize,
            mode,
            size,
            uid,
            gid,
            blkaddr,
            chunkformat,
            lclusterbits,
            advise,
            algtype0,
            algtype1,
            idata_size,
        })
    }

    /// Порт `__erofs_map_blocks` для не-сжатых раскладок.
    fn map_blocks(&self, inode: &Inode, la: u64) -> Result<Map> {
        let blksz = self.sb.blksz;

        if inode.datalayout == DATALAYOUT_CHUNK_BASED {
            let chunkbits = (inode.chunkformat & CHUNK_FORMAT_BLKBITS_MASK) as u64;
            if chunkbits == 0 {
                return Err(MagicError::ParseError("Invalid chunk block shift".into()));
            }

            let unit = if inode.chunkformat & CHUNK_FORMAT_INDEXES != 0 {
                CHUNK_INDEX_SIZE as u64
            } else {
                BLOCK_MAP_ENTRY_SIZE as u64
            };

            let chunknr = la >> chunkbits;
            let chunk_start = chunknr << chunkbits;
            let head = inode.offset + inode.inode_isize + inode.xattr_isize;
            let pos = head.div_ceil(unit) * unit + unit * chunknr;

            let startblk = if inode.chunkformat & CHUNK_FORMAT_INDEXES != 0 {
                let mut idx = [0u8; CHUNK_INDEX_SIZE];
                self.read_at(pos, &mut idx)
                    .map_err(|e| MagicError::ParseError(format!("chunk index read: {}", e)))?;
                let addrmask = if inode.chunkformat & CHUNK_FORMAT_48BIT != 0 {
                    ADDR_MASK_48
                } else {
                    ADDR_MASK_32
                };
                let lo = u32::from_le_bytes(idx[0..4].try_into().unwrap()) as u64;
                let hi = u16::from_le_bytes(idx[4..6].try_into().unwrap()) as u64;
                ((hi << 32) | lo) & addrmask
            } else {
                let mut entry = [0u8; 4];
                self.read_at(pos, &mut entry)
                    .map_err(|e| MagicError::ParseError(format!("block map read: {}", e)))?;
                u32::from_le_bytes(entry) as u64
            };

            if startblk == NULL_ADDR {
                return Err(MagicError::ParseError(
                    "Hole inside a chunk-based file".into(),
                ));
            }

            let rest = inode.size - chunk_start;
            let rounded = rest.div_ceil(blksz) * blksz;
            let len = (1u64 << chunkbits).min(rounded);

            return Ok(Map {
                offset: startblk * blksz + (la - chunk_start),
                len,
                hole: false,
            });
        }

        let tailpacking = inode.datalayout == DATALAYOUT_FLAT_INLINE;

        if !tailpacking && inode.blkaddr == NULL_ADDR {
            return Ok(Map {
                offset: 0,
                len: inode.size - la,
                hole: true,
            });
        }

        let nblocks = inode.size.div_ceil(blksz);
        let pos = (nblocks - tailpacking as u64) * blksz;

        if la < pos {
            Ok(Map {
                offset: inode.blkaddr * blksz + la,
                len: pos - la,
                hole: false,
            })
        } else {
            // tail-packed: данные лежат в хвосте самого инода
            let head = inode.offset + inode.inode_isize + inode.xattr_isize;
            Ok(Map {
                offset: head + (la - pos),
                len: inode.size - la,
                hole: false,
            })
        }
    }

    fn read_range(&self, inode: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut done = 0usize;

        while done < buf.len() {
            crate::cancel::check()?;
            let la = offset + done as u64;
            if la >= inode.size {
                break;
            }

            let map = self.map_blocks(inode, la)?;
            let n = ((buf.len() - done) as u64)
                .min(map.len)
                .min(inode.size - la) as usize;
            if n == 0 {
                break;
            }

            if map.hole {
                for b in &mut buf[done..done + n] {
                    *b = 0;
                }
            } else {
                self.read_at(map.offset, &mut buf[done..done + n])
                    .map_err(|e| MagicError::Io(format!("Read data: {}", e)))?;
            }

            done += n;
        }

        Ok(done)
    }

    fn copy_data(
        &self,
        inode: &Inode,
        out: &mut impl Write,
        scratch: &mut ExtractScratch,
    ) -> Result<()> {
        if matches!(
            inode.datalayout,
            DATALAYOUT_COMPRESSED_FULL | DATALAYOUT_COMPRESSED_COMPACT
        ) {
            return self.copy_compressed_data(inode, out, scratch);
        }

        let mut offset = 0u64;
        while offset < inode.size {
            crate::cancel::check()?;
            let want = (inode.size - offset).min(scratch.copy_buf.len() as u64) as usize;
            let n = self.read_range(inode, offset, &mut scratch.copy_buf[..want])?;
            if n == 0 {
                break;
            }
            out.write_all(&scratch.copy_buf[..n])?;
            offset += n as u64;
        }

        Ok(())
    }

    /// Считывает и распаковывает файл в раскладке `COMPRESSED_FULL` /
    /// `COMPRESSED_COMPACT`, записывая результат последовательно в `out`.
    ///
    /// Проходит логические кластеры от начала файла до конца: каждая
    /// запись типа HEAD/PLAIN начинает новый физический кластер (pcluster),
    /// а записи NONHEAD лишь продлевают текущий. Граница между кластерами
    /// — это и есть длина распакованных данных предыдущего pcluster'а, что
    /// избавляет от необходимости портировать поиск вперёд/назад,
    /// используемый ядром для произвольного доступа.
    fn copy_compressed_data(
        &self,
        inode: &Inode,
        out: &mut impl Write,
        scratch: &mut ExtractScratch,
    ) -> Result<()> {
        if inode.size == 0 {
            return Ok(());
        }

        let lclustersize = 1u64 << inode.lclusterbits;
        let nlcn = inode.size.div_ceil(lclustersize).max(1);
        let ebase = inode.offset + inode.inode_isize + inode.xattr_isize;
        scratch.meta.reset();

        struct Pending {
            ltype: u8,
            la_start: u64,
            loc: PclusterLoc,
        }
        let mut pending: Option<Pending> = None;
        let mut last_nextpackoff = 0u64;

        for lcn in 0..nlcn {
            crate::cancel::check()?;
            let rec = self.read_lcluster_cached(inode, ebase, nlcn, lcn, &mut scratch.meta)?;
            last_nextpackoff = rec.nextpackoff;

            if rec.ltype == Z_LCLUSTER_TYPE_NONHEAD {
                continue;
            }

            let la_start = (lcn << inode.lclusterbits) + rec.clusterofs as u64;
            if let Some(p) = pending.take() {
                let la_len = la_start.saturating_sub(p.la_start);
                // Экстент, упирающийся в конец файла, при ztailpacking лежит
                // сразу за метаданными (граница может задаваться завершающей
                // записью-маркером, поэтому проверяем здесь, а не только после цикла).
                let loc = if inode.idata_size > 0 && la_start >= inode.size {
                    PclusterLoc::Inline(last_nextpackoff)
                } else {
                    p.loc
                };
                self.emit_extent(inode, p.ltype, p.la_start, la_len, &loc, out, scratch)?;
            }
            pending = Some(Pending {
                ltype: rec.ltype,
                la_start,
                loc: rec.loc,
            });
        }

        if let Some(p) = pending {
            let la_len = inode.size.saturating_sub(p.la_start);
            // ztailpacking: хвостовой экстент упакован сразу за метаданными
            // инода, а не в отдельном блоке.
            let loc = if inode.idata_size > 0 {
                PclusterLoc::Inline(last_nextpackoff)
            } else {
                p.loc
            };
            self.emit_extent(inode, p.ltype, p.la_start, la_len, &loc, out, scratch)?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_extent(
        &self,
        inode: &Inode,
        ltype: u8,
        _la_start: u64,
        la_len: u64,
        loc: &PclusterLoc,
        out: &mut impl Write,
        scratch: &mut ExtractScratch,
    ) -> Result<()> {
        if la_len == 0 {
            return Ok(());
        }
        crate::cancel::check()?;

        let phys_len = if inode.idata_size > 0 && matches!(loc, PclusterLoc::Inline(_)) {
            inode.idata_size
        } else {
            self.sb.blksz
        };

        let (base_off, avail) = match *loc {
            PclusterLoc::Hole => {
                let zeros = [0u8; 8192];
                let mut remaining = la_len;
                while remaining > 0 {
                    crate::cancel::check()?;
                    let count = remaining.min(zeros.len() as u64) as usize;
                    out.write_all(&zeros[..count])?;
                    remaining -= count as u64;
                }
                return Ok(());
            }
            PclusterLoc::Block(pblk) => (pblk * self.sb.blksz, phys_len),
            PclusterLoc::Inline(pos) => (pos, phys_len),
        };

        let avail = avail.min(self.len.saturating_sub(base_off)) as usize;
        let ExtractScratch { raw, decoded, .. } = scratch;
        raw.resize(avail, 0);
        self.read_at(base_off, raw.as_mut_slice())
            .map_err(|e| MagicError::Io(format!("Read compressed extent: {}", e)))?;
        let raw = raw.as_slice();

        if ltype == Z_LCLUSTER_TYPE_PLAIN {
            // Кластер без сжатия: физические байты — это и есть данные.
            if raw.len() < la_len as usize {
                return Err(MagicError::CorruptedData(
                    "EROFS plain extent extends beyond image".into(),
                ));
            }
            out.write_all(&raw[..la_len as usize])?;
            return Ok(());
        }

        let alg = if ltype == Z_LCLUSTER_TYPE_HEAD2 {
            inode.algtype1
        } else {
            inode.algtype0
        };
        if alg != Z_COMPRESSION_LZ4 {
            return Err(MagicError::UnsupportedFormat(format!(
                "EROFS compression algorithm {} is not supported (only LZ4)",
                alg
            )));
        }

        // mkfs.erofs выравнивает сжатые данные по концу блока и дополняет
        // начало нулями (ядро пропускает их в z_erofs_fixup_insize).
        let margin = raw.iter().position(|&b| b != 0).unwrap_or(raw.len());
        let body = &raw[margin..];
        // Длина сжатого потока внутри блока не хранится: данные могут
        // сопровождаться нулевым хвостом-паддингом. Начинаем с длины без
        // хвостовых нулей и наращиваем, пока поток не декодируется точно.
        let trimmed = body.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
        let decoded_len = la_len as usize;
        let decoded_size = i32::try_from(decoded_len).map_err(|_| {
            MagicError::CorruptedData(format!("EROFS extent too large: {} bytes", decoded_len))
        })?;
        if decoded.len() < decoded_len {
            decoded.resize(decoded_len, 0);
        }
        let out_buf = &mut decoded[..decoded_len];

        let mut ok = false;
        let mut last_err = String::new();
        for n in trimmed.max(1)..=body.len() {
            crate::cancel::check()?;
            match lz4::block::decompress_to_buffer(&body[..n], Some(decoded_size), out_buf) {
                Ok(d) if d == decoded_len => {
                    ok = true;
                    break;
                }
                Ok(_) => {}
                Err(e) => last_err = e.to_string(),
            }
        }
        if !ok {
            return Err(MagicError::CorruptedData(format!(
                "LZ4 decompress failed: {}",
                last_err
            )));
        }
        out.write_all(out_buf)?;
        Ok(())
    }

    /// Читает запись логического кластера `lcn`, определяя раскладку
    /// (полная / компактная) по `inode.datalayout`.
    fn read_lcluster_cached(
        &self,
        inode: &Inode,
        ebase: u64,
        totalidx: u64,
        lcn: u64,
        cache: &mut LclusterCache,
    ) -> Result<LclusterRec> {
        if lcn >= totalidx || inode.lclusterbits > 14 {
            return Err(MagicError::ParseError(format!(
                "lcn {} out of range for nid {}",
                lcn, inode.nid
            )));
        }
        if inode.datalayout == DATALAYOUT_COMPRESSED_COMPACT {
            self.read_compact_lcluster(
                inode,
                round_up8(ebase) + Z_MAP_HEADER_SIZE,
                totalidx,
                lcn,
                cache,
            )
        } else {
            self.read_full_lcluster(inode, ebase, totalidx, lcn, cache)
        }
    }

    /// Порт `z_erofs_load_full_lcluster` (раскладка `COMPRESSED_FULL`).
    /// Индекс читается кусками по несколько килобайт: последовательный обход
    /// файла больше не делает системный вызов на каждый кластер.
    fn read_full_lcluster(
        &self,
        _inode: &Inode,
        ebase: u64,
        totalidx: u64,
        lcn: u64,
        cache: &mut LclusterCache,
    ) -> Result<LclusterRec> {
        const CHUNK_ENTRIES: u64 = 1024;
        let index_start = round_up8(ebase) + Z_MAP_HEADER_SIZE + Z_FULL_HEADER_PADDING;
        let cached = cache.full_first_lcn.is_some_and(|first| {
            let entries = (cache.full_buf.len() / Z_FULL_INDEX_ENTRY_SIZE as usize) as u64;
            lcn >= first && lcn < first + entries
        });
        if !cached {
            let count = CHUNK_ENTRIES.min(totalidx - lcn) as usize;
            let start = index_start + lcn * Z_FULL_INDEX_ENTRY_SIZE;
            cache
                .full_buf
                .resize(count * Z_FULL_INDEX_ENTRY_SIZE as usize, 0);
            self.read_at(start, &mut cache.full_buf)
                .map_err(|e| MagicError::ParseError(format!("full lcluster read: {}", e)))?;
            cache.full_first_lcn = Some(lcn);
        }

        let first = cache.full_first_lcn.unwrap_or(lcn);
        let rel = (lcn - first) as usize * Z_FULL_INDEX_ENTRY_SIZE as usize;
        let buf = &cache.full_buf[rel..rel + Z_FULL_INDEX_ENTRY_SIZE as usize];
        let pos = index_start + lcn * Z_FULL_INDEX_ENTRY_SIZE;

        let advise = u16::from_le_bytes(buf[0..2].try_into().unwrap());
        let ltype = (advise & 0x3) as u8;
        let nextpackoff = pos + Z_FULL_INDEX_ENTRY_SIZE;

        if ltype == Z_LCLUSTER_TYPE_NONHEAD {
            return Ok(LclusterRec {
                ltype,
                clusterofs: 0,
                loc: PclusterLoc::Hole, // не используется вызывающим кодом
                nextpackoff,
            });
        }

        let clusterofs = u16::from_le_bytes(buf[2..4].try_into().unwrap());
        let loc = if advise & Z_LI_HOLE != 0 {
            PclusterLoc::Hole
        } else {
            let blkaddr = u32::from_le_bytes(buf[4..8].try_into().unwrap());
            PclusterLoc::Block(blkaddr as u64)
        };

        Ok(LclusterRec {
            ltype,
            clusterofs,
            loc,
            nextpackoff,
        })
    }

    /// Порт `z_erofs_load_compact_lcluster` (раскладка `COMPRESSED_COMPACT`,
    /// без поддержки BIG_PCLUSTER — она отклоняется ещё в `read_inode`).
    ///
    /// `header_end` — позиция сразу после 8-байтного `z_erofs_map_header`
    /// (т.е. `round_up8(ebase) + 8`). Группа индексов кэшируется, так как
    /// один `read_at` покрывает до 16 логических кластеров.
    fn read_compact_lcluster(
        &self,
        inode: &Inode,
        header_end: u64,
        totalidx: u64,
        lcn: u64,
        cache: &mut LclusterCache,
    ) -> Result<LclusterRec> {
        let lclusterbits = inode.lclusterbits;

        // Выравнивание начального 4-байтного ("compact_4b") участка по 32
        // байтам, за которым (если разрешено заголовком) идёт более
        // компактный 2-байтный участок.
        let compacted_4b_initial = ((32 - header_end % 32) / 4) & 7;
        let mut compacted_2b = 0u64;
        if inode.advise & Z_ADVISE_COMPACTED_2B_OR_EXTENTS != 0 && compacted_4b_initial < totalidx {
            compacted_2b = round_down(totalidx - compacted_4b_initial, 16);
        }

        let mut pos = header_end;
        let mut amortizedshift = 2u64; // 4 байта/кластер (compact_4b)
        let mut lcn = lcn;
        if lcn >= compacted_4b_initial {
            pos += compacted_4b_initial * 4;
            lcn -= compacted_4b_initial;
            if lcn < compacted_2b {
                amortizedshift = 1; // 2 байта/кластер (compact_2b)
            } else {
                pos += compacted_2b * 2;
                lcn -= compacted_2b;
            }
        }
        pos += lcn * (1u64 << amortizedshift);

        let vcnt: u64 = if amortizedshift == 2 && lclusterbits <= 14 {
            2
        } else if amortizedshift == 1 && lclusterbits <= 12 {
            16
        } else {
            return Err(MagicError::UnsupportedFormat(
                "Unsupported EROFS compact index packing".into(),
            ));
        };
        let groupsize = vcnt << amortizedshift;

        let group_start = round_down(pos, groupsize);
        let key = (group_start, groupsize);
        if cache.compact_key != Some(key) {
            if cache.compact_buf.len() as u64 != groupsize {
                cache.compact_buf.resize(groupsize as usize, 0);
            }
            self.read_at(group_start, &mut cache.compact_buf)
                .map_err(|e| MagicError::ParseError(format!("compact lcluster read: {}", e)))?;
            cache.compact_key = Some(key);
        }
        let group = cache.compact_buf.as_slice();

        let nextpackoff = group_start + groupsize;
        let i = ((pos - group_start) >> amortizedshift) as usize;

        let lobits = lclusterbits.max(12); // max(lclusterbits, ilog2(D0_CBLKCNT)+1)
        let encodebits = ((groupsize - 4) * 8 / vcnt) as u32;

        let decode = |slot: usize| -> Result<(u32, u8)> {
            let bitpos = encodebits as u64 * slot as u64;
            let bytepos = (bitpos / 8) as usize;
            let shift = (bitpos % 8) as u32;
            if bytepos + 4 > group.len() {
                return Err(MagicError::ParseError(
                    "compact lcluster slot out of range".into(),
                ));
            }
            let v = u32::from_le_bytes(group[bytepos..bytepos + 4].try_into().unwrap()) >> shift;
            let lo = v & ((1u32 << lobits) - 1);
            let ty = ((v >> lobits) & 3) as u8;
            Ok((lo, ty))
        };

        let (lo, ltype) = decode(i)?;

        if ltype == Z_LCLUSTER_TYPE_NONHEAD {
            if lo & Z_LI_D0_CBLKCNT != 0 {
                return Err(MagicError::UnsupportedFormat(
                    "EROFS big physical clusters are not supported".into(),
                ));
            }
            return Ok(LclusterRec {
                ltype,
                clusterofs: 0,
                loc: PclusterLoc::Hole, // не используется вызывающим кодом
                nextpackoff,
            });
        }

        let clusterofs = lo as u16;

        // Физический адрес HEAD-кластера не хранится напрямую: считаем
        // число предшествующих HEAD-кластеров в этой же группе и
        // прибавляем к "якорному" значению в конце группы.
        let mut nblk = 1u64;
        let mut ii = i as i64;
        while ii > 0 {
            ii -= 1;
            let (lo2, ty2) = decode(ii as usize)?;
            if ty2 == Z_LCLUSTER_TYPE_NONHEAD {
                if lo2 & Z_LI_D0_CBLKCNT != 0 {
                    return Err(MagicError::UnsupportedFormat(
                        "EROFS big physical clusters are not supported".into(),
                    ));
                }
                ii -= lo2 as i64;
            }
            if ii >= 0 {
                nblk += 1;
            }
        }

        let anchor = u32::from_le_bytes(group[groupsize as usize - 4..].try_into().unwrap()) as u64;

        Ok(LclusterRec {
            ltype,
            clusterofs,
            loc: PclusterLoc::Block(anchor + nblk),
            nextpackoff,
        })
    }

    fn read_link(&self, inode: &Inode, scratch: &mut ExtractScratch) -> Result<String> {
        let mut out = Vec::new();
        self.copy_data(inode, &mut out, scratch)?;
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    fn fs_entry(&self, inode: &Inode, path: String) -> FsEntry {
        let (selinux, capabilities) = self.read_security_xattrs(inode);
        FsEntry {
            path,
            uid: inode.uid,
            gid: inode.gid,
            mode: (inode.mode & 0o7777) as u32,
            capabilities,
            selinux,
        }
    }

    /// Ищет `security.selinux` и `security.capability` среди xattr'ов инода
    /// (shared + inline), для `<image>_file_contexts` / `<image>_fs_config`.
    /// Формат сверен с реальными образами `mkfs.erofs` и `fs/erofs/erofs_fs.h`.
    fn read_security_xattrs(&self, inode: &Inode) -> (Option<String>, Option<u64>) {
        const SECURITY: u8 = 6;

        if inode.xattr_isize < 12 {
            return (None, None);
        }

        let mut inline = vec![0u8; inode.xattr_isize as usize];
        if self
            .read_at(inode.offset + inode.inode_isize, &mut inline)
            .is_err()
        {
            return (None, None);
        }

        let mut selinux = None;
        let mut capabilities = None;
        let shared_count = inline[4] as usize;

        let mut classify = |idx: u8, name: &str, value: Vec<u8>| {
            if idx != SECURITY {
                return;
            }
            match name {
                "selinux" => {
                    let mut v = value;
                    while v.last() == Some(&0) {
                        v.pop();
                    }
                    selinux = Some(String::from_utf8_lossy(&v).into_owned());
                }
                "capability" => capabilities = decode_capability(&value),
                _ => {}
            }
        };

        for i in 0..shared_count {
            let pos = 12 + i * 4;
            if pos + 4 > inline.len() {
                break;
            }
            let id = u32::from_le_bytes(inline[pos..pos + 4].try_into().unwrap()) as u64;
            let epos = self.sb.xattr_blkaddr * self.sb.blksz + id * 4;
            if let Some((idx, name, value)) = self.read_xattr_entry_at(epos) {
                classify(idx, &name, value);
            }
        }

        let mut pos = 12 + shared_count * 4;
        while pos + 4 <= inline.len() {
            let name_len = inline[pos] as usize;
            let name_index = inline[pos + 1];
            let value_size =
                u16::from_le_bytes(inline[pos + 2..pos + 4].try_into().unwrap()) as usize;
            if name_len == 0 && value_size == 0 {
                break;
            }
            let name_start = pos + 4;
            let value_start = name_start + name_len;
            let value_end = value_start + value_size;
            if value_end > inline.len() {
                break;
            }
            let name = String::from_utf8_lossy(&inline[name_start..value_start]).into_owned();
            let value = inline[value_start..value_end].to_vec();
            classify(name_index, &name, value);

            let entry_len = 4 + name_len + value_size;
            pos += (entry_len + 3) & !3;
        }

        (selinux, capabilities)
    }

    /// Читает один `erofs_xattr_entry` (и inline, и shared имеют одинаковый
    /// формат: 4-байтный заголовок, затем имя и значение).
    fn read_xattr_entry_at(&self, pos: u64) -> Option<(u8, String, Vec<u8>)> {
        let mut hdr = [0u8; 4];
        self.read_at(pos, &mut hdr).ok()?;
        let name_len = hdr[0] as usize;
        let name_index = hdr[1];
        let value_size = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;

        let mut rest = vec![0u8; name_len + value_size];
        self.read_at(pos + 4, &mut rest).ok()?;
        let name = String::from_utf8_lossy(&rest[..name_len]).into_owned();
        let value = rest[name_len..].to_vec();
        Some((name_index, name, value))
    }

    fn read_dirents(&self, inode: &Inode) -> Result<Vec<Dirent>> {
        let blksz = self.sb.blksz as usize;
        let mut dirents = Vec::new();
        let mut pos = 0u64;
        let mut buf = vec![0u8; blksz];

        while pos < inode.size {
            crate::cancel::check()?;
            let maxsize = ((inode.size - pos) as usize).min(blksz);

            let n = self.read_range(inode, pos, &mut buf[..maxsize])?;
            if n < DIRENT_SIZE {
                break;
            }

            // Первый dirent: nid@0, nameoff@8, file_type@10.
            let nameoff = u16::from_le_bytes(buf[8..10].try_into().unwrap()) as usize;
            if nameoff < DIRENT_SIZE || nameoff > n {
                return Err(MagicError::ParseError(format!(
                    "Invalid dirent nameoff {} in directory nid {}",
                    nameoff, inode.nid
                )));
            }

            let mut off = 0usize;
            let mut expected = nameoff;

            while off + DIRENT_SIZE <= nameoff {
                let nid = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
                let no = u16::from_le_bytes(buf[off + 8..off + 10].try_into().unwrap()) as usize;
                let ftype = buf[off + 10];

                if no != expected {
                    return Err(MagicError::ParseError(format!(
                        "Bogus dirent nameoff {} (expected {}) in directory nid {}",
                        no, expected, inode.nid
                    )));
                }

                // У всех dirent, кроме последнего, длина имени берётся из
                // nameoff следующего; у последнего — по NUL-терминатору.
                let namelen = if off + DIRENT_SIZE < nameoff {
                    let next = u16::from_le_bytes(
                        buf[off + DIRENT_SIZE + 8..off + DIRENT_SIZE + 10]
                            .try_into()
                            .unwrap(),
                    ) as usize;
                    next.saturating_sub(no)
                } else {
                    let tail = buf.get(no..n).unwrap_or(&[]);
                    tail.iter().position(|&b| b == 0).unwrap_or(tail.len())
                };

                if namelen == 0 || namelen > NAME_LEN_MAX || no >= n || no + namelen > n {
                    return Err(MagicError::ParseError(format!(
                        "Bogus dirent namelen in directory nid {}",
                        inode.nid
                    )));
                }

                dirents.push(Dirent {
                    nid,
                    name: buf[no..no + namelen].to_vec(),
                    ftype,
                });

                expected = no + namelen;
                off += DIRENT_SIZE;
            }

            pos += maxsize as u64;
        }

        Ok(dirents)
    }
}

/// Приводит имя из образа к виду, допустимому на Windows.
fn sanitize(name: &[u8]) -> Option<String> {
    let text: String = name.iter().map(|&b| b as char).collect();

    if text == "." || text == ".." || text.is_empty() {
        return None;
    }

    let mut out: String = text
        .chars()
        .map(|c| if ILLEGAL.contains(&c) { '_' } else { c })
        .collect();

    if cfg!(windows) {
        out = out.trim_end_matches(['.', ' ']).to_string();
    }

    if out.is_empty() {
        out.push('_');
    }

    Some(out)
}

fn dedupe(output: &Path, rel: &Path, used: &mut HashSet<PathBuf>) -> PathBuf {
    let key = |p: &Path| {
        if cfg!(windows) {
            PathBuf::from(p.to_string_lossy().to_lowercase())
        } else {
            p.to_path_buf()
        }
    };

    let mut candidate = output.join(rel);
    let mut counter = 1;

    while used.contains(&key(&candidate)) {
        let stem = rel
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "_".to_string());
        let renamed = rel.with_file_name(format!("{}_{}", stem, counter));
        candidate = output.join(renamed);
        counter += 1;
    }

    used.insert(key(&candidate));
    candidate
}

fn write_symlink(dest: &Path, target: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dest)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        // Симлинки на Windows требуют Developer Mode или прав администратора.
        let attempt = if target.contains('\\') || target.contains('/') {
            symlink_dir(target, dest)
        } else {
            symlink_file(target, dest)
        };

        attempt.or_else(|_| fs::write(dest, target))
    }
}

/// Собирает список файлов образа без копирования: `read_dirents` уже
/// умеет разбирать сжатые каталоги, поэтому отдельного обхода данных не
/// нужно — и он дёшев.
pub fn list_files(
    image: &Path,
    prefix: &str,
    limit: usize,
    out: &mut Vec<super::browse::ImageFile>,
) -> Result<()> {
    let reader = Reader::open(image)?;

    let root = reader.read_inode(reader.sb.root_nid)?;
    if root.mode & S_IFMT != S_IFDIR {
        return Err(MagicError::ParseError(
            "ERoFS root inode is not a directory".into(),
        ));
    }

    let filter = Selection::from_paths([prefix]);
    let mut stack = vec![(reader.sb.root_nid, String::new())];

    'outer: while let Some((nid, rel)) = stack.pop() {
        let inode = match reader.read_inode(nid) {
            Ok(inode) => inode,
            Err(_) => continue,
        };
        if inode.mode & S_IFMT != S_IFDIR {
            continue;
        }
        let Ok(dirents) = reader.read_dirents(&inode) else {
            continue;
        };

        for dirent in dirents {
            if dirent.nid == nid || dirent.nid & (1 << 63) != 0 {
                continue;
            }
            let Some(name) = sanitize(&dirent.name) else {
                continue;
            };

            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{}/{}", rel, name)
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

            let Ok(child) = reader.read_inode(dirent.nid) else {
                continue;
            };
            let kind = match child.mode & S_IFMT {
                S_IFDIR => "dir",
                S_IFREG => "file",
                S_IFLNK => "link",
                _ => continue,
            };

            if under_prefix {
                out.push(super::browse::ImageFile {
                    path: child_rel.clone(),
                    size: child.size,
                    kind,
                    mode: (child.mode & 0o7777) as u32,
                    uid: child.uid,
                    gid: child.gid,
                });
            }

            if out.len() >= limit {
                tracing::info!(
                    "erofs: listing stopped at {} entries; narrow the search prefix",
                    out.len()
                );
                break 'outer;
            }

            if kind == "dir" {
                stack.push((dirent.nid, child_rel));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::selection::Selection;

    fn section(file_count: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("lib");
        fs::create_dir_all(&big).unwrap();
        for i in 0..file_count {
            fs::write(big.join(format!("lib{:04}.so", i)), format!("{}", i)).unwrap();
        }
        dir
    }

    fn image(dir: &Path) -> Option<PathBuf> {
        image_with_args(dir, &[])
    }

    fn image_with_args(dir: &Path, extra: &[&str]) -> Option<PathBuf> {
        if std::process::Command::new("mkfs.erofs")
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            return None;
        }

        let img = dir.with_extension("img");
        let mut cmd = std::process::Command::new("mkfs.erofs");
        cmd.arg("-zlz4hc").args(extra).arg(&img).arg(dir);
        let status = cmd.status().unwrap();
        assert!(status.success(), "mkfs.erofs failed");
        Some(img)
    }

    /// Детерминированные данные: чередуем хорошо сжимаемые участки с
    /// псевдослучайными, чтобы в образе были и сжатые, и обычные экстенты.
    fn pattern(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            if i % 8192 < 6144 {
                out.push(((i * 31 + seed as usize) % 251) as u8);
            } else {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.push((state >> 24) as u8);
            }
        }
        out
    }

    fn run_large_extract(label: &str, extra: &[&str]) -> bool {
        let dir = section(0);
        let root = dir.path();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("nested/deep")).unwrap();

        let big = pattern(700_000, 1);
        let mixed = pattern(300_000, 2);
        let zeros = vec![0u8; 100_000];
        fs::write(root.join("big.bin"), &big).unwrap();
        fs::write(root.join("nested/deep/mixed.bin"), &mixed).unwrap();
        fs::write(root.join("zeros.bin"), &zeros).unwrap();
        let mut expected: Vec<(String, Vec<u8>)> = vec![
            ("big.bin".to_string(), big),
            ("nested/deep/mixed.bin".to_string(), mixed),
            ("zeros.bin".to_string(), zeros),
        ];

        for i in 0..80u64 {
            let data = pattern(1_000 + (i as usize) * 37, i + 10);
            let rel = format!("lib/lib{:03}.so", i);
            fs::write(root.join(&rel), &data).unwrap();
            expected.push((rel, data));
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("big.bin", root.join("link.bin")).unwrap();
        }

        let Some(img) = image_with_args(root, extra) else {
            eprintln!("skip: mkfs.erofs not installed");
            return false;
        };
        let out = img.with_extension(label);
        let result = extract_counted(&img, &out).unwrap();

        #[cfg(unix)]
        let expected_files = expected.len() + 1;
        #[cfg(not(unix))]
        let expected_files = expected.len();
        assert_eq!(result.files, expected_files);
        assert!(result.missing.is_empty());
        for (rel, data) in &expected {
            assert_eq!(fs::read(out.join(rel)).unwrap(), *data, "{} mismatch", rel);
        }
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(out.join("link.bin")).unwrap(),
            PathBuf::from("big.bin")
        );
        true
    }

    /// Большие файлы в обычной (компактной) раскладке индексов.
    #[test]
    fn large_compressed_files_extract_correctly() {
        run_large_extract("large", &[]);
    }

    /// Полная (legacy) раскладка индексов: её кэш читает индекс кусками.
    #[test]
    fn legacy_full_index_layout_extracts_correctly() {
        if std::process::Command::new("mkfs.erofs")
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        }
        // Старые версии erofs-utils могут не знать -E legacy-compress.
        let dir = section(0);
        let probe = dir.path().with_extension("probe.img");
        let ok = std::process::Command::new("mkfs.erofs")
            .args(["-zlz4hc", "-E", "legacy-compress"])
            .arg(&probe)
            .arg(dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skip: mkfs.erofs does not support legacy-compress");
            return;
        }
        run_large_extract("legacy", &["-E", "legacy-compress"]);
    }

    #[test]
    fn cancelled_task_stops_extract() {
        let dir = section(200);
        let Some(img) = image(dir.path()) else {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        };
        let out = img.with_extension("cancelled");
        let id = 920_001;
        assert!(crate::cancel::cancel_task(id));
        let result = crate::cancel::with_task(Some(id), || extract_counted(&img, &out));
        assert!(matches!(result, Err(MagicError::Cancelled(_))));
    }

    #[test]
    fn selection_extracts_only_requested_paths() {
        let dir = section(200);
        let Some(img) = image(dir.path()) else {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        };
        let out = img.with_extension("picked");

        let wanted = vec!["lib/lib0007.so".to_string(), "lib/lib0199.so".to_string()];
        let result = extract_selected(&img, &out, &Selection::from_paths(&wanted), true).unwrap();

        assert_eq!(result.files, 2);
        assert!(result.missing.is_empty());
        assert_eq!(fs::read(out.join("lib/lib0007.so")).unwrap(), b"7".to_vec());
        assert!(!out.join("lib/lib0100.so").exists());
    }

    #[test]
    fn full_extract_still_works() {
        let dir = section(120);
        let Some(img) = image(dir.path()) else {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        };
        let out = img.with_extension("all");

        let result = extract_counted(&img, &out).unwrap();
        assert_eq!(result.files, 120);
        assert_eq!(
            fs::read(out.join("lib/lib0119.so")).unwrap(),
            b"119".to_vec()
        );
    }

    #[test]
    fn list_files_filters_by_prefix() {
        let dir = section(50);
        let Some(img) = image(dir.path()) else {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        };

        let mut all = Vec::new();
        list_files(&img, "", 1000, &mut all).unwrap();
        assert!(all.iter().any(|f| f.path == "lib/lib0049.so"));

        let mut scoped = Vec::new();
        list_files(&img, "lib", 1000, &mut scoped).unwrap();
        assert!(scoped.iter().any(|f| f.path == "lib"));
        assert!(scoped
            .iter()
            .all(|f| f.path == "lib" || f.path.starts_with("lib/")));
    }

    #[test]
    fn failed_extract_preserves_existing_file() {
        let dir = section(1);
        let Some(img) = image(dir.path()) else {
            eprintln!("skip: mkfs.erofs not installed");
            return;
        };
        let reader = Reader::open(&img).unwrap();
        let root = reader.read_inode(reader.sb.root_nid).unwrap();
        let lib = reader
            .read_dirents(&root)
            .unwrap()
            .into_iter()
            .find(|entry| entry.name == b"lib")
            .unwrap();
        let folder = reader.read_inode(lib.nid).unwrap();
        let file = reader
            .read_dirents(&folder)
            .unwrap()
            .into_iter()
            .find(|entry| entry.name == b"lib0000.so")
            .unwrap();
        let mut inode = reader.read_inode(file.nid).unwrap();
        inode.size = reader.len + 1;

        let dest = dir.path().join("existing");
        fs::write(&dest, b"original").unwrap();
        assert!(extract_file(&reader, &inode, &dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"original");
    }
}
