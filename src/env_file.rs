//! Editing of `.env`-style `KEY=value` files.

use std::io;
use std::path::Path;

use crate::file_utils::write_private_atomic;

/// Sets `key` to `value` in the `.env`-style file at `path`. Every existing `KEY=` line is
/// replaced in place; when there is none, the pair is appended. Other lines are kept as they
/// are. The file is rewritten with owner-only permissions because it usually holds secrets.
pub fn upsert_env_var(path: &Path, key: &str, value: &str) -> io::Result<()> {
    if key.is_empty() || key.contains(['=', '\n', '\r']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "env key must be non-empty and contain no '=' or line break",
        ));
    }
    if value.contains(['\n', '\r']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "env value must not contain a line break",
        ));
    }
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let prefix = format!("{key}=");
    let assignment = format!("{prefix}{value}");
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in existing.lines() {
        if line.starts_with(&prefix) {
            lines.push(assignment.clone());
            replaced = true;
        } else {
            lines.push(line.to_owned());
        }
    }
    if !replaced {
        lines.push(assignment);
    }
    write_private_atomic(path, format!("{}\n", lines.join("\n")).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_upsert_env_var_appends_missing_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(&path, "A=1\n").unwrap();

        upsert_env_var(&path, "B", "2").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "A=1\nB=2\n");
    }

    #[test]
    fn test_upsert_env_var_replaces_existing_line_in_place() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(&path, "A=1\nB=old\nC=3\n").unwrap();

        upsert_env_var(&path, "B", "new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "A=1\nB=new\nC=3\n");
    }

    #[test]
    fn test_upsert_env_var_creates_missing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".env");

        upsert_env_var(&path, "TOKEN", "abc").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "TOKEN=abc\n");
    }

    #[test]
    fn test_upsert_env_var_rejects_malformed_keys_without_changing_the_file() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join(".env");
        fs::write(&path, "EXISTING=yes\n")?;
        for key in ["", "A=B", "A\nB", "A\rB"] {
            let err = upsert_env_var(&path, key, "new").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{key:?}");
        }
        assert_eq!(fs::read_to_string(path)?, "EXISTING=yes\n");
        Ok(())
    }

    #[test]
    fn test_upsert_env_var_preserves_non_utf8_file_on_read_error() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join(".env");
        let original = b"KEY=\xff\n";
        fs::write(&path, original)?;
        let err = upsert_env_var(&path, "KEY", "value").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path)?, original);
        Ok(())
    }

    #[test]
    fn test_upsert_env_var_rejects_newline_in_value() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".env");

        let error = upsert_env_var(&path, "A", "x\nB=evil").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_upsert_env_var_keeps_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join(".env");

        upsert_env_var(&path, "TOKEN", "abc").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
