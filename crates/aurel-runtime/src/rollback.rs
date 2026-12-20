//! Session rollback from the patch journal.

use aurel_storage::{JournalEntry, Storage, StorageError};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// What a rollback changed on disk.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RollbackReport {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
}

impl RollbackReport {
    pub fn summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Rolled back: {} restored, {} removed, {} skipped, {} error(s).",
            self.restored.len(),
            self.removed.len(),
            self.skipped.len(),
            self.errors.len()
        ));
        for path in &self.restored {
            out.push_str(&format!("\n  restored {path}"));
        }
        for path in &self.removed {
            out.push_str(&format!("\n  removed {path}"));
        }
        for path in &self.skipped {
            out.push_str(&format!("\n  skipped {path}"));
        }
        for error in &self.errors {
            out.push_str(&format!("\n  error: {error}"));
        }
        out
    }
}

fn safe_relative_path(raw: &str) -> Option<PathBuf> {
    if raw.trim().is_empty() {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if part == ".git" {
                    return None;
                }
                out.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Confirm the nearest existing ancestor resolves inside `root`, preventing a
/// symlinked directory from redirecting rollback writes outside the project.
fn checked_target(root: &Path, rel: &Path) -> Result<PathBuf, String> {
    let mut ancestor = root.join(rel);
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if fs::symlink_metadata(&ancestor).is_ok() {
            break;
        }
        let Some(name) = ancestor.file_name().map(|n| n.to_os_string()) else {
            return Err("invalid rollback path".into());
        };
        suffix.push(name);
        match ancestor.parent() {
            Some(parent) => ancestor = parent.to_path_buf(),
            None => return Err("invalid rollback path".into()),
        }
    }
    let canonical_ancestor =
        fs::canonicalize(&ancestor).map_err(|err| format!("could not resolve path: {err}"))?;
    if !canonical_ancestor.starts_with(root) {
        return Err("path escapes the project root".into());
    }
    let mut target = canonical_ancestor;
    for part in suffix.iter().rev() {
        target.push(part);
    }
    Ok(target)
}

fn apply_entry(root: &Path, entry: &JournalEntry, report: &mut RollbackReport) -> bool {
    let Some(rel) = safe_relative_path(&entry.path) else {
        report
            .skipped
            .push(format!("{} (outside project or unsafe)", entry.path));
        return true;
    };
    let target = match checked_target(root, &rel) {
        Ok(target) => target,
        Err(err) => {
            report.skipped.push(format!("{} ({err})", entry.path));
            return !(entry.change_type == "dir_created" || entry.change_type == "modified");
        }
    };
    match entry.change_type.as_str() {
        "created" => match fs::symlink_metadata(&target) {
            Ok(_) => match fs::remove_file(&target) {
                Ok(()) => report.removed.push(entry.path.clone()),
                Err(err) => {
                    report
                        .errors
                        .push(format!("{}: could not remove: {err}", entry.path));
                    return false;
                }
            },
            Err(_) => report
                .skipped
                .push(format!("{} (already absent)", entry.path)),
        },
        "modified" | "deleted" => {
            let Some(before) = entry.before_image.as_deref() else {
                report
                    .skipped
                    .push(format!("{} (no pre-image stored)", entry.path));
                return false;
            };
            if let Some(parent) = target.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    report
                        .errors
                        .push(format!("{}: could not create parent: {err}", entry.path));
                    return false;
                }
            }
            match fs::write(&target, before) {
                Ok(()) => report.restored.push(entry.path.clone()),
                Err(err) => {
                    report
                        .errors
                        .push(format!("{}: could not restore: {err}", entry.path));
                    return false;
                }
            }
            return true;
        }
        "dir_created" => match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => match fs::remove_dir(&target) {
                Ok(()) => report.removed.push(entry.path.clone()),
                Err(err) => {
                    report
                        .skipped
                        .push(format!("{} (directory not empty: {err})", entry.path));
                }
            },
            Ok(_) => report
                .skipped
                .push(format!("{} (not a directory)", entry.path)),
            Err(_) => report
                .skipped
                .push(format!("{} (already absent)", entry.path)),
        },
        "dir_deleted" => {
            if target.is_dir() {
                report
                    .skipped
                    .push(format!("{} (directory already exists)", entry.path));
            } else {
                match fs::create_dir_all(&target) {
                    Ok(()) => report.restored.push(entry.path.clone()),
                    Err(err) => {
                        report.errors.push(format!(
                            "{}: could not recreate directory: {err}",
                            entry.path
                        ));
                        return false;
                    }
                }
            }
        }
        other => {
            report
                .skipped
                .push(format!("{} (unknown change type '{other}')", entry.path));
            return false;
        }
    }
    true
}

