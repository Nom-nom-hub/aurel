//! Unified diff generation for the session patch journal.
//!
//! No external diff crate is used. The implementation computes a longest
//! common subsequence over lines and formats standard unified hunks with
//! three lines of context. Large inputs are bounded to avoid excessive memory.

use std::collections::BTreeMap;

const MAX_DIFF_LINES: usize = 4_000;
const CONTEXT_LINES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub change_type: String,
    pub unified: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionDiff {
    pub files: Vec<FileDiff>,
    pub unified: String,
}

impl SessionDiff {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// Build unified diff text for one file. `None` means the file did not exist
/// before or after the change.
pub fn unified_diff(path: &str, before: Option<&[u8]>, after: Option<&[u8]>) -> String {
    let before_bytes = before.unwrap_or(&[]);
    let after_bytes = after.unwrap_or(&[]);
    if before_bytes == after_bytes {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "--- {}\n",
        if before.is_some() {
            format!("a/{path}")
        } else {
            "/dev/null".into()
        }
    ));
    out.push_str(&format!(
        "+++ {}\n",
        if after.is_some() {
            format!("b/{path}")
        } else {
            "/dev/null".into()
        }
    ));

    let before_text = std::str::from_utf8(before_bytes);
    let after_text = std::str::from_utf8(after_bytes);
    let (Ok(before_text), Ok(after_text)) = (before_text, after_text) else {
        out.push_str("Binary files differ\n");
        return out;
    };
    let before_lines = split_lines(before_text);
    let after_lines = split_lines(after_text);
    if before_lines.len() > MAX_DIFF_LINES || after_lines.len() > MAX_DIFF_LINES {
        out.push_str(&format!(
            "[diff omitted: file exceeds the {MAX_DIFF_LINES}-line diff limit]\n"
        ));
        return out;
    }

    let n = before_lines.len();
    let m = after_lines.len();
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if before_lines[i] == after_lines[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(Op, Option<usize>, Option<usize>)> = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if before_lines[i] == after_lines[j] {
            ops.push((Op::Equal, Some(i), Some(j)));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push((Op::Delete, Some(i), None));
            i += 1;
        } else {
            ops.push((Op::Insert, None, Some(j)));
            j += 1;
        }
    }
    while i < n {
        ops.push((Op::Delete, Some(i), None));
        i += 1;
    }
    while j < m {
        ops.push((Op::Insert, None, Some(j)));
        j += 1;
    }

