//! Patch journal helpers.
//!
//! Before a mutating tool runs, the agent snapshots every path the tool
//! declares as affected. After the tool finishes, the agent records only paths
//! whose pre-image and post-image differ. The journal is stored in SQLite with
//! the tool call id so a session can be rolled back later.

use aurel_storage::Storage;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
pub(crate) struct SnapshotEntry {
    pub storage_path: String,
    pub fs_path: PathBuf,
    pub existed: bool,
    pub is_dir: bool,
    pub before: Option<Vec<u8>>,
    pub before_hash: Option<String>,
}

fn is_external(raw: &str) -> bool {
    let path = Path::new(raw);
    path.is_absolute()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

fn has_git_component(raw: &str) -> bool {
    Path::new(raw)
        .components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
}

fn display_rel(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root).ok().map(|rel| {
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/")
    })
}

pub(crate) fn fnv_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}")
}

fn push_missing(storage_path: String, fs_path: PathBuf, out: &mut Vec<SnapshotEntry>) {
    out.push(SnapshotEntry {
        storage_path,
        fs_path,
        existed: false,
        is_dir: false,
        before: None,
        before_hash: None,
    });
}

fn collect_entry(
    root: &Path,
    fs_path: &Path,
    storage_path: String,
    external: bool,
    out: &mut Vec<SnapshotEntry>,
) {
    let metadata = match fs::symlink_metadata(fs_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            push_missing(storage_path, fs_path.to_path_buf(), out);
            return;
        }
        Err(_) => return,
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        // Never follow a symlink while snapshotting. Mutation tools refuse
        // symlink escapes; skipping avoids reading outside the project.
        return;
    }
    if file_type.is_dir() {
        if !external {
            match fs::canonicalize(fs_path) {
                Ok(canonical) if canonical.starts_with(root) => {}
                _ => return,
            }
        }
        out.push(SnapshotEntry {
            storage_path: storage_path.clone(),
            fs_path: fs_path.to_path_buf(),
            existed: true,
            is_dir: true,
            before: None,
            before_hash: None,
        });
        let mut children: Vec<_> = match fs::read_dir(fs_path) {
            Ok(read) => read.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        };
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            let child_fs = child.path();
            let child_storage = if storage_path.is_empty() {
                name
            } else {
                format!("{storage_path}/{name}")
            };
            collect_entry(root, &child_fs, child_storage, external, out);
        }
    } else if file_type.is_file() {
        if !external {
            match fs::canonicalize(fs_path) {
                Ok(canonical) if canonical.starts_with(root) => {}
                _ => return,
            }
        }
        if let Ok(bytes) = fs::read(fs_path) {
            let hash = fnv_hash(&bytes);
            out.push(SnapshotEntry {
                storage_path,
                fs_path: fs_path.to_path_buf(),
                existed: true,
                is_dir: false,
                before: Some(bytes),
                before_hash: Some(hash),
            });
        }
    }
}

/// Snapshot the pre-images for each raw affected path. External paths are
/// skipped unless the external-directories permission was granted.
pub(crate) fn snapshot_before(
    root: &Path,
    raw_paths: &[String],
    external_allowed: bool,
) -> Vec<SnapshotEntry> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in raw_paths {
        let raw = raw.trim();
        if raw.is_empty() || has_git_component(raw) {
            continue;
        }
        let external = is_external(raw);
        if external && !external_allowed {
            continue;
        }
        let candidate = Path::new(raw);
        let fs_path = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            let mut joined = root.clone();
            for component in candidate.components() {
                match component {
                    Component::CurDir => {}
                    Component::Normal(part) => joined.push(part),
                    Component::ParentDir => {
                        if !external {
                            continue;
                        }
                        joined.push("..");
                    }
                    Component::RootDir | Component::Prefix(_) => {}
                }
            }
            joined
        };
        let storage_path = if external {
            fs_path.to_string_lossy().replace('\\', "/")
        } else {
            match display_rel(&root, &fs_path) {
                Some(rel) if !rel.is_empty() => rel,
                _ => continue,
            }
        };
        if !seen.insert(storage_path.clone()) {
            continue;
        }
        collect_entry(&root, &fs_path, storage_path, external, &mut out);
    }
    out
}

