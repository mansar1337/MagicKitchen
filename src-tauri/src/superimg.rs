//! Android Super (`super.img`) и логические разделы (liblp).
//!
//! Метаданные читаются через `lpdump`, извлечение разделов — через
//! `lpunpack`, сборка — через `lpmake`. Sparse-контейнеры эти утилиты
//! не понимают, поэтому для них Super разворачивается во временный raw:
//! полностью для `lpunpack` и только префикс с метаданными для `lpdump`.

use crate::error::{MagicError, Result};
use crate::formats::sparse;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Магия геометрии liblp (`LP_METADATA_GEOMETRY_MAGIC`, «gDla»).
const SUPER_MAGIC: u32 = 0x616c_4467;
const GEOMETRY_OFFSET: u64 = 4096;
const GEOMETRY_STRUCT_SIZE: usize = 52;
const SECTOR_SIZE: u64 = 512;
const BLOCK_SIZE: u64 = 4096;
const LP_RESERVED_BYTES: u64 = 4096;
/// Максимальный размер одной копии метаданных при сборке.
const LP_METADATA_SIZE: u64 = 65536;

pub const SUPER_CONFIG_FILE: &str = "super.json";

pub const LAYOUT_A_ONLY: &str = "a-only";
pub const LAYOUT_AB: &str = "ab";
pub const LAYOUT_VIRTUAL_AB: &str = "virtual-ab";

/// Логический раздел внутри Super.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SuperPartition {
    pub name: String,
    pub size: u64,
    pub group_name: String,
    /// `readonly` или `none` — как в `lpdump`.
    pub attributes: String,
}

impl Default for SuperPartition {
    fn default() -> Self {
        Self {
            name: String::new(),
            size: 0,
            group_name: "default".to_string(),
            attributes: "none".to_string(),
        }
    }
}

/// Метаданные Super, которые сохраняются в `<проект>/config/super.json`
/// и используются как значения по умолчанию в Super Pack.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SuperMetadata {
    /// Размер устройства Super в байтах.
    pub size: u64,
    /// Исходный/целевой образ в формате Android Sparse.
    pub sparse: bool,
    /// `a-only`, `ab` или `virtual-ab`.
    pub layout: String,
    /// Базовое имя группы без суффиксов `_a`/`_b`.
    pub group_name: String,
    /// Тип атрибутов разделов: `readonly` или `none`.
    pub partition_type: String,
    pub metadata_slots: u32,
    pub partitions: Vec<SuperPartition>,
}

/// Параметры сборки Super.
#[derive(Debug, Clone)]
pub struct SuperPackOptions {
    pub output_name: String,
    pub size: u64,
    pub layout: String,
    pub partition_type: String,
    pub group_name: String,
    /// Имена `.img`-файлов в корне проекта.
    pub partitions: Vec<String>,
    pub sparse: bool,
}

/// Подробный дамп Super-образа для инструмента Super info dumper.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SuperInfoDump {
    pub metadata: SuperMetadata,
    pub file_size: u64,
    pub metadata_version: String,
    pub metadata_max_size: u64,
    pub logical_block_size: u64,
    pub virtual_ab: bool,
    /// Полный текстовый вывод `lpdump -s 0`.
    pub lpdump: String,
    /// Вывод `lpdump -j -s 0`, если утилита его поддерживает.
    pub lpdump_json: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Geometry {
    metadata_max_size: u32,
    metadata_slot_count: u32,
    logical_block_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    AOnly,
    Ab,
    VirtualAb,
}

impl Layout {
    fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            LAYOUT_A_ONLY | "aonly" | "a_only" => Ok(Layout::AOnly),
            LAYOUT_AB | "a/b" => Ok(Layout::Ab),
            LAYOUT_VIRTUAL_AB | "virtual_ab" | "vab" => Ok(Layout::VirtualAb),
            other => Err(MagicError::ParseError(format!(
                "Unknown Super layout: {}",
                other
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Layout::AOnly => LAYOUT_A_ONLY,
            Layout::Ab => LAYOUT_AB,
            Layout::VirtualAb => LAYOUT_VIRTUAL_AB,
        }
    }

    fn slots(self) -> u32 {
        match self {
            Layout::AOnly => 2,
            Layout::Ab | Layout::VirtualAb => 3,
        }
    }
}

fn normalize_partition_type(value: &str) -> Result<String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "readonly" => Ok("readonly".to_string()),
        "none" | "" => Ok("none".to_string()),
        other => Err(MagicError::ParseError(format!(
            "Partition attributes must be 'readonly' or 'none', got '{}'",
            other
        ))),
    }
}

// ─── Геометрия и определение формата ────────────────────────────────────────

fn geometry_bytes(path: &Path) -> Result<[u8; GEOMETRY_STRUCT_SIZE]> {
    let mut buf = [0u8; GEOMETRY_STRUCT_SIZE];
    if sparse::is_sparse(path)? {
        if !sparse::read_logical_range(path, GEOMETRY_OFFSET, &mut buf)? {
            return Err(MagicError::CorruptedData(
                "Super image is too small for geometry".into(),
            ));
        }
    } else {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(GEOMETRY_OFFSET))
            .map_err(|_| MagicError::CorruptedData("Super image is too small".into()))?;
        file.read_exact(&mut buf)
            .map_err(|_| MagicError::CorruptedData("Super image is too small".into()))?;
    }
    Ok(buf)
}