/// Roll back all unrolled journal entries for `session_id` in reverse order.
/// External paths are refused. Entries that roll back successfully are marked
/// so a second rollback does not repeat them.
pub fn rollback_session_changes(
    storage: &Storage,
    session_id: &str,
    project_root: &Path,
) -> Result<RollbackReport, StorageError> {
    let root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let entries = storage.list_journal_entries(session_id, true)?;
    let mut report = RollbackReport::default();
    let mut done_ids = Vec::new();
    for entry in entries.iter().rev() {
        if apply_entry(&root, entry, &mut report) {
            done_ids.push(entry.id);
        }
    }
    if !done_ids.is_empty() {
        storage.mark_journal_rolled_back(&done_ids)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_paths_reject_escapes_and_git() {
        assert!(safe_relative_path("src/main.rs").is_some());
        assert!(safe_relative_path("../outside.txt").is_none());
        assert!(safe_relative_path("/etc/passwd").is_none());
        assert!(safe_relative_path(".git/config").is_none());
        assert!(safe_relative_path("").is_none());
    }

    #[test]
    fn rollback_restores_modified_removes_created_and_recreates_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("keep.txt"), "original").unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let session = storage.create_session(&root, "mock", "mock-model").unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c1",
                "keep.txt",
                "modified",
                Some(b"original"),
                Some(b"changed"),
                None,
                None,
            )
            .unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c2",
                "new.txt",
                "created",
                None,
                Some(b"new"),
                None,
                None,
            )
            .unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c3",
                "gone.txt",
                "deleted",
                Some(b"deleted content"),
                None,
                None,
                None,
            )
            .unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c4",
                "newdir",
                "dir_created",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        std::fs::write(root.join("keep.txt"), "changed").unwrap();
        std::fs::write(root.join("new.txt"), "new").unwrap();
        std::fs::create_dir(root.join("newdir")).unwrap();

        let report = rollback_session_changes(&storage, &session.id, &root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("keep.txt")).unwrap(),
            "original"
        );
        assert!(!root.join("new.txt").exists());
        assert!(!root.join("newdir").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("gone.txt")).unwrap(),
            "deleted content"
        );
        assert_eq!(report.restored.len(), 2);
        assert_eq!(report.removed.len(), 2);
        assert!(storage
            .list_journal_entries(&session.id, true)
            .unwrap()
            .is_empty());
        // A second rollback is a no-op.
        let second = rollback_session_changes(&storage, &session.id, &root).unwrap();
        assert!(second.restored.is_empty());
        assert!(second.removed.is_empty());
    }

    #[test]
    fn rollback_refuses_external_and_traversal_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let session = storage.create_session(&root, "mock", "mock-model").unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c1",
                "../outside.txt",
                "modified",
                Some(b"x"),
                Some(b"y"),
                None,
                None,
            )
            .unwrap();
        storage
            .record_journal_entry(
                &session.id,
                "c2",
                "/tmp/aurel-outside.txt",
                "modified",
                Some(b"x"),
                Some(b"y"),
                None,
                None,
            )
            .unwrap();
        let report = rollback_session_changes(&storage, &session.id, &root).unwrap();
        assert!(report.restored.is_empty());
        assert_eq!(report.skipped.len(), 2);
    }
}
