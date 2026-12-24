//! Сквозная проверка работы с apk: список файлов, разбор dex в smali,
//! правка smali и сборка обратно.
//!
//! Нужны две переменные окружения:
//!
//! - `MAGICKITCHEN_APK_FIXTURE` — путь к apk (копируется во временную
//!   папку, оригинал тест не трогает);
//! - `MAGICKITCHEN_APKEDITOR` — путь к `APKEditor.jar`.
//!
//! Без них тест пропускается: держать apk в репозитории незачем, а jar
//! весит семь мегабайт.
//!
//! ```bash
//! MAGICKITCHEN_APK_FIXTURE=~/apks/BTmono.apk \\
//! MAGICKITCHEN_APKEDITOR=~/APKEditor.jar cargo test --test apk
//! ```

use magickitchen_lib::fs::{apk, arsc};
use std::fs;
use std::path::{Path, PathBuf};

/// Проект для теста: apk лежит в корне, разбор — в `<проект>/.apk`.
fn project_of(apk_path: &Path) -> PathBuf {
    apk_path.parent().unwrap().to_path_buf()
}

/// Копия apk во временной папке: разбор и сборка пишут рядом с архивом,
/// а оригинал должен остаться нетронутым.
fn fixture_apk() -> Option<(tempfile::TempDir, PathBuf)> {
    let source = PathBuf::from(std::env::var_os("MAGICKITCHEN_APK_FIXTURE")?);
    if !source.is_file() {
        eprintln!("skip: {} is not a file", source.display());
        return None;
    }

    let dir = tempfile::tempdir().ok()?;
    let copy = dir.path().join(source.file_name().unwrap());
    fs::copy(&source, &copy).ok()?;

    Some((dir, copy))
}

fn has_editor() -> bool {
    match apk::jar_available() {
        Some(path) => {
            println!("APKEditor: {}", path.display());
            true
        }
        None => {
            eprintln!("skip: APKEditor.jar not found (set MAGICKITCHEN_APKEDITOR)");
            false
        }
    }
}

/// Список содержимого apk: корневые файлы, папки и dex с отметкой
/// разбора.
#[test]
fn lists_apk_contents() {
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    let root = apk::list(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        "",
    )
    .unwrap();
    assert!(!root.is_empty(), "apk should not be empty");

    let names: Vec<&str> = root.iter().map(|e| e.path.as_str()).collect();
    assert!(
        !names.iter().any(|n| n.starts_with('/')),
        "paths inside the archive start without a slash: {names:?}"
    );

    // Папки идут раньше файлов — как в проводнике разделов.
    if let Some(first_file) = root.iter().position(|e| e.kind == "file") {
        assert!(
            root[..first_file].iter().all(|e| e.kind == "dir"),
            "folders must come before files: {names:?}"
        );
    }

    let dexes =
        apk::dex_files(&apk_path, &apk::work_dir(&apk_path, &project_of(&apk_path))).unwrap();
    let listed = root.iter().filter(|e| e.action == "open-dex").count();
    assert_eq!(dexes.len(), listed, "dex list and root listing disagree");
    assert!(
        dexes.iter().all(|d| !d.smali_dir.is_some()),
        "nothing is decoded yet"
    );

    // Содержимое читается по имени записи из списка.
    if let Some(dex) = dexes.first() {
        let bytes = apk::read_file(&apk_path, &dex.name).unwrap();
        assert_eq!(bytes.len() as u64, dex.size);
        assert_eq!(&bytes[..4], b"dex\n", "not a dex: {}", dex.name);
    }
}

