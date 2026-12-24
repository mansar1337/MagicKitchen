//! Отмена длинных операций из дока задач.
//!
//! Каждая команда, у которой на фронтенде есть задача, регистрирует свой
//! `CancelToken` под её id. Пока команда выполняется в потоке
//! `spawn_blocking`, токен лежит в thread-local, поэтому вложенный код
//! (упаковщик, распаковщик, запуск внешних утилит) может проверять отмену
//! через [`check`] без протаскивания параметра через все сигнатуры.
//!
//! Внешние процессы запускаются через [`run_captured`]: он опрашивает
//! `try_wait` и убивает дочерний процесс, как только пользователь нажал
//! Cancel, вместо того чтобы ждать завершения `mkfs`, `java` или `lpmake`.

use crate::error::{MagicError, Result};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

fn registry() -> &'static Mutex<HashMap<u64, CancelToken>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, CancelToken>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Отмена могла прийти раньше, чем команда успела зарегистрировать токен:
/// запоминаем такие id и применяем флаг при регистрации.
fn pending_cancellations() -> &'static Mutex<HashSet<u64>> {
    static PENDING: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn register(id: u64, token: &CancelToken) {
    let was_pending = pending_cancellations()
        .lock()
        .ok()
        .map(|mut pending| pending.remove(&id))
        .unwrap_or(false);
    if was_pending {
        token.cancel();
    }
    if let Ok(mut map) = registry().lock() {
        map.insert(id, token.clone());
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Регистрирует токен команды на время работы и кладёт его в thread-local.
pub struct TaskScope {
    task_id: Option<u64>,
    previous: Option<CancelToken>,
}

impl TaskScope {
    pub fn enter(task_id: Option<u64>) -> Self {
        let token = task_id.map(|id| {
            let token = CancelToken::new();
            register(id, &token);
            token
        });
        let previous = CURRENT.with(|cell| cell.replace(token));
        Self { task_id, previous }
    }
}

impl Drop for TaskScope {
    fn drop(&mut self) {
        CURRENT.with(|cell| {
            cell.replace(self.previous.take());
        });
        if let Some(id) = self.task_id {
            if let Ok(mut map) = registry().lock() {
                map.remove(&id);
            }
        }
    }
}

pub fn with_task<T>(task_id: Option<u64>, f: impl FnOnce() -> T) -> T {
    let _scope = TaskScope::enter(task_id);
    f()
}

/// Отдельная регистрация для операций без единого thread-local контекста
/// (например, параллельные разделы payload.bin).
pub struct TaskRegistration {
    task_id: Option<u64>,
}

impl TaskRegistration {
    pub fn new(task_id: u64, token: CancelToken) -> Self {
        register(task_id, &token);
        Self {
            task_id: Some(task_id),
        }
    }
}

impl Drop for TaskRegistration {
    fn drop(&mut self) {
        if let Some(id) = self.task_id.take() {
            if let Ok(mut map) = registry().lock() {
                map.remove(&id);
            }
        }
    }
}

pub fn register_token(task_id: u64, token: CancelToken) -> TaskRegistration {
    TaskRegistration::new(task_id, token)
}

pub fn current_token() -> Option<CancelToken> {
    CURRENT.with(|cell| cell.borrow().clone())
}

/// Временно делает `token` текущим для этого потока.
///
/// Рабочие потоки rayon не наследуют thread-local родителя, поэтому каждый
/// воркер ставит токен задачи на время копирования — иначе [`check`] внутри
/// чтения и декодирования не увидел бы нажатие Cancel.
pub fn with_token<T>(token: CancelToken, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<CancelToken>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|cell| {
                cell.replace(self.0.take());
            });
        }
    }

    let previous = CURRENT.with(|cell| cell.replace(Some(token)));
    let _restore = Restore(previous);
    f()
}

pub fn current_flag() -> Option<Arc<AtomicBool>> {
    current_token().map(|token| token.flag())
}

pub fn is_cancelled() -> bool {
    CURRENT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(CancelToken::is_cancelled)
            .unwrap_or(false)
    })
}

