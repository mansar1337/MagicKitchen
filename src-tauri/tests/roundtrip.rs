//! Сквозная проверка упаковки на настоящем разделе из репозитория.
//!
//! `MAGICKITCHEN_FIXTURE` должен указывать на папку проекта, где для
//! какого-нибудь раздела есть и папка (`vendor`), и образ (`vendor.img`),
//! и `config/vendor_fs_config` + `config/vendor_file_contexts`. Тест
//! собирает из папки новый образ, читает его обратно и сверяет
//! метаданные с исходными — то, что и делает пользователь кухни.
//!
//! Без переменной окружения или без нужных утилит тест пропускается.

use magickitchen_lib::formats::{detect_format, ImageFormat};
use magickitchen_lib::fs::fscontext;
use magickitchen_lib::fs::pack;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    /// Папка с распакованным разделом.
    section: PathBuf,
    /// Образ, из которого её распаковали.
    image: PathBuf,
    fs_config: PathBuf,
    file_contexts: PathBuf,
}

/// Ищет в папке проекта любой раздел, для которого есть и папка, и
/// `config/<имя>_fs_config`. Благодаря этому тест идёт по любому
/// распакованному разделу, а не только по `vendor`.
fn fixture() -> Option<Fixture> {
    let root = PathBuf::from(std::env::var_os("MAGICKITCHEN_FIXTURE")?);
    if !root.is_dir() {
        return None;
    }

    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    candidates.sort();

    candidates.into_iter().find_map(|section| {
        let stem = section.file_name()?.to_str()?;
        let config = root.join("config");
        let fs_config = config.join(format!("{}_fs_config", stem));
        let file_contexts = config.join(format!("{}_file_contexts", stem));
        let image = root.join(format!("{}.img", stem));

        (fs_config.is_file() && file_contexts.is_file() && image.is_file()).then_some(Fixture {
            section,
            image,
            fs_config,
            file_contexts,
        })
    })
}

fn pack_fixture(format: ImageFormat, tag: &str) {
    let Some(f) = fixture() else {
        eprintln!("skip: set MAGICKITCHEN_FIXTURE to a folder with vendor.img");
        return;
    };

    let out = f.section.with_extension(tag);
    let report = pack::pack_directory(
        &f.section,
        &out,
        format,
        &pack::PackOptions {
            fs_config: Some(f.fs_config.clone()),
            file_contexts: Some(f.file_contexts.clone()),
            timestamp: Some(0),
            compress_erofs: true,
            ..Default::default()
        },
        &mut |_, _| {},
    )
    .unwrap();

    assert_eq!(detect_format(&out).unwrap(), format);

    let actual = match format {
        // EROFS читаем своим же ридером — он ходит по образу сам.
        ImageFormat::Erofs => {
            let restored = f.section.with_extension(format!("{}-restored", tag));
            magickitchen_lib::fs::erofs_extract::extract(&out, &restored).unwrap();
            magickitchen_lib::fs::erofs_extract::extract_metadata_only(&out, &restored).unwrap();

            let stem = out.file_stem().unwrap().to_string_lossy().into_owned();
            let actual = probe_meta(&restored, &stem);
            let _ = std::fs::remove_dir_all(&restored);
            actual
        }
        // Для ext4 берём `debugfs`: крейт `ext4`, которым читает кухня,
        // обрывает каталог на первой границе блока и молча теряет файлы
        // в больших каталогах, поэтому сверить с ним нельзя.
        _ => probe_ext4_debugfs(&out),
    };

    compare(&f, &actual);
    eprintln!(
        "{}: {} bytes, {} metadata entries applied",
        format.name(),
        report.size,
        report.metadata_applied
    );

    let _ = std::fs::remove_file(&out);
    // Побочный `config/<stem>_*` от прогона распаковки тоже убираем.
    if let Some(path) = out.parent() {
        for stem in [out.file_stem().map(|s| s.to_string_lossy().into_owned())] {
            let Some(stem) = stem else { continue };
            let _ = std::fs::remove_file(path.join(format!("config/{}_fs_config", stem)));
            let _ = std::fs::remove_file(path.join(format!("config/{}_file_contexts", stem)));
        }
    }
}

