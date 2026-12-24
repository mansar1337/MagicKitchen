//! Минимальный писатель tar-архивов (ustar + pax) для сборки EROFS.
//!
//! Нужен потому, что `mkfs.erofs` берёт метаданные файлов только из
//! tar-архива: в pax-заголовки кладутся uid, gid, mode и расширенные
//! атрибуты `SCHILY.xattr.*`, которые потом попадают в образ один в один.
//! С папки на диске `mkfs.erofs` прочитал бы владельцев текущего
//! пользователя и SELinux-меток не было бы вовсе.
//!
//! Свой writer вместо крейта `tar`: тот не умеет писать pax-записи с
//! произвольными ключами, а именно в них и живут `security.selinux`
//! и `security.capability`.

use crate::error::{MagicError, Result};
use crate::fs::fscontext::encode_capability_v3;
use crate::fs::fscontext::FsConfigMap;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Полный блок архива.
const BLOCK: usize = 512;

pub enum TarKind {
    File,
    Dir,
    Symlink,
}

/// Одна запись архива: путь внутри раздела и всё, что в него попадёт.
pub struct TarEntry {
    /// Путь относительно корня раздела, `/` в начале и в конце не нужен.
    /// Корень записывается как `.`.
    pub path: String,
    pub kind: TarKind,
    pub uid: u32,
    pub gid: u32,
    /// Права доступа (0o7777), без битов типа файла.
    pub mode: u32,
    /// Метка времени в целых секундах с эпохи.
    pub mtime: u64,
    /// Содержимое файла; для каталогов и ярлыков не нужно.
    pub data: Option<PathBuf>,
    /// Цель ярлыка.
    pub link_target: Option<String>,
    /// `security.selinux` и `security.capability` для этого пути.
    pub xattrs: Vec<(String, Vec<u8>)>,
}

/// Пишет дерево раздела в tar, подставляя владельцев, права и xattr
/// из `fs_config` и `file_contexts`. Возвращает число записей, к которым
/// метаданные применились.
pub fn write_tree<W: Write>(
    out: &mut W,
    dir: &Path,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
    timestamp: Option<u64>,
    applied: &mut usize,
) -> Result<()> {
    // Корень раздела — обычная запись, только с путём `.`. Его владельцы
    // и права тоже берутся из fs_config: у разделов Android корень
    // нередко принадлежит не 0:0, а 0:2000.
    let root_meta = fs::symlink_metadata(dir)?;
    let mut root = TarEntry {
        path: ".".into(),
        kind: TarKind::Dir,
        uid: 0,
        gid: 0,
        mode: mode_of(&root_meta),
        mtime: timestamp.unwrap_or_else(|| mtime_of(&root_meta)),
        data: None,
        link_target: None,
        xattrs: Vec::new(),
    };
    let had_root = fill_metadata(&mut root, fs_config, file_contexts, timestamp);
    if had_root {
        *applied += 1;
    }

    write_entry(out, &root)?;

    // Каталоги идят раньше содержимого, иначе `mkfs.erofs` может не найти
    // родителя ещё не созданной записи.
    let mut entries = collect(dir)?;

    for entry in entries
        .iter_mut()
        .filter(|e| matches!(e.kind, TarKind::Dir))
    {
        crate::cancel::check()?;
        fill_metadata(entry, fs_config, file_contexts, timestamp);
        *applied += 1;
        write_entry(out, entry)?;
    }
    for entry in entries
        .iter_mut()
        .filter(|e| !matches!(e.kind, TarKind::Dir))
    {
        crate::cancel::check()?;
        fill_metadata(entry, fs_config, file_contexts, timestamp);
        *applied += 1;
        write_entry(out, entry)?;
    }

    // Два пустых блока в конце архива — обязательный признак EOF.
    out.write_all(&[0u8; BLOCK * 2])?;
    Ok(())
}

/// Раскладывает дерево в список записей, parents-first не требуется:
/// порядок восстанавливается при записи.
fn collect(dir: &Path) -> Result<Vec<TarEntry>> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mut out = Vec::new();
    for item in walkdir::WalkDir::new(dir).follow_links(false) {
        crate::cancel::check()?;
        let item = item?;
        if item.depth() == 0 {
            continue;
        }
        let rel = item
            .path()
            .strip_prefix(dir)
            .map_err(|_| MagicError::ParseError("path escaped the section dir".into()))?
            .to_string_lossy()
            .replace('\\', "/");

        let meta = item.metadata()?;
        let ft = item.file_type();

        let kind = if ft.is_symlink() {
            TarKind::Symlink
        } else if ft.is_dir() {
            TarKind::Dir
        } else {
            TarKind::File
        };

        let link_target = if ft.is_symlink() {
            Some(fs::read_link(item.path())?.to_string_lossy().into_owned())
        } else {
            None
        };

        out.push(TarEntry {
            path: rel,
            kind,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.permissions().mode() & 0o7777,
            mtime: mtime_of(&meta),
            data: if ft.is_file() {
                Some(item.path().to_path_buf())
            } else {
                None
            },
            link_target,
            xattrs: Vec::new(),
        });
    }

    Ok(out)
}

