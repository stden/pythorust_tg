//! Exclusive ownership of a Telegram session, including grammers clients and network tasks.

use std::fs::{File, OpenOptions};
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fs2::FileExt;
use grammers_client::Client;
use grammers_mtsender::{ConnectionParams, SenderPool, SenderPoolHandle};
use grammers_session::storages::{SqliteSession, SqliteSessionError};
use grammers_session::types::{DcOption, PeerId, PeerInfo, UpdateState, UpdatesState};
use grammers_session::updates::UpdatesLike;
use grammers_session::{BoxFuture, Session};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::error::{Error, Result};

fn session_file_path() -> Result<PathBuf> {
    let config = Config::new();
    let value = match std::env::var("TELEGRAM_SESSION_FILE") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => config.session_name,
        Err(_) => {
            return Err(Error::InvalidArgument(
                "Invalid TELEGRAM_SESSION_FILE".into(),
            ))
        }
    };
    if value.trim().is_empty() {
        return Err(Error::InvalidArgument("Empty Telegram session path".into()));
    }
    let stem = value.strip_suffix(".session").unwrap_or(&value);
    Ok(PathBuf::from(format!("{stem}.session")))
}

/// Resolve symlink aliases. During initialization only the leaf may be missing.
fn canonical_location(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Err(err) if err.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(parent.canonicalize()?.join(path.file_name().ok_or(err)?))
        }
        result => result,
    }
}

fn lock_for(session: &Path) -> PathBuf {
    if session.extension().is_some_and(|ext| ext == "session") {
        session.with_extension("lock")
    } else {
        // The target of a symlink can have any extension.
        let mut path = session.as_os_str().to_owned();
        path.push(".lock");
        path.into()
    }
}

/// The mandatory sidecar for the configured session, even before initialization.
pub fn lock_file_path() -> Result<PathBuf> {
    Ok(lock_for(&canonical_location(&session_file_path()?)?))
}

/// A persistent lock file. Removing the path on unlock would let a different
/// process create and lock a second inode while the original is still held.
pub struct SessionLock {
    path: PathBuf,
    files: Vec<File>,
}

impl SessionLock {
    pub fn acquire() -> Result<Self> {
        let session = session_file_path()?;
        let legacy = std::env::var_os("TELEGRAM_LOCK_FILE").map(PathBuf::from);
        Self::for_session(&session, legacy.as_deref())
    }

    fn for_session(session: &Path, legacy: Option<&Path>) -> Result<Self> {
        Self::for_canonical(&canonical_location(session)?, legacy)
    }

    fn for_canonical(session: &Path, legacy: Option<&Path>) -> Result<Self> {
        let path = lock_for(session);
        let mut guard = Self {
            files: vec![Self::lock(&path)?],
            path,
        };
        // An explicit legacy path adds exclusion, but cannot override the
        // canonical lock and accidentally admit a second writer.
        if let Some(extra) = legacy {
            let extra = canonical_location(extra)?;
            if extra != guard.path {
                if extra == session {
                    return Err(Error::LockError(
                        "TELEGRAM_LOCK_FILE points to the session itself".into(),
                    ));
                }
                guard.files.push(Self::lock(&extra)?);
            }
        }
        Ok(guard)
    }