fn parse_geometry(bytes: &[u8]) -> Option<Geometry> {
    if bytes.len() < GEOMETRY_STRUCT_SIZE {
        return None;
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let struct_size = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if magic != SUPER_MAGIC || struct_size as usize != GEOMETRY_STRUCT_SIZE {
        return None;
    }
    let metadata_max_size = u32::from_le_bytes(bytes[40..44].try_into().ok()?);
    let metadata_slot_count = u32::from_le_bytes(bytes[44..48].try_into().ok()?);
    let logical_block_size = u32::from_le_bytes(bytes[48..52].try_into().ok()?);
    // Защищаемся от бессмысленных значений в повреждённом заголовке:
    // иначе префикс для lpdump мог бы вырасти до гигабайт.
    if metadata_slot_count == 0 || metadata_slot_count > 16 {
        return None;
    }
    if metadata_max_size < SECTOR_SIZE as u32
        || metadata_max_size as u64 > 64 * 1024 * 1024
        || metadata_max_size % SECTOR_SIZE as u32 != 0
    {
        return None;
    }
    if logical_block_size == 0 || logical_block_size % SECTOR_SIZE as u32 != 0 {
        return None;
    }
    Some(Geometry {
        metadata_max_size,
        metadata_slot_count,
        logical_block_size,
    })
}

fn read_geometry(path: &Path) -> Result<Geometry> {
    let bytes = geometry_bytes(path)?;
    parse_geometry(&bytes).ok_or_else(|| {
        MagicError::InvalidSignature("Not an Android Super image (invalid liblp geometry)".into())
    })
}

/// Проверяет, является ли файл Super-образом (raw или sparse).
pub fn is_super(path: &Path) -> bool {
    geometry_bytes(path)
        .ok()
        .and_then(|bytes| parse_geometry(&bytes))
        .is_some()
}

fn total_metadata_size(metadata_max_size: u64, slots: u32) -> u64 {
    // reserved + две копии геометрии + основной и резервный наборы слотов.
    LP_RESERVED_BYTES + (4096 + metadata_max_size * u64::from(slots)) * 2
}

// ─── Разбор вывода lpdump ────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct PlainPartition {
    name: String,
    group: String,
    attributes: String,
}

#[derive(Debug, Default)]
struct PlainInfo {
    metadata_slots: Option<u32>,
    metadata_max_size: Option<u64>,
    metadata_version: String,
    virtual_ab: bool,
    device_size: Option<u64>,
    partitions: Vec<PlainPartition>,
    layout_sizes: HashMap<String, u64>,
    groups: Vec<String>,
}

fn normalize_attributes(raw: &str) -> String {
    if raw.to_ascii_lowercase().contains("readonly") {
        "readonly".to_string()
    } else {
        "none".to_string()
    }
}

fn strip_number_unit(raw: &str) -> Option<u64> {
    raw.split_whitespace()
        .next()
        .and_then(|part| part.replace(',', "").parse::<u64>().ok())
}

fn parse_plain_lpdump(text: &str) -> Option<PlainInfo> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Header,
        Partitions,
        Layout,
        BlockDevices,
        Groups,
    }

    let mut info = PlainInfo::default();
    let mut section = Section::Header;
    let mut current: Option<PlainPartition> = None;
    let mut saw_header = false;

    let flush = |current: &mut Option<PlainPartition>, info: &mut PlainInfo| {
        if let Some(part) = current.take() {
            if !part.name.is_empty() {
                info.partitions.push(part);
            }
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.chars().all(|c| c == '-') {
            continue;
        }

        match line {
            "Partition table:" => {
                flush(&mut current, &mut info);
                section = Section::Partitions;
                continue;
            }
            "Super partition layout:" => {
                flush(&mut current, &mut info);
                section = Section::Layout;
                continue;
            }
            "Block device table:" => {
                flush(&mut current, &mut info);
                section = Section::BlockDevices;
                continue;
            }
            "Group table:" => {
                flush(&mut current, &mut info);
                section = Section::Groups;
                continue;
            }
            _ => {}
        }

        match section {
            Section::Header => {
                if let Some(v) = line.strip_prefix("Metadata version:") {
                    info.metadata_version = v.trim().to_string();
                    saw_header = true;
                } else if let Some(v) = line.strip_prefix("Metadata max size:") {
                    info.metadata_max_size = strip_number_unit(v.trim());
                } else if let Some(v) = line.strip_prefix("Metadata slot count:") {
                    info.metadata_slots = v.trim().parse::<u32>().ok();
                } else if let Some(v) = line.strip_prefix("Header flags:") {
                    let flags = v.trim().to_ascii_lowercase();
                    info.virtual_ab = flags.contains("virtual_ab");
                }
            }
            Section::Partitions => {
                if let Some(v) = line.strip_prefix("Name:") {
                    flush(&mut current, &mut info);
                    current = Some(PlainPartition {
                        name: v.trim().to_string(),
                        group: "default".to_string(),
                        attributes: "none".to_string(),
                    });
                } else if let Some(v) = line.strip_prefix("Group:") {
                    if let Some(part) = current.as_mut() {
                        part.group = v.trim().to_string();
                    }
                } else if let Some(v) = line.strip_prefix("Attributes:") {
                    if let Some(part) = current.as_mut() {
                        part.attributes = normalize_attributes(v);
                    }
                }
            }
            Section::Layout => {
                // `super: 2048 .. 2064: system (16 sectors)`
                let mut parts = line.splitn(3, ": ");
                let _device = parts.next();
                let _range = parts.next();
                if let Some(rest) = parts.next() {
                    let name = rest.split(" (").next().unwrap_or("").trim();
                    let sectors = rest
                        .rsplit_once('(')
                        .and_then(|(_, tail)| tail.strip_suffix(" sectors)"))
                        .and_then(|s| s.trim().parse::<u64>().ok());
                    if let (false, Some(sectors)) = (name.is_empty(), sectors) {
                        *info.layout_sizes.entry(name.to_string()).or_default() +=
                            sectors * SECTOR_SIZE;
                    }
                }
            }
            Section::BlockDevices => {
                if info.device_size.is_none() {
                    if let Some(v) = line.strip_prefix("Size:") {
                        info.device_size = strip_number_unit(v.trim());
                    }
                }
            }
            Section::Groups => {
                if let Some(v) = line.strip_prefix("Name:") {
                    let name = v.trim();
                    if !name.is_empty() {
                        info.groups.push(name.to_string());
                    }
                }
            }
        }
    }
    flush(&mut current, &mut info);

    if saw_header || info.metadata_slots.is_some() {
        Some(info)
    } else {
        None
    }
}

#[derive(Debug, Default)]
struct JsonPartition {
    name: String,
    group: String,
    size: u64,
}

#[derive(Debug, Default)]
struct JsonInfo {
    partitions: Vec<JsonPartition>,
    groups: Vec<String>,
    device_size: Option<u64>,
}

fn json_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<u64>().ok()
}

