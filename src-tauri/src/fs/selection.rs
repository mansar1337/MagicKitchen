//! Что именно доставать из образа: всё дерево или только перечисленные пути.
//!
//! Обычная распаковка работает с [`Selection::All`]. Выборочная нужна, когда
//! образ весит гигабайты, а пользователю нужны два-три файла из него:
//! тогда обход не заходит в каталоги, в которых ничего не выбрано.
//!
//! Пути сравниваются без ведущего и завершающего `/`, поэтому `system/bin`,
//! `/system/bin` и `system/bin/` — это один и тот же путь.

use std::collections::BTreeSet;

/// Разделитель, который мы используем внутри себя.
const SEP: char = '/';

#[derive(Debug, Clone, Default)]
pub enum Selection {
    /// Всё дерево образа.
    #[default]
    All,
    /// Только эти пути. Каталог тянет за собой всё своё содержимое.
    Only(BTreeSet<String>),
}

/// Сколько файлов выбрано — для отчёта и сообщений об ошибке.
pub fn normalize(path: &str) -> String {
    let trimmed = path.trim_matches(SEP);
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_sep = false;

    for ch in trimmed.chars() {
        if ch == SEP {
            if !prev_sep && !out.is_empty() {
                out.push(SEP);
            }
            prev_sep = true;
        } else {
            out.push(ch);
            prev_sep = false;
        }
    }

    out.trim_end_matches(SEP).to_string()
}

impl Selection {
    /// Разбирает список путей из интерфейса, отбрасывая пустые.
    pub fn from_paths<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let set: BTreeSet<String> = paths
            .into_iter()
            // `normalize` не трогает пробелы: имя файла из пробелов
            // бывает. А вот строку из одних пробелов считаем мусором.
            .filter(|p| !p.as_ref().trim().is_empty())
            .map(|p| normalize(p.as_ref()))
            .filter(|p| !p.is_empty())
            .collect();

        if set.is_empty() {
            Selection::All
        } else {
            Selection::Only(set)
        }
    }

    pub fn is_all(&self) -> bool {
        matches!(self, Selection::All)
    }

    pub fn len(&self) -> usize {
        match self {
            Selection::All => 0,
            Selection::Only(paths) => paths.len(),
        }
    }

    /// Нужно ли копировать этот путь.
    pub fn wants(&self, path: &str) -> bool {
        let path = normalize(path);
        match self {
            Selection::All => true,
            Selection::Only(paths) => paths.iter().any(|p| matches_path(p, &path)),
        }
    }

    /// Нужно ли заходить внутрь этого каталога. Для выбранного каталога —
    /// да: выбрано всё его содержимое. Для невыбранного — только если
    /// внутри есть хоть один выбранный путь.
    pub fn may_contain(&self, path: &str) -> bool {
        let path = normalize(path);
        match self {
            Selection::All => true,
            Selection::Only(paths) => {
                if path.is_empty() {
                    return true;
                }
                let prefix = format!("{}{}", path, SEP);
                paths
                    .iter()
                    .any(|p| p.starts_with(&prefix) || matches_path(p, &path))
            }
        }
    }
}

/// Совпадение с учётом родителей: `system` подходит под `system/bin/sh`,
/// потому что выбранный каталог тянет за собой содержимое.
fn matches_path(wanted: &str, path: &str) -> bool {
    if wanted == path {
        return true;
    }
    path.starts_with(wanted) && path.as_bytes().get(wanted.len()) == Some(&(SEP as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_slashes() {
        assert_eq!(normalize("/system/bin/"), "system/bin");
        assert_eq!(normalize("system//bin///"), "system/bin");
        assert_eq!(normalize("//"), "");
    }

    #[test]
    fn empty_list_means_everything() {
        // Пустой выбор — это «выгрузить всё», иначе команда с пустым
        // списком молча ничего не сделала бы.
        assert!(Selection::from_paths(Vec::<String>::new()).is_all());
        assert!(Selection::from_paths(["", "  "]).is_all());
    }

    #[test]
    fn selected_directory_pulls_in_its_contents() {
        let selection = Selection::from_paths(["system/bin"]);

        assert!(selection.wants("system/bin"));
        assert!(selection.wants("system/bin/sh"));
        assert!(selection.wants("/system/bin/sh"));
        assert!(!selection.wants("system/lib"));
        // Соседний каталог с тем же префиксом — не подходит.
        assert!(!selection.wants("system/bin2/sh"));
    }

    #[test]
    fn only_ancestors_of_selection_are_traversed() {
        let selection = Selection::from_paths(["system/bin/sh"]);

        assert!(selection.may_contain(""));
        assert!(selection.may_contain("system"));
        assert!(selection.may_contain("system/bin"));
        assert!(!selection.may_contain("system/lib"));
        assert!(!selection.may_contain("vendor"));
        // Сам выбранный файл каталогом не является, но обходить его
        // родителя нужно — `may_contain` это и отражает.
        assert!(selection.wants("system/bin/sh"));
        assert!(!selection.wants("system/bin"));
    }

    #[test]
    fn all_selects_everything() {
        let selection = Selection::All;
        assert!(selection.wants(""));
        assert!(selection.wants("a/b/c"));
        assert!(selection.may_contain(""));
        assert!(selection.may_contain("a"));
    }
}
