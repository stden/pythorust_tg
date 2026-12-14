//! Session management for Telegram client
//!
//! Provides:
//! - File-based session locking to prevent parallel execution
//! - Session file validation
//! - Client creation with proper configuration
//!
//! Ownership: [`get_client`] and [`get_client_for_init`] acquire the session lock, and the
//! returned [`TelegramClient`] keeps it until it is dropped. Commands do not take the lock
//! themselves, so a process never tries to take the same lock twice.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::num::NonZeroUsize;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs2::FileExt;
use grammers_client::Client;
use grammers_mtsender::{ConnectionParams, SenderPool, SenderPoolHandle};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::error::{Error, Result};

/// Exclusive lock on one Telegram session.
///
/// The lock file sits in the session file's directory, so every process that opens the
/// same session takes the same lock from any working directory. The file is never
/// deleted: releasing closes the descriptor, and removing the path would let a second
/// process lock a new file while the first still believes it holds the lock.
pub struct SessionLock {
    lock_file: Option<File>,
}

impl SessionLock {
    /// Acquire an exclusive lock on the session.
    pub fn acquire() -> Result<Self> {
        let lock_path = lock_path(&session_file_path())?;
        let lock_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&lock_path)
            .map_err(|e| {
                Error::LockError(format!(
                    "Failed to open lock file {}: {}",
                    lock_path.display(),
                    e
                ))
            })?;

        match lock_file.try_lock_exclusive() {
            Ok(()) => Ok(Self {
                lock_file: Some(lock_file),
            }),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                eprintln!(
                    r#"
⚠️  ОШИБКА: Telegram сессия уже используется другим скриптом!

Telegram требует последовательного выполнения операций.
Параллельное использование одной сессии может привести к конфликтам и блокировкам.

Подождите, пока завершится другой скрипт, и попробуйте снова.
"#
                );
                Err(Error::SessionLocked)
            }
            Err(e) => Err(Error::LockError(format!(
                "Failed to lock {}: {}",
                lock_path.display(),
                e
            ))),
        }
    }

    /// Release the lock. The lock file stays on disk, and calling this again does nothing.
    pub fn release(&mut self) {
        if let Some(file) = self.lock_file.take() {
            // Closing the descriptor releases the lock even when unlocking fails.
            let _ = file.unlock();
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Path of the lock file for the session at `session_file`.
///
/// The configured name (`TELEGRAM_LOCK_FILE`, default `telegram_session.lock`) is taken
/// relative to the session file's directory, not the working directory. The directory is
/// canonicalized, so one session reached by different spellings of its path shares one lock.
fn lock_path(session_file: &str) -> Result<PathBuf> {
    let session_dir = Path::new(session_file)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let lock = session_dir.join(Config::new().lock_file);
    let (Some(dir), Some(name)) = (lock.parent(), lock.file_name()) else {
        return Err(Error::LockError(format!(
            "lock path {} has no file name",
            lock.display()
        )));
    };
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::LockError(format!("Failed to create {}: {}", dir.display(), e)))?;
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| Error::LockError(format!("Failed to resolve {}: {}", dir.display(), e)))?;
    Ok(dir.join(name))
}

/// Check if the session file exists.
pub fn check_session_exists() -> Result<()> {
    let session_file = session_file_path();

    if !Path::new(&session_file).exists() {
        eprintln!(
            r#"
⚠️  ОШИБКА: Session файл '{}' не найден!

Для создания session файла:
1. Запустите: cargo run --bin init_session
2. Введите код из Telegram
"#,
            session_file
        );
        return Err(Error::SessionNotFound(session_file));
    }

    Ok(())
}

/// Creates the session file when it is missing, and limits it to its owner when it is
/// wider. The file holds the auth key, so other users must not read it. A read-only file
/// keeps its own mode; only its permission bits are tightened.
fn restrict_session_file(path: &str) -> Result<()> {
    let fail = |e: std::io::Error| {
        Error::SessionNotFound(format!("Failed to prepare session file {path}: {e}"))
    };
    if !Path::new(path).exists() {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        options.open(path).map_err(fail)?;
    }
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(path).map_err(fail)?;
        if metadata.is_file() && metadata.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(fail)?;
        }
    }
    Ok(())
}

/// Load an existing session from file.
pub async fn load_session() -> Result<Arc<SqliteSession>> {
    let session_file = session_file_path();
    restrict_session_file(&session_file)?;
    let session = SqliteSession::open(&session_file)
        .await
        .map_err(|e| Error::SessionNotFound(format!("Failed to load session: {}", e)))?;
    Ok(Arc::new(session))
}