/// Полный круг: разбор dex в smali, правка строки и сборка apk обратно.
#[test]
fn disassembles_edits_and_rebuilds_apk() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    let dexes =
        apk::dex_files(&apk_path, &apk::work_dir(&apk_path, &project_of(&apk_path))).unwrap();
    let Some(dex) = dexes.first() else {
        eprintln!("skip: the fixture apk has no dex files");
        return;
    };

    // 1. Разбор.
    let decoded = apk::disassemble(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        &[dex.name.clone()],
        |_, _| {},
    )
    .unwrap();
    assert!(decoded.missing.is_empty(), "missing: {:?}", decoded.missing);
    assert_eq!(decoded.smali_dirs.len(), 1);

    let smali_dir = PathBuf::from(&decoded.smali_dirs[0].path);
    assert!(smali_dir.is_dir(), "{}", smali_dir.display());

    // Папка с разбором прячется от списка разделов проекта: сам проект
    // не трогаем, работаем с копией.
    assert!(
        Path::new(&decoded.work_dir).starts_with(apk_path.parent().unwrap()),
        "the work dir should sit next to the apk: {}",
        decoded.work_dir
    );
    assert!(
        decoded.work_dir.contains("/.apk/"),
        "the work dir must live in the project root: {}",
        decoded.work_dir
    );

    // Повторный разбор того же dex не должен затирать правки: папка
    // smali уже есть, значит decode пропускается.
    let marker = "MAGICKITCHEN_KEEP_ME";
    let file = match find_const_string(&smali_dir) {
        Some(file) => file,
        None => {
            eprintln!("skip: no const-string in the fixture apk");
            return;
        }
    };

    let original = fs::read_to_string(&file).unwrap();
    let edited = replace_first_literal(&original, marker).expect("no string literal found");
    assert_ne!(edited, original);
    fs::write(&file, edited).unwrap();

    let again = apk::disassemble(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        &[dex.name.clone()],
        |_, _| {},
    )
    .unwrap();
    assert_eq!(again.work_dir, decoded.work_dir);
    assert!(
        fs::read_to_string(&file).unwrap().contains(marker),
        "re-decoding wiped the edited smali"
    );

    // 2. Сборка: исходный apk заменяется целиком, а полоса прогресса
    // получает этапы из вывода APKEditor и не откатывается назад.
    let stages = std::cell::RefCell::new(Vec::<(String, u8)>::new());
    let built = apk::build(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        |stage, percent| stages.borrow_mut().push((stage.to_string(), percent)),
    )
    .unwrap();
    let stages = stages.into_inner();
    assert!(
        stages.len() > 3,
        "expected real build stages, got: {:?}",
        stages
    );
    assert!(
        stages.windows(2).all(|pair| pair[0].1 <= pair[1].1),
        "progress must not go backwards: {:?}",
        stages
    );
    assert_eq!(
        stages
            .last()
            .map(|(stage, percent)| (stage.as_str(), *percent)),
        Some(("Done", 100))
    );
    assert_eq!(built.path, apk_path.to_string_lossy());
    assert!(built.size > 0);
    assert!(apk_path.is_file(), "the apk should still be there");

    // 3. Правка должна оказаться в dex нового apk.
    let rebuilt = apk::read_file(&apk_path, &dex.name).unwrap();
    assert!(
        rebuilt
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()),
        "the edited string did not reach the rebuilt dex"
    );
}

/// Редактор dex: список классов, чтение, запись, поиск по коду и сброс
/// отметок изменённых классов после сборки.
#[test]
fn edits_class_through_dex_editor_api() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };
    let project = project_of(&apk_path);
    let work = apk::work_dir(&apk_path, &project);
    let dexes = apk::dex_files(&apk_path, &work).unwrap();
    let Some(dex) = dexes.first() else {
        eprintln!("skip: the fixture apk has no dex files");
        return;
    };

    let decoded = apk::disassemble(&apk_path, &work, &[dex.name.clone()], |_, _| {}).unwrap();
    assert!(!decoded.smali_dirs.is_empty());

    let mut classes = apk::dex_classes(&work, &dex.name).unwrap();
    assert!(
        !classes.classes.is_empty(),
        "the decoded dex has no classes"
    );
    assert!(
        classes.modified.is_empty(),
        "a fresh decode must not mark classes as edited: {:?}",
        classes.modified
    );

    let target = classes.classes[0].clone();
    let read = apk::read_class(&work, &dex.name, &target.path).unwrap();
    assert_eq!(read.descriptor, target.descriptor);
    assert_eq!(read.dex, dex.name);
    let marker = "MAGICKITCHEN_DEX_CLASS_TEST";
    assert!(!read.content.contains(marker));

    // Комментарий после первой строки не ломает smali и однозначно
    // находится и чтением, и поиском.
    let edited = match read.content.find('\n') {
        Some(at) => format!(
            "{}\n# {}{}",
            &read.content[..at],
            marker,
            &read.content[at..]
        ),
        None => format!("{}\n# {}", read.content, marker),
    };
    apk::write_class(&work, &dex.name, &target.path, &edited).unwrap();

    let reread = apk::read_class(&work, &dex.name, &target.path).unwrap();
    assert!(reread.content.contains(marker));
    assert_eq!(reread.size, edited.len() as u64);

    classes = apk::dex_classes(&work, &dex.name).unwrap();
    assert!(
        classes.modified.contains(&target.path),
        "edited class is not marked modified: {:?}",
        classes.modified
    );

    let query = marker.to_lowercase();
    let found = apk::search(&work, &dex.name, &query).unwrap();
    assert!(
        found.hits.iter().any(|hit| {
            hit.class_path == target.path
                && hit.descriptor == target.descriptor
                && hit.text.contains(marker)
        }),
        "search did not find the edited class: {:?}",
        found.hits
    );
    assert!(!found.truncated);

    // Из smali-папки нельзя выйти по `..` и нельзя открыть чужой dex.
    let err = apk::read_class(&work, &dex.name, "../outside.smali").unwrap_err();
    assert!(err.to_string().contains("Invalid class path"), "{}", err);
    let err = apk::write_class(&work, &dex.name, "../outside.smali", "x").unwrap_err();
    assert!(err.to_string().contains("Invalid class path"), "{}", err);
    assert!(apk::dex_classes(&work, "missing.dex").is_err());
    assert!(apk::search(&work, "missing.dex", "x").is_err());

    // Сборка переносит smali в apk и заново запоминает чистый слепок.
    apk::build(&apk_path, &work, |_, _| {}).unwrap();
    let after = apk::dex_classes(&work, &dex.name).unwrap();
    assert!(
        after.modified.is_empty(),
        "classes should be clean after build: {:?}",
        after.modified
    );
}

