//! Проводник по распакованному разделу и правка текстовых файлов.
//!
//! В отличие от [`super::browse`], который читает образ напрямую, здесь
//! всё берётся с диска: раздел уже распакован, и обход папки ничего не
//! стоит, пока образ на два гигабайта пришлось бы ещё и распаковывать.
//!
//! Редактор умеет только текст, и это осознанное ограничение:
//! [`write_text`] пишет файл целиком и на месте, поэтому обрезанный или
//! нетекстовый файл он открывать не должен — сохранение испортило бы его.

use crate::error::{MagicError, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// Сколько байт файла редактор готов принять. Всё, что больше, в
/// редактируемом виде всё равно бесполезно, а читать целиком — это
/// уже не просмотр, а отдельная задача.
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

/// Предел HEX-редактора. Байты передаются через IPC одной base64-строкой,
/// поэтому слишком большой файл не только съел бы память, но и гонял бы
/// десятки мегабайт JSON на каждое открытие и сохранение.
pub const MAX_HEX_BYTES: u64 = 16 * 1024 * 1024;

/// Лимит для JSON-таблицы ресурсов: настоящий `resources.arsc` бывает
/// большим, а его JSON-представление ещё больше — в несколько раз
/// превышает 4 МиБ, которые редактор обычного текста позволяет открыть.
/// Но без предела читать файл целиком тоже нельзя.
pub const MAX_TABLE_BYTES: u64 = 256 * 1024 * 1024;

/// Расширения, которые в разделах Android почти всегда текстовые.
/// Список расширений, а не «всё, что без NUL»: у бинарников вроде
/// `libfoo.so` расширения нет, и без проверки содержимого они
/// попали бы в редактор.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "xml",
    "prop",
    "properties",
    "conf",
    "cfg",
    "ini",
    "rc",
    "list",
    "json",
    "csv",
    "sh",
    "bash",
    "profile",
    "te",
    "mk",
    "gradle",
    "smali",
    "java",
    "kt",
    "c",
    "h",
    "cpp",
    "hpp",
    "sql",
    "md",
    "log",
    "patch",
    "diff",
    "pem",
    "key",
];

/// Расширения, которые бинарные всегда. Список нужен из-за `looks_like_text`:
/// apk, dex и библиотека начинаются с printable-байтов и без нулей, так
/// что проверка «utf-8 без NUL» уверенно называла их текстом.
const BINARY_EXTENSIONS: &[&str] = &[
    "apk", "apks", "xapk", "apkm", "apks", "jar", "zip", "7z", "rar", "gz", "bz2", "xz", "zst",
    "lz4", "tar", "tgz", "odex", "vdex", "cdex", "art", "oat", "so", "dylib", "dll", "exe", "bin",
    "img", "raw", "iso", "sparse", "arsc", "pb", "dat", "db", "sqlite", "idl", "prof", "profm",
    "idmap", "dm", "vec", "class", "dex2oat", "pixelfmt", "png", "jpg", "jpeg", "gif", "webp",
    "bmp", "ico", "tif", "tiff", "mp3", "mp4", "m4a", "ogg", "oga", "opus", "wav", "flac", "aac",
    "mkv", "avi", "mov", "webm", "3gp", "ttf", "otf", "ttc", "woff", "woff2", "pdf", "doc", "docx",
    "xls", "xlsx", "ppt", "pptx", "keystore", "jks", "der", "key",
];

/// Сколько байт прочитать у файла без расширения, чтобы понять, текст
/// ли он. В разделах полно имён вроде `init.rc` или `fstab`, которые
/// смотрятся как бинарники по расширению, но на деле обычный текст.
const SNIFF_BYTES: usize = 4096;

/// Доля непечатаемых байтов, после которой файл считается бинарником.
/// Текст даёт единицы процента (управляющие символы), архив или
/// библиотека — десятки.
const MAX_CONTROL_RATIO: usize = 2;