/// Compare current disk state with snapshots and store changed paths.
pub(crate) fn record_after(
    storage: &Storage,
    session_id: &str,
    tool_call_id: &str,
    entries: Vec<SnapshotEntry>,
) {
    for entry in entries {
        let after_meta = fs::symlink_metadata(&entry.fs_path).ok();
        match (entry.existed, entry.is_dir) {
            (true, true) => {
                if after_meta.map(|m| m.is_dir()).unwrap_or(false) {
                    continue;
                }
                if let Err(err) = storage.record_journal_entry(
                    session_id,
                    tool_call_id,
                    &entry.storage_path,
                    "dir_deleted",
                    None,
                    None,
                    None,
                    None,
                ) {
                    tracing::warn!(%err, "could not record directory deletion in journal");
                }
            }
            (true, false) => {
                let after = after_meta
                    .filter(|m| m.is_file())
                    .and_then(|_| fs::read(&entry.fs_path).ok());
                let before = entry.before.as_deref();
                match after {
                    Some(after_bytes) => {
                        if before == Some(after_bytes.as_slice()) {
                            continue;
                        }
                        let after_hash = fnv_hash(&after_bytes);
                        if let Err(err) = storage.record_journal_entry(
                            session_id,
                            tool_call_id,
                            &entry.storage_path,
                            "modified",
                            before,
                            Some(&after_bytes),
                            entry.before_hash.as_deref(),
                            Some(&after_hash),
                        ) {
                            tracing::warn!(%err, "could not record file modification in journal");
                        }
                    }
                    None => {
                        if let Err(err) = storage.record_journal_entry(
                            session_id,
                            tool_call_id,
                            &entry.storage_path,
                            "deleted",
                            before,
                            None,
                            entry.before_hash.as_deref(),
                            None,
                        ) {
                            tracing::warn!(%err, "could not record file deletion in journal");
                        }
                    }
                }
            }
            (false, _) => match after_meta {
                None => {}
                Some(meta) if meta.is_dir() => {
                    if let Err(err) = storage.record_journal_entry(
                        session_id,
                        tool_call_id,
                        &entry.storage_path,
                        "dir_created",
                        None,
                        None,
                        None,
                        None,
                    ) {
                        tracing::warn!(%err, "could not record directory creation in journal");
                    }
                }
                Some(meta) if meta.is_file() => {
                    if let Ok(after_bytes) = fs::read(&entry.fs_path) {
                        let after_hash = fnv_hash(&after_bytes);
                        if let Err(err) = storage.record_journal_entry(
                            session_id,
                            tool_call_id,
                            &entry.storage_path,
                            "created",
                            None,
                            Some(&after_bytes),
                            None,
                            Some(&after_hash),
                        ) {
                            tracing::warn!(%err, "could not record file creation in journal");
                        }
                    }
                }
                Some(_) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_and_record_capture_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "before").unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let session = storage
            .create_session(dir.path(), "mock", "mock-model")
            .unwrap();
        let entries = snapshot_before(dir.path(), &["a.txt".into()], false);
        std::fs::write(dir.path().join("a.txt"), "after").unwrap();
        record_after(&storage, &session.id, "call-1", entries);
        let journal = storage.list_journal_entries(&session.id, true).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].path, "a.txt");
        assert_eq!(journal[0].change_type, "modified");
        assert_eq!(journal[0].before_image.as_deref(), Some(&b"before"[..]));
        assert_eq!(journal[0].after_image.as_deref(), Some(&b"after"[..]));
        assert_eq!(journal[0].tool_call_id, "call-1");
    }

    #[test]
    fn unchanged_files_are_not_journaled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "same").unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let session = storage
            .create_session(dir.path(), "mock", "mock-model")
            .unwrap();
        let entries = snapshot_before(dir.path(), &["a.txt".into()], false);
        record_after(&storage, &session.id, "call-1", entries);
        assert!(storage
            .list_journal_entries(&session.id, true)
            .unwrap()
            .is_empty());
    }
}
