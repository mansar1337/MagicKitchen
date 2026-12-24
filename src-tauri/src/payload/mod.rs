//! Собственный распаковщик Android OTA `payload.bin`.
//!
//! Заголовок и protobuf-манифест разбираются в [`format`], извлечение
//! разделов — в [`extract`]. Поддерживаются полные OTA: REPLACE, REPLACE_BZ,
//! REPLACE_XZ, REPLACE_ZSTD, ZERO и DISCARD. Инкрементальные payload-ы
//! отклоняются с понятной ошибкой, так как требуют старый образ раздела.

mod extract;
mod format;

use crate::cancel::{self, CancelToken};
use crate::error::{MagicError, Result};
use extract::ProgressSink;
use format::PartitionUpdate;
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;

const MAGIC: &[u8; 4] = b"CrAU";
/// Частота событий прогресса. Счётчики обновляются на каждой операции, но
/// отправка события в Tauri заметно дороже декомпрессии мелкой операции.
const PROGRESS_EVENT_EVERY: u64 = 32;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionInfo {
    pub name: String,
    pub size: u64,
    pub hash: String,
    pub operations: u32,
    pub filesystem_type: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadProgressEvent {
    pub partition_name: String,
    /// Прогресс конкретного раздела (в операциях).
    pub current: u64,
    pub total: u64,
    pub percent: f64,
    /// Суммарный прогресс всей распаковки — для общей полосы прогресса.
    pub overall_current: u64,
    pub overall_total: u64,
    pub overall_percent: f64,
    pub status: String,
    /// Id задачи конкретного раздела во фронтенде: у каждой задачи свой
    /// прогресс, поэтому события разных разделов не смешиваются.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn percent_of(done: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (done.min(total) as f64 / total as f64) * 100.0
    }
}

/// Общие счётчики одной операции извлечения: по ним считается прогресс
/// общей полосы, пока разделы распаковываются параллельно.
struct JobProgress {
    total_ops: AtomicU64,
    done_ops: AtomicU64,
}

impl JobProgress {
    fn new(total_ops: u64) -> Self {
        Self {
            total_ops: AtomicU64::new(total_ops),
            done_ops: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.done_ops.load(Ordering::Relaxed),
            self.total_ops.load(Ordering::Relaxed),
        )
    }

    fn percent(&self) -> f64 {
        let (done, total) = self.snapshot();
        percent_of(done, total)
    }
}

fn emit_job_event(app: &AppHandle, job: &JobProgress, status: &str, percent: f64) {
    let (current, total) = job.snapshot();
    let _ = app.emit(
        "payload-progress",
        PayloadProgressEvent {
            partition_name: String::new(),
            current,
            total,
            percent: 0.0,
            overall_current: current,
            overall_total: total,
            overall_percent: percent,
            status: status.to_string(),
            task_id: None,
            error: None,
        },
    );
}

/// Репортёр одного раздела. Считает и свой прогресс, и общий по задаче.
struct PartitionReporter {
    app: AppHandle,
    partition_name: String,
    total_ops: AtomicU64,
    done_ops: AtomicU64,
    task_id: Option<u64>,
    job: Arc<JobProgress>,
}

impl PartitionReporter {
    fn new(
        app: AppHandle,
        partition_name: String,
        total_ops: u64,
        task_id: Option<u64>,
        job: Arc<JobProgress>,
    ) -> Self {
        Self {
            app,
            partition_name,
            total_ops: AtomicU64::new(total_ops),
            done_ops: AtomicU64::new(0),
            task_id,
            job,
        }
    }

    fn emit(&self, status: &str, error: Option<&str>) {
        let current = self.done_ops.load(Ordering::Relaxed);
        let total = self.total_ops.load(Ordering::Relaxed);
        let (overall_current, overall_total) = self.job.snapshot();
        let _ = self.app.emit(
            "payload-progress",
            PayloadProgressEvent {
                partition_name: self.partition_name.clone(),
                current,
                total,
                percent: percent_of(current, total),
                overall_current,
                overall_total,
                overall_percent: self.job.percent(),
                status: status.to_string(),
                task_id: self.task_id,
                error: error.map(str::to_string),
            },
        );
    }

    fn emit_error(&self, message: &str) {
        self.emit("error", Some(message));
    }
}

impl ProgressSink for PartitionReporter {
    fn on_start(&self, total_operations: u64) {
        self.total_ops.store(total_operations, Ordering::Relaxed);
        self.emit("extracting", None);
    }