/// Запись в списке содержимого папки.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    /// Имя записи: то, что показывается в списке.
    pub name: String,
    /// Абсолютный путь — его и показываем, и отдаём обратно в `read_text`.
    pub path: String,
    /// `dir`, `file` или `link`.
    pub kind: &'static str,
    pub size: u64,
    /// Похоже ли содержимое на текст: такие файлы открываются во
    /// встроенном редакторе, остальные — только внешней программой.
    pub text: bool,
}

/// Прочитанный текстовый файл целиком.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextFile {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub content: String,
}

/// Файл, открытый в HEX-редакторе. Байты лежат в base64: JSON-массив
/// чисел на файле в несколько мегабайт раздувается в разы сильнее.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HexFile {
    pub name: String,
    /// Для файла на диске — его путь, для записи apk — путь самого apk.
    pub path: String,
    /// Имя записи внутри архива; `None` у обычного файла на диске.
    pub entry: Option<String>,
    pub size: u64,
    pub data: String,
}

/// Содержимое одной папки раздела. `sub_path` — путь внутри раздела,
/// пустая строка означает корень. За пределы раздела (`..`) пройти
/// нельзя: иначе проводник проекта показывал бы половину диска.
pub fn list_dir(section: &Path, sub_path: &str) -> Result<Vec<DirEntry>> {
    let root = section
        .canonicalize()
        .map_err(|e| MagicError::Io(format!("Cannot open section: {}", e)))?;

    if !root.is_dir() {
        return Err(MagicError::Io("Unpacked section not found".into()));
    }

    let dir = resolve_inside(&root, sub_path)?;
    if !dir.is_dir() {
        return Err(MagicError::Io("Not a folder".into()));
    }

    let mut out = Vec::new();

    for entry in fs::read_dir(&dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        // `file_type` не идёт по ссылкам: в распакованном разделе они
        // часто ведут в никуда (на устройстве путь разрешает корень
        // раздела, на диске — нет), и обходить их нельзя, зато видно,
        // что ссылка вообще есть.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        let (kind, size) = if file_type.is_dir() {
            ("dir", 0)
        } else if file_type.is_symlink() {
            ("link", 0)
        } else {
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            ("file", size)
        };

        out.push(DirEntry {
            name,
            path: path.to_string_lossy().into_owned(),
            kind,
            size,
            text: kind != "dir" && looks_like_text(&path, kind),
        });
    }

    // Папки раньше файлов, внутри — по алфавиту без учёта регистра:
    // в разделах встречаются и `Bin`, и `bin`.
    out.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(out)
}

/// Собирает путь внутри раздела и не даёт ему из него выйти.
fn resolve_inside(root: &Path, sub_path: &str) -> Result<PathBuf> {
    let requested = sub_path.trim();

    // Абсолютный путь — это уже не «папка раздела». Отрезать ведущий
    // слэш и продолжить нельзя: `/etc` молча превратился бы в `etc`
    // внутри раздела, и пользователь смотрел бы не туда.
    if Path::new(requested).is_absolute() {
        return Err(MagicError::Io("Path is outside the section".into()));
    }

    let trimmed = requested.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(root.to_path_buf());
    }

    let joined = root.join(trimmed);
    // Разрешаем symlink-и и `..` и только потом проверяем: иначе
    // проверка обходилась бы самой папкой, а не тем, куда в неё
    // попали.
    let real = joined
        .canonicalize()
        .map_err(|e| MagicError::Io(format!("Cannot open folder: {}", e)))?;

    // `strip_prefix`, а не склейка строк: у раздела на диске путь
    // непустой, и сравнение с `root + "/"` молча пропускало бы всё,
    // что просто начинается с тех же букв.
    let inside = real == root
        || real
            .strip_prefix(&root)
            .map(|rest| !rest.as_os_str().is_empty())
            .unwrap_or(false);

    if !inside {
        return Err(MagicError::Io("Path is outside the section".into()));
    }

    Ok(real)
}