/// Подставляет метаданные из `fs_config`/`file_contexts`. Возвращает
/// `true`, если что-то применилось: у корня это единственный признак того,
/// что для раздела вообще нашлись метаданные.
fn fill_metadata(
    entry: &mut TarEntry,
    fs_config: &FsConfigMap,
    file_contexts: &HashMap<String, String>,
    timestamp: Option<u64>,
) -> bool {
    if let Some(ts) = timestamp {
        entry.mtime = ts;
    }

    // Корень раздела записывается как `.`, а в fs_config и file_contexts
    // он лежит под пустым ключом — это один и тот же путь.
    let key = if entry.path == "." { "" } else { &entry.path };

    let mut applied = false;
    if let Some(cfg) = fs_config.get(key) {
        entry.uid = cfg.uid;
        entry.gid = cfg.gid;
        entry.mode = cfg.mode & 0o7777;
        applied = true;
        if let Some(caps) = cfg.capabilities.filter(|c| *c != 0) {
            entry.xattrs.push((
                "security.capability".into(),
                encode_capability_v3(caps).to_vec(),
            ));
        }
    }
    if let Some(ctx) = file_contexts.get(key) {
        entry
            .xattrs
            .push(("security.selinux".into(), ctx.as_bytes().to_vec()));
        applied = true;
    }
    applied
}

fn write_entry<W: Write>(out: &mut W, entry: &TarEntry) -> Result<()> {
    let (type_flag, size, link) = match &entry.kind {
        TarKind::File => (b'0', entry.data.as_deref().map(file_len).unwrap_or(0), None),
        TarKind::Dir => (b'5', 0, None),
        TarKind::Symlink => (b'2', 0, Some(entry.link_target.clone().unwrap_or_default())),
    };

    // Без pax-записей длинный путь или uid больше 8 цифр не поместятся
    // в ustar, поэтому всё, что не влезло, уходит в расширенный заголовок.
    let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
    if entry.path.len() > 100 || !is_utf8_field(&entry.path) {
        pax.push(("path".into(), entry.path.as_bytes().to_vec()));
    }
    if let Some(link) = &link {
        if link.len() > 100 || !is_utf8_field(link) {
            pax.push(("linkpath".into(), link.as_bytes().to_vec()));
        }
    }
    if entry.uid > 0o7777777 {
        pax.push(("uid".into(), entry.uid.to_string().into_bytes()));
    }
    if entry.gid > 0o7777777 {
        pax.push(("gid".into(), entry.gid.to_string().into_bytes()));
    }
    if size > 0o77777777777 {
        pax.push(("size".into(), size.to_string().into_bytes()));
    }
    for (name, value) in &entry.xattrs {
        pax.push((format!("SCHILY.xattr.{}", name), value.clone()));
    }

    if !pax.is_empty() {
        let records = pax_records(&pax);
        let mut header = Header::new(b'x', records.len() as u64);
        // Имя записи pax-заголовка попадает в сам архив, но игнорируется.
        let name = format!("PaxHeader/{}", entry.path);
        header.set_name(&name);
        header.set_mode(0o644);
        header.set_uid(entry.uid as u64);
        header.set_gid(entry.gid as u64);
        header.set_mtime(entry.mtime);
        out.write_all(&header.finish())?;
        out.write_all(&records)?;
        out.write_all(&pad(records.len()))?;
    }

    let mut header = Header::new(type_flag, size);
    header.set_name(&entry.path);
    header.set_mode(entry.mode);
    header.set_uid(entry.uid as u64);
    header.set_gid(entry.gid as u64);
    header.set_mtime(entry.mtime);
    if let Some(link) = &link {
        header.set_link_name(link);
    }
    out.write_all(&header.finish())?;

    if let Some(path) = &entry.data {
        let mut file = fs::File::open(path)?;
        crate::cancel::copy_stream(&mut file, out)?;
        out.write_all(&pad(size as usize))?;
    }

    Ok(())
}

/// Сериализует pax-записи: `<длина> <ключ>=<значение>\n`, где длина
/// учитывает и саму себя, поэтому считаем в две итерации.
fn pax_records(pairs: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in pairs {
        let mut body = Vec::new();
        body.push(b' ');
        body.extend_from_slice(key.as_bytes());
        body.push(b'=');
        body.extend_from_slice(value);
        body.push(b'\n');

        // len = digits + body
        let mut len = body.len() + 1;
        len = body.len() + digits(len);
        out.extend_from_slice(len.to_string().as_bytes());
        out.extend_from_slice(&body);
    }
    out
}

