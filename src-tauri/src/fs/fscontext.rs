//! Общий формат для `<образ>_fs_config` и `<образ>_file_contexts`, которые
//! кухня достаёт при распаковке ext4/EROFS — в папку `config` рядом с
//! распакованными разделами, а не внутрь них.
//!
//! `fs_config` — это "canned fs_config", тот же текстовый формат, что
//! понимают `make_ext4fs -C`, `mksquashfs --fs-config-file` и большинство
//! Android-кухонь (сверено построчно с `libcutils/canned_fs_config.cpp`
//! из AOSP):
//! ```text
//! <path без ведущего "/"> <uid> <gid> <mode восьмеричный> [capabilities=N]
//! ```
//! Путь корневого каталога — пустая строка (строка начинается с пробела) —
//! так исторически принято в этом формате.
//!
//! `file_contexts` — обычный формат libselinux:
//! ```text
//! /system/bin/app_process32 u:object_r:zygote_exec:s0
//! ```
//! libselinux привязывает шаблон к строке целиком сам, поэтому явные
//! `^...$` не нужны и только мешают — кухонные скрипты и `secilc` такое
//! не ожидают. Спецсимволы пути остаются экранированными.

use crate::error::Result;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Папка внутри проекта, куда кладутся `*_fs_config` и `*_file_contexts`.
pub const CONFIG_DIR: &str = "config";

/// Метаданные одной записи дерева (файл, каталог или симлинк) образа.
#[derive(Debug, Clone)]
pub struct FsEntry {
    /// Путь внутри образа без ведущего `/`. Пустая строка — корень.
    pub path: String,
    pub uid: u32,
    pub gid: u32,
    /// Только биты доступа (0o7777), без битов типа файла.
    pub mode: u32,
    /// Декодированный `security.capability` (permitted-набор, 64 бита).
    pub capabilities: Option<u64>,
    /// Сырое значение `security.selinux`, если есть.
    pub selinux: Option<String>,
}

/// Запись разобранного `fs_config`: путь → владельцы и права.
pub type FsConfigMap = HashMap<String, FsConfigEntry>;

/// Владельцы и права одного пути из `fs_config`.
#[derive(Debug, Clone)]
pub struct FsConfigEntry {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub capabilities: Option<u64>,
}

/// Пишет `<base>_fs_config`: `<path> <uid> <gid> <mode> [capabilities=N]`.
pub fn write_fs_config(entries: &[FsEntry], path: &Path) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    for e in entries {
        crate::cancel::check()?;
        write!(w, "{} {} {} {:04o}", e.path, e.uid, e.gid, e.mode & 0o7777)?;
        if let Some(caps) = e.capabilities {
            if caps != 0 {
                write!(w, " capabilities={}", caps)?;
            }
        }
        writeln!(w)?;
    }
    Ok(())
}

/// Пишет `<base>_file_contexts`. Записи без известного SELinux-контекста
/// пропускаются.
pub fn write_file_contexts(entries: &[FsEntry], path: &Path) -> Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    for e in entries {
        crate::cancel::check()?;
        let Some(ctx) = &e.selinux else {
            continue;
        };
        let full = if e.path.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", e.path)
        };
        writeln!(w, "{} {}", escape_regex(&full), ctx)?;
    }
    Ok(())
}

/// Папка проекта, если дерево раздела распаковано в подпапку
/// (`<проект>/vendor` → `<проект>`).
pub fn project_dir_of(section_dir: &Path) -> PathBuf {
    match section_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => section_dir.to_path_buf(),
    }
}

/// Создаёт `<project_dir>/config` и возвращает путь к ней.
pub fn ensure_config_dir(project_dir: &Path) -> Result<PathBuf> {
    let dir = project_dir.join(CONFIG_DIR);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Пишет `<name>_fs_config` и `<name>_file_contexts` в `<project_dir>/config`,
/// используя имя `name_source` (без `.img`) как основу имени:
/// `system.img` → `config/system_fs_config`, `config/system_file_contexts`.
pub fn write_sidecars(entries: &[FsEntry], name_source: &Path, project_dir: &Path) -> Result<()> {
    let stem = name_source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string());

    let dir = ensure_config_dir(project_dir)?;
    write_fs_config(entries, &dir.join(format!("{}_fs_config", stem)))?;
    write_file_contexts(entries, &dir.join(format!("{}_file_contexts", stem)))?;
    Ok(())
}