/// Открывает файл в редакторе. Не-текст и файлы больше
/// [`MAX_TEXT_BYTES`] отклоняются: молча обрезанный текст при
/// сохранении стёр бы хвост файла.
pub fn read_text(path: &Path) -> Result<TextFile> {
    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;

    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }

    if meta.len() > MAX_TEXT_BYTES {
        return Err(MagicError::Io(format!(
            "File is too large to edit here ({} of {})",
            format_size(meta.len()),
            format_size(MAX_TEXT_BYTES)
        )));
    }

    let bytes = fs::read(path)?;
    if bytes.contains(&0) {
        return Err(MagicError::UnsupportedFormat(
            "This looks like a binary file — open it with an external app".into(),
        ));
    }

    let content = String::from_utf8(bytes).map_err(|_| {
        MagicError::UnsupportedFormat(
            "File is not UTF-8 text — open it with an external app".into(),
        )
    })?;

    Ok(TextFile {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        size: meta.len(),
        content,
    })
}

/// Сохраняет файл на месте, а не через временный файл с переименованием:
/// у разделов права и владелец заданы распаковкой, и подмена файла
/// сбросила бы их на значения по умолчанию, а это уже другая картинка
/// в разделе.
pub fn write_text(path: &Path, content: &str) -> Result<()> {
    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;

    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }

    if content.len() as u64 > MAX_TEXT_BYTES {
        return Err(MagicError::WriteError(format!(
            "Refusing to write {} — the editor only handles up to {}",
            format_size(content.len() as u64),
            format_size(MAX_TEXT_BYTES)
        )));
    }

    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;

    tracing::info!(
        "explorer: saved {} ({} bytes)",
        path.display(),
        content.len()
    );
    Ok(())
}

/// Ошибка превышения лимита HEX-редактора: одна формулировка и для
/// файлов на диске, и для записей внутри apk.
pub(crate) fn hex_size_error(size: u64) -> MagicError {
    MagicError::Io(format!(
        "File is too large to edit in hex ({} of {})",
        format_size(size),
        format_size(MAX_HEX_BYTES)
    ))
}

/// Собирает [`HexFile`] из уже прочитанных байт. Проверка размера здесь
/// же: так её не забудет ни дисковый файл, ни запись apk.
pub(crate) fn hex_file_from_bytes(
    name: String,
    path: String,
    entry: Option<String>,
    bytes: Vec<u8>,
) -> Result<HexFile> {
    let size = bytes.len() as u64;
    if size > MAX_HEX_BYTES {
        return Err(hex_size_error(size));
    }

    Ok(HexFile {
        name,
        path,
        entry,
        size,
        data: STANDARD.encode(bytes),
    })
}

/// Читает файл для HEX-редактора целиком: бинарник не обязан быть
/// текстом, поэтому проверок на UTF-8 и NUL здесь нет.
pub fn read_hex(path: &Path) -> Result<HexFile> {
    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;

    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }
    if !meta.is_file() {
        return Err(MagicError::Io("Not a regular file".into()));
    }
    if meta.len() > MAX_HEX_BYTES {
        return Err(hex_size_error(meta.len()));
    }

    let bytes = fs::read(path)?;
    hex_file_from_bytes(
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path.to_string_lossy().into_owned(),
        None,
        bytes,
    )
}

/// Разбирает base64 из HEX-редактора и проверяет лимит до записи на
/// диск: иначе слишком большой буфер успел бы обрезать файл.
pub fn decode_hex_data(data_base64: &str) -> Result<Vec<u8>> {
    let bytes = STANDARD
        .decode(data_base64)
        .map_err(|e| MagicError::WriteError(format!("Invalid hex data: {}", e)))?;

    if bytes.len() as u64 > MAX_HEX_BYTES {
        return Err(MagicError::WriteError(format!(
            "Refusing to write {} — the hex editor only handles up to {}",
            format_size(bytes.len() as u64),
            format_size(MAX_HEX_BYTES)
        )));
    }

    Ok(bytes)
}

