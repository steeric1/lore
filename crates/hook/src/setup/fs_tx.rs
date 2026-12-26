//! Atomic file writes, Unix permission/UID helpers, and LIFO transactional rollback.
//!
//! Never creates `.bak` backup files. Temp files are written in the same parent
//! directory with tight permissions set at creation time, fsynced, and renamed
//! atomically into place.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns a path's parent directory, normalizing empty parents (like `"known_hosts"`) to `"."`.
pub fn normalized_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Generates a unique sibling temp file path in `parent`.
pub fn unique_temp_path(parent: &Path, label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".lore-tmp.{label}.{pid}.{seq}"))
}

#[cfg(unix)]
pub fn get_mode(path: &Path) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
pub fn get_mode(_path: &Path) -> io::Result<u32> {
    Ok(0o600)
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn get_uid(path: &Path) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(path)?.uid())
}

#[cfg(not(unix))]
pub fn get_uid(_path: &Path) -> io::Result<u32> {
    Ok(0)
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> io::Result<bool> {
    Ok(get_mode(path)? & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> io::Result<bool> {
    Ok(path.is_file())
}

/// Atomically writes `content` to `path` with exact Unix permission `mode`.
///
/// Writes to a newly created sibling temp file (`create_new(true)`), flushes and
/// fsyncs it, enforces `mode` (overriding process umask), and renames it over `path`.
/// Cleans up the temp file on any error.
pub fn atomic_write_file(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let parent = normalized_parent(path);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = unique_temp_path(parent, file_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode & 0o7777);
    }

    let mut file = opts.open(&tmp_path)?;

    let write_res: io::Result<()> = (|| {
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        set_mode(&tmp_path, mode)?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

/// Summary of ensuring a directory exists with an optional target mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEnsureOutcome {
    pub created: bool,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
}

#[derive(Debug)]
enum RollbackAction {
    RemoveCreatedFile(PathBuf),
    RemoveCreatedDir(PathBuf),
    RestoreFile {
        path: PathBuf,
        bytes: Vec<u8>,
        mode: u32,
    },
    RestoreMode {
        path: PathBuf,
        mode: u32,
    },
}

/// LIFO rollback guard for multi-step filesystem updates.
#[derive(Debug, Default)]
pub struct RollbackGuard {
    actions: Vec<RollbackAction>,
}

impl RollbackGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates missing directories along `dir` (recording each created dir for rollback)
    /// and optionally enforces `mode` on `dir` (recording its prior mode if changed).
    ///
    /// Never calls `set_mode` when the directory already has the requested mode,
    /// avoiding `EPERM` on shared directories owned by another UID (Scenario 3a).
    pub fn ensure_dir(&mut self, dir: &Path, mode: Option<u32>) -> io::Result<DirEnsureOutcome> {
        let existed = dir.exists();
        if existed {
            if !dir.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("path '{}' exists and is not a directory", dir.display()),
                ));
            }
            let old_mode = get_mode(dir)?;
            let mut new_mode = None;
            if let Some(target_mode) = mode
                && (old_mode & 0o7777) != (target_mode & 0o7777)
            {
                set_mode(dir, target_mode)?;
                self.actions.push(RollbackAction::RestoreMode {
                    path: dir.to_path_buf(),
                    mode: old_mode,
                });
                new_mode = Some(target_mode & 0o7777);
            }
            return Ok(DirEnsureOutcome {
                created: false,
                old_mode: Some(old_mode),
                new_mode,
            });
        }

        // Collect missing ancestor directories from innermost to outermost.
        let mut missing = Vec::new();
        let mut cursor = dir;
        while !cursor.exists() {
            if cursor.as_os_str().is_empty() {
                break;
            }
            missing.push(cursor.to_path_buf());
            match cursor.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                _ => break,
            }
        }
        // Create outermost first so LIFO rollback removes innermost first.
        missing.reverse();
        for created_dir in &missing {
            fs::create_dir(created_dir)?;
            self.actions
                .push(RollbackAction::RemoveCreatedDir(created_dir.clone()));
        }

        let new_mode = if let Some(target_mode) = mode {
            set_mode(dir, target_mode)?;
            Some(target_mode & 0o7777)
        } else {
            None
        };

        Ok(DirEnsureOutcome {
            created: true,
            old_mode: None,
            new_mode,
        })
    }

    /// Writes `content` to `path` atomically with `mode`, recording restore or delete on rollback.
    pub fn write_file_atomic(&mut self, path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
        let prior = match fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("path '{}' exists and is not a regular file", path.display()),
                    ));
                }
                let bytes = fs::read(path)?;
                let old_mode = get_mode(path)?;
                Some((bytes, old_mode))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        atomic_write_file(path, content, mode)?;

        match prior {
            Some((bytes, old_mode)) => self.actions.push(RollbackAction::RestoreFile {
                path: path.to_path_buf(),
                bytes,
                mode: old_mode,
            }),
            None => self
                .actions
                .push(RollbackAction::RemoveCreatedFile(path.to_path_buf())),
        }

        Ok(())
    }

    /// Updates `path`'s Unix mode, recording its prior mode for rollback.
    pub fn set_file_mode(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        let old_mode = get_mode(path)?;
        if (old_mode & 0o7777) == (mode & 0o7777) {
            return Ok(());
        }
        set_mode(path, mode)?;
        self.actions.push(RollbackAction::RestoreMode {
            path: path.to_path_buf(),
            mode: old_mode,
        });
        Ok(())
    }

    /// Removes regular file `path`, keeping its bytes/mode in memory for rollback.
    pub fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        let bytes = fs::read(path)?;
        let old_mode = get_mode(path)?;
        fs::remove_file(path)?;
        self.actions.push(RollbackAction::RestoreFile {
            path: path.to_path_buf(),
            bytes,
            mode: old_mode,
        });
        Ok(())
    }

    /// Records a newly created file (e.g. from `ssh-keygen` + rename) for deletion on rollback.
    pub fn record_created_file(&mut self, path: PathBuf) {
        self.actions.push(RollbackAction::RemoveCreatedFile(path));
    }

    /// Finalizes all recorded mutations so they will not be undone.
    pub fn commit(mut self) {
        self.actions.clear();
    }

    /// Replays all recorded mutations in reverse (LIFO) order, returning any undo errors.
    pub fn rollback(mut self) -> Vec<String> {
        let mut errors = Vec::new();
        while let Some(action) = self.actions.pop() {
            let res = match action {
                RollbackAction::RemoveCreatedFile(path) => match fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(format!("remove file '{}': {err}", path.display())),
                },
                RollbackAction::RemoveCreatedDir(dir) => match fs::remove_dir(&dir) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(format!("remove dir '{}': {err}", dir.display())),
                },
                RollbackAction::RestoreFile { path, bytes, mode } => {
                    atomic_write_file(&path, &bytes, mode)
                        .map_err(|err| format!("restore file '{}': {err}", path.display()))
                }
                RollbackAction::RestoreMode { path, mode } => set_mode(&path, mode)
                    .map_err(|err| format!("restore mode on '{}': {err}", path.display())),
            };
            if let Err(msg) = res {
                errors.push(msg);
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn atomic_write_sets_mode_and_leaves_no_temp_or_bak_files() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("known_hosts");
        atomic_write_file(&target, b"hello\n", 0o600).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello\n");
        #[cfg(unix)]
        assert_eq!(get_mode(&target).unwrap(), 0o600);

        atomic_write_file(&target, b"world\n", 0o644).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "world\n");
        #[cfg(unix)]
        assert_eq!(get_mode(&target).unwrap(), 0o644);

        let entries: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["known_hosts"]);
    }

    #[test]
    fn rollback_guard_undoes_dirs_modes_overwrites_created_and_deletes_in_lifo_order() {
        let tmp = TempDir::new().unwrap();

        let existing_dir = tmp.path().join("existing_ssh");
        fs::create_dir(&existing_dir).unwrap();
        set_mode(&existing_dir, 0o755).unwrap();

        let existing_file = existing_dir.join("known_hosts");
        atomic_write_file(&existing_file, b"original\n", 0o644).unwrap();

        let removed_file = tmp.path().join("removed_hook");
        atomic_write_file(&removed_file, b"#!/bin/sh\necho old\n", 0o755).unwrap();

        let nested_dir = tmp.path().join("a").join("b");
        let new_file = nested_dir.join("created");
        let external_file = nested_dir.join("keygen_out");

        let mut guard = RollbackGuard::new();
        let out = guard.ensure_dir(&existing_dir, Some(0o700)).unwrap();
        assert!(!out.created);
        assert_eq!(out.new_mode, Some(0o700));
        #[cfg(unix)]
        assert_eq!(get_mode(&existing_dir).unwrap(), 0o700);

        guard
            .write_file_atomic(&existing_file, b"modified\n", 0o600)
            .unwrap();
        guard.remove_file(&removed_file).unwrap();
        assert!(!removed_file.exists());

        let nested_out = guard.ensure_dir(&nested_dir, Some(0o1775)).unwrap();
        assert!(nested_out.created);
        #[cfg(unix)]
        assert_eq!(get_mode(&nested_dir).unwrap(), 0o1775);

        guard
            .write_file_atomic(&new_file, b"temp\n", 0o600)
            .unwrap();
        fs::write(&external_file, b"key\n").unwrap();
        guard.record_created_file(external_file.clone());

        let errs = guard.rollback();
        assert!(errs.is_empty(), "unexpected rollback errors: {errs:?}");

        assert!(!tmp.path().join("a").exists());
        assert!(!new_file.exists());
        assert!(!external_file.exists());
        assert_eq!(fs::read_to_string(&existing_file).unwrap(), "original\n");
        assert_eq!(
            fs::read_to_string(&removed_file).unwrap(),
            "#!/bin/sh\necho old\n"
        );
        #[cfg(unix)]
        {
            assert_eq!(get_mode(&existing_dir).unwrap(), 0o755);
            assert_eq!(get_mode(&existing_file).unwrap(), 0o644);
            assert_eq!(get_mode(&removed_file).unwrap(), 0o755);
        }
    }

    #[test]
    fn rollback_guard_commit_keeps_changes() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("file");
        let mut guard = RollbackGuard::new();
        guard
            .write_file_atomic(&target, b"persisted\n", 0o600)
            .unwrap();
        guard.commit();
        assert_eq!(fs::read_to_string(&target).unwrap(), "persisted\n");
    }
}