/// Разбирает `struct vfs_cap_data` (значение xattr `security.capability`) в
/// 64-битный набор permitted-капабилити — именно это число ожидает поле
/// `capabilities=N` в fs_config. Ревизии 1 (32-битная, 12 байт) и 2/3
/// (64-битная, 20/24 байта) сверены с `linux/capability.h`.
pub fn decode_capability(v: &[u8]) -> Option<u64> {
    if v.len() < 8 {
        return None;
    }
    let magic_etc = u32::from_le_bytes(v[0..4].try_into().unwrap());
    let revision = magic_etc & 0xFF00_0000;
    let perm_lo = u32::from_le_bytes(v[4..8].try_into().unwrap());
    if revision == 0x0100_0000 || v.len() < 20 {
        return Some(perm_lo as u64);
    }
    let perm_hi = u32::from_le_bytes(v[12..16].try_into().unwrap());
    Some((perm_lo as u64) | ((perm_hi as u64) << 32))
}

/// Собирает `struct vfs_cap_data` ревизии 3 (20 байт) из 64-битного
/// permitted-набора — обратная операция к [`decode_capability`].
/// Флаг `EFFECTIVE` выставляется, как в образах Android.
pub fn encode_capability_v3(caps: u64) -> [u8; 20] {
    const VFS_CAP_REVISION_3: u32 = 0x0300_0000;
    const VFS_CAP_FLAGS_EFFECTIVE: u32 = 0x0000_0001;

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&(VFS_CAP_REVISION_3 | VFS_CAP_FLAGS_EFFECTIVE).to_le_bytes());
    out[4..8].copy_from_slice(&((caps & 0xFFFF_FFFF) as u32).to_le_bytes());
    out[12..16].copy_from_slice(&((caps >> 32) as u32).to_le_bytes());
    out
}

fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if ".+*?()[]{}|^$\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Читает `<name>_fs_config` обратно в карту путь → владельцы/права.
/// Формат тот же, что пишет [`write_fs_config`], поэтому распакованный
/// раздел можно собрать заново с теми же uid/gid/mode/capabilities.
pub fn read_fs_config(path: &Path) -> Result<FsConfigMap> {
    let text = fs::read_to_string(path)?;
    Ok(parse_fs_config(&text))
}

/// Разбирает текст `fs_config` в карту путь → владельцы/права.
/// Вынесено отдельно от чтения файла: плагины несут sidecar внутри
/// zip-архива и разбираются прямо из строки.
pub fn parse_fs_config(text: &str) -> FsConfigMap {
    let mut map = FsConfigMap::new();

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }

        // Путь может содержать пробелы, а полей всего три — поэтому
        // режем строку с конца: последние 3 поля это uid/gid/mode,
        // а перед ними может быть `capabilities=N`.
        let mut rest = line;
        let mut capabilities = None;

        if let Some(idx) = rest.rfind(" capabilities=") {
            let value = rest[idx + " capabilities=".len()..].trim();
            let (digits, radix) = match value.strip_prefix("0x") {
                Some(d) => (d, 16),
                None => (value, 10),
            };
            capabilities = u64::from_str_radix(digits, radix).ok();
            rest = rest[..idx].trim_end();
        }

        // Три последних поля — uid, gid и mode; всё до них — путь,
        // в котором пробелы допустимы. Режем строку справа налево.
        let Some((before_mode, mode_s)) = rest.rsplit_once(' ') else {
            continue;
        };
        let Some((before_gid, gid_s)) = before_mode.rsplit_once(' ') else {
            continue;
        };
        let Some((path_part, uid_s)) = before_gid.rsplit_once(' ') else {
            continue;
        };

        let (Some(uid), Some(gid), Some(mode)) = (
            uid_s.parse().ok(),
            gid_s.parse().ok(),
            u32::from_str_radix(mode_s, 8).ok(),
        ) else {
            continue;
        };

        map.insert(
            path_part.trim().trim_start_matches('/').to_string(),
            FsConfigEntry {
                uid,
                gid,
                mode: mode & 0o7777,
                capabilities,
            },
        );
    }

    map
}

/// Читает `<name>_file_contexts` в карту путь → SELinux-контекст.
/// Ключ приводится к тому же виду, что и в fs_config: без ведущего `/`
/// и без экранирования регулярки.
pub fn read_file_contexts(path: &Path) -> Result<HashMap<String, String>> {
    let text = fs::read_to_string(path)?;
    Ok(parse_file_contexts(&text))
}

/// Разбирает текст `file_contexts` в карту путь → контекст.
pub fn parse_file_contexts(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some((pattern, context)) = line
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
        else {
            continue;
        };
        if context.is_empty() {
            continue;
        }

        // Ключ приводится к тому же виду, что и путь в fs_config: без
        // ведущего `/`. Корень при этом становится пустой строкой, а не
        // теряется — метка корня нужна упаковщику не меньше остальных.
        let normalized = unescape_regex(pattern);
        map.insert(
            normalized.trim_start_matches('/').to_string(),
            context.to_string(),
        );
    }

    map
}