fn parse_json_lpdump(text: &str) -> Option<JsonInfo> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let partitions_json = root.get("partitions")?.as_array()?;
    let mut info = JsonInfo::default();

    for part in partitions_json {
        let name = part.get("name")?.as_str()?.to_string();
        let group = part
            .get("group_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        let size = json_u64(part.get("size")).unwrap_or(0);
        info.partitions.push(JsonPartition { name, group, size });
    }

    if let Some(groups) = root.get("groups").and_then(|v| v.as_array()) {
        for group in groups {
            if let Some(name) = group.get("name").and_then(|v| v.as_str()) {
                info.groups.push(name.to_string());
            }
        }
    }

    let super_device_size = root
        .get("super_device")
        .and_then(|v| json_u64(v.get("total_size")));
    let block_device_size = root
        .get("block_devices")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|dev| json_u64(dev.get("size")));
    info.device_size = super_device_size.or(block_device_size);
    Some(info)
}

// ─── Чтение метаданных ───────────────────────────────────────────────────────

fn require_tool(name: &str) -> Result<()> {
    if crate::fs::pack::has_tool(name) {
        Ok(())
    } else {
        Err(MagicError::UnsupportedFormat(format!(
            "{} not found in PATH (install android-tools / liblp)",
            name
        )))
    }
}

fn summarize_tool_error(stdout: &str, stderr: &str) -> String {
    let source = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let lines: Vec<&str> = source
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return "unknown error".into();
    }
    let start = lines.len().saturating_sub(6);
    let mut text = lines[start..].join(" | ");
    if text.len() > 600 {
        let cut = text.len() - 600;
        text = text[cut..].to_string();
    }
    text
}

fn run_capture(mut cmd: Command, tool: &str) -> Result<(String, String)> {
    let out = crate::cancel::run_captured(&mut cmd, |e| {
        MagicError::WriteError(format!("Cannot run {}: {}", tool, e))
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(MagicError::WriteError(format!(
            "{} failed ({}): {}",
            tool,
            out.status,
            summarize_tool_error(&stdout, &stderr)
        )));
    }
    Ok((stdout, stderr))
}

fn run_lpdump(path: &Path, json: bool) -> Result<String> {
    require_tool("lpdump")?;
    let mut cmd = Command::new("lpdump");
    if json {
        cmd.arg("-j");
    }
    cmd.arg("-s").arg("0").arg(path);
    let (stdout, _stderr) = run_capture(cmd, "lpdump")?;
    Ok(stdout)
}

fn detect_layout(
    virtual_ab: bool,
    metadata_slots: Option<u32>,
    partitions: &[SuperPartition],
    groups: &[String],
) -> String {
    if virtual_ab {
        return LAYOUT_VIRTUAL_AB.to_string();
    }
    let suffixed_partition = partitions
        .iter()
        .any(|p| p.name.ends_with("_a") || p.name.ends_with("_b"));
    let suffixed_group = groups
        .iter()
        .filter(|g| g.as_str() != "default")
        .any(|g| g.ends_with("_a") || g.ends_with("_b"));
    if suffixed_partition || suffixed_group || metadata_slots.unwrap_or(0) >= 3 {
        LAYOUT_AB.to_string()
    } else {
        LAYOUT_A_ONLY.to_string()
    }
}

fn derive_group_base(layout: &str, partitions: &[SuperPartition], groups: &[String]) -> String {
    let strip_slot = |name: &str| -> String {
        if layout == LAYOUT_A_ONLY {
            return name.to_string();
        }
        name.strip_suffix("_a")
            .or_else(|| name.strip_suffix("_b"))
            .unwrap_or(name)
            .to_string()
    };

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for part in partitions {
        let base = strip_slot(&part.group_name);
        if !base.is_empty() && base != "default" {
            *counts.entry(base).or_default() += 1;
        }
    }
    if counts.is_empty() {
        for group in groups {
            let base = strip_slot(group);
            if !base.is_empty() && base != "default" {
                *counts.entry(base).or_default() += 1;
            }
        }
    }
    let mut best: Option<(String, usize)> = None;
    for (name, count) in counts {
        if best.as_ref().map(|(_, c)| count > *c).unwrap_or(true) {
            best = Some((name, count));
        }
    }
    best.map(|(name, _)| name)
        .unwrap_or_else(|| "default".to_string())
}

struct ParsedSuper {
    metadata: SuperMetadata,
    metadata_version: String,
    metadata_max_size: u64,
    logical_block_size: u64,
    virtual_ab: bool,
    lpdump: String,
    lpdump_json: Option<String>,
}

/// Читает метаданные Super-образа и сохраняет исходный вывод `lpdump`.
/// Для sparse-образа префикс метаданных разворачивается один раз.
fn parse_super(path: &Path) -> Result<ParsedSuper> {
    if !path.is_file() {
        return Err(MagicError::Io(format!(
            "Super image not found: {}",
            path.display()
        )));
    }
    let geom = read_geometry(path)?;
    let sparse_input = sparse::is_sparse(path)?;

    // Sparse Super lpdump не читает — разворачиваем только префикс
    // с геометрией и всеми копиями метаданных.
    let mut scratch: Option<(tempfile::TempDir, PathBuf)> = None;
    if sparse_input {
        let dir = tempfile::Builder::new()
            .prefix("magickitchen-super-meta-")
            .tempdir()?;
        let raw_path = dir.path().join("super.raw");
        let prefix =
            total_metadata_size(u64::from(geom.metadata_max_size), geom.metadata_slot_count);
        sparse::expand_sparse_prefix(path, &raw_path, prefix)?;
        scratch = Some((dir, raw_path));
    }
    let tool_input = scratch
        .as_ref()
        .map(|(_, raw)| raw.as_path())
        .unwrap_or(path);

    let plain_text = run_lpdump(tool_input, false)?;
    let plain = parse_plain_lpdump(&plain_text).ok_or_else(|| {
        MagicError::CorruptedData("lpdump could not read Super metadata (corrupted image?)".into())
    })?;

    let lpdump_json = run_lpdump(tool_input, true).ok();
    let json = lpdump_json.as_deref().and_then(parse_json_lpdump);

    let plain_by_name: HashMap<&str, &PlainPartition> = plain
        .partitions
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();

    let mut partitions: Vec<SuperPartition> = if let Some(json) = &json {
        json.partitions
            .iter()
            .map(|jp| {
                let plain_part = plain_by_name.get(jp.name.as_str());
                let layout_size = plain.layout_sizes.get(&jp.name).copied().unwrap_or(0);
                SuperPartition {
                    name: jp.name.clone(),
                    size: if jp.size > 0 { jp.size } else { layout_size },
                    group_name: if jp.group.is_empty() {
                        plain_part
                            .map(|p| p.group.clone())
                            .unwrap_or_else(|| "default".to_string())
                    } else {
                        jp.group.clone()
                    },
                    attributes: plain_part
                        .map(|p| normalize_attributes(&p.attributes))
                        .unwrap_or_else(|| "none".to_string()),
                }
            })
            .collect()
    } else {
        plain
            .partitions
            .iter()
            .map(|p| SuperPartition {
                name: p.name.clone(),
                size: plain.layout_sizes.get(&p.name).copied().unwrap_or(0),
                group_name: if p.group.is_empty() {
                    "default".to_string()
                } else {
                    p.group.clone()
                },
                attributes: normalize_attributes(&p.attributes),
            })
            .collect()
    };
    partitions.sort_by(|a, b| a.name.cmp(&b.name));

    let groups: Vec<String> = json
        .as_ref()
        .map(|j| j.groups.clone())
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| plain.groups.clone());

    let metadata_slots = plain.metadata_slots.unwrap_or_else(|| {
        if detect_layout(plain.virtual_ab, None, &partitions, &groups) == LAYOUT_A_ONLY {
            2
        } else {
            3
        }
    });
    let layout = detect_layout(plain.virtual_ab, Some(metadata_slots), &partitions, &groups);
    let group_name = derive_group_base(&layout, &partitions, &groups);
    let partition_type = if partitions.iter().any(|p| p.attributes == "readonly") {
        "readonly".to_string()
    } else {
        "none".to_string()
    };

    let fallback_size = if sparse_input {
        sparse::logical_size(path).unwrap_or(0)
    } else {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    };
    let size = json
        .as_ref()
        .and_then(|j| j.device_size)
        .or(plain.device_size)
        .or_else(|| plain.metadata_version.is_empty().then_some(fallback_size))
        .unwrap_or(fallback_size);

    Ok(ParsedSuper {
        metadata: SuperMetadata {
            size,
            sparse: sparse_input,
            layout,
            group_name,
            partition_type,
            metadata_slots,
            partitions,
        },
        metadata_version: plain.metadata_version,
        metadata_max_size: u64::from(geom.metadata_max_size),
        logical_block_size: u64::from(geom.logical_block_size),
        virtual_ab: plain.virtual_ab,
        lpdump: plain_text,
        lpdump_json,
    })
}