/// Сохраняет байты на месте, как и текстовый редактор: права и владелец
/// файла в распакованном разделе должны остаться прежними.
pub fn write_hex(path: &Path, data_base64: &str) -> Result<()> {
    let bytes = decode_hex_data(data_base64)?;
    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;

    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }
    if !meta.is_file() {
        return Err(MagicError::Io("Not a regular file".into()));
    }

    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&bytes)?;
    file.flush()?;

    tracing::info!(
        "explorer: saved {} hex bytes to {}",
        bytes.len(),
        path.display()
    );
    Ok(())
}

/// Читает JSON-таблицу ресурсов без лимита обычного текстового
/// редактора. Формат тот же [`TextFile`], что у [`read_text`], поэтому
/// фронтенд получает имя, путь, размер и содержимое.
pub fn read_table_json(path: &Path) -> Result<TextFile> {
    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;

    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }

    if meta.len() > MAX_TABLE_BYTES {
        return Err(MagicError::Io(format!(
            "Resource table is too large to edit here ({} of {})",
            format_size(meta.len()),
            format_size(MAX_TABLE_BYTES)
        )));
    }

    let content = fs::read_to_string(path).map_err(|e| {
        MagicError::UnsupportedFormat(format!("Resource table is not UTF-8 JSON: {}", e))
    })?;

    Ok(TextFile {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        size: meta.len(),
        content,
    })
}

/// Сохраняет JSON-таблицу ресурсов на месте. Таблица лежит в служебной
/// скрытой папке разбора, поэтому правами распакованного раздела не
/// дорожим, зато пишем через временный файл: оборванная запись не
/// оставит от таблицы половину JSON и не отнимет её у APKEditor.
pub fn write_table_json(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;

    let meta =
        fs::metadata(path).map_err(|e| MagicError::Io(format!("Cannot open file: {}", e)))?;
    if meta.is_dir() {
        return Err(MagicError::Io("This is a folder".into()));
    }

    if content.len() as u64 > MAX_TABLE_BYTES {
        return Err(MagicError::WriteError(format!(
            "Refusing to write {} — the resource table limit is {}",
            format_size(content.len() as u64),
            format_size(MAX_TABLE_BYTES)
        )));
    }

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all().ok();
    tmp.persist(path).map_err(|e| {
        MagicError::WriteError(format!("Cannot replace {}: {}", path.display(), e.error))
    })?;

    tracing::info!(
        "explorer: saved resource table {} ({} bytes)",
        path.display(),
        content.len()
    );
    Ok(())
}

/// Текст ли это. У ссылки смотрим на имя цели: `prop.link ->
/// build.prop` открывается как `build.prop`, а не по своему
/// расширению. У файла решает расширение, а если его нет — первые
/// байты содержимого.
fn looks_like_text(path: &Path, kind: &str) -> bool {
    if kind == "link" {
        return match fs::read_link(path) {
            Ok(target) => match target.extension().and_then(|e| e.to_str()) {
                Some(ext) => is_text_extension(ext),
                // Ссылка без расширения — скорее всего на каталог или
                // на файл вроде `init.rc`; открыть дадим, а бинарник
                // всё равно отсечёт чтение по содержимому.
                None => true,
            },
            Err(_) => false,
        };
    }

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        return is_text_extension(ext);
    }

    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };

    use std::io::Read;
    let mut buf = vec![0u8; SNIFF_BYTES];
    let Ok(read) = file.read(&mut buf) else {
        return false;
    };
    buf.truncate(read);

    is_text_bytes(&buf)
}

/// Текст ли содержимое. Только «utf-8 без NUL» мало: у zip, elf и
/// картинок в начале бывает printable-байты, и такой файл проходил бы
/// как текст — а потом редактор пытался бы править архив.
fn is_text_bytes(head: &[u8]) -> bool {
    if head.is_empty() {
        return true;
    }

    if head.contains(&0) || has_binary_magic(head) {
        return false;
    }

    if std::str::from_utf8(head).is_err() {
        return false;
    }

    let control = head
        .iter()
        .filter(|byte| {
            let b = **byte;
            (b < 0x09 || (b > 0x0d && b < 0x20) || b == 0x7f)
                && b != b'\n'
                && b != b'\r'
                && b != b'\t'
        })
        .count();

    control * 100 <= head.len() * MAX_CONTROL_RATIO
}