/// Поиск по именам классов и методов находит объявления `.class` и
/// `.method`, а не произвольные строки кода.
#[test]
fn searches_class_and_method_names() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };
    let project = project_of(&apk_path);
    let work = apk::work_dir(&apk_path, &project);
    let dexes = apk::dex_files(&apk_path, &work).unwrap();
    let Some(dex) = dexes.first() else {
        eprintln!("skip: the fixture apk has no dex files");
        return;
    };

    let decoded = apk::disassemble(&apk_path, &work, &[dex.name.clone()], |_, _| {}).unwrap();
    let Some(root) = decoded
        .smali_dirs
        .first()
        .map(|dir| PathBuf::from(&dir.path))
    else {
        eprintln!("skip: the fixture apk produced no smali folders");
        return;
    };

    // Отдельный класс с уникальными именами: результат не зависит от
    // классов фикстуры и не упирается в лимит совпадений.
    let probe_path = "com/magickitchen/Probe.smali";
    let probe = root.join(probe_path);
    fs::create_dir_all(probe.parent().unwrap()).unwrap();
    fs::write(
        &probe,
        "# unusualMethodName appears in a comment\n.class public Lcom/magickitchen/Probe;\n.super Ljava/lang/Object;\n\n.method public static unusualMethodName(Ljava/lang/String;)V\n    .locals 0\n    return-void\n.end method\n",
    )
    .unwrap();

    let classes = apk::search_names(&work, &dex.name, "probe").unwrap();
    assert!(classes.files_scanned >= 1);
    let class_hit = classes
        .hits
        .iter()
        .find(|hit| hit.kind == "class" && hit.name == "Probe")
        .unwrap_or_else(|| panic!("class name not found: {:?}", classes.hits));
    assert_eq!(class_hit.class_path, probe_path);
    assert_eq!(class_hit.descriptor, "Lcom/magickitchen/Probe;");
    assert_eq!(class_hit.line, 2);
    assert!(class_hit.text.contains(".class public"));

    // Регистр не важен; совпадение в комментарии не должно считаться
    // объявлением метода.
    let methods = apk::search_names(&work, &dex.name, "UNUSUALmethod").unwrap();
    let method_hits: Vec<_> = methods
        .hits
        .iter()
        .filter(|hit| hit.kind == "method" && hit.name == "unusualMethodName")
        .collect();
    assert_eq!(method_hits.len(), 1, "hits: {:?}", methods.hits);
    let method_hit = method_hits[0];
    assert_eq!(method_hit.class_path, probe_path);
    assert_eq!(method_hit.descriptor, "Lcom/magickitchen/Probe;");
    assert_eq!(method_hit.line, 5);
    assert!(method_hit
        .text
        .contains(".method public static unusualMethodName"));
    assert!(
        methods.hits.iter().all(|hit| hit.kind == "method"),
        "name search must not return code lines: {:?}",
        methods.hits
    );

    // Путь и пакет класса тоже ищутся.
    let by_path = apk::search_names(&work, &dex.name, "magickitchen/probe").unwrap();
    assert!(by_path
        .hits
        .iter()
        .any(|hit| hit.kind == "class" && hit.class_path == probe_path));

    // Обычный поиск по коду остаётся построчным и помечает себя `code`.
    let code = apk::search(&work, &dex.name, "unusualMethodName").unwrap();
    assert!(
        code.hits
            .iter()
            .any(|hit| hit.kind == "code" && hit.text.contains("unusualMethodName")),
        "code search lost its hits: {:?}",
        code.hits
    );
    assert!(code
        .hits
        .iter()
        .all(|hit| hit.kind == "code" && hit.name.is_empty()));

    let empty = apk::search_names(&work, &dex.name, "   ").unwrap();
    assert!(empty.hits.is_empty());
    let none = apk::search_names(&work, &dex.name, "zzz_no_such_symbol").unwrap();
    assert!(none.hits.is_empty());
}

