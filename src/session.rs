//! Session management for Telegram client
//!
//! Provides:
//! - File-based session locking to prevent parallel execution
//! - Session file validation
//! - Client creation with proper configuration

use std::fs::{File, OpenOptions};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use fs2::FileExt;
use grammers_client::Client;
use grammers_mtsender::{ConnectionParams, SenderPool, SenderPoolHandle};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::error::{Error, Result};

/// Session lock guard that ensures exclusive access to the Telegram session.
pub struct SessionLock {
    lock_file: Option<File>,
}

impl SessionLock {
    /// Acquire an exclusive lock on the session.
    pub fn acquire() -> Result<Self> {
        let lock_path = Config::new().lock_file;
        let lock_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&lock_path)
            .map_err(|e| Error::LockError(format!("Failed to open lock file: {}", e)))?;

        match lock_file.try_lock_exclusive() {
            Ok(()) => Ok(Self {
                lock_file: Some(lock_file),
            }),
            Err(_) => {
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
        }
    }

    /// Release the lock manually
    pub fn release(&mut self) {
        if let Some(ref file) = self.lock_file {
            let _ = file.unlock();
        }
        self.lock_file = None;
        let _ = std::fs::remove_file(Config::new().lock_file);
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        self.release();
    }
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

/// Load an existing session from file.
pub async fn load_session() -> Result<Arc<SqliteSession>> {
    let session_file = session_file_path();
    let session = SqliteSession::open(&session_file)
        .await
        .map_err(|e| Error::SessionNotFound(format!("Failed to load session: {}", e)))?;
    Ok(Arc::new(session))
}

/// Create a new session (for init_session only).
pub async fn create_session() -> Result<Arc<SqliteSession>> {
    let session_file = session_file_path();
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

/// Holder for SenderPool components and Client
pub struct TelegramClient {
    pub client: Client,
    pub handle: SenderPoolHandle,
    session: Arc<SqliteSession>,
    updates: Option<mpsc::Receiver<UpdatesLike>>,
    _runner_handle: tokio::task::JoinHandle<()>,
}

impl TelegramClient {
    /// Create a new TelegramClient from session
    pub async fn connect(session: Arc<SqliteSession>) -> Result<Self> {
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

/// Create and connect a Telegram client with an existing session.
pub async fn get_client() -> Result<TelegramClient> {
    check_session_exists()?;
    let session = load_session().await?;
    TelegramClient::connect(session).await
}

/// Create a Telegram client for initialization (no session check).
pub async fn get_client_for_init() -> Result<TelegramClient> {
    let session = create_session().await?;
    TelegramClient::connect(session).await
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
    fn release_removes_lock_file() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let mut lock = SessionLock::acquire().expect("lock");
        assert!(PathBuf::from(LOCK_FILE).exists());
        lock.release();
        assert!(!PathBuf::from(LOCK_FILE).exists());
    }

    #[test]
    fn lock_dropped_releases_automatically() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        {
            let _lock = SessionLock::acquire().expect("lock");
            assert!(PathBuf::from(LOCK_FILE).exists());
        }
        // Lock should be released after drop
        assert!(!PathBuf::from(LOCK_FILE).exists());
    }

    #[test]
    fn double_release_is_safe() {
        let _lock = WORKDIR_LOCK.lock().unwrap();
        let temp = tempdir().expect("tempdir");
        let _guard = DirGuard::change_to(temp.path());

        let mut lock = SessionLock::acquire().expect("lock");
        lock.release();
        lock.release(); // Should not panic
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
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("c2.session");

        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                let session = SqliteSession::open(&path).await.expect("session");
                let mut client = TelegramClient::connect(Arc::new(session))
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
}