/// Сигнатуры форматов, у которых первые байты читаются как текст.
/// Проверка дешевле, чем разбирать содержимое, и закрывает то, что
/// расширением не поймать.
fn has_binary_magic(head: &[u8]) -> bool {
    const MAGIC: &[&[u8]] = &[
        b"PK\x03\x04", // zip, apk, jar, xapk
        b"PK\x05\x06",
        b"PK\x07\x08",
        b"\x7fELF", // so, odex, oat
        b"dex\n",   // dex, vdex
        b"\x89PNG",
        b"\xff\xd8\xff", // jpeg
        b"GIF8",
        b"OggS",
        b"fLaC",
        b"ID3",
        b"RIFF",
        b"\x1a\x45\xdf\xa3", // matroska
        b"\x1f\x8b",         // gzip
        b"BZh",
        b"\xfd7zXZ",
        b"7z\xbc\xaf\x27\x1c",
        b"Rar!",
        b"\x28\xb5\x2f\xfd", // zstd
        b"\x04\x22\x4d\x18", // lz4
        b"SQLite format 3\x00",
        b"\xca\xfe\xba\xbe", // class
        b"\xfe\xed\xfa\xce", // Mach-O
        b"%PDF",
        b"!<arch>",
    ];

    MAGIC.iter().any(|magic| head.starts_with(magic))
}