    fn lock(path: &Path) -> Result<File> {
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        let file = options
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| {
                Error::LockError(format!("Failed to open lock file {}: {e}", path.display()))
            })?;
        if !file.metadata()?.is_file() {
            return Err(Error::LockError(format!(
                "Invalid lock file {}",
                path.display()
            )));
        }
        match file.try_lock_exclusive() {
            Ok(()) => Ok(file),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Err(Error::SessionLocked)
            }
            Err(e) => Err(Error::LockError(format!(
                "Failed to lock {}: {e}",
                path.display()
            ))),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unlock explicitly because a concurrently spawned child may briefly
    /// inherit a descriptor before exec. Drop cannot unlock a later owner.
    pub fn release(&mut self) {
        for file in self.files.drain(..) {
            if let Err(error) = FileExt::unlock(&file) {
                tracing::warn!(%error, "Closing Telegram lock after unlock failed");
            }
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn check_exists(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Err(Error::SessionNotFound(format!(
            "{} (run init-session first)",
            path.display()
        )));
    }
    Ok(())
}

pub fn check_session_exists() -> Result<()> {
    check_exists(&session_file_path()?)
}

/// The session itself owns the lock. grammers keeps it in an Arc inside its
/// runner and every Client, including clones owned by peers and update streams.
/// Field order closes SQLite before releasing the file descriptors.
pub struct LockedSession {
    storage: SqliteSession,
    ownership: SessionLock,
}

/// SQLite stores authentication material. Restrict its file before the first write.
#[cfg(unix)]
fn restrict_session_file(path: &Path, init: bool) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(init)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("Not a regular session file"));
    }
    let mode = metadata.permissions().mode();
    if mode & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(mode & 0o600))?;
    }
    Ok(())
}

impl LockedSession {
    async fn open(path: &Path, legacy: Option<&Path>, init: bool) -> Result<Self> {
        let path = canonical_location(path)?;
        if !init {
            check_exists(&path)?;
        }
        let ownership = SessionLock::for_canonical(&path, legacy)?;
        #[cfg(unix)]
        restrict_session_file(&path, init).map_err(|e| {
            Error::SessionNotFound(format!("Failed to prepare session {}: {e}", path.display()))
        })?;
        let storage = SqliteSession::open(&path).await.map_err(|e| {
            let action = if init { "create" } else { "load" };
            Error::SessionNotFound(format!(
                "Failed to {action} session {}: {e}",
                path.display()
            ))
        })?;
        Ok(Self { storage, ownership })
    }
}

// Forward the complete storage API, including SQLite's optimized batch writes.
type StorageResult<T> = std::result::Result<T, SqliteSessionError>;

impl Session for LockedSession {
    type Error = SqliteSessionError;

    fn home_dc_id(&self) -> StorageResult<i32> {
        self.storage.home_dc_id()
    }
    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, StorageResult<()>> {
        self.storage.set_home_dc_id(dc_id)
    }
    fn dc_option(&self, dc_id: i32) -> StorageResult<Option<DcOption>> {
        self.storage.dc_option(dc_id)
    }
    fn set_dc_option(&self, option: &DcOption) -> BoxFuture<'_, StorageResult<()>> {
        self.storage.set_dc_option(option)
    }
    fn peer(&self, peer: PeerId) -> BoxFuture<'_, StorageResult<Option<PeerInfo>>> {
        self.storage.peer(peer)
    }
    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, StorageResult<()>> {
        self.storage.cache_peer(peer)
    }
    fn cache_peers(&self, peers: Vec<PeerInfo>) -> BoxFuture<'_, StorageResult<()>> {
        self.storage.cache_peers(peers)
    }
    fn updates_state(&self) -> BoxFuture<'_, StorageResult<UpdatesState>> {
        self.storage.updates_state()
    }
    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, StorageResult<()>> {
        self.storage.set_update_state(update)
    }
}

async fn configured_session(init: bool) -> Result<LockedSession> {
    let path = session_file_path()?;
    let legacy = std::env::var_os("TELEGRAM_LOCK_FILE").map(PathBuf::from);
    LockedSession::open(&path, legacy.as_deref(), init).await
}

pub async fn load_session() -> Result<LockedSession> {
    configured_session(false).await
}