/// Читает метаданные Super-образа (raw или sparse).
pub fn read_metadata(path: &Path) -> Result<SuperMetadata> {
    Ok(parse_super(path)?.metadata)
}

/// Собирает подробный дамп Super-образа вместе с текстом `lpdump`.
pub fn dump_info(path: &Path) -> Result<SuperInfoDump> {
    let parsed = parse_super(path)?;
    let file_size = fs::metadata(path)?.len();
    Ok(SuperInfoDump {
        metadata: parsed.metadata,
        file_size,
        metadata_version: parsed.metadata_version,
        metadata_max_size: parsed.metadata_max_size,
        logical_block_size: parsed.logical_block_size,
        virtual_ab: parsed.virtual_ab,
        lpdump: parsed.lpdump,
        lpdump_json: parsed.lpdump_json,
    })
}

// ─── Конфиг проекта ──────────────────────────────────────────────────────────

pub fn config_path(project: &Path) -> PathBuf {
    project
        .join(crate::fs::fscontext::CONFIG_DIR)
        .join(SUPER_CONFIG_FILE)
}

pub fn load_metadata(project: &Path) -> Result<Option<SuperMetadata>> {
    let path = config_path(project);
    if !path.is_file() {
        return Ok(None);
    }
    let data = fs::read_to_string(&path)?;
    if data.trim().is_empty() {
        return Ok(None);
    }
    let meta: SuperMetadata = serde_json::from_str(&data)
        .map_err(|e| MagicError::ParseError(format!("Corrupted Super metadata config: {}", e)))?;
    Ok(Some(meta))
}

pub fn save_metadata(project: &Path, meta: &SuperMetadata) -> Result<()> {
    let dir = crate::fs::fscontext::ensure_config_dir(project)?;
    let data = serde_json::to_string_pretty(meta).map_err(|e| {
        MagicError::WriteError(format!("Failed to serialize Super metadata: {}", e))
    })?;
    fs::write(dir.join(SUPER_CONFIG_FILE), data)?;
    Ok(())
}

// ─── Распаковка логических разделов ──────────────────────────────────────────

pub type Progress<'a> = &'a mut dyn FnMut(&str, u8);