    fn on_progress(&self, _completed: u64, total_operations: u64) {
        let completed = self.done_ops.fetch_add(1, Ordering::Relaxed) + 1;
        self.job.done_ops.fetch_add(1, Ordering::Relaxed);
        if completed % PROGRESS_EVENT_EVERY == 0 || completed == total_operations {
            self.emit("extracting", None);
        }
    }

    fn on_complete(&self, total_operations: u64) {
        self.total_ops.store(total_operations, Ordering::Relaxed);
        self.done_ops.store(total_operations, Ordering::Relaxed);
        self.emit("done", None);
    }
}

pub fn is_payload(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).is_ok() && &magic == MAGIC
}

pub async fn list_partitions(path: &Path) -> Result<Vec<PartitionInfo>> {
    let parsed = format::parse_payload_file(path)?;

    let mut partitions: Vec<PartitionInfo> = parsed
        .manifest
        .partitions
        .iter()
        .map(|p| PartitionInfo {
            name: p.partition_name.clone(),
            size: p.size.unwrap_or(0),
            hash: p.hash.as_ref().map(hex::encode).unwrap_or_default(),
            operations: p.operations.len() as u32,
            filesystem_type: p.filesystem_type.clone().unwrap_or_default(),
        })
        .collect();

    partitions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(partitions)
}

/// Если распаковка не успела начаться (ошибка разбора payload.bin и т.п.),
/// всё равно закрываем задачи разделов: иначе они остались бы в доке
/// навсегда в состоянии «Queued».
fn emit_early_failure(
    app: &AppHandle,
    partition_names: &[String],
    task_ids: &HashMap<String, u64>,
    message: &str,
) {
    for name in partition_names {
        let Some(task_id) = task_ids.get(name).copied() else {
            continue;
        };
        let _ = app.emit(
            "payload-progress",
            PayloadProgressEvent {
                partition_name: name.clone(),
                current: 0,
                total: 0,
                percent: 0.0,
                overall_current: 0,
                overall_total: 0,
                overall_percent: 0.0,
                status: "error".to_string(),
                task_id: Some(task_id),
                error: Some(message.to_string()),
            },
        );
    }
}