fn compare(f: &Fixture, actual: &HashMap<String, (u32, u32, u32, Option<String>, Option<u64>)>) {
    let expected = fscontext::read_fs_config(&f.fs_config).unwrap();
    let expected_contexts = fscontext::read_file_contexts(&f.file_contexts).unwrap();

    let mut mismatch = Vec::new();
    let mut checked = 0usize;
    for (path, want) in &expected {
        let Some(got) = actual.get(path) else {
            mismatch.push(format!("{}: missing", path));
            continue;
        };
        if got.0 != want.uid || got.1 != want.gid || got.2 != want.mode & 0o7777 {
            mismatch.push(format!(
                "{}: {}:{} {:o} != {}:{} {:o}",
                path, got.0, got.1, got.2, want.uid, want.gid, want.mode
            ));
            continue;
        }
        if let Some(ctx) = expected_contexts.get(path) {
            if got.3.as_deref() != Some(ctx.as_str()) {
                mismatch.push(format!("{}: selinux {:?} != {:?}", path, got.3, ctx));
                continue;
            }
        }
        if want.capabilities.filter(|c| *c != 0).is_some() && got.4 != want.capabilities {
            mismatch.push(format!(
                "{}: caps {:?} != {:?}",
                path, got.4, want.capabilities
            ));
            continue;
        }
        checked += 1;
    }

    assert!(
        mismatch.is_empty(),
        "{} mismatches out of {} (first 10): {:?}",
        mismatch.len(),
        expected.len(),
        &mismatch[..mismatch.len().min(10)]
    );
    // Порог не привязан к размеру конкретного раздела: проверяем, что
    // сверено подавляющее большинство записей, а не первые две.
    assert!(
        checked > expected.len() * 9 / 10,
        "only {} of {} entries compared",
        checked,
        expected.len()
    );
}

/// Собирает `(uid, gid, mode, selinux, caps)` по распакованной папке,
/// сверяясь с тем, что лежит в `config/`.
fn probe_meta(
    dir: &Path,
    stem: &str,
) -> HashMap<String, (u32, u32, u32, Option<String>, Option<u64>)> {
    let parent = dir.parent().unwrap();
    // Распаковка называет `*_fs_config` по образу, из которого достали
    // раздел, — то есть по имени выходного файла без расширения.
    let (fs_config, file_contexts) = fscontext::find_sidecars(parent, stem);

    let fs_config =
        fscontext::read_fs_config(fs_config.as_deref().expect("restored fs_config")).unwrap();
    let file_contexts =
        fscontext::read_file_contexts(file_contexts.as_deref().expect("restored file_contexts"))
            .unwrap();

    let mut out = HashMap::new();

    // Корень раздела в обход не попадает, а владельцы у него свои.
    if let Some(root) = fs_config.get("") {
        out.insert(
            String::new(),
            (
                root.uid,
                root.gid,
                root.mode & 0o7777,
                file_contexts.get("").cloned(),
                root.capabilities.filter(|c| *c != 0),
            ),
        );
    }

    for item in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if item.depth() == 0 {
            continue;
        }
        let rel = item
            .path()
            .strip_prefix(dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let Some(entry) = fs_config.get(&rel) else {
            continue;
        };
        let selinux = file_contexts.get(&rel).cloned();
        out.insert(
            rel.clone(),
            (
                entry.uid,
                entry.gid,
                entry.mode & 0o7777,
                selinux,
                entry.capabilities.filter(|c| *c != 0),
            ),
        );
    }
    out
}

