//! Filesystem helpers: owner-only atomic writes, reads confined to a root
//! directory, and reading the last lines of a large file.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

/// Bytes read per step when scanning a file backwards for its last lines.
const TAIL_BLOCK_BYTES: u64 = 8192;

/// Why [`read_within_root`] refused to read a file.
#[derive(Debug, thiserror::Error)]
pub enum ConfinedReadError {
    #[error("path must be relative to the root")]
    AbsolutePath,
    #[error("path must not contain '..'")]
    ParentComponent,
    #[error("path resolves outside the root")]
    OutsideRoot,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Reads the file at `relative` below `root`. Absolute paths, `..` components and symlinks
/// that resolve outside `root` are refused.
pub fn read_within_root(root: &Path, relative: &Path) -> Result<String, ConfinedReadError> {
    if relative.is_absolute() {
        return Err(ConfinedReadError::AbsolutePath);
    }
    if relative
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(ConfinedReadError::ParentComponent);
    }
    let root = fs::canonicalize(root)?;
    let target = fs::canonicalize(root.join(relative))?;
    if !target.starts_with(&root) {
        return Err(ConfinedReadError::OutsideRoot);
    }
    Ok(fs::read_to_string(target)?)
}

/// Replaces the file at `path` with `bytes`: the data goes to a temporary sibling file that is
/// synced and renamed into place, so readers never see a partial write. On unix the file is
/// created with mode 0600.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let temporary = temporary_sibling(path);
    // Only clean up a file we created. A competing writer can own this name.
    let file = private_file_options().open(&temporary)?;
    let written = write_and_sync(file, bytes).and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Returns the last `count` lines of the file at `path`. The file is read backwards in blocks,
/// so large logs are never loaded whole.
pub fn tail_lines(path: &Path, count: usize) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut position = file.seek(SeekFrom::End(0))?;
    let mut tail: Vec<u8> = Vec::new();
    let mut newlines = 0;
    while position > 0 && newlines <= count {
        let block = TAIL_BLOCK_BYTES.min(position);
        position -= block;
        file.seek(SeekFrom::Start(position))?;
        let mut bytes = vec![0_u8; block as usize];
        file.read_exact(&mut bytes)?;
        newlines += bytes.iter().filter(|&&byte| byte == b'\n').count();
        bytes.append(&mut tail);
        tail = bytes;
    }
    let text = String::from_utf8_lossy(&tail);
    let lines: Vec<&str> = text.lines().collect();
    Ok(lines[lines.len().saturating_sub(count)..].join("\n"))
}

fn write_and_sync(mut file: File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// `<name>.<pid>.tmp` next to `path`. `create_new` turns a name clash into an error, not a clobber.
fn temporary_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or(OsStr::new("file"))
        .to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_read_within_root_reads_nested_file() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("wiki")).unwrap();
        fs::write(root.path().join("wiki/page.md"), "hello").unwrap();

        let text = read_within_root(root.path(), Path::new("wiki/page.md")).unwrap();

        assert_eq!(text, "hello");
    }

    #[test]
    fn test_read_within_root_rejects_absolute_path() {
        let root = tempdir().unwrap();

        let error = read_within_root(root.path(), Path::new("/etc/hosts")).unwrap_err();

        assert!(matches!(error, ConfinedReadError::AbsolutePath));
    }

    #[test]
    fn test_read_within_root_rejects_parent_component() {
        let root = tempdir().unwrap();

        let error = read_within_root(root.path(), Path::new("../outside.txt")).unwrap_err();

        assert!(matches!(error, ConfinedReadError::ParentComponent));
    }

    #[cfg(unix)]
    #[test]
    fn test_read_within_root_rejects_symlink_escape() {
        let base = tempdir().unwrap();
        let root = base.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(base.path().join("outside.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(base.path().join("outside.txt"), root.join("link.txt")).unwrap();

        let error = read_within_root(&root, Path::new("link.txt")).unwrap_err();

        assert!(matches!(error, ConfinedReadError::OutsideRoot));
    }

    #[test]
    fn test_write_private_atomic_accepts_a_bare_filename() -> io::Result<()> {
        if !crate::test_support::isolated(&[]) {
            return Ok(());
        }
        let path = Path::new("settings");
        write_private_atomic(path, b"saved")?;
        assert_eq!(fs::read(path)?, b"saved");
        Ok(())
    }

    #[test]
    fn test_write_private_atomic_cleans_up_if_rename_fails() -> io::Result<()> {
        let root = tempdir()?;
        let path = root.path().join("directory");
        fs::create_dir(&path)?;
        assert!(write_private_atomic(&path, b"cannot replace a directory").is_err());
        assert!(path.is_dir());
        assert!(!temporary_sibling(&path).exists());
        Ok(())
    }

    #[test]
    fn test_write_private_atomic_preserves_an_existing_temporary_file() -> io::Result<()> {
        let root = tempdir()?;
        let path = root.path().join("settings");
        let sibling = temporary_sibling(&path);
        fs::write(&sibling, b"another write in progress")?;
        let error = write_private_atomic(&path, b"new data").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(sibling)?, b"another write in progress");
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn test_write_private_atomic_creates_missing_parent_directories() {
        let root = tempdir().unwrap();
        let path = root.path().join("nested/dir/state.json");

        write_private_atomic(&path, b"{}").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"{}");
    }

    #[test]
    fn test_write_private_atomic_replaces_existing_content() {
        let root = tempdir().unwrap();
        let path = root.path().join("state.txt");
        fs::write(&path, "old").unwrap();

        write_private_atomic(&path, b"new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn test_write_private_atomic_leaves_no_temporary_file_behind() {
        let root = tempdir().unwrap();

        write_private_atomic(&root.path().join("data.txt"), b"x").unwrap();

        let names: Vec<OsString> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![OsString::from("data.txt")]);
    }

    #[cfg(unix)]
    #[test]
    fn test_write_private_atomic_sets_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let path = root.path().join("secret.env");

        write_private_atomic(&path, b"TOKEN=1").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn test_tail_lines_returns_last_lines() {
        let root = tempdir().unwrap();
        let path = root.path().join("app.log");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();

        assert_eq!(tail_lines(&path, 2).unwrap(), "three\nfour");
    }

    #[test]
    fn test_tail_lines_reads_across_block_boundaries() {
        let root = tempdir().unwrap();
        let path = root.path().join("big.log");
        let content: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
        fs::write(&path, content).unwrap();

        assert_eq!(tail_lines(&path, 2).unwrap(), "line 19998\nline 19999");
    }

    #[test]
    fn test_tail_lines_returns_whole_file_when_shorter_than_count() {
        let root = tempdir().unwrap();
        let path = root.path().join("short.log");
        fs::write(&path, "a\nb").unwrap();

        assert_eq!(tail_lines(&path, 10).unwrap(), "a\nb");
    }

    #[test]
    fn test_tail_lines_returns_empty_text_for_zero_count() {
        let root = tempdir().unwrap();
        let path = root.path().join("app.log");
        fs::write(&path, "a\nb\n").unwrap();

        assert_eq!(tail_lines(&path, 0).unwrap(), "");
    }
}