    let change_positions: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, (op, _, _))| *op != Op::Equal)
        .map(|(index, _)| index)
        .collect();
    if change_positions.is_empty() {
        return String::new();
    }
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for pos in change_positions {
        let start = pos.saturating_sub(CONTEXT_LINES);
        let end = (pos + CONTEXT_LINES + 1).min(ops.len());
        match hunks.last_mut() {
            Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
            _ => hunks.push((start, end)),
        }
    }

    for (start, end) in hunks {
        let slice = &ops[start..end];
        let mut before_start = 0usize;
        let mut after_start = 0usize;
        let mut before_count = 0usize;
        let mut after_count = 0usize;
        for (op, b, a) in &ops[..start] {
            let _ = op;
            if b.is_some() {
                before_start += 1;
            }
            if a.is_some() {
                after_start += 1;
            }
        }
        for (op, b, a) in slice {
            let _ = op;
            if b.is_some() {
                before_count += 1;
            }
            if a.is_some() {
                after_count += 1;
            }
        }
        let before_display = if before_count == 0 {
            before_start
        } else {
            before_start + 1
        };
        let after_display = if after_count == 0 {
            after_start
        } else {
            after_start + 1
        };
        out.push_str(&format!(
            "@@ -{before_display},{before_count} +{after_display},{after_count} @@\n"
        ));
        for (op, b, a) in slice {
            match op {
                Op::Equal => {
                    out.push(' ');
                    out.push_str(before_lines[b.unwrap_or(0)]);
                    out.push('\n');
                }
                Op::Delete => {
                    out.push('-');
                    out.push_str(before_lines[b.unwrap_or(0)]);
                    out.push('\n');
                }
                Op::Insert => {
                    out.push('+');
                    out.push_str(after_lines[a.unwrap_or(0)]);
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// Build the diff for all journaled, not-yet-rolled-back changes in a session.
/// The before side is the first pre-image recorded for a path; the after side
/// is the latest post-image.
pub fn session_diff_from_journal<'a>(
    entries: impl IntoIterator<Item = &'a aurel_storage::JournalEntry>,
) -> SessionDiff {
    struct Aggregate {
        change_type: String,
        before: Option<Vec<u8>>,
        after: Option<Vec<u8>>,
    }
    let mut by_path: BTreeMap<String, Aggregate> = BTreeMap::new();
    for entry in entries {
        if !matches!(
            entry.change_type.as_str(),
            "created" | "modified" | "deleted"
        ) {
            continue;
        }
        match by_path.get_mut(&entry.path) {
            Some(aggregate) => {
                aggregate.after = entry.after_image.clone();
                aggregate.change_type = entry.change_type.clone();
            }
            None => {
                by_path.insert(
                    entry.path.clone(),
                    Aggregate {
                        change_type: entry.change_type.clone(),
                        before: entry.before_image.clone(),
                        after: entry.after_image.clone(),
                    },
                );
            }
        }
    }
    let mut files = Vec::new();
    for (path, aggregate) in by_path {
        let unified = unified_diff(
            &path,
            aggregate.before.as_deref(),
            aggregate.after.as_deref(),
        );
        if !unified.is_empty() {
            files.push(FileDiff {
                path,
                change_type: aggregate.change_type,
                unified,
            });
        }
    }
    let unified = files
        .iter()
        .map(|file| file.unified.trim_end_matches('\n').to_string())
        .collect::<Vec<_>>()
        .join("\n");
    SessionDiff { files, unified }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_file_produces_unified_hunk() {
        let diff = unified_diff(
            "src/lib.rs",
            Some(b"fn a() {}\nfn b() {}\n"),
            Some(b"fn a() {}\nfn b() { }\n"),
        );
        assert!(diff.contains("--- a/src/lib.rs"));
        assert!(diff.contains("+++ b/src/lib.rs"));
        assert!(diff.contains("@@ -1,2 +1,2 @@"));
        assert!(diff.contains("-fn b() {}"));
        assert!(diff.contains("+fn b() { }"));
    }

    #[test]
    fn created_and_deleted_files_use_dev_null() {
        let created = unified_diff("new.txt", None, Some(b"hello\n"));
        assert!(created.contains("--- /dev/null"));
        assert!(created.contains("+hello"));
        let deleted = unified_diff("old.txt", Some(b"bye\n"), None);
        assert!(deleted.contains("+++ /dev/null"));
        assert!(deleted.contains("-bye"));
    }

    #[test]
    fn identical_and_binary_inputs_are_handled() {
        assert!(unified_diff("a", Some(b"x"), Some(b"x")).is_empty());
        let binary = unified_diff("a.bin", Some(&[0xff, 0xfe]), Some(&[0x00, 0xfd]));
        assert!(binary.contains("Binary files differ"));
    }

    #[test]
    fn many_changes_use_separate_hunks_with_context() {
        let before: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let mut after_lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        after_lines[0] = "changed 1".into();
        after_lines[19] = "changed 20".into();
        let after = format!("{}\n", after_lines.join("\n"));
        let diff = unified_diff("many.txt", Some(before.as_bytes()), Some(after.as_bytes()));
        assert_eq!(diff.matches("@@ -").count(), 2);
        assert!(diff.contains("-line 1"));
        assert!(diff.contains("+changed 20"));
        assert!(diff.contains(" line 2"));
    }

    #[test]
    fn journal_aggregation_uses_first_before_and_latest_after() {
        let make = |id: i64, kind: &str, before: Option<&[u8]>, after: Option<&[u8]>| {
            aurel_storage::JournalEntry {
                id,
                session_id: "s".into(),
                tool_call_id: format!("c{id}"),
                path: "a.txt".into(),
                change_type: kind.into(),
                before_image: before.map(|b| b.to_vec()),
                after_image: after.map(|b| b.to_vec()),
                before_hash: None,
                after_hash: None,
                rolled_back: false,
                created_at: String::new(),
            }
        };
        let entries = [
            make(1, "created", None, Some(b"one\n")),
            make(2, "modified", Some(b"one\n"), Some(b"two\n")),
        ];
        let session = session_diff_from_journal(entries.iter());
        assert_eq!(session.files.len(), 1);
        assert!(session.files[0].unified.contains("--- /dev/null"));
        assert!(session.files[0].unified.contains("+two"));
        assert!(!session.files[0].unified.contains("+one"));
    }
}