/// Create a new session (for init_session only).
pub async fn create_session() -> Result<Arc<SqliteSession>> {
    let session_file = session_file_path();
    restrict_session_file(&session_file)?;
    let session = SqliteSession::open(&session_file)
        .await
        .map_err(|e| Error::SessionNotFound(format!("Failed to create session: {}", e)))?;
    Ok(Arc::new(session))
}

fn session_file_path() -> String {
    let value =
        std::env::var("TELEGRAM_SESSION_FILE").unwrap_or_else(|_| Config::new().session_name);
    let stem = value.strip_suffix(".session").unwrap_or(&value);
    format!("{}.session", stem)
}

/// Size of the queue for received updates.
///
/// grammers drops new updates when this queue is full (its default is 100).
/// `read --watch` reads updates only after a long history export, and the
/// devops probe waits on RPCs without reading them, so a small queue loses
/// messages. grammers 0.10 used an unbounded queue.
const UPDATES_QUEUE_CAPACITY: NonZeroUsize = match NonZeroUsize::new(100_000) {
    Some(capacity) => capacity,
    None => NonZeroUsize::MIN,
};

/// Connection settings for every Telegram client of this crate.
fn connection_params() -> ConnectionParams {
    ConnectionParams {
        updates_channel_capacity: UPDATES_QUEUE_CAPACITY,
        ..Default::default()
    }
}

/// A connected Telegram client. It owns the session lock, so the session stays exclusive
/// to this process for as long as the client exists.
pub struct TelegramClient {
    pub client: Client,
    pub handle: SenderPoolHandle,
    session: Arc<SqliteSession>,
    updates: Option<mpsc::Receiver<UpdatesLike>>,
    _runner_handle: tokio::task::JoinHandle<()>,
    // Declared last, so the lock is released after the runner handle has been aborted.
    _lock: SessionLock,
}

impl TelegramClient {
    /// Create a new TelegramClient from session. `lock` must be the session's lock; the
    /// client keeps it, and an error here drops it.
    pub async fn connect(session: Arc<SqliteSession>, lock: SessionLock) -> Result<Self> {
        let config = Config::new();
        let pool =
            SenderPool::with_configuration(session.clone(), config.api_id, connection_params());

        // Create client from pool (need reference to whole pool)
        let client = Client::new(pool.handle.clone());

        // Get handle and runner after client is created
        let SenderPool {
            runner,
            updates,
            handle,
        } = pool;

        // Spawn the runner in background
        let runner_handle = tokio::spawn(async move {
            runner.run().await;
        });

        Ok(Self {
            client,
            handle: handle.thin,
            session,
            updates: Some(updates),
            _runner_handle: runner_handle,
            _lock: lock,
        })
    }

    /// Take ownership of the updates receiver to build an UpdateStream.
    /// Returns None if updates were already taken.
    pub fn take_updates(&mut self) -> Option<mpsc::Receiver<UpdatesLike>> {
        self.updates.take()
    }

    /// Save the session to file
    pub fn save(&self) -> Result<()> {
        save_session(&self.session)
    }
}

impl Drop for TelegramClient {
    fn drop(&mut self) {
        // The abort takes effect at the runner's next await point, so the runner may still
        // be finishing when the lock is released just after this call.
        self._runner_handle.abort();
    }
}

// Implement Deref to allow using TelegramClient as &Client
impl std::ops::Deref for TelegramClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

/// Save session - SqliteSession auto-saves, this is a no-op for compatibility
pub fn save_session(_session: &SqliteSession) -> Result<()> {
    // SqliteSession auto-saves to the database file
    Ok(())
}

/// Create and connect a Telegram client with an existing session. The lock is taken
/// before the session file is read, and the client keeps it.
pub async fn get_client() -> Result<TelegramClient> {
    let lock = SessionLock::acquire()?;
    check_session_exists()?;
    let session = load_session().await?;
    TelegramClient::connect(session, lock).await
}

