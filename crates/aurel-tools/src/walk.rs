//! Deterministic project walking with a small `.gitignore` implementation.
//!
//! No external crates are used. The matcher supports comments, blank lines,
//! negation, directory-only rules, anchoring with a leading `/`, and `*`,
//! `**`, and `?` wildcards. The walker never follows symlinks.

use std::fs;
use std::io::Read;
use std::path::Path;

pub const IGNORED_DIRS: [&str; 12] = [
    ".git",
    ".aurel",
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".next",
    "vendor",
];

const MAX_SCAN_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkedFile {
    pub rel_path: String,
    pub size: u64,
    pub language: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IgnoreRule {
    base: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl IgnoreRule {
    fn parse(base: &str, raw: &str) -> Option<Self> {
        let mut line = raw.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            return None;
        }
        let mut negated = false;
        if let Some(rest) = line.strip_prefix('!') {
            negated = true;
            line = rest;
        } else if let Some(rest) = line.strip_prefix("\\#") {
            line = &raw[1..];
            let _ = rest;
        } else if let Some(rest) = line.strip_prefix("\\!") {
            line = &raw[1..];
            let _ = rest;
        }
        let mut pattern = line.trim().to_string();
        if pattern.is_empty() {
            return None;
        }
        let dir_only = pattern.ends_with('/');
        if dir_only {
            pattern.pop();
        }
        let anchored = pattern.starts_with('/');
        if anchored {
            pattern.remove(0);
        }
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            base: base.to_string(),
            pattern,
            negated,
            dir_only,
            anchored,
        })
    }

    fn matches(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let candidate = if self.base.is_empty() {
            rel_path
        } else {
            match rel_path.strip_prefix(&self.base) {
                Some(rest) => rest.strip_prefix('/').unwrap_or(rest),
                None => return false,
            }
        };
        if self.anchored || self.pattern.contains('/') {
            return glob_match(&self.pattern, candidate);
        }
        // A pattern without a slash matches the basename at any depth under
        // its `.gitignore` directory.
        let basename = candidate.rsplit('/').next().unwrap_or(candidate);
        glob_match(&self.pattern, basename)
    }
}

#[derive(Clone, Debug, Default)]
struct IgnoreRules {
    rules: Vec<IgnoreRule>,
}

impl IgnoreRules {
    fn load_dir(&self, dir: &Path, base_rel: &str) -> Self {
        let mut next = self.clone();
        let path = dir.join(".gitignore");
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some(rule) = IgnoreRule::parse(base_rel, line) {
                    next.rules.push(rule);
                }
            }
        }
        next
    }

    fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches(rel_path, is_dir) {
                ignored = !rule.negated;
            }
            // A directory rule also ignores descendants when matched against
            // an ancestor component. Directories are checked before descent,
            // so this mainly covers explicit checks of files.
            if !ignored && !is_dir {
                let mut prefix = String::new();
                let parts: Vec<&str> = rel_path.split('/').collect();
                for part in &parts[..parts.len().saturating_sub(1)] {
                    if !prefix.is_empty() {
                        prefix.push('/');
                    }
                    prefix.push_str(part);
                    if rule.matches(&prefix, true) {
                        ignored = !rule.negated;
                    }
                }
            }
        }
        ignored
    }
}

/// Match a path pattern using `*` (within one segment), `**` (zero or more
/// segments), and `?` (one character within a segment).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat_segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&pat_segments, &path_segments)
}