/// Обходит ext4-образ через `debugfs`. Один процесс на файл не годится:
/// в разделе их тысячи, и обход растянется на часы, поэтому сначала
/// `rdump` отдаёт дерево, а `stat`/`ea_list` для всех путей выполняются
/// одним пакетным запуском.
fn probe_ext4_debugfs(
    image: &Path,
) -> HashMap<String, (u32, u32, u32, Option<String>, Option<u64>)> {
    let dump = tempfile::Builder::new()
        .prefix("magickitchen-probe-")
        .tempdir()
        .unwrap();

    let status = Command::new("debugfs")
        .arg("-R")
        .arg(format!("rdump / {}", dump.path().display()))
        .arg(image)
        // `rdump` пытается выставить владельцев выкачанных файлов и ругается
        // на каждый — права всё равно мы читаем через `stat`.
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "debugfs rdump failed");

    // Ключи повторяют fs_config: без ведущего слэша, корень — пустая строка.
    let mut paths: Vec<String> = vec![String::new()];
    for item in walkdir::WalkDir::new(dump.path())
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if item.depth() == 0 {
            continue;
        }
        paths.push(
            item.path()
                .strip_prefix(dump.path())
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
    }

    // Пакетный запуск: `debugfs` печатает эхом саму команду, поэтому
    // вывод можно разложить обратно по путям. Значения xattr читаем через
    // `ea_get`: `ea_list` для длинных меток печатает только имя атрибута.
    let script = dump.path().join("commands.txt");
    let body: String = paths
        .iter()
        .map(|p| {
            let abs = format!("/{}", p);
            format!(
                "stat {abs}\nea_get {abs} security.selinux\nea_get {abs} security.capability\n",
                abs = abs
            )
        })
        .collect();
    std::fs::write(&script, &body).unwrap();

    let output = Command::new("debugfs")
        .arg("-f")
        .arg(&script)
        .arg(image)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();

    let mut out = HashMap::new();
    let mut current = String::new();
    let mut block = String::new();
    let mut seen_stat = false;

    let mut commit = |out: &mut HashMap<String, (u32, u32, u32, Option<String>, Option<u64>)>,
                      path: &str,
                      seen: bool,
                      block: &str| {
        if !seen {
            return;
        }
        // Поля `stat` разнесены по строкам, поэтому ищем их в блоке.
        let field = |name: &str| -> Option<&str> {
            block
                .lines()
                .find_map(|line| line.split(name).nth(1))
                .and_then(|rest| rest.split_whitespace().next())
        };
        // Для xattr нужен весь хвост строки, а не первое слово. Ищем именно
        // строку со значением: `stat` в блоке «Extended attributes» тоже
        // называет атрибут, но для длинных меток печатает его без `=`.
        let xattr = |name: &str| -> Option<&str> {
            block.lines().find_map(|line| {
                let rest = line.split(name).nth(1)?.trim();
                rest.contains('=').then_some(rest)
            })
        };
        let Some(mode) = field("Mode:") else {
            return;
        };
        let (Ok(mode), Some(uid), Some(gid)) = (
            u32::from_str_radix(mode, 8),
            field("User:").and_then(|v| v.parse().ok()),
            field("Group:").and_then(|v| v.parse().ok()),
        ) else {
            return;
        };

        // `ea_get` либо печатает `security.selinux (43) = "u:object_r:..."`,
        // либо сообщает, что атрибута нет — тогда и оставляем `None`.
        let selinux = xattr("security.selinux")
            .and_then(|rest| rest.split_once('='))
            .map(|(_, value)| value.trim().trim_matches('"').to_string());
        let caps = xattr("security.capability").and_then(|rest| {
            // `security.capability (20) = 01 00 00 03 ...` — после `=`
            // идут байты `vfs_cap_data` в шестнадцатеричном виде.
            let hex = rest.split_once('=')?.1;
            let bytes: Vec<u8> = hex
                .split_whitespace()
                .flat_map(|t| u8::from_str_radix(t, 16).ok())
                .collect();
            fscontext::decode_capability(&bytes)
        });

        out.insert(path.to_string(), (uid, gid, mode, selinux, caps));
    };

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("debugfs: stat ") {
            commit(&mut out, &current, seen_stat, &block);
            seen_stat = true;
            block.clear();
            current = rest.trim().trim_start_matches('/').to_string();
            continue;
        }
        // `ea_list` печатает те же атрибуты, что и `stat`; интересен
        // только `stat`, поэтому лишний вывод пропускаем.
        if line.starts_with("debugfs: ea_list") {
            continue;
        }
        if seen_stat {
            block.push_str(line);
            block.push('\n');
        }
    }
    commit(&mut out, &current, seen_stat, &block);

    out
}