/// Create a Telegram client for initialization (no session check). It takes the session
/// lock like [`get_client`].
pub async fn get_client_for_init() -> Result<TelegramClient> {
    let lock = SessionLock::acquire()?;
    let session = create_session().await?;
    TelegramClient::connect(session, lock).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sender_pool_keeps_large_updates_queue() {
        // grammers drops new updates once the queue is full; watch mode reads
        // updates only after a long history export.
        let pool = SenderPool::with_configuration(
            Arc::new(grammers_session::storages::MemorySession::default()),
            1,
            connection_params(),
        );

        assert_eq!(pool.updates.max_capacity(), UPDATES_QUEUE_CAPACITY.get());
        assert!(UPDATES_QUEUE_CAPACITY.get() >= 100_000);
    }
    use crate::config::{LOCK_FILE, SESSION_NAME};
    use std::env;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex};
    use tempfile::tempdir;

    /// Serializes the tests that change the working directory or the session environment.
    static WORKDIR_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct DirGuard {
        original: PathBuf,
    }

    impl DirGuard {
        fn change_to(path: &std::path::Path) -> Self {
            let original = env::current_dir().expect("current dir");
            env::set_current_dir(path).expect("set current dir");
            Self { original }
        }
    }

    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = env::set_current_dir(&self.original);
        }
    }

    /// Sets an environment variable for one test and restores the previous value on drop.
    struct EnvVarGuard {
        key: &'static str,
        original: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &std::ffi::OsStr) -> Self {
            let original = env::var_os(key);
            env::set_var(key, value);
            Self { key, original }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.original.take() {
                Some(value) => env::set_var(self.key, value),
                None => env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn test_session_lock_creation() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let result = SessionLock::acquire();
        if let Ok(mut lock) = result {
            lock.release();
        }
    }

    #[test]
    fn test_session_lock_second_acquire_reports_locked() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let first = SessionLock::acquire().expect("first lock");
        let second = SessionLock::acquire();
        assert!(matches!(second, Err(Error::SessionLocked)));

        drop(first);
        assert!(SessionLock::acquire().is_ok());
    }

    #[test]
    fn check_session_exists_reports_missing_and_success() {
        use std::fs::File;

        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let err = check_session_exists().unwrap_err();
        assert!(matches!(err, Error::SessionNotFound(_)));

        let session_file = format!("{}.session", SESSION_NAME);
        File::create(&session_file).expect("create session file");

        check_session_exists().expect("session should exist");
    }

    #[test]
    fn release_keeps_lock_file_on_disk() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let mut lock = SessionLock::acquire().expect("lock");
        assert!(PathBuf::from(LOCK_FILE).exists());
        lock.release();
        assert!(PathBuf::from(LOCK_FILE).exists());
    }

    #[test]
    fn lock_dropped_keeps_file_and_frees_lock() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        {
            let _lock = SessionLock::acquire().expect("lock");
            assert!(PathBuf::from(LOCK_FILE).exists());
        }
        assert!(PathBuf::from(LOCK_FILE).exists());
        assert!(SessionLock::acquire().is_ok());
    }

    #[test]
    fn double_release_is_safe() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let mut lock = SessionLock::acquire().expect("lock");
        lock.release();
        lock.release(); // Should not panic
        drop(lock); // Drop after an explicit release does nothing more
        assert!(SessionLock::acquire().is_ok());
    }

    #[test]
    fn save_session_returns_ok() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let session = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(create_session())
            .expect("create session");
        save_session(session.as_ref()).expect("save session");
    }

    #[test]
    fn dir_guard_restores_original_directory() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let original = env::current_dir().expect("current dir");
        let temp = tempdir().expect("tempdir");

        {
            let _guard = DirGuard::change_to(temp.path());
            assert_eq!(env::current_dir().unwrap(), temp.path());
        }

        assert_eq!(env::current_dir().unwrap(), original);
    }

    #[test]
    fn check_session_exists_with_missing_file_returns_session_not_found() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let result = check_session_exists();
        assert!(result.is_err());

        if let Err(Error::SessionNotFound(path)) = result {
            assert!(path.contains(".session"));
        } else {
            panic!("Expected SessionNotFound error");
        }
    }

    #[test]
    fn lock_file_is_created_on_acquire() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        assert!(!PathBuf::from(LOCK_FILE).exists());
        let mut lock = SessionLock::acquire().expect("lock");
        assert!(PathBuf::from(LOCK_FILE).exists());
        lock.release();
    }

    #[test]
    fn test_session_lock_released_by_a_stays_held_by_b_after_a_is_dropped() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let mut first = SessionLock::acquire().expect("A acquires");
        first.release();
        let second = SessionLock::acquire().expect("B acquires");
        drop(first);
        assert!(matches!(SessionLock::acquire(), Err(Error::SessionLocked)));
        drop(second);
        assert!(SessionLock::acquire().is_ok());
    }

    #[test]
    fn test_session_lock_equivalent_paths_share_one_lock() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("nested")).expect("nested directory");
        let direct = temp.path().join("telegram_session.session");
        let roundabout = temp
            .path()
            .join("nested")
            .join("..")
            .join("telegram_session.session");

        let held = {
            let _env = EnvVarGuard::set("TELEGRAM_SESSION_FILE", roundabout.as_os_str());
            SessionLock::acquire().expect("first spelling locks")
        };
        let _env = EnvVarGuard::set("TELEGRAM_SESSION_FILE", direct.as_os_str());
        assert!(matches!(SessionLock::acquire(), Err(Error::SessionLocked)));
        drop(held);
    }

    /// Set in the child process of the cross-process test, which only probes the lock.
    const PROBE_ENV: &str = "TELEGRAM_SESSION_LOCK_PROBE";

    #[test]
    fn test_session_lock_excludes_process_in_other_working_directory() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let session_dir = tempdir().expect("tempdir");
        let session_file = session_dir.path().join("telegram_session.session");
        let _env = EnvVarGuard::set("TELEGRAM_SESSION_FILE", session_file.as_os_str());
        let held = SessionLock::acquire().expect("this process holds the lock");

        let other_dir = tempdir().expect("tempdir");
        let output = std::process::Command::new(env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "session::tests::test_session_lock_probe",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("TELEGRAM_SESSION_FILE", &session_file)
            .current_dir(other_dir.path())
            .output()
            .expect("probe process runs");
        drop(held);

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("PROBE_RESULT=session-locked"), "{stdout}");
    }

    #[test]
    fn test_session_lock_probe() {
        if env::var_os(PROBE_ENV).is_none() {
            return;
        }
        match SessionLock::acquire() {
            Err(Error::SessionLocked) => println!("PROBE_RESULT=session-locked"),
            Ok(_) => println!("PROBE_RESULT=acquired"),
            Err(e) => println!("PROBE_RESULT=error {e}"),
        }
    }

    // --- group C2 tests ---

    #[test]
    fn test_session_lock_reports_unopenable_lock_file() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());
        std::fs::create_dir(LOCK_FILE).expect("directory in place of the lock file");

        let result = SessionLock::acquire();

        assert!(
            matches!(result, Err(Error::LockError(ref msg)) if msg.contains("Failed to open lock file"))
        );
    }

    #[test]
    fn test_session_file_path_uses_env_and_appends_suffix_once() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let original = env::var("TELEGRAM_SESSION_FILE").ok();

        env::set_var("TELEGRAM_SESSION_FILE", "custom");
        let bare = session_file_path();
        env::set_var("TELEGRAM_SESSION_FILE", "custom.session");
        let suffixed = session_file_path();
        match original {
            Some(value) => env::set_var("TELEGRAM_SESSION_FILE", value),
            None => env::remove_var("TELEGRAM_SESSION_FILE"),
        }

        assert_eq!(bare, "custom.session");
        assert_eq!(suffixed, "custom.session");
    }

    #[test]
    fn test_telegram_client_hands_out_updates_once() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());
        let path = temp.path().join("c2.session");

        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let session = SqliteSession::open(&path).await.expect("session");
                let lock = SessionLock::acquire().expect("lock");
                let mut client = TelegramClient::connect(Arc::new(session), lock)
                    .await
                    .expect("client");

                assert!(client.take_updates().is_some());
                assert!(client.take_updates().is_none());
                client.save().expect("save");
                assert!(std::ptr::eq(&*client, &client.client));
            });
    }

    #[test]
    fn test_get_client_for_init_creates_session_that_get_client_opens() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                drop(get_client_for_init().await.expect("new session"));
                check_session_exists().expect("session file created");

                let mut client = get_client().await.expect("existing session");
                assert!(client.take_updates().is_some());
            });
    }

    #[test]
    fn test_get_client_reports_unopenable_session_file() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());
        std::fs::create_dir(format!("{}.session", SESSION_NAME)).expect("directory");

        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let load = get_client().await.map(|_| ());
                let create = get_client_for_init().await.map(|_| ());

                assert!(
                    matches!(load, Err(Error::SessionNotFound(ref msg)) if msg.starts_with("Failed to load session")),
                    "{load:?}"
                );
                assert!(
                    matches!(create, Err(Error::SessionNotFound(ref msg)) if msg.starts_with("Failed to create session")),
                    "{create:?}"
                );
            });
    }

    #[test]
    fn test_get_client_failure_releases_session_lock() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());
        std::fs::create_dir(format!("{}.session", SESSION_NAME)).expect("directory");

        let result = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(get_client());

        assert!(result.is_err());
        assert!(
            SessionLock::acquire().is_ok(),
            "a client that failed to start must not keep the session lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_restrict_session_file_creates_and_tightens_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("new.session");
        let path_text = path.to_str().expect("utf-8 path");
        let mode = |p: &Path| std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777;

        restrict_session_file(path_text).expect("created");
        assert_eq!(mode(&path), 0o600);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("widen");
        restrict_session_file(path_text).expect("tightened");
        assert_eq!(mode(&path), 0o600);
    }
}