/// Ищет `config/<stem>_fs_config` и `config/<stem>_file_contexts` для
/// распакованного раздела `section_dir`. `stem` — имя образа без `.img`.
pub fn find_sidecars(project_dir: &Path, stem: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let config_dir = project_dir.join(CONFIG_DIR);
    let fs_config = config_dir.join(format!("{}_fs_config", stem));
    let file_contexts = config_dir.join(format!("{}_file_contexts", stem));

    (
        fs_config.is_file().then_some(fs_config),
        file_contexts.is_file().then_some(file_contexts),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Полный круг: то, что пишет распаковка, должно читаться упаковкой
    /// в те же самые uid/gid/mode/capabilities.
    #[test]
    fn fs_config_survives_write_read_roundtrip() {
        let entries = vec![
            FsEntry {
                path: String::new(),
                uid: 0,
                gid: 0,
                mode: 0o755,
                capabilities: None,
                selinux: Some("u:object_r:rootfs:s0".into()),
            },
            FsEntry {
                path: "bin".into(),
                uid: 0,
                gid: 2000,
                mode: 0o750,
                capabilities: None,
                selinux: None,
            },
            FsEntry {
                path: "bin/sh".into(),
                uid: 0,
                gid: 2000,
                mode: 0o755,
                capabilities: Some(0x2000_0000),
                selinux: Some("u:object_r:shell_exec:s0".into()),
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        let fs_config_path = dir.path().join("vendor_fs_config");
        let file_contexts_path = dir.path().join("vendor_file_contexts");
        write_fs_config(&entries, &fs_config_path).unwrap();
        write_file_contexts(&entries, &file_contexts_path).unwrap();

        let parsed = read_fs_config(&fs_config_path).unwrap();
        assert_eq!(parsed.len(), 3);

        // Корень записывается строкой, начинающейся с пробела, — пустой путь.
        assert_eq!(parsed[""].uid, 0);
        assert_eq!(parsed[""].mode, 0o755);

        assert_eq!(parsed["bin"].gid, 2000);
        assert_eq!(parsed["bin"].mode, 0o750);

        let sh = parsed.get("bin/sh").expect("bin/sh must be parsed");
        assert_eq!((sh.uid, sh.gid, sh.mode), (0, 2000, 0o755));
        assert_eq!(sh.capabilities, Some(0x2000_0000));

        // Ключи везде приведены к виду fs_config, поэтому корень —
        // пустая строка, а не `/`.
        let contexts = read_file_contexts(&file_contexts_path).unwrap();
        assert_eq!(contexts[""], "u:object_r:rootfs:s0");
        assert_eq!(contexts["bin/sh"], "u:object_r:shell_exec:s0");
        assert!(!contexts.contains_key("bin"));
    }

    /// Путь с пробелами обязан выжить: в образах такие каталоги есть,
    /// а `sif` без кавычек такой путь разбирает неверно.
    #[test]
    fn fs_config_keeps_paths_with_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fs_config");
        fs::write(
            &path,
            "some dir 0 2000 0775 capabilities=1234\nvendor/a b 1000 1000 0644\n",
        )
        .unwrap();

        let parsed = read_fs_config(&path).unwrap();
        assert_eq!(parsed["some dir"].mode, 0o775);
        assert_eq!(parsed["some dir"].capabilities, Some(1234));
        assert_eq!(parsed["vendor/a b"].uid, 1000);
    }

    /// Спецсимволы пути экранируются при записи и должны разэкранироваться
    /// при чтении, иначе `file_contexts` не найдёт свой путь.
    #[test]
    fn file_contexts_unescape_regex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file_contexts");
        fs::write(
            &path,
            "/ u:object_r:vendor_file:s0\n\
             /apex/com\\.google\\.android\\.widevine\\.apex u:object_r:vendor_apex_file:s0\n",
        )
        .unwrap();

        let parsed = read_file_contexts(&path).unwrap();
        assert_eq!(parsed[""], "u:object_r:vendor_file:s0");
        assert_eq!(
            parsed["apex/com.google.android.widevine.apex"],
            "u:object_r:vendor_apex_file:s0"
        );
    }

    #[test]
    fn capability_encode_decode_roundtrip() {
        let caps = 0x0000_2000_0000_1234u64;
        let bytes = encode_capability_v3(caps);
        assert_eq!(bytes.len(), 20);
        assert_eq!(decode_capability(&bytes), Some(caps));
    }

    #[test]
    fn find_sidecars_picks_up_both_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = ensure_config_dir(dir.path()).unwrap();
        fs::write(config.join("vendor_fs_config"), "").unwrap();

        let (fs_config, file_contexts) = find_sidecars(dir.path(), "vendor");
        assert!(fs_config.is_some());
        assert!(file_contexts.is_none());
    }
}

/// Снимает экранирование регулярки, записанное [`escape_regex`].
fn unescape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}