/// Меняет содержимое первого строкового литерала в smali. Именно
/// литерал, а не всю инструкцию: у каждого метода своё число регистров,
/// и лишний `const-string vN` в методе без регистров не собирается.
fn replace_first_literal(smali: &str, marker: &str) -> Option<String> {
    let mut out = String::with_capacity(smali.len() + marker.len());
    let mut replaced = false;

    for line in smali.split_inclusive('\n') {
        if !replaced && line.trim_start().starts_with("const-string v") {
            let open = line.find('"')?;
            let close = line.rfind('"')?;

            if close > open {
                out.push_str(&line[..=open]);
                out.push_str(marker);
                out.push_str(&line[close..]);
                replaced = true;
                continue;
            }
        }

        out.push_str(line);
    }

    replaced.then_some(out)
}

/// Таблица ресурсов: разбирается в json, правка значения доезжает до
/// нового resources.arsc.
#[test]
fn edits_resource_table_and_rebuilds() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    // Таблица разбирается сама, если apk ещё не открывали.
    let table = apk::resources_table(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        |_, _| {},
    )
    .unwrap();
    assert!(table.is_file(), "{}", table.display());
    assert!(
        table.ends_with("resources/resources.arsc.json"),
        "{}",
        table.display()
    );

    let json = fs::read_to_string(&table).unwrap();
    assert!(json.contains("\"packages\""), "not a resource table json");

    // Правим первый строковый литерал в таблице.
    let marker = "MAGICKITCHEN_KEEP_ME";
    let Some(at) = json.find("\"value_type\": \"STRING\"") else {
        eprintln!("skip: no string value in the table");
        return;
    };
    // Значение идёт после `value_type`, заменяем ближайшую строку.
    let after = &json[at..];
    let Some(value_at) = after.find("\"data\": \"") else {
        eprintln!("skip: no data field in the table");
        return;
    };
    let value_start = at + value_at + "\"data\": \"".len();
    let value_end = value_start + json[value_start..].find('"').unwrap();

    let mut json = json;
    json.replace_range(value_start..value_end, marker);
    fs::write(&table, &json).unwrap();

    // Сборка и проверка: строка должна оказаться в resources.arsc.
    apk::build(
        &apk_path,
        &apk::work_dir(&apk_path, &project_of(&apk_path)),
        |_, _| {},
    )
    .unwrap();
    let arsc = apk::read_file(&apk_path, "resources.arsc").unwrap();

    assert!(
        arsc.windows(marker.len()).any(|w| w == marker.as_bytes()),
        "the edited resource did not reach the rebuilt table"
    );
}