pub async fn extract_partitions(
    app: AppHandle,
    payload_path: &Path,
    partition_names: &[String],
    output_dir: &Path,
    partition_task_ids: Option<HashMap<String, u64>>,
) -> Result<()> {
    let task_ids = partition_task_ids.unwrap_or_default();

    if partition_names.is_empty() {
        return Err(MagicError::ParseError("No partitions selected".into()));
    }

    if let Err(err) = std::fs::create_dir_all(output_dir) {
        emit_early_failure(
            &app,
            partition_names,
            &task_ids,
            &format!("Failed to create output directory: {}", err),
        );
        return Err(err.into());
    }

    let parsed = match format::parse_payload_file(payload_path) {
        Ok(parsed) => parsed,
        Err(err) => {
            emit_early_failure(&app, partition_names, &task_ids, &err.to_string());
            return Err(err);
        }
    };
    let data_offset = parsed.data_offset;
    let block_size = parsed.manifest.block_size;

    let selected: Vec<PartitionUpdate> = parsed
        .manifest
        .partitions
        .iter()
        .filter(|p| partition_names.iter().any(|n| n == &p.partition_name))
        .cloned()
        .collect();

    if selected.len() != partition_names.len() {
        let found: Vec<_> = selected.iter().map(|p| p.partition_name.as_str()).collect();
        let missing: Vec<_> = partition_names
            .iter()
            .filter(|n| !found.contains(&n.as_str()))
            .cloned()
            .collect();
        let message = format!("Partitions not found: {}", missing.join(", "));
        emit_early_failure(&app, partition_names, &task_ids, &message);
        return Err(MagicError::ParseError(message));
    }

    let total_ops: u64 = selected.iter().map(|p| p.operations.len() as u64).sum();
    let job = Arc::new(JobProgress::new(total_ops));
    emit_job_event(&app, &job, "starting", 0.0);

    // Разделы распаковываются параллельно: каждый — отдельная задача tokio
    // с собственным репортёром и id задачи для фронтенда. Тяжёлая работа
    // уходит в spawn_blocking, а семафор ограничивает число одновременно
    // активных разделов числом ядер.
    let thread_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(selected.len())
        .max(1);
    let semaphore = Arc::new(Semaphore::new(thread_count));

    enum PartitionOutcome {
        Done,
        Cancelled,
        Failed(String),
    }

    let mut tasks = Vec::new();
    for partition in selected {
        let job = Arc::clone(&job);
        let semaphore = Arc::clone(&semaphore);
        let partition_name = partition.partition_name.clone();
        let output_path: PathBuf = output_dir.join(format!("{}.img", partition_name));
        let task_id = task_ids.get(&partition_name).copied();
        let token = CancelToken::new();
        let registration = task_id.map(|id| cancel::register_token(id, token.clone()));
        let reporter = Arc::new(PartitionReporter::new(
            app.clone(),
            partition_name.clone(),
            partition.operations.len() as u64,
            task_id,
            Arc::clone(&job),
        ));
        let task_reporter = Arc::clone(&reporter);
        let task_name = partition_name.clone();
        let payload_path = payload_path.to_path_buf();

        let handle = tokio::spawn(async move {
            let _registration = registration;
            let _permit = match semaphore.acquire().await {
                Ok(permit) => permit,
                Err(err) => {
                    let message = err.to_string();
                    reporter.emit_error(&message);
                    return PartitionOutcome::Failed(format!("{}: {}", partition_name, message));
                }
            };

            if token.is_cancelled() {
                reporter.emit("cancelled", None);
                return PartitionOutcome::Cancelled;
            }

            let blocking_reporter = Arc::clone(&reporter);
            let blocking_token = token.clone();
            let blocking_output = output_path.clone();
            let join = tokio::task::spawn_blocking(move || {
                extract::extract_partition(
                    &payload_path,
                    data_offset,
                    block_size,
                    &partition,
                    &blocking_output,
                    blocking_reporter.as_ref(),
                    &blocking_token,
                )
            })
            .await;

            let result = match join {
                Ok(result) => result,
                Err(err) => Err(MagicError::ExtractError(format!("task panicked: {}", err))),
            };

            match result {
                Ok(()) => PartitionOutcome::Done,
                Err(err) => {
                    if token.is_cancelled() {
                        reporter.emit("cancelled", None);
                        PartitionOutcome::Cancelled
                    } else {
                        let detail = err.to_string();
                        reporter.emit_error(&detail);
                        PartitionOutcome::Failed(format!("{}: {}", partition_name, detail))
                    }
                }
            }
        });

        tasks.push((task_name, task_reporter, handle));
    }

    let mut errors = Vec::new();
    let mut cancelled_any = false;
    for (partition_name, reporter, handle) in tasks {
        match handle.await {
            Ok(PartitionOutcome::Done) => {}
            Ok(PartitionOutcome::Cancelled) => cancelled_any = true,
            Ok(PartitionOutcome::Failed(err)) => errors.push(err),
            Err(err) => {
                let message = format!("task panicked: {}", err);
                reporter.emit_error(&message);
                errors.push(format!("{}: {}", partition_name, message));
            }
        }
    }

    if !errors.is_empty() {
        return Err(MagicError::ExtractError(errors.join("; ")));
    }

    if cancelled_any {
        emit_job_event(&app, &job, "cancelled", job.percent());
        return Err(MagicError::Cancelled("Payload extraction cancelled".into()));
    }

    emit_job_event(&app, &job, "complete", 100.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // ─── Сборка синтетического payload.bin для тестов ──────────────────

    fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn field_varint(out: &mut Vec<u8>, field: u32, value: u64) {
        put_varint(out, (field as u64) << 3);
        put_varint(out, value);
    }

    fn field_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
        put_varint(out, ((field as u64) << 3) | 2);
        put_varint(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }

    fn encode_extent(start_block: u64, num_blocks: u64) -> Vec<u8> {
        let mut out = Vec::new();
        field_varint(&mut out, 1, start_block);
        field_varint(&mut out, 2, num_blocks);
        out
    }

    fn encode_operation(
        op_type: u64,
        data_offset: u64,
        data_length: u64,
        dst_extents: &[(u64, u64)],
        dst_length: Option<u64>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        field_varint(&mut out, 1, op_type);
        field_varint(&mut out, 2, data_offset);
        field_varint(&mut out, 3, data_length);
        for (start, blocks) in dst_extents {
            let extent = encode_extent(*start, *blocks);
            field_bytes(&mut out, 6, &extent);
        }
        if let Some(length) = dst_length {
            field_varint(&mut out, 7, length);
        }
        out
    }

    fn encode_partition(
        name: &str,
        size: u64,
        operations: &[Vec<u8>],
        filesystem_type: Option<&str>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        field_bytes(&mut out, 1, name.as_bytes());
        if let Some(fs) = filesystem_type {
            field_bytes(&mut out, 4, fs.as_bytes());
        }
        let mut info = Vec::new();
        field_varint(&mut info, 1, size);
        field_bytes(&mut info, 2, &[0xab; 32]);
        field_bytes(&mut out, 7, &info);
        for operation in operations {
            field_bytes(&mut out, 8, operation);
        }
        out
    }

    fn encode_payload(
        version: u64,
        block_size: u64,
        metadata_signature_size: u32,
        partitions: &[Vec<u8>],
        data: &[u8],
    ) -> Vec<u8> {
        let mut manifest = Vec::new();
        field_varint(&mut manifest, 3, block_size);
        for partition in partitions {
            field_bytes(&mut manifest, 13, partition);
        }

        let mut payload = Vec::new();
        payload.extend_from_slice(MAGIC);
        payload.extend_from_slice(&version.to_be_bytes());
        payload.extend_from_slice(&(manifest.len() as u64).to_be_bytes());
        if version >= 2 {
            payload.extend_from_slice(&metadata_signature_size.to_be_bytes());
        }
        payload.extend_from_slice(&manifest);
        if version >= 2 {
            let end = payload.len() + metadata_signature_size as usize;
            payload.resize(end, 0);
        }
        payload.extend_from_slice(data);
        payload
    }

    struct RecordingReporter {
        started: AtomicU64,
        progress: AtomicU64,
        completed: AtomicU64,
    }

    impl RecordingReporter {
        fn new() -> Self {
            Self {
                started: AtomicU64::new(0),
                progress: AtomicU64::new(0),
                completed: AtomicU64::new(0),
            }
        }
    }

    impl ProgressSink for RecordingReporter {
        fn on_start(&self, total_operations: u64) {
            self.started.store(total_operations, Ordering::Relaxed);
        }

        fn on_progress(&self, completed: u64, _total_operations: u64) {
            self.progress.store(completed, Ordering::Relaxed);
        }

        fn on_complete(&self, total_operations: u64) {
            self.completed.store(total_operations, Ordering::Relaxed);
        }
    }

    #[test]
    fn progress_event_interval_is_bounded_and_finishes_on_last_operation() {
        let total = PROGRESS_EVENT_EVERY * 3 + 5;
        let should_emit: Vec<bool> = (1..=total)
            .map(|completed| completed % PROGRESS_EVENT_EVERY == 0 || completed == total)
            .collect();

        assert_eq!(should_emit.iter().filter(|emit| **emit).count(), 4);
        assert!(should_emit[PROGRESS_EVENT_EVERY as usize - 1]);
        assert!(should_emit[total as usize - 1]);
    }

    fn write_temp_payload(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    // ─── Тесты разбора и распаковки ────────────────────────────────────

    #[test]
    fn parses_v2_header_manifest_and_partition_info() {
        let operations = vec![encode_operation(0, 0, 4096, &[(0, 1)], None)];
        let partition = encode_partition("boot", 4096, &operations, Some("ext4"));
        let payload = encode_payload(2, 4096, 7, &[partition], &[0x11; 4096]);
        let (_dir, path) = write_temp_payload(&payload);

        let parsed = format::parse_payload_file(&path).unwrap();
        let manifest_size = u64::from_be_bytes(payload[12..20].try_into().unwrap());
        assert_eq!(parsed.data_offset, 24 + manifest_size + 7);
        assert_eq!(parsed.manifest.block_size, 4096);
        assert_eq!(parsed.manifest.partitions.len(), 1);
        let boot = &parsed.manifest.partitions[0];
        assert_eq!(boot.partition_name, "boot");
        assert_eq!(boot.filesystem_type.as_deref(), Some("ext4"));
        assert_eq!(boot.size, Some(4096));
        assert_eq!(boot.hash.as_deref(), Some(&[0xab; 32][..]));
        assert_eq!(boot.operations.len(), 1);
        assert_eq!(boot.operations[0].op_type, format::OperationType::Replace);
        assert_eq!(boot.operations[0].dst_extents.len(), 1);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let listed = runtime.block_on(list_partitions(&path)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "boot");
        assert_eq!(listed[0].size, 4096);
        assert_eq!(listed[0].operations, 1);
        assert_eq!(listed[0].filesystem_type, "ext4");
        assert_eq!(listed[0].hash, hex::encode([0xab; 32]));
    }

    #[test]
    fn rejects_bad_magic_version_and_truncated_payload() {
        let mut bad_magic = encode_payload(2, 4096, 0, &[], &[]);
        bad_magic[..4].copy_from_slice(b"XXXX");
        let (_dir, path) = write_temp_payload(&bad_magic);
        assert!(matches!(
            format::parse_payload_file(&path),
            Err(MagicError::ParseError(_))
        ));

        let bad_version = encode_payload(9, 4096, 0, &[], &[]);
        let (_dir, path) = write_temp_payload(&bad_version);
        let err = format::parse_payload_file(&path).unwrap_err();
        assert!(err.to_string().contains("Unsupported payload version: 9"));

        let mut truncated = encode_payload(2, 4096, 0, &[], &[]);
        truncated.truncate(26);
        let (_dir, path) = write_temp_payload(&truncated);
        assert!(matches!(
            format::parse_payload_file(&path),
            Err(MagicError::ParseError(_))
        ));
    }

    #[test]
    fn extracts_raw_bz2_xz_zstd_and_sparse_zero_operations() {
        let block = 4096u64;
        let data = |seed: u8, len: usize| -> Vec<u8> {
            (0..len)
                .map(|i| seed.wrapping_add((i % 251) as u8))
                .collect()
        };

        // Раздел из 8 блоков: raw, bz2, xz, zstd, zero, discard.
        let raw = data(1, block as usize);
        let bz_plain = data(2, block as usize);
        let xz_plain = data(3, block as usize);
        let zstd_plain = data(4, block as usize);

        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz.write_all(&bz_plain).unwrap();
        let bz_data = bz.finish().unwrap();

        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 6);
        xz.write_all(&xz_plain).unwrap();
        let xz_data = xz.finish().unwrap();

        let zstd_data = zstd::encode_all(&zstd_plain[..], 3).unwrap();

        let mut blob = Vec::new();
        let raw_offset = blob.len() as u64;
        blob.extend_from_slice(&raw);
        let bz_offset = blob.len() as u64;
        blob.extend_from_slice(&bz_data);
        let xz_offset = blob.len() as u64;
        blob.extend_from_slice(&xz_data);
        let zstd_offset = blob.len() as u64;
        blob.extend_from_slice(&zstd_data);

        let operations = vec![
            encode_operation(0, raw_offset, raw.len() as u64, &[(0, 1)], None),
            encode_operation(1, bz_offset, bz_data.len() as u64, &[(1, 1)], None),
            encode_operation(8, xz_offset, xz_data.len() as u64, &[(2, 1)], None),
            encode_operation(14, zstd_offset, zstd_data.len() as u64, &[(3, 1)], None),
            encode_operation(6, 0, 0, &[(4, 2)], None),
            encode_operation(7, 0, 0, &[(6, 1)], None),
        ];
        let partition = encode_partition("mixed", 7 * block, &operations, None);
        let payload = encode_payload(2, block, 0, &[partition], &blob);
        let (dir, payload_path) = write_temp_payload(&payload);

        let parsed = format::parse_payload_file(&payload_path).unwrap();
        let part = &parsed.manifest.partitions[0];
        let output_path = dir.path().join("mixed.img");
        let reporter = RecordingReporter::new();
        let token = CancelToken::new();
        extract::extract_partition(
            &payload_path,
            parsed.data_offset,
            parsed.manifest.block_size,
            part,
            &output_path,
            &reporter,
            &token,
        )
        .unwrap();

        let result = std::fs::read(&output_path).unwrap();
        assert_eq!(result.len(), 7 * block as usize);
        assert_eq!(&result[0..block as usize], &raw[..]);
        assert_eq!(&result[block as usize..2 * block as usize], &bz_plain[..]);
        assert_eq!(
            &result[2 * block as usize..3 * block as usize],
            &xz_plain[..]
        );
        assert_eq!(
            &result[3 * block as usize..4 * block as usize],
            &zstd_plain[..]
        );
        assert!(result[4 * block as usize..7 * block as usize]
            .iter()
            .all(|&b| b == 0));
        assert_eq!(reporter.started.load(Ordering::Relaxed), 6);
        assert_eq!(reporter.progress.load(Ordering::Relaxed), 6);
        assert_eq!(reporter.completed.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn extracts_compressed_stream_across_multiple_destination_extents() {
        let block = 4096u64;
        let plain: Vec<u8> = (0..(3 * block as usize))
            .map(|i| ((i * 7 + 3) % 256) as u8)
            .collect();
        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 6);
        xz.write_all(&plain).unwrap();
        let compressed = xz.finish().unwrap();

        // Второй extent начинается с пропуском блока: между кусками дыра.
        let operations = vec![encode_operation(
            8,
            0,
            compressed.len() as u64,
            &[(1, 1), (3, 2)],
            Some(plain.len() as u64),
        )];
        let partition = encode_partition("split", 5 * block, &operations, None);
        let payload = encode_payload(2, block, 0, &[partition], &compressed);
        let (dir, payload_path) = write_temp_payload(&payload);

        let parsed = format::parse_payload_file(&payload_path).unwrap();
        let part = &parsed.manifest.partitions[0];
        let output_path = dir.path().join("split.img");
        let reporter = RecordingReporter::new();
        let token = CancelToken::new();
        extract::extract_partition(
            &payload_path,
            parsed.data_offset,
            parsed.manifest.block_size,
            part,
            &output_path,
            &reporter,
            &token,
        )
        .unwrap();

        let result = std::fs::read(&output_path).unwrap();
        assert_eq!(result.len(), 5 * block as usize);
        assert_eq!(
            &result[block as usize..2 * block as usize],
            &plain[..block as usize]
        );
        assert_eq!(
            &result[3 * block as usize..5 * block as usize],
            &plain[block as usize..]
        );
        assert!(result[..block as usize].iter().all(|&b| b == 0));
        assert!(result[2 * block as usize..3 * block as usize]
            .iter()
            .all(|&b| b == 0));
    }

    #[test]
    fn differential_operation_is_rejected_without_touching_output() {
        let block = 4096u64;
        let operations = vec![encode_operation(4, 0, 0, &[(0, 1)], None)];
        let partition = encode_partition("system", block, &operations, None);
        let payload = encode_payload(2, block, 0, &[partition], &[]);
        let (dir, payload_path) = write_temp_payload(&payload);
        let parsed = format::parse_payload_file(&payload_path).unwrap();
        let part = &parsed.manifest.partitions[0];

        let output_path = dir.path().join("system.img");
        std::fs::write(&output_path, b"old image").unwrap();
        let reporter = RecordingReporter::new();
        let token = CancelToken::new();
        let err = extract::extract_partition(
            &payload_path,
            parsed.data_offset,
            parsed.manifest.block_size,
            part,
            &output_path,
            &reporter,
            &token,
        )
        .unwrap_err();
        assert!(matches!(err, MagicError::UnsupportedFormat(_)));
        assert!(err.to_string().contains("SOURCE_COPY"));
        assert_eq!(std::fs::read(&output_path).unwrap(), b"old image");
    }

    #[test]
    fn cancellation_stops_extraction_and_removes_partial_output() {
        let block = 4096u64;
        let operations = vec![encode_operation(0, 0, block, &[(0, 1)], None)];
        let partition = encode_partition("boot", block, &operations, None);
        let payload = encode_payload(2, block, 0, &[partition], &vec![0x5a; block as usize]);
        let (dir, payload_path) = write_temp_payload(&payload);
        let parsed = format::parse_payload_file(&payload_path).unwrap();
        let part = &parsed.manifest.partitions[0];

        let output_path = dir.path().join("boot.img");
        let reporter = RecordingReporter::new();
        let token = CancelToken::new();
        token.cancel();
        let err = extract::extract_partition(
            &payload_path,
            parsed.data_offset,
            parsed.manifest.block_size,
            part,
            &output_path,
            &reporter,
            &token,
        )
        .unwrap_err();
        assert!(matches!(err, MagicError::Cancelled(_)));
        assert!(!output_path.exists());
    }

    #[test]
    fn parses_version_one_payload_without_signature_size() {
        let block = 4096u64;
        let operations = vec![encode_operation(0, 0, block, &[(0, 1)], None)];
        let partition = encode_partition("boot", block, &operations, None);
        let payload = encode_payload(1, block, 0, &[partition], &vec![0x42; block as usize]);
        let (dir, payload_path) = write_temp_payload(&payload);

        let parsed = format::parse_payload_file(&payload_path).unwrap();
        let manifest_size = u64::from_be_bytes(payload[12..20].try_into().unwrap());
        assert_eq!(parsed.data_offset, 20 + manifest_size);
        let part = &parsed.manifest.partitions[0];
        let output_path = dir.path().join("boot.img");
        let reporter = RecordingReporter::new();
        let token = CancelToken::new();
        extract::extract_partition(
            &payload_path,
            parsed.data_offset,
            parsed.manifest.block_size,
            part,
            &output_path,
            &reporter,
            &token,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&output_path).unwrap(),
            vec![0x42; block as usize]
        );
    }
}