pub fn check() -> Result<()> {
    if is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

pub fn cancelled() -> MagicError {
    MagicError::Cancelled("Task cancelled".into())
}

/// Ставит флаг отмены задаче. Если задача ещё не успела
/// зарегистрироваться, отмена запомнится до регистрации.
pub fn cancel_task(task_id: u64) -> bool {
    let token = registry()
        .lock()
        .ok()
        .and_then(|map| map.get(&task_id).cloned());
    match token {
        Some(token) => {
            token.cancel();
            true
        }
        None => {
            if let Ok(mut pending) = pending_cancellations().lock() {
                if pending.len() >= 256 {
                    pending.clear();
                }
                pending.insert(task_id);
            }
            true
        }
    }
}

/// Запускает команду и ждёт её завершения, периодически проверяя отмену.
/// Если отмена запрошена, дочерний процесс убивается и возвращается
/// `Err(MagicError::Cancelled)`.
pub fn run_captured(
    cmd: &mut Command,
    map_spawn_err: impl FnOnce(io::Error) -> MagicError,
) -> Result<Output> {
    let token = current_token();
    let Some(token) = token else {
        return cmd.output().map_err(map_spawn_err);
    };
    if token.is_cancelled() {
        return Err(cancelled());
    }

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(map_spawn_err)?;

    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let status = loop {
        if token.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(cancelled());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(MagicError::Io(format!("Failed to wait for process: {}", e)));
            }
        }
    };

    let stdout = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Копирует поток кусками с проверкой отмены между блоками: большой образ
/// не должен переживать нажатие Cancel до конца `fs::copy`.
pub fn copy_stream<R: Read + ?Sized, W: Write + ?Sized>(
    reader: &mut R,
    writer: &mut W,
) -> Result<u64> {
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        check()?;
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok(total)
}

/// Копирует файл кусками с проверкой отмены.
pub fn copy_file(src: &Path, dst: &Path) -> Result<u64> {
    let mut input = File::open(src)?;
    let mut output = File::create(dst)?;
    copy_stream(&mut input, &mut output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;

    #[test]
    fn pending_cancellation_applies_when_task_registers() {
        let id = 910_001;
        assert!(cancel_task(id));
        with_task(Some(id), || {
            assert!(is_cancelled());
            assert!(matches!(check(), Err(MagicError::Cancelled(_))));
            let mut out = Vec::new();
            let err = copy_stream(&mut Cursor::new(vec![1u8; 4096]), &mut out).unwrap_err();
            assert!(matches!(err, MagicError::Cancelled(_)));
            assert!(out.is_empty());
        });
        // Регистрация снята, отмена не должна «протечь» в следующую задачу.
        with_task(Some(id + 1), || assert!(!is_cancelled()));
    }

    #[test]
    fn copy_stream_stops_after_cancellation_between_chunks() {
        struct CancelOnFirstRead {
            data: Vec<u8>,
            pos: usize,
        }

        impl Read for CancelOnFirstRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos == 0 {
                    if let Some(token) = current_token() {
                        token.cancel();
                    }
                }
                let remaining = &self.data[self.pos..];
                let count = remaining.len().min(buf.len());
                buf[..count].copy_from_slice(&remaining[..count]);
                self.pos += count;
                Ok(count)
            }
        }

        with_task(Some(910_002), || {
            let mut input = CancelOnFirstRead {
                data: vec![7u8; 2 * 1024 * 1024],
                pos: 0,
            };
            let mut output = Vec::new();
            let err = copy_stream(&mut input, &mut output).unwrap_err();
            assert!(matches!(err, MagicError::Cancelled(_)));
            assert_eq!(output.len(), 1024 * 1024);
            assert_eq!(input.pos, 1024 * 1024);
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_kills_child_when_cancelled() {
        let id = 910_003;
        let (ready_tx, ready_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            with_task(Some(id), || {
                ready_tx.send(()).unwrap();
                let mut cmd = Command::new("sleep");
                cmd.arg("10");
                run_captured(&mut cmd, MagicError::from)
            })
        });
        ready_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(cancel_task(id));
        let result = handle.join().unwrap();
        assert!(matches!(result, Err(MagicError::Cancelled(_))));
    }
}