fn match_segments(pattern: &[&str], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        if match_segments(&pattern[1..], path) {
            return true;
        }
        for skip in 1..=path.len() {
            if match_segments(&pattern[1..], &path[skip..]) {
                return true;
            }
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    if !wildcard_segment(pattern[0], path[0]) {
        return false;
    }
    match_segments(&pattern[1..], &path[1..])
}

fn wildcard_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                ch => dp[i - 1][j - 1] && ch == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// Detect binary files conservatively by scanning the first 8 KiB for a NUL
/// byte or invalid UTF-8 at the sample boundary.
pub fn is_binary_file(path: &Path) -> bool {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut sample = vec![0u8; 8192];
    let read = match file.read(&mut sample) {
        Ok(read) => read,
        Err(_) => return false,
    };
    sample.truncate(read);
    if sample.contains(&0) {
        return true;
    }
    match std::str::from_utf8(&sample) {
        Ok(_) => false,
        Err(err) => {
            // A multi-byte character cut at the sample boundary is still text.
            err.error_len().is_some()
        }
    }
}

/// Collect project files in stable sorted order. Symlinks are skipped, as are
/// ignored directories, `.gitignore` matches, binary files, and files larger
/// than 2 MiB.
pub fn collect_project_files(root: &Path, max_files: usize) -> Vec<WalkedFile> {
    if max_files == 0 {
        return Vec::new();
    }
    let mut files = Vec::new();
    let rules = IgnoreRules::default();
    walk_dir(root, root, "", &rules, max_files, &mut files);
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    files.truncate(max_files);
    files
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    rel_dir: &str,
    parent_rules: &IgnoreRules,
    max_files: usize,
    out: &mut Vec<WalkedFile>,
) {
    if out.len() >= max_files {
        return;
    }
    let rules = parent_rules.load_dir(dir, rel_dir);
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(_) => return,
    };
    let mut entries: Vec<_> = read.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= max_files {
            return;
        }
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let rel_path = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{rel_dir}/{name}")
        };
        let path = entry.path();
        if file_type.is_dir() {
            if IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            if rules.is_ignored(&rel_path, true) {
                continue;
            }
            walk_dir(root, &path, &rel_path, &rules, max_files, out);
        } else if file_type.is_file() {
            if rules.is_ignored(&rel_path, false) {
                continue;
            }
            let size = match entry.metadata() {
                Ok(meta) => meta.len(),
                Err(_) => continue,
            };
            if size > MAX_SCAN_BYTES {
                continue;
            }
            if is_binary_file(&path) {
                continue;
            }
            let _ = root;
            out.push(WalkedFile {
                rel_path: rel_path.clone(),
                size,
                language: language_for_path(&rel_path),
            });
        }
    }
}