/// XML внутри apk: манифест разбирается в XML-режиме, правка собирается
/// обратно вместе с изменёнными smali и таблицей ресурсов, а нетронутые
/// dex остаются байт в байт.
#[test]
fn edits_xml_and_rebuilds_with_resource_table() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    let project = project_of(&apk_path);
    let work = apk::work_dir(&apk_path, &project);

    // Первый dex разбирается в smali, изменяется строковый литерал:
    // сборка XML не должна откатить dex к исходному apk.
    let dexes = apk::dex_files(&apk_path, &work).unwrap();
    let mut smali_marker = None;
    if let Some(dex) = dexes.first() {
        let decoded = apk::disassemble(&apk_path, &work, &[dex.name.clone()], |_, _| {}).unwrap();
        if let Some(root) = decoded
            .smali_dirs
            .first()
            .map(|dir| PathBuf::from(&dir.path))
        {
            if let Some(file) = find_const_string(&root) {
                let marker = "MAGICKITCHEN_XML_AND_SMALI_TEST";
                let original = fs::read_to_string(&file).unwrap();
                let edited = replace_first_literal(&original, marker).unwrap();
                fs::write(&file, edited).unwrap();
                smali_marker = Some((dex.name.clone(), marker));
            }
        }
    }

    // Таблица правится в JSON-рабочей папке.
    let table = apk::resources_table(&apk_path, &work, |_, _| {}).unwrap();
    let json = fs::read_to_string(&table).unwrap();
    let table_marker = "MAGICKITCHEN_XML_AND_TABLE_TEST";
    let Some(at) = json.find("\"value_type\": \"STRING\"") else {
        eprintln!("skip: no string value in the table");
        return;
    };
    let after = &json[at..];
    let Some(value_at) = after.find("\"data\": \"") else {
        eprintln!("skip: no data field in the table");
        return;
    };
    let value_start = at + value_at + "\"data\": \"".len();
    let value_end = value_start + json[value_start..].find('"').unwrap();
    let mut edited_table = json;
    edited_table.replace_range(value_start..value_end, table_marker);
    fs::write(&table, &edited_table).unwrap();

    // Манифест разбирается отдельно в XML-папку; комментарий переживает
    // кодирование в бинарный XML и проверяется после сборки.
    let xml = apk::open_xml(&apk_path, &work, "AndroidManifest.xml", |_, _| {}).unwrap();
    assert!(!xml.modified, "fresh XML should be clean");
    assert!(xml.path.ends_with("AndroidManifest.xml"), "{}", xml.path);
    let manifest = fs::read_to_string(&xml.path).unwrap();
    assert!(
        manifest.contains("<manifest"),
        "not a manifest: {}",
        xml.path
    );
    let xml_marker = "MAGICKITCHEN_XML_MARKER_TEST";
    let edited_manifest = match manifest.find("?>") {
        Some(end) => format!(
            "{}\n<!-- {} -->{}",
            &manifest[..end + 2],
            xml_marker,
            &manifest[end + 2..]
        ),
        None => format!("<!-- {} -->\n{}", xml_marker, manifest),
    };
    fs::write(&xml.path, &edited_manifest).unwrap();
    let reopened = apk::open_xml(&apk_path, &work, "AndroidManifest.xml", |_, _| {}).unwrap();
    assert!(reopened.modified, "edited XML should be marked modified");

    let other_dex_before = dexes.iter().skip(1).next().map(|dex| {
        (
            dex.name.clone(),
            apk::read_file(&apk_path, &dex.name).unwrap(),
        )
    });

    apk::build(&apk_path, &work, |_, _| {}).unwrap();

    let arsc = apk::read_file(&apk_path, "resources.arsc").unwrap();
    assert!(
        arsc.windows(table_marker.len())
            .any(|w| w == table_marker.as_bytes()),
        "the table edit did not reach the rebuilt apk"
    );
    if let Some((dex_name, marker)) = smali_marker {
        let rebuilt = apk::read_file(&apk_path, &dex_name).unwrap();
        assert!(
            rebuilt
                .windows(marker.len())
                .any(|w| w == marker.as_bytes()),
            "the smali edit did not reach the rebuilt apk"
        );
    }
    if let Some((name, before)) = other_dex_before {
        let after = apk::read_file(&apk_path, &name).unwrap();
        assert_eq!(before, after, "XML build must preserve untouched dex");
    }

    // Сборка не сбрасывает слепок XML: правка продолжит переноситься
    // в следующие сборки, пока её явно не вернут кнопкой Reset XML.
    let xml_work = apk::xml_work_dir(&apk_path, &project);
    assert!(
        apk::xml_modified_files(&xml_work)
            .iter()
            .any(|key| key == "AndroidManifest.xml"),
        "XML edit must stay marked for the next build"
    );

    // Возврат записи из собранного apk подтверждает, что правка XML
    // действительно попала в бинарный манифест.
    let restored = apk::reset_xml(&apk_path, &work, "AndroidManifest.xml", |_, _| {}).unwrap();
    assert!(!restored.modified);
    let restored_text = fs::read_to_string(&restored.path).unwrap();
    assert!(
        restored_text.contains(xml_marker),
        "the XML edit did not reach the rebuilt apk"
    );

    // Сброшенная запись больше не считается изменённой при сборке.
    assert!(apk::xml_modified_files(&xml_work).is_empty());
}