pub async fn create_session() -> Result<LockedSession> {
    configured_session(true).await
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

/// A single session owner and its network runner.
pub struct TelegramClient {
    pub client: Client,
    pub handle: SenderPoolHandle,
    session: Arc<LockedSession>,
    updates: Option<mpsc::Receiver<UpdatesLike>>,
    runner: tokio::task::JoinHandle<()>,
}

impl TelegramClient {
    pub async fn connect(session: LockedSession) -> Result<Self> {
        let session = Arc::new(session);
        let SenderPool {
            runner,
            updates,
            handle,
        } = SenderPool::with_configuration(
            session.clone(),
            Config::new().api_id,
            connection_params(),
        );
        let client = Client::new(handle.clone());
        Ok(Self {
            client,
            handle: handle.thin,
            session,
            updates: Some(updates),
            runner: tokio::spawn(runner.run()),
        })
    }

    pub fn take_updates(&mut self) -> Option<mpsc::Receiver<UpdatesLike>> {
        self.updates.take()
    }

    pub fn lock_path(&self) -> &Path {
        self.session.ownership.path()
    }

    pub fn save(&self) -> Result<()> {
        save_session(&self.session.storage)
    }

    /// Stop accepting RPCs and join the pool, including active connections.
    /// A clone can still hold the database open after this method returns.
    pub async fn shutdown(mut self) -> Result<()> {
        self.handle.quit();
        match tokio::time::timeout(Duration::from_secs(10), &mut self.runner).await {
            Ok(joined) => {
                joined.map_err(|e| Error::ConnectionError(format!("Telegram runner: {e}")))
            }
            Err(_) => {
                self.runner.abort();
                let _ = (&mut self.runner).await;
                Err(Error::ConnectionError(
                    "Telegram runner shutdown timed out".into(),
                ))
            }
        }
    }
}

impl Drop for TelegramClient {
    fn drop(&mut self) {
        // Early error or cancelled caller. The runner owns a LockedSession
        // until its future exits, even when this JoinHandle gets dropped.
        if !self.runner.is_finished() {
            self.handle.quit();
        }
    }
}

impl std::ops::Deref for TelegramClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

/// SQLite commits each mutation. Kept for callers of the old save API.
pub fn save_session(_session: &SqliteSession) -> Result<()> {
    Ok(())
}

pub async fn get_client() -> Result<TelegramClient> {
    TelegramClient::connect(load_session().await?).await
}

pub async fn get_client_for_init() -> Result<TelegramClient> {
    TelegramClient::connect(create_session().await?).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn test_sender_pool_keeps_large_updates_queue() {
        let pool = SenderPool::with_configuration(
            Arc::new(grammers_session::storages::MemorySession::default()),
            1,
            connection_params(),
        );
        assert_eq!(pool.updates.max_capacity(), UPDATES_QUEUE_CAPACITY.get());
        assert!(UPDATES_QUEUE_CAPACITY.get() >= 100_000);
    }

    #[test]
    fn test_released_guard_cannot_unlock_successor() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("account.session");
        let acquire = || SessionLock::for_session(&path, None);
        let mut a = acquire()?;
        let sidecar = a.path().to_owned();
        assert_eq!(sidecar, dir.path().canonicalize()?.join("account.lock"));
        a.release();
        a.release();
        assert!(sidecar.is_file());
        let b = acquire()?;
        drop(a);
        assert!(matches!(acquire(), Err(Error::SessionLocked)));
        drop(b);
        assert!(sidecar.is_file());
        acquire()?;
        Ok(())
    }

    #[test]
    fn test_equivalent_paths_and_legacy_locks() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("account.session");
        let legacy = dir.path().join("legacy.lock");
        let _owner = SessionLock::for_session(&path, Some(&legacy))?;
        let alias = dir.path().join(".").join("account.session");
        assert!(matches!(
            SessionLock::for_session(&alias, None),
            Err(Error::SessionLocked)
        ));
        let other = dir.path().join("other.session");
        assert!(matches!(
            SessionLock::for_session(&other, Some(&legacy)),
            Err(Error::SessionLocked)
        ));
        // A failed second lock must release the first one.
        SessionLock::for_session(&other, None)?;
        File::create(&path)?;
        #[cfg(unix)]
        {
            let link = dir.path().join("alias.session");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(matches!(
                SessionLock::for_session(&link, None),
                Err(Error::SessionLocked)
            ));
        }
        Ok(())
    }

    #[test]
    fn test_processes_in_different_directories_share_the_session_lock() -> Result<()> {
        const CHILD: &str = "TELEGRAM_READER_LOCK_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(matches!(SessionLock::acquire(), Err(Error::SessionLocked)));
            return Ok(());
        }
        let dir = tempdir()?;
        let other = dir.path().join("second");
        std::fs::create_dir(&other)?;
        let _guard = SessionLock::for_session(&dir.path().join("shared.session"), None)?;
        for name in ["../shared", "../shared.session"] {
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", std::thread::current().name().expect("test name")])
                .current_dir(&other)
                .env(CHILD, "1")
                .env("TELEGRAM_SESSION_FILE", name)
                .env("TELEGRAM_LOCK_FILE", "different.lock")
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_session_lock_reports_unopenable_lock_file() -> Result<()> {
        let dir = tempdir()?;
        std::fs::create_dir(dir.path().join("blocked.lock"))?;
        assert!(matches!(
            SessionLock::for_session(&dir.path().join("blocked.session"), None),
            Err(Error::LockError(ref msg)) if msg.contains("blocked.lock")
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_session_file_is_private_on_creation_and_reopen() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir()?;
        let path = temp.path().join("new.session");
        drop(LockedSession::open(&path, None, true).await?);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        drop(LockedSession::open(&path, None, false).await?);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[tokio::test]
    async fn test_failed_setup_releases_session_lock() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("broken.session");
        assert!(matches!(
            LockedSession::open(&path, None, false).await,
            Err(Error::SessionNotFound(_))
        ));
        std::fs::create_dir(&path)?;
        for init in [true, false] {
            let result = LockedSession::open(&path, None, init).await;
            assert!(matches!(result, Err(Error::SessionNotFound(_))));
            SessionLock::for_session(&path, None)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_runner_owns_lock_after_client_drop() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("runner.session");
        let session = LockedSession::open(&path, None, true).await?;
        let mut client = TelegramClient::connect(session).await?;
        let mut updates = client.take_updates().expect("updates");
        assert!(client.take_updates().is_none());
        assert!(std::ptr::eq(&*client, &client.client));
        client.save()?;
        drop(client);
        // Current-thread runtime: the quit request is queued but has not yet been consumed.
        assert!(matches!(
            SessionLock::for_session(&path, None),
            Err(Error::SessionLocked)
        ));
        assert!(tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .expect("runner stopped")
            .is_none());
        SessionLock::for_session(&path, None)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_client_clone_holds_lock_even_after_runner_shutdown() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("client.session");
        let session = LockedSession::open(&path, None, true).await?;
        let client = TelegramClient::connect(session).await?;
        let clone = client.client.clone();
        client.shutdown().await?;
        assert!(matches!(
            LockedSession::open(&path, None, false).await,
            Err(Error::SessionLocked)
        ));
        drop(clone);
        let reopened = LockedSession::open(&path, None, false).await?;
        TelegramClient::connect(reopened).await?.shutdown().await
    }

    #[tokio::test]
    async fn test_session_init_and_reopen_from_config() -> Result<()> {
        const CHILD: &str = "TELEGRAM_READER_INIT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempdir()?;
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", std::thread::current().name().expect("test name")])
                .current_dir(dir.path())
                .env(CHILD, "1")
                .env("TELEGRAM_SESSION_FILE", "custom")
                .env("TELEGRAM_LOCK_FILE", "old.lock")
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return Ok(());
        }
        assert!(matches!(
            check_session_exists(),
            Err(Error::SessionNotFound(_))
        ));
        let client = get_client_for_init().await?;
        check_session_exists()?;
        assert!(Path::new("custom.session").is_file());
        assert!(matches!(get_client().await, Err(Error::SessionLocked)));
        client.shutdown().await?;
        get_client().await?.shutdown().await?;
        assert!(Path::new("old.lock").is_file());
        Ok(())
    }
}