/// Best-effort language label from a file extension or well-known file name.
pub fn language_for_path(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower_name = name.to_ascii_lowercase();
    match lower_name.as_str() {
        "cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "poetry.lock" => {
            return "Lockfile".into()
        }
        "makefile" | "gnumakefile" => return "Makefile".into(),
        "dockerfile" => return "Dockerfile".into(),
        ".gitignore" => return "Gitignore".into(),
        _ => {}
    }
    let ext = lower_name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .unwrap_or("");
    let language = match ext {
        "rs" => "Rust",
        "py" | "pyi" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" => "TypeScript",
        "tsx" => "TypeScript JSX",
        "jsx" => "JavaScript JSX",
        "go" => "Go",
        "java" => "Java",
        "rb" => "Ruby",
        "php" => "PHP",
        "c" => "C",
        "h" => "C header",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => "C++",
        "cs" => "C#",
        "swift" => "Swift",
        "kt" | "kts" => "Kotlin",
        "sh" | "bash" | "zsh" => "Shell",
        "ps1" | "psm1" => "PowerShell",
        "bat" | "cmd" => "Batch",
        "toml" => "TOML",
        "json" => "JSON",
        "yaml" | "yml" => "YAML",
        "md" | "markdown" => "Markdown",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "sql" => "SQL",
        "xml" => "XML",
        "txt" => "Text",
        "lock" => "Lockfile",
        "proto" => "Protocol Buffers",
        "lua" => "Lua",
        "dart" => "Dart",
        "ex" | "exs" => "Elixir",
        "hs" => "Haskell",
        "scala" => "Scala",
        "zig" => "Zig",
        _ => "Other",
    };
    language.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn glob_matching_handles_double_star_and_segments() {
        assert!(glob_match("**/*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "main.rs"));
        assert!(glob_match("src/*.txt", "src/a.txt"));
        assert!(!glob_match("src/*.txt", "src/nested/a.txt"));
        assert!(glob_match("src/**/*.txt", "src/nested/deep/a.txt"));
        assert!(glob_match("src/**/*.txt", "src/a.txt"));
        assert!(glob_match("?.md", "a.md"));
        assert!(!glob_match("?.md", "ab.md"));
        assert!(glob_match("a*b", "axxxb"));
        assert!(!glob_match("a*b", "ax/b"));
    }

    #[test]
    fn gitignore_rules_respect_negation_dir_only_and_anchor() {
        let rule = |line: &str| IgnoreRule::parse("", line).unwrap();
        let ignored = rule("*.log");
        assert!(ignored.matches("debug.log", false));
        assert!(ignored.matches("logs/debug.log", false));
        assert!(!ignored.matches("main.rs", false));

        let negated = rule("!keep.log");
        assert!(negated.negated);
        assert!(negated.matches("keep.log", false));

        let dir_only = rule("build/");
        assert!(dir_only.matches("build", true));
        assert!(!dir_only.matches("build", false));

        let anchored = rule("/root.txt");
        assert!(anchored.matches("root.txt", false));
        assert!(!anchored.matches("sub/root.txt", false));
    }

    #[test]
    fn walker_respects_gitignore_negation_nested_rules_and_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            ".gitignore",
            "*.log\n!keep.log\n/only-root.txt\nbuild/\n",
        );
        write(root, "src/main.rs", "fn main() {}\n");
        write(root, "debug.log", "x");
        write(root, "keep.log", "x");
        write(root, "only-root.txt", "x");
        write(root, "sub/only-root.txt", "keep");
        write(root, "src/nested/.gitignore", "secret.txt\n");
        write(root, "src/nested/secret.txt", "hidden");
        write(root, "src/nested/code.py", "print('hi')\n");
        write(root, "target/junk.rs", "junk");
        write(root, "node_modules/pkg/index.js", "junk");
        write(root, ".git/config", "junk");
        let binary = root.join("image.bin");
        fs::write(&binary, [0u8, 1, 2, 3]).unwrap();

        let files = collect_project_files(root, 100);
        let paths: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"keep.log"));
        assert!(paths.contains(&"sub/only-root.txt"));
        assert!(paths.contains(&"src/nested/code.py"));
        assert!(!paths.contains(&"debug.log"));
        assert!(!paths.contains(&"only-root.txt"));
        assert!(!paths.contains(&"src/nested/secret.txt"));
        assert!(!paths.iter().any(|p| p.starts_with("target/")));
        assert!(!paths.iter().any(|p| p.starts_with("node_modules/")));
        assert!(!paths.iter().any(|p| p.starts_with(".git/")));
        assert!(!paths.contains(&"image.bin"));

        let main = files.iter().find(|f| f.rel_path == "src/main.rs").unwrap();
        assert_eq!(main.language, "Rust");
        assert_eq!(main.size, 13);
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn walker_respects_max_files_and_ignores_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..10 {
            write(root, &format!("f{i}.txt"), "x");
        }
        assert_eq!(collect_project_files(root, 3).len(), 3);
        assert_eq!(collect_project_files(root, 0).len(), 0);

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret.txt"), "secret").unwrap();
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("link.txt"))
                .unwrap();
            let files = collect_project_files(root, 100);
            assert!(!files.iter().any(|f| f.rel_path == "link.txt"));
        }
    }

    #[test]
    fn language_detection_covers_common_files() {
        assert_eq!(language_for_path("src/lib.rs"), "Rust");
        assert_eq!(language_for_path("windows/run.ps1"), "PowerShell");
        assert_eq!(language_for_path("scripts/setup.cmd"), "Batch");
        assert_eq!(language_for_path("Cargo.lock"), "Lockfile");
        assert_eq!(language_for_path("README.md"), "Markdown");
        assert_eq!(language_for_path("Makefile"), "Makefile");
        assert_eq!(language_for_path("file.unknown"), "Other");
        let _ = PathBuf::new();
    }
}