fn is_text_extension(ext: &str) -> bool {
    if BINARY_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(ext))
    {
        return false;
    }

    TEXT_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(ext))
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::PermissionsExt;

    fn temp_section() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let section = dir.path().join("vendor");
        fs::create_dir_all(section.join("etc/permissions")).unwrap();
        fs::create_dir_all(section.join("overlay")).unwrap();
        fs::create_dir_all(section.join("lib")).unwrap();
        fs::write(section.join("etc/build.prop"), "ro.vendor=1\n").unwrap();
        fs::write(section.join("etc/init.rc"), "service x\n").unwrap();
        fs::write(
            section.join("lib/libfoo.so"),
            [0x7f, 0x45, 0x4c, 0x46, 0x00],
        )
        .unwrap();
        fs::write(section.join("big.txt"), "x".repeat(64)).unwrap();
        dir
    }

    /// Начало настоящего zip: сигнатура и printable-имена внутри.
    fn zip_bytes() -> Vec<u8> {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[0x14, 0x00, 0x00, 0x00, 0x08, 0x00]);
        out.extend_from_slice(b"AndroidManifest.xml");
        out.extend_from_slice(b"classes.dexres/layout/main.xml");
        out
    }

    fn elf_bytes() -> Vec<u8> {
        let mut out = b"\x7fELF\x02\x01\x01\x00".to_vec();
        out.extend(std::iter::repeat(b'\x00').take(16));
        out
    }

    fn dex_bytes() -> Vec<u8> {
        let mut out = b"dex\n035\x00".to_vec();
        out.extend(std::iter::repeat(b'\x00').take(16));
        out
    }

    fn find<'a>(entries: &'a [DirEntry], name: &str) -> &'a DirEntry {
        entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no {} in {:?}", name, entries))
    }

    /// Список папки: папки раньше файлов, имена и размеры на месте.
    #[test]
    fn lists_folder_with_dirs_first() {
        let dir = temp_section();
        let section = dir.path().join("vendor");
        let entries = list_dir(&section, "").unwrap();

        assert_eq!(entries[0].name, "etc");
        assert_eq!(entries[0].kind, "dir");
        assert!(!entries[0].text);

        let prop = find(&entries, "big.txt");
        assert_eq!(prop.kind, "file");
        assert_eq!(prop.size, 64);
        assert!(prop.text, "txt должен открываться в редакторе");

        // Бинарник в списке лежит рядом с папкой, но текстом не считается.
        let lib = list_dir(&section, "lib").unwrap();
        let so = find(&lib, "libfoo.so");
        assert_eq!(so.size, 5);
        assert!(!so.text, "бинарник не должен считаться текстом");
    }

    /// Архивы и библиотеки не должны открываться как текст: у них в
    /// начале printable-байты и нет нулей, поэтому старая проверка
    /// называла их текстом, а редактор потом правил бы их как utf-8.
    #[test]
    fn refuses_binary_by_extension_and_magic() {
        let dir = temp_section();
        let section = dir.path().join("vendor");

        // Настоящий apk: zip с printable-именами внутри.
        fs::write(section.join("overlay/WifiResTarget.apk"), zip_bytes()).unwrap();
        fs::write(section.join("lib/libfoo.so"), elf_bytes()).unwrap();
        fs::write(section.join("base.odex"), dex_bytes()).unwrap();

        let entries = list_dir(&section, "").unwrap();
        for name in ["overlay", "lib", "base.odex"] {
            let entry = find(&entries, name);
            assert!(!entry.text, "{name} must not be text");
        }

        let overlay = list_dir(&section, "overlay").unwrap();
        assert!(!find(&overlay, "WifiResTarget.apk").text);
    }

    /// Файл без расширения с признаками бинарника — тоже не текст, а
    /// файл с printable-байтами и переводами строк — текст.
    #[test]
    fn sniffs_extensionless_files() {
        let dir = temp_section();
        let section = dir.path().join("vendor");

        fs::write(section.join("fstab"), "devroot /dev/block/sda1\n").unwrap();
        assert!(find(&list_dir(&section, "").unwrap(), "fstab").text);

        // Тот же размер и валидный utf-8, но с управляющими байтами.
        let mut binary = b"plain text head".to_vec();
        binary.extend(std::iter::repeat(0x01u8).take(200));
        fs::write(section.join("vendor.dat"), &binary).unwrap();
        assert!(!find(&list_dir(&section, "").unwrap(), "vendor.dat").text);

        // Тот же состав байтов, но это zip — сигнатура важнее текста.
        fs::write(section.join("noext"), zip_bytes()).unwrap();
        assert!(!find(&list_dir(&section, "").unwrap(), "noext").text);
    }

    /// Расширение решает, откроется файл в редакторе или нет; у файлов
    /// без расширения смотрим содержимое.
    #[test]
    fn marks_text_files() {
        let dir = temp_section();
        let etc = list_dir(&dir.path().join("vendor"), "etc").unwrap();

        assert!(find(&etc, "build.prop").text);
        // `init.rc` выглядит как расширение `rc`, но в списке файлов
        // без точки — поэтому проверяем содержимое.
        assert!(find(&etc, "init.rc").text);
    }

    /// Содержимое читается целиком и переживает круговой рейс.
    #[test]
    fn reads_and_writes_text_in_place() {
        let dir = temp_section();
        let path = dir.path().join("vendor/etc/build.prop");

        let before = read_text(&path).unwrap();
        assert_eq!(before.content, "ro.vendor=1\n");
        assert_eq!(before.name, "build.prop");

        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        write_text(&path, "ro.vendor=2\n").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "ro.vendor=2\n");
        // Права распаковки должны пережить сохранение: у раздела они
        // заданы fs_config, а не текущим umask.
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "сохранение сбросило права файла");
    }

    /// Бинарник и огромный файл в редактор не пускаем: обрезанный
    /// текст при сохранении стёр бы содержимое.
    #[test]
    fn refuses_binary_and_huge_files() {
        let dir = temp_section();

        let err = read_text(&dir.path().join("vendor/lib/libfoo.so")).unwrap_err();
        assert!(err.to_string().contains("binary"), "{}", err);

        let huge = dir.path().join("vendor/huge.txt");
        fs::write(&huge, "x".repeat(MAX_TEXT_BYTES as usize + 1)).unwrap();
        let err = read_text(&huge).unwrap_err();
        assert!(err.to_string().contains("too large"), "{}", err);
    }

    /// JSON-таблица ресурсов читается и пишется, даже когда она больше
    /// лимита обычного текстового редактора.
    #[test]
    fn resource_table_ignores_text_editor_limit() {
        let dir = temp_section();
        let path = dir.path().join("resources.arsc.json");
        let content = format!("{{\"data\":\"{}\"}}", "x".repeat(MAX_TEXT_BYTES as usize));

        fs::write(&path, &content).unwrap();
        let err = read_text(&path).unwrap_err();
        assert!(err.to_string().contains("too large"), "{}", err);

        let file = read_table_json(&path).unwrap();
        assert_eq!(file.content, content);
        assert_eq!(file.name, "resources.arsc.json");

        write_table_json(&path, "{\"packages\":[]}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"packages\":[]}");
        assert!(write_table_json(&dir.path(), "{}").is_err());
    }

    /// Проводник проекта не должен выпускать за пределы раздела.
    #[test]
    fn refuses_to_escape_the_section() {
        let dir = temp_section();

        for attempt in ["..", "../..", "/etc", "etc/../../.."] {
            let err = list_dir(&dir.path().join("vendor"), attempt).unwrap_err();
            assert!(err.to_string().contains("outside"), "{attempt} -> {}", err);
        }

        // Внутри раздела — обычное дело.
        assert!(list_dir(&dir.path().join("vendor"), "etc/permissions").is_ok());
    }

    /// Ссылка видна как ссылка: по содержимому её не прочитать, а
    /// обходить её нельзя, иначе можно уйти из раздела.
    #[test]
    fn reports_symlinks_without_following() {
        let dir = temp_section();
        let section = dir.path().join("vendor");
        symlink("build.prop", section.join("etc/prop.link")).unwrap();

        let entries = list_dir(&section, "etc").unwrap();
        let link = find(&entries, "prop.link");

        assert_eq!(link.kind, "link");
        assert!(link.text, "ссылка на текст должна открываться в редакторе");
    }

    /// HEX-редактор читает и бинарник, пишет его на месте и сохраняет
    /// права файла — как и текстовый.
    #[test]
    fn reads_and_writes_binary_files_for_hex() {
        let dir = temp_section();
        let path = dir.path().join("vendor/lib/libfoo.so");
        let original = fs::read(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        let file = read_hex(&path).unwrap();
        assert_eq!(file.name, "libfoo.so");
        assert_eq!(file.entry, None);
        assert_eq!(file.size, original.len() as u64);
        assert_eq!(STANDARD.decode(&file.data).unwrap(), original);

        let updated = [0xde, 0xad, 0xbe, 0xef, 0x00, 0xff];
        write_hex(&path, &STANDARD.encode(updated)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), updated);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "сохранение сбросило права файла");
        assert_eq!(read_hex(&path).unwrap().size, updated.len() as u64);
    }

    /// Мусор в base64, папка и слишком большой файл отклоняются до
    /// записи: иначе можно было бы обрезать файл.
    #[test]
    fn rejects_bad_and_oversized_hex_files() {
        let dir = temp_section();
        let path = dir.path().join("vendor/lib/libfoo.so");

        assert!(write_hex(&path, "not base64!!").is_err());
        assert!(read_hex(&dir.path().join("vendor")).is_err());

        let huge = dir.path().join("vendor/huge.bin");
        let file = fs::File::create(&huge).unwrap();
        file.set_len(MAX_HEX_BYTES + 1).unwrap();
        let err = read_hex(&huge).unwrap_err();
        assert!(err.to_string().contains("too large"), "{}", err);

        let too_big = vec![0u8; MAX_HEX_BYTES as usize + 1];
        let err = write_hex(&path, &STANDARD.encode(too_big)).unwrap_err();
        assert!(err.to_string().contains("Refusing to write"), "{}", err);
    }
}