#[test]
fn erofs_roundtrip_preserves_metadata() {
    if !pack::has_tool("mkfs.erofs") {
        eprintln!("skip: mkfs.erofs not installed");
        return;
    }
    pack_fixture(ImageFormat::Erofs, "roundtrip-erofs.img");
}

#[test]
fn ext4_roundtrip_preserves_metadata() {
    if !pack::has_tool("mkfs.ext4") || !pack::has_tool("debugfs") {
        eprintln!("skip: mkfs.ext4/debugfs not installed");
        return;
    }
    pack_fixture(ImageFormat::Ext4, "roundtrip-ext4.img");
}
/// Поиск и выборочная распаковка на настоящем разделе: список содержимого
/// читается прямо из образа, выбранные пути достаются без выгрузки
/// остальных двух гигабайт.
#[test]
fn browse_and_selective_extract_on_real_section() {
    let Some(f) = fixture() else {
        eprintln!("skip: set MAGICKITCHEN_FIXTURE");
        return;
    };

    // Базовый список: читаем прямо из образа, ничего не распаковывая.
    let all = magickitchen_lib::fs::browse::list_files(&f.image, "", 100_000).unwrap();
    assert!(!all.is_empty());

    // Каталог для проверки поиска берём из самого раздела, а не
    // захардкодим: имя папки зависит от прошивки.
    let prefix = all
        .iter()
        .find(|e| e.kind == "dir" && e.path.contains('/'))
        .map(|e| e.path.clone())
        .expect("the section must have a nested directory");

    let scoped = magickitchen_lib::fs::browse::list_files(&f.image, &prefix, 100_000).unwrap();
    assert!(!scoped.is_empty());
    assert!(
        scoped
            .iter()
            .all(|e| e.path == prefix || e.path.starts_with(&format!("{}/", prefix))),
        "prefix leaked other directories"
    );

    // Файлы из разных веток — включая симлинк, если он есть.
    let files = all.iter().filter(|e| e.kind == "file");
    let mut wanted: Vec<String> = files
        .filter(|e| e.path.contains('/'))
        .take(2)
        .map(|e| e.path.clone())
        .collect();
    if let Some(link) = all.iter().find(|e| e.kind == "link") {
        wanted.push(link.path.clone());
    }

    let out = f.image.with_extension("picked-out");
    let _ = std::fs::remove_dir_all(&out);
    let result = magickitchen_lib::fs::browse::extract_files(&f.image, &out, &wanted).unwrap();

    assert!(result.missing.is_empty(), "missing: {:?}", result.missing);
    assert_eq!(result.files, wanted.len());

    for path in &wanted {
        assert!(out.join(path).exists(), "{} was not extracted", path);
    }

    let _ = std::fs::remove_dir_all(&out);
}

/// Путь, которого в образе нет, попадает в отчёт, а не роняет выгрузку.
#[test]
fn selective_extract_reports_missing_paths() {
    let Some(f) = fixture() else {
        eprintln!("skip: set MAGICKITCHEN_FIXTURE");
        return;
    };

    let image = f.image.clone();

    // Берём реальный файл из образа: иначе тест проверял бы только
    // ветку «ничего не нашлось».
    let existing = magickitchen_lib::fs::browse::list_files(&image, "", 1000)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "file")
        .map(|e| e.path)
        .expect("the section must contain a regular file");

    let absent = "definitely/not/here.so".to_string();
    let out = f.image.with_extension("missing-out");
    let _ = std::fs::remove_dir_all(&out);

    let result = magickitchen_lib::fs::browse::extract_files(
        &image,
        &out,
        &[existing.clone(), absent.clone()],
    )
    .unwrap();

    assert_eq!(result.files, 1);
    assert_eq!(result.missing, vec![absent]);
    assert!(out.join(&existing).is_file());

    let _ = std::fs::remove_dir_all(&out);
}