fn digits(mut n: usize) -> usize {
    let mut count = 0;
    while n > 0 {
        count += 1;
        n /= 10;
    }
    count.max(1)
}

fn pad(len: usize) -> Vec<u8> {
    let rest = len % BLOCK;
    if rest == 0 {
        Vec::new()
    } else {
        vec![0u8; BLOCK - rest]
    }
}

fn is_utf8_field(s: &str) -> bool {
    s.is_ascii()
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

fn mtime_of(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime().max(0) as u64
}

// ─── ustar ──────────────────────────────────────────────────────────────────

struct Header {
    bytes: [u8; BLOCK],
}

impl Header {
    fn new(type_flag: u8, size: u64) -> Self {
        let mut h = Header {
            bytes: [0u8; BLOCK],
        };
        // Поле контрольной суммы при подсчёте считается пробелами — так его
        // трактует любой читатель по POSIX, иначе проверка не сойдётся.
        h.set_field(b"        ", 148, 8);
        h.bytes[156] = type_flag;
        h.set_octal(size, 124, 12);
        h.bytes[257..263].copy_from_slice(b"ustar\0");
        h.bytes[263..265].copy_from_slice(b"00");
        h
    }

    fn set_name(&mut self, name: &str) {
        self.set_field(name.as_bytes(), 0, 100);
    }

    fn set_link_name(&mut self, link: &str) {
        self.set_field(link.as_bytes(), 157, 100);
    }

    fn set_mode(&mut self, mode: u32) {
        self.set_octal(mode as u64, 100, 8);
    }

    fn set_uid(&mut self, uid: u64) {
        self.set_octal(uid, 108, 8);
    }

    fn set_gid(&mut self, gid: u64) {
        self.set_octal(gid, 116, 8);
    }

    fn set_mtime(&mut self, mtime: u64) {
        self.set_octal(mtime, 136, 12);
    }

    /// Записывает строку в поле фиксированной ширины, дописывая остаток
    /// поля нулями. Обнуляется только само поле: затирать хвост блока
    /// нельзя, иначе следом идущие mode/uid/size пропадут.
    fn set_field(&mut self, value: &[u8], offset: usize, width: usize) {
        let end = offset + width;
        let len = value.len().min(width);
        self.bytes[offset..offset + len].copy_from_slice(&value[..len]);
        for b in self.bytes[offset + len..end].iter_mut() {
            *b = 0;
        }
    }

    /// Восьмеричное число с завершающим NUL в поле длиной `width`.
    fn set_octal(&mut self, value: u64, offset: usize, width: usize) {
        let text = format!("{:0width$o}", value, width = width - 1);
        let bytes = text.as_bytes();
        let len = bytes.len().min(width - 1);
        self.bytes[offset..offset + len].copy_from_slice(&bytes[..len]);
        self.bytes[offset + len] = 0;
    }

    /// Пересчитывает контрольную сумму и отдаёт готовый блок.
    fn finish(mut self) -> [u8; BLOCK] {
        let sum: u32 = self.bytes.iter().map(|b| *b as u32).sum();
        let text = format!("{:06o}\0 ", sum);
        self.bytes[148..156].copy_from_slice(text.as_bytes());
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/sh"), b"#!/system/bin/sh\n").unwrap();
        fs::create_dir_all(dir.path().join("we ird")).unwrap();
        fs::write(dir.path().join("we ird/a b"), b"data").unwrap();
        std::os::unix::fs::symlink("sh", dir.path().join("bin/sh2")).unwrap();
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
                    capabilities: if path == "bin/sh" {
                        Some(0x2000_0000)
                    } else {
                        None
                    },
                },
            );
        };
        put("", 0, 0, 0o755);
        put("bin", 0, 2000, 0o750);
        put("bin/sh", 0, 2000, 0o755);
        put("bin/sh2", 0, 2000, 0o777);
        put("we ird", 1000, 1000, 0o700);
        put("we ird/a b", 1000, 1000, 0o644);

        let mut contexts = HashMap::new();
        contexts.insert("".to_string(), "u:object_r:rootfs:s0".into());
        contexts.insert("bin/sh".to_string(), "u:object_r:shell_exec:s0".into());

        (fs_config, contexts)
    }

    /// Собранный архив обязан читаться эталонным парсером: если заголовки
    /// или контрольные суммы неверны, `mkfs.erofs` отвергнет архив целиком.
    #[test]
    fn tar_is_readable_and_carries_metadata() {
        let dir = tree();
        let (fs_config, contexts) = metadata();

        let mut out = Vec::new();
        let mut applied = 0;
        write_tree(
            &mut out,
            dir.path(),
            &fs_config,
            &contexts,
            Some(0),
            &mut applied,
        )
        .unwrap();
        assert_eq!(applied, 6);

        let mut archive = tar::Archive::new(std::io::Cursor::new(out));
        let mut seen: HashMap<String, (u64, u64, u32, Vec<(String, Vec<u8>)>, Vec<u8>)> =
            HashMap::new();

        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().replace('\\', "/");
            let uid = entry.header().uid().unwrap() as u64;
            let gid = entry.header().gid().unwrap() as u64;
            let mode = entry.header().mode().unwrap() & 0o7777;

            let mut xattrs = Vec::new();
            if let Ok(Some(pax)) = entry.pax_extensions() {
                for pax in pax {
                    let pax = pax.unwrap();
                    if let Ok(key) = pax.key() {
                        if let Some(name) = key.strip_prefix("SCHILY.xattr.") {
                            xattrs.push((name.to_string(), pax.value_bytes().to_vec()));
                        }
                    }
                }
            }

            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            seen.insert(path, (uid, gid, mode, xattrs, data));
        }

        // uid/gid/mode из fs_config, а не с диска.
        let (uid, gid, mode, _, _) = seen.get("bin/sh").unwrap();
        assert_eq!((*uid, *gid, *mode), (0, 2000, 0o755));

        let (_, _, mode, _, _) = seen.get("bin").unwrap();
        assert_eq!(*mode, 0o750);

        // SELinux-метка и capability попадают в SCHILY.xattr.*.
        let (_, _, _, xattrs, _) = seen.get("bin/sh").unwrap();
        let selinux = xattrs
            .iter()
            .find(|(n, _)| n == "security.selinux")
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned());
        assert_eq!(selinux.as_deref(), Some("u:object_r:shell_exec:s0"));

        let caps = xattrs
            .iter()
            .find(|(n, _)| n == "security.capability")
            .map(|(_, v)| v.clone());
        let caps = caps.expect("capability must be present");
        assert_eq!(
            crate::fs::fscontext::decode_capability(&caps),
            Some(0x2000_0000)
        );

        // Содержимое и ярлыки не теряются, путь с пробелом выживает.
        assert_eq!(seen.get("bin/sh").unwrap().4, b"#!/system/bin/sh\n");
        assert_eq!(seen.get("we ird/a b").unwrap().4, b"data");
        assert!(seen.get("bin/sh2").is_some());
    }

    /// Корень раздела — полноценная запись: без неё `mkfs.erofs --tar=f`
    /// не получает владельцев и метки самого корня.
    #[test]
    fn root_entry_is_written() {
        let dir = tree();
        let (fs_config, contexts) = metadata();

        let mut out = Vec::new();
        let mut applied = 0;
        write_tree(
            &mut out,
            dir.path(),
            &fs_config,
            &contexts,
            Some(0),
            &mut applied,
        )
        .unwrap();

        let mut archive = tar::Archive::new(std::io::Cursor::new(out));
        let mut first = archive.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(first.header().entry_type(), tar::EntryType::Directory);
        assert_eq!(first.path().unwrap().to_string_lossy(), ".");

        let xattrs: Vec<String> = first
            .pax_extensions()
            .unwrap()
            .map(|list| {
                list.map(|p| p.unwrap().key().map(|k| k.to_string()).unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default();
        assert!(xattrs.iter().any(|k| k == "SCHILY.xattr.security.selinux"));
    }

    /// Фиксированное время сборки: два прогона дают побайтово одно и то же,
    /// иначе образ нельзя сравнивать с эталоном.
    #[test]
    fn timestamp_makes_output_reproducible() {
        let dir = tree();
        let (fs_config, contexts) = metadata();

        let render = || {
            let mut out = Vec::new();
            let mut applied = 0;
            write_tree(
                &mut out,
                dir.path(),
                &fs_config,
                &contexts,
                Some(0),
                &mut applied,
            )
            .unwrap();
            out
        };

        assert_eq!(render(), render());
    }

    /// Длинные пути не помещаются в ustar — обязаны уехать в pax `path`,
    /// иначе имя обрежется и файл потеряется.
    #[test]
    fn long_paths_go_to_pax_header() {
        let dir = tempfile::tempdir().unwrap();
        let deep = format!("a/{}leaf", "segment/".repeat(20));
        let path = dir.path().join(&deep);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"deep").unwrap();

        let mut out = Vec::new();
        let mut applied = 0;
        write_tree(
            &mut out,
            dir.path(),
            &FsConfigMap::new(),
            &HashMap::new(),
            Some(0),
            &mut applied,
        )
        .unwrap();

        let mut archive = tar::Archive::new(std::io::Cursor::new(out));
        let paths: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(paths.contains(&deep), "long path lost: {:?}", paths);
    }
}