/// Извлекает выбранные логические разделы из Super в `output_dir`
/// как `<имя>.img` и сохраняет метаданные в `<output_dir>/config/super.json`.
pub fn extract_partitions(
    input: &Path,
    partition_names: &[String],
    output_dir: &Path,
    progress: Progress,
) -> Result<SuperMetadata> {
    if !input.is_file() {
        return Err(MagicError::Io(format!(
            "Super image not found: {}",
            input.display()
        )));
    }
    if !is_super(input) {
        return Err(MagicError::InvalidSignature(
            "Not an Android Super image".into(),
        ));
    }
    if partition_names.is_empty() {
        return Err(MagicError::ParseError(
            "Select at least one partition to extract".into(),
        ));
    }

    progress("Reading Super metadata", 3);
    let metadata = read_metadata(input)?;

    let known: HashSet<&str> = metadata
        .partitions
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    let missing: Vec<String> = partition_names
        .iter()
        .filter(|name| !known.contains(name.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(MagicError::ParseError(format!(
            "Partitions not found: {}",
            missing.join(", ")
        )));
    }

    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for name in partition_names {
        if crate::cancel::check().is_err() {
            return Err(crate::cancel::cancelled());
        }
        if seen.insert(name) {
            selected.push(name.clone());
        }
    }

    fs::create_dir_all(output_dir)?;

    let sparse_input = sparse::is_sparse(input)?;
    progress(
        if sparse_input {
            "Expanding sparse Super image"
        } else {
            "Preparing extraction"
        },
        8,
    );

    let mut scratch: Option<(tempfile::TempDir, PathBuf)> = None;
    if sparse_input {
        let dir = tempfile::Builder::new()
            .prefix("magickitchen-super-unpack-")
            .tempdir_in(output_dir)?;
        let raw_path = dir.path().join("super.raw");
        sparse::expand_sparse(input, &raw_path)?;
        scratch = Some((dir, raw_path));
    }
    let tool_input = scratch
        .as_ref()
        .map(|(_, raw)| raw.as_path())
        .unwrap_or(input);

    require_tool("lpunpack")?;
    progress(
        &format!(
            "Extracting {} partition{}",
            selected.len(),
            if selected.len() == 1 { "" } else { "s" }
        ),
        35,
    );

    // lpunpack пишет разделы по одному: распаковываем в отдельную папку,
    // чтобы извлечение можно было отменить, не оставив обрезанных .img.
    let staging = tempfile::Builder::new()
        .prefix("magickitchen-lpunpack-")
        .tempdir_in(output_dir)?;
    let mut cmd = Command::new("lpunpack");
    cmd.arg("--slot=0");
    for name in &selected {
        cmd.arg(format!("--partition={}", name));
    }
    cmd.arg(tool_input).arg(staging.path());
    run_capture(cmd, "lpunpack")?;
    crate::cancel::check()?;

    progress("Saving extracted partitions", 82);
    for entry in fs::read_dir(staging.path())?.flatten() {
        crate::cancel::check()?;
        let dest = output_dir.join(entry.file_name());
        if dest.exists() {
            fs::remove_file(&dest)?;
        }
        if fs::rename(entry.path(), &dest).is_err() {
            if let Err(err) = crate::cancel::copy_file(&entry.path(), &dest) {
                let _ = fs::remove_file(&dest);
                return Err(err);
            }
        }
    }

    crate::cancel::check()?;
    progress("Saving Super metadata", 90);
    save_metadata(output_dir, &metadata)?;
    progress("Done", 100);
    Ok(metadata)
}

// ─── Сборка Super ────────────────────────────────────────────────────────────

struct PreparedPartition {
    logical_name: String,
    group: String,
    size: u64,
    image: Option<PathBuf>,
}

fn align_up(value: u64, alignment: u64) -> Result<u64> {
    if value == 0 {
        return Ok(0);
    }
    let rem = value % alignment;
    if rem == 0 {
        Ok(value)
    } else {
        value
            .checked_add(alignment - rem)
            .ok_or_else(|| MagicError::ParseError("Partition image is too large".into()))
    }
}

fn validate_liblp_name(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(MagicError::ParseError(format!("{} name is empty", kind)));
    }
    // В liblp имя лежит в char[36] вместе с завершающим нулём.
    if name.len() > 35 {
        return Err(MagicError::ParseError(format!(
            "{} name '{}' is too long (max 35 characters)",
            kind, name
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(MagicError::ParseError(format!(
            "Invalid {} name '{}': use letters, digits, '_' and '-'",
            kind, name
        )));
    }
    Ok(())
}

fn validate_output_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(MagicError::ParseError("Output image name is empty".into()));
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(MagicError::ParseError(format!(
            "Output image must be a file name, not a path: {}",
            trimmed
        )));
    }
    Ok(trimmed.to_string())
}

/// Собирает Super-образ из выбранных `.img` в корне проекта.
pub fn pack_super(
    project: &Path,
    options: &SuperPackOptions,
    progress: Progress,
) -> Result<SuperMetadata> {
    if !project.is_dir() {
        return Err(MagicError::ParseError(format!(
            "Project folder not found: {}",
            project.display()
        )));
    }
    progress("Checking Super options", 2);

    let layout = Layout::parse(&options.layout)?;
    let partition_attributes = normalize_partition_type(&options.partition_type)?;
    let output_name = validate_output_name(&options.output_name)?;
    if options.size == 0 {
        return Err(MagicError::ParseError(
            "Super size must be greater than 0".into(),
        ));
    }
    if !options.size.is_multiple_of(BLOCK_SIZE) {
        return Err(MagicError::ParseError(
            "Super size must be a multiple of 4096 bytes".into(),
        ));
    }
    if options.partitions.is_empty() {
        return Err(MagicError::ParseError(
            "Select at least one partition image".into(),
        ));
    }

    let group_base = options.group_name.trim();
    if group_base.is_empty() {
        return Err(MagicError::ParseError("Group name is empty".into()));
    }
    if group_base != "default" {
        validate_liblp_name("Group", group_base)?;
    }
    if layout != Layout::AOnly {
        for suffix in ["_a", "_b"] {
            validate_liblp_name("Group", &format!("{}{}", group_base, suffix))?;
        }
    }

    let slots = layout.slots();
    let actual_metadata = total_metadata_size(LP_METADATA_SIZE, slots);
    if options.size <= actual_metadata {
        return Err(MagicError::ParseError(format!(
            "Super size {} bytes is too small: headers and metadata need {} bytes",
            options.size, actual_metadata
        )));
    }
    // Как в super-tools: максимальный размер группы — полезная ёмкость
    // за вычетом резерва и максимального размера метаданных на слоты.
    let max_group_size = options
        .size
        .saturating_sub(LP_RESERVED_BYTES + LP_METADATA_SIZE * u64::from(slots));
    if max_group_size == 0 {
        return Err(MagicError::ParseError(
            "Super size is too small for partition groups".into(),
        ));
    }

    require_tool("lpmake")?;

    let workdir = tempfile::Builder::new()
        .prefix("magickitchen-super-pack-")
        .tempdir_in(project)?;

    let mut seen_files: HashSet<String> = HashSet::new();
    let mut seen_logical: HashMap<String, String> = HashMap::new();
    let mut prepared: Vec<PreparedPartition> = Vec::new();
    let total_files = options.partitions.len();

    for (index, raw_name) in options.partitions.iter().enumerate() {
        crate::cancel::check()?;
        let file_name = raw_name.trim();
        if file_name.is_empty()
            || file_name == "."
            || file_name == ".."
            || file_name.contains('/')
            || file_name.contains('\\')
        {
            return Err(MagicError::ParseError(format!(
                "Invalid partition image name: {}",
                raw_name
            )));
        }
        if !seen_files.insert(file_name.to_string()) {
            return Err(MagicError::ParseError(format!(
                "Partition image selected twice: {}",
                file_name
            )));
        }
        if file_name == output_name {
            return Err(MagicError::ParseError(format!(
                "Output image '{}' cannot overwrite a selected partition image",
                output_name
            )));
        }

        let source = project.join(file_name);
        if !source.is_file() {
            return Err(MagicError::Io(format!(
                "Partition image not found: {}",
                source.display()
            )));
        }
        if is_super(&source) {
            return Err(MagicError::ParseError(format!(
                "{} is a Super image, not a partition image",
                file_name
            )));
        }

        let stem = if file_name.to_ascii_lowercase().ends_with(".img") {
            &file_name[..file_name.len() - 4]
        } else {
            file_name
        };
        if stem.is_empty() {
            return Err(MagicError::ParseError(format!(
                "Invalid partition image name: {}",
                file_name
            )));
        }

        let (logical_name, group) = match layout {
            Layout::AOnly => (
                stem.to_string(),
                if group_base == "default" {
                    "default".to_string()
                } else {
                    group_base.to_string()
                },
            ),
            Layout::Ab | Layout::VirtualAb => {
                let (base, slot) = if let Some(base) = stem.strip_suffix("_a") {
                    (base, "a")
                } else if let Some(base) = stem.strip_suffix("_b") {
                    (base, "b")
                } else {
                    // Удобство для A/B: непомеченный образ идёт в слот A.
                    (stem, "a")
                };
                if base.is_empty() {
                    return Err(MagicError::ParseError(format!(
                        "Invalid partition image name: {}",
                        file_name
                    )));
                }
                (
                    format!("{}_{}", base, slot),
                    format!("{}_{}", group_base, slot),
                )
            }
        };

        validate_liblp_name("Partition", &logical_name)?;
        validate_liblp_name("Group", &group)?;
        if let Some(previous) = seen_logical.insert(logical_name.clone(), file_name.to_string()) {
            return Err(MagicError::ParseError(format!(
                "{} and {} both map to logical partition '{}'",
                previous, file_name, logical_name
            )));
        }

        let percent = 5 + ((index * 45) / total_files.max(1)) as u8;
        progress(&format!("Preparing {}", file_name), percent);

        let source_is_sparse = sparse::is_sparse(&source)?;
        let logical_len = if source_is_sparse {
            sparse::logical_size(&source)?
        } else {
            fs::metadata(&source)?.len()
        };
        let size = align_up(logical_len, BLOCK_SIZE)?;

        let image = if size == 0 {
            None
        } else if source_is_sparse && logical_len == size && logical_len % BLOCK_SIZE == 0 {
            // Корректный sparse уже понимает lpmake — копия не нужна.
            Some(source.clone())
        } else {
            let sparse_path = workdir.path().join(format!("{}-input.simg", index));
            if source_is_sparse {
                // Редкий случай: sparse с логическим размером не по блоку 4096.
                let raw_path = workdir.path().join(format!("{}-input.raw", index));
                sparse::expand_sparse(&source, &raw_path)?;
                sparse::create_sparse_file(&raw_path, &sparse_path, BLOCK_SIZE as u32)?;
                let _ = fs::remove_file(&raw_path);
            } else {
                // lpmake ждёт sparse-вход (raw он читает только с шумом и
                // спотыкается о размер, не кратный блоку).
                sparse::create_sparse_file(&source, &sparse_path, BLOCK_SIZE as u32)?;
            }
            Some(sparse_path)
        };

        prepared.push(PreparedPartition {
            logical_name,
            group,
            size,
            image,
        });
    }

    let mut cmd = Command::new("lpmake");
    // lpmake распаковывает sparse-входы во временные raw-файлы; держим их
    // рядом с проектом, а не в небольшом /tmp.
    cmd.env("TMPDIR", workdir.path())
        .env("TMP", workdir.path())
        .env("TEMP", workdir.path());
    cmd.arg("--metadata-size").arg(LP_METADATA_SIZE.to_string());
    cmd.arg("--metadata-slots").arg(slots.to_string());
    cmd.arg("--super-name").arg("super");
    cmd.arg("--device-size").arg(options.size.to_string());
    if layout == Layout::VirtualAb {
        cmd.arg("--virtual-ab");
    }

    match layout {
        Layout::AOnly => {
            if group_base != "default" {
                cmd.arg("--group")
                    .arg(format!("{}:{}", group_base, max_group_size));
            }
        }
        Layout::Ab | Layout::VirtualAb => {
            for suffix in ["_a", "_b"] {
                cmd.arg("--group")
                    .arg(format!("{}{}:{}", group_base, suffix, max_group_size));
            }
        }
    }

    for part in &prepared {
        let spec = if part.group == "default" {
            format!(
                "{}:{}:{}",
                part.logical_name, partition_attributes, part.size
            )
        } else {
            format!(
                "{}:{}:{}:{}",
                part.logical_name, partition_attributes, part.size, part.group
            )
        };
        cmd.arg("--partition").arg(spec);

        if let Some(image) = &part.image {
            let mut image_arg = OsString::from(format!("{}=", part.logical_name));
            image_arg.push(image.as_os_str());
            cmd.arg("--image").arg(image_arg);
        }
    }

    if options.sparse {
        cmd.arg("--sparse");
    }
    let temp_output = workdir.path().join("output.img");
    cmd.arg("--output").arg(&temp_output);

    progress(
        if options.sparse {
            "Building sparse Super image"
        } else {
            "Building Super image"
        },
        55,
    );
    run_capture(cmd, "lpmake")?;
    crate::cancel::check()?;
    if !temp_output.is_file() || fs::metadata(&temp_output)?.len() == 0 {
        return Err(MagicError::WriteError(
            "lpmake finished without producing an output image".into(),
        ));
    }

    progress("Saving Super image", 90);
    let output_path = project.join(&output_name);
    if output_path.exists() {
        fs::remove_file(&output_path)?;
    }
    fs::rename(&temp_output, &output_path).map_err(|e| {
        MagicError::Io(format!(
            "Cannot move Super image to {}: {}",
            output_path.display(),
            e
        ))
    })?;

    let mut partitions: Vec<SuperPartition> = prepared
        .iter()
        .map(|p| SuperPartition {
            name: p.logical_name.clone(),
            size: p.size,
            group_name: p.group.clone(),
            attributes: partition_attributes.clone(),
        })
        .collect();
    partitions.sort_by(|a, b| a.name.cmp(&b.name));

    let metadata = SuperMetadata {
        size: options.size,
        sparse: options.sparse,
        layout: layout.as_str().to_string(),
        group_name: group_base.to_string(),
        partition_type: partition_attributes,
        metadata_slots: slots,
        partitions,
    };

    progress("Saving Super metadata", 96);
    save_metadata(project, &metadata)?;
    progress("Done", 100);
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools_available() -> bool {
        crate::fs::pack::has_tool("lpmake")
            && crate::fs::pack::has_tool("lpdump")
            && crate::fs::pack::has_tool("lpunpack")
    }

    #[test]
    fn parses_plain_and_json_lpdump() {
        let plain = "\
Slot 0:
Metadata version: 10.2
Metadata size: 616 bytes
Metadata max size: 65536 bytes
Metadata slot count: 3
Header flags: virtual_ab_device
Partition table:
------------------------
  Name: system_a
  Group: mot_dp_group_a
  Attributes: readonly
  Extents:
    0 .. 15 linear super 2048
------------------------
  Name: system_b
  Group: mot_dp_group_b
  Attributes: none
  Extents:
------------------------
Super partition layout:
------------------------
super: 2048 .. 2064: system_a (16 sectors)
------------------------
Block device table:
------------------------
  Partition name: super
  First sector: 2048
  Size: 16777216 bytes
  Flags: none
------------------------
Group table:
------------------------
  Name: default
  Maximum size: 0 bytes
  Flags: none
------------------------
  Name: mot_dp_group_a
  Maximum size: 12582912 bytes
  Flags: none
";
        let info = parse_plain_lpdump(plain).unwrap();
        assert_eq!(info.metadata_slots, Some(3));
        assert_eq!(info.metadata_max_size, Some(65536));
        assert!(info.virtual_ab);
        assert_eq!(info.device_size, Some(16_777_216));
        assert_eq!(info.partitions.len(), 2);
        assert_eq!(info.partitions[0].name, "system_a");
        assert_eq!(info.partitions[0].attributes, "readonly");
        assert_eq!(info.partitions[1].attributes, "none");
        assert_eq!(info.layout_sizes.get("system_a"), Some(&8192));
        assert_eq!(info.layout_sizes.get("system_b"), None);

        let json = r#"{
            "partitions": [
                {"name":"system_a","group_name":"mot_dp_group_a","is_dynamic":true,"size":"8192"},
                {"name":"system_b","group_name":"mot_dp_group_b","is_dynamic":true}
            ],
            "groups": [{"name":"default"},{"name":"mot_dp_group_a","maximum_size":"12582912"}],
            "block_devices": [{"name":"super","size":"16777216","block_size":"4096"}],
            "super_device": {"name":"super","used_size":"8192","total_size":"16777216"}
        }"#;
        let jinfo = parse_json_lpdump(json).unwrap();
        assert_eq!(jinfo.device_size, Some(16_777_216));
        assert_eq!(jinfo.partitions.len(), 2);
        assert_eq!(jinfo.partitions[0].size, 8192);
        assert_eq!(jinfo.partitions[1].size, 0);
        assert_eq!(jinfo.groups.len(), 2);
    }

    #[test]
    fn metadata_config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_metadata(dir.path()).unwrap().is_none());
        let meta = SuperMetadata {
            size: 16_777_216,
            sparse: true,
            layout: LAYOUT_VIRTUAL_AB.into(),
            group_name: "mot_dp_group".into(),
            partition_type: "readonly".into(),
            metadata_slots: 3,
            partitions: vec![SuperPartition {
                name: "system_a".into(),
                size: 8192,
                group_name: "mot_dp_group_a".into(),
                attributes: "readonly".into(),
            }],
        };
        save_metadata(dir.path(), &meta).unwrap();
        assert!(config_path(dir.path()).is_file());
        assert_eq!(load_metadata(dir.path()).unwrap(), Some(meta));
    }

    #[test]
    fn detects_super_and_packs_virtual_ab() {
        if !tools_available() {
            eprintln!("skip: lpmake/lpdump/lpunpack not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("system_a.img"), b"ABCD".repeat(2048)).unwrap();
        fs::write(dir.path().join("system_b.img"), b"EFGH".repeat(2048)).unwrap();
        fs::write(dir.path().join("vendor.img"), b"").unwrap();

        let options = SuperPackOptions {
            output_name: "super.img".into(),
            size: 16 * 1024 * 1024,
            layout: LAYOUT_VIRTUAL_AB.into(),
            partition_type: "readonly".into(),
            group_name: "mot_dp_group".into(),
            partitions: vec![
                "system_a.img".into(),
                "system_b.img".into(),
                "vendor.img".into(),
            ],
            sparse: true,
        };

        let mut stages = Vec::new();
        let mut progress = |stage: &str, percent: u8| stages.push((stage.to_string(), percent));
        let meta = pack_super(dir.path(), &options, &mut progress).unwrap();
        assert!(!stages.is_empty());
        assert_eq!(meta.layout, LAYOUT_VIRTUAL_AB);
        assert_eq!(meta.group_name, "mot_dp_group");
        assert_eq!(meta.metadata_slots, 3);
        assert_eq!(meta.partitions.len(), 3);
        assert_eq!(
            meta.partitions
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["system_a", "system_b", "vendor_a"]
        );
        let vendor = meta
            .partitions
            .iter()
            .find(|p| p.name == "vendor_a")
            .unwrap();
        assert_eq!(vendor.size, 0);
        assert_eq!(vendor.group_name, "mot_dp_group_a");

        let super_path = dir.path().join("super.img");
        assert!(is_super(&super_path));
        assert_eq!(
            crate::formats::detect_format(&super_path).unwrap(),
            crate::formats::ImageFormat::Super
        );
        assert!(sparse::is_sparse(&super_path).unwrap());

        let read = read_metadata(&super_path).unwrap();
        assert_eq!(read, meta);

        let dump = dump_info(&super_path).unwrap();
        assert_eq!(dump.metadata, meta);
        assert_eq!(dump.file_size, fs::metadata(&super_path).unwrap().len());
        assert_eq!(dump.metadata_max_size, 65536);
        assert_eq!(dump.logical_block_size, 4096);
        assert!(dump.virtual_ab);
        assert!(!dump.metadata_version.is_empty());
        assert!(dump.lpdump.contains("system_a"));
        assert!(dump.lpdump.contains("mot_dp_group_a"));
        assert!(dump
            .lpdump_json
            .as_deref()
            .unwrap_or("")
            .contains("system_a"));
        assert_eq!(load_metadata(dir.path()).unwrap(), Some(meta));

        // Sparse Super разворачивается во временный raw для lpunpack.
        let out = tempfile::tempdir().unwrap();
        let mut noop = |_: &str, _: u8| {};
        extract_partitions(
            &super_path,
            &["system_a".into(), "system_b".into(), "vendor_a".into()],
            out.path(),
            &mut noop,
        )
        .unwrap();
        assert_eq!(
            fs::read(out.path().join("system_a.img")).unwrap(),
            b"ABCD".repeat(2048)
        );
        assert_eq!(
            fs::read(out.path().join("system_b.img")).unwrap(),
            b"EFGH".repeat(2048)
        );
        assert_eq!(
            fs::metadata(out.path().join("vendor_a.img")).unwrap().len(),
            0
        );
        assert!(load_metadata(out.path()).unwrap().is_some());
    }

    #[test]
    fn roundtrips_raw_super_and_extracts_partitions() {
        if !tools_available() {
            eprintln!("skip: lpmake/lpdump/lpunpack not installed");
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let system_data = b"system-data".repeat(1000);
        let vendor_data = b"vendor-data".repeat(300);
        fs::write(project.path().join("system.img"), &system_data).unwrap();
        fs::write(project.path().join("vendor.img"), &vendor_data).unwrap();

        let options = SuperPackOptions {
            output_name: "super.img".into(),
            size: 16 * 1024 * 1024,
            layout: LAYOUT_A_ONLY.into(),
            partition_type: "readonly".into(),
            group_name: "qti_dynamic_partitions".into(),
            partitions: vec!["system.img".into(), "vendor.img".into()],
            sparse: false,
        };
        let mut noop = |_: &str, _: u8| {};
        let meta = pack_super(project.path(), &options, &mut noop).unwrap();
        assert_eq!(meta.layout, LAYOUT_A_ONLY);
        assert_eq!(meta.metadata_slots, 2);
        assert!(!meta.sparse);
        let super_path = project.path().join("super.img");
        assert!(!sparse::is_sparse(&super_path).unwrap());
        let read = read_metadata(&super_path).unwrap();
        assert_eq!(read.layout, LAYOUT_A_ONLY);
        assert_eq!(read.group_name, "qti_dynamic_partitions");
        assert_eq!(read.partition_type, "readonly");
        assert_eq!(read.size, 16 * 1024 * 1024);
        let dump = dump_info(&super_path).unwrap();
        assert_eq!(dump.metadata, read);
        assert_eq!(dump.file_size, fs::metadata(&super_path).unwrap().len());
        assert!(!dump.virtual_ab);
        assert!(!dump.metadata_version.is_empty());
        assert!(dump.lpdump.contains("qti_dynamic_partitions"));
        let system = read.partitions.iter().find(|p| p.name == "system").unwrap();
        assert_eq!(system.size, system_data.len().div_ceil(4096) as u64 * 4096);
        assert_eq!(system.attributes, "readonly");

        // Распаковка всех разделов в отдельную папку проекта.
        let out = tempfile::tempdir().unwrap();
        let names: Vec<String> = read.partitions.iter().map(|p| p.name.clone()).collect();
        let mut extract_progress = |_: &str, _: u8| {};
        extract_partitions(&super_path, &names, out.path(), &mut extract_progress).unwrap();
        let extracted_system = fs::read(out.path().join("system.img")).unwrap();
        assert_eq!(extracted_system.len(), system.size as usize);
        assert_eq!(
            &extracted_system[..system_data.len()],
            system_data.as_slice()
        );
        let extracted_vendor = fs::read(out.path().join("vendor.img")).unwrap();
        assert_eq!(
            extracted_vendor.len(),
            read.partitions
                .iter()
                .find(|p| p.name == "vendor")
                .unwrap()
                .size as usize
        );
        assert_eq!(
            &extracted_vendor[..vendor_data.len()],
            vendor_data.as_slice()
        );
        assert!(load_metadata(out.path()).unwrap().is_some());
    }

    #[test]
    fn validates_pack_options() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("system.img"), b"data").unwrap();
        let mut noop = |_: &str, _: u8| {};
        let base = SuperPackOptions {
            output_name: "super.img".into(),
            size: 16 * 1024 * 1024,
            layout: LAYOUT_A_ONLY.into(),
            partition_type: "readonly".into(),
            group_name: "main".into(),
            partitions: vec!["system.img".into()],
            sparse: false,
        };
        let mut bad = base.clone();
        bad.partitions = vec![];
        assert!(pack_super(project.path(), &bad, &mut noop).is_err());
        let mut bad = base.clone();
        bad.output_name = "../super.img".into();
        assert!(pack_super(project.path(), &bad, &mut noop).is_err());
        let mut bad = base.clone();
        bad.partitions = vec!["system.img".into(), "system.img".into()];
        assert!(pack_super(project.path(), &bad, &mut noop).is_err());
        let mut bad = base;
        bad.partition_type = "encrypted".into();
        assert!(pack_super(project.path(), &bad, &mut noop).is_err());

        let bogus = project.path().join("not_super.img");
        fs::write(&bogus, b"not a Super image").unwrap();
        assert!(dump_info(&bogus).is_err());
    }
}