/// Повреждённая рабочая таблица восстанавливается из самого apk, не
/// затрагивая остальные результаты разбора в work-dir.
#[test]
fn resets_invalid_resource_table() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    let project = project_of(&apk_path);
    let work = apk::work_dir(&apk_path, &project);
    let table = apk::resources_table(&apk_path, &work, |_, _| {}).unwrap();
    std::fs::write(&table, "{\"packages\":[]}").unwrap();

    let restored = apk::reset_resources_table(&apk_path, &work, |_, _| {}).unwrap();
    let json = std::fs::read_to_string(restored).unwrap();
    assert!(json.contains("\"packages\""));
    assert_ne!(json, "{\"packages\":[]}");
}

/// Самостоятельный `.arsc`: распаковка в JSON, правка значения, сборка
/// обратно в файл и восстановление испорченной таблицы.
#[test]
fn unpacks_edits_and_packs_standalone_arsc() {
    if !has_editor() {
        return;
    }
    let Some((_dir, apk_path)) = fixture_apk() else {
        return;
    };

    let project = project_of(&apk_path);
    let source = apk::read_file(&apk_path, "resources.arsc").unwrap();
    let standalone = project.join("resources.arsc");
    fs::write(&standalone, &source).unwrap();

    let work = arsc::work_dir(&standalone, &project);
    let unpacked = arsc::unpack_to_work(&standalone, &work, |_, _| {}).unwrap();
    let table = PathBuf::from(&unpacked.table);
    assert!(table.is_file(), "{}", table.display());
    assert!(
        Path::new(&unpacked.work_dir).starts_with(project.join(".arsc")),
        "standalone work dir must stay in the project: {}",
        unpacked.work_dir
    );

    // Повторное открытие переиспользует разобранную таблицу, а не
    // затирает уже сделанные в ней правки.
    let again = arsc::unpack_to_work(&standalone, &work, |_, _| {}).unwrap();
    assert_eq!(again.table, unpacked.table);

    let json = fs::read_to_string(&table).unwrap();
    let marker = "MAGICKITCHEN_STANDALONE_ARSC_TEST";
    let Some(at) = json.find("\"value_type\": \"STRING\"") else {
        eprintln!("skip: no string value in the table");
        return;
    };
    let after = &json[at..];
    let Some(value_at) = after.find("\"data\": \"") else {
        eprintln!("skip: no data field in the table");
        return;
    };
    let value_start = at + value_at + "\"data\": \"".len();
    let value_end = value_start + json[value_start..].find('"').unwrap();

    let mut edited = json;
    edited.replace_range(value_start..value_end, marker);
    fs::write(&table, &edited).unwrap();

    let packed = arsc::pack_standalone(&standalone, &work, |_, _| {}).unwrap();
    assert_eq!(packed.path, standalone.to_string_lossy());
    assert_eq!(packed.size, fs::metadata(&standalone).unwrap().len());
    let bytes = fs::read(&standalone).unwrap();
    assert!(
        bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
        "the edited string did not reach the packed standalone table"
    );

    // Испорченный JSON восстанавливается из самостоятельного `.arsc`,
    // а прочие файлы рабочей папки остаются на месте.
    let keep = work.join("keep.txt");
    fs::write(&keep, "keep me").unwrap();
    fs::write(&table, "{\"packages\":[]}").unwrap();
    let restored = arsc::reset_table(&standalone, &work, |_, _| {}).unwrap();
    let fresh = fs::read_to_string(restored).unwrap();
    assert!(fresh.contains("\"packages\""));
    assert_ne!(fresh, "{\"packages\":[]}");
    assert_eq!(fs::read_to_string(&keep).unwrap(), "keep me");
    assert!(
        fs::read(&standalone)
            .unwrap()
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()),
        "reset_table must not modify the source .arsc"
    );
}

/// Первый smali-файл со строковым литералом: их в apk десятки, а править
/// нужно тот, где литерал точно есть.
fn find_const_string(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();

            if path.is_dir() {
                stack.push(path);
                continue;
            }

            if path.extension().and_then(|e| e.to_str()) != Some("smali") {
                continue;
            }

            if fs::read_to_string(&path)
                .map(|text| {
                    text.lines().any(|line| {
                        let line = line.trim_start();
                        line.starts_with("const-string v") && line.matches('"').count() >= 2
                    })
                })
                .unwrap_or(false)
            {
                return Some(path);
            }
        }
    }

    None
}
