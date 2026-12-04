use crate::error::{AppError, AppResult};
use crate::utils::{hash_file, is_safe_relative_path};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MANIFEST_FILE: &str = ".ssh-wrapper-sync.json";
const MANIFEST_VERSION: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManifestFile {
    pub size: u64,
    #[serde(default)]
    pub mtime: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub generated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub files: BTreeMap<String, ManifestFile>,
}

fn default_version() -> u8 {
    MANIFEST_VERSION
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            profile: None,
            sha: None,
            git_ref: None,
            generated_at_ms: now_ms(),
            mode: None,
            files: BTreeMap::new(),
        }
    }
}

impl Manifest {
    pub fn load(bytes: &[u8]) -> AppResult<Self> {
        let manifest: Manifest = serde_json::from_slice(bytes)
            .map_err(|error| AppError::new(format!("Failed to parse sync manifest: {}", error)))?;
        if manifest.version != MANIFEST_VERSION {
            return Err(AppError::new(format!(
                "Unsupported sync manifest version: {}",
                manifest.version
            )));
        }
        Ok(manifest)
    }

    pub fn to_bytes(&self) -> AppResult<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(AppError::from)
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.values().map(|file| file.size).sum()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl ManifestDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct GlobPattern {
    regex: Regex,
    has_slash: bool,
}

impl GlobPattern {
    pub fn new(pattern: &str) -> AppResult<Self> {
        if pattern.is_empty() {
            return Err(AppError::new("glob pattern must not be empty"));
        }
        if pattern.contains('[') || pattern.contains('{') {
            return Err(AppError::new(format!(
                "unsupported glob syntax in pattern {:?} (only '*', '**' and '?' are supported)",
                pattern
            )));
        }
        Ok(Self {
            regex: compile_glob(pattern)?,
            has_slash: pattern.contains('/'),
        })
    }

    pub fn matches(&self, path: &str) -> bool {
        if self.has_slash {
            return self.regex.is_match(path);
        }
        path.split('/').any(|segment| self.regex.is_match(segment)) || self.regex.is_match(path)
    }
}

#[derive(Debug, Clone, Default)]
pub struct GlobSet {
    patterns: Vec<GlobPattern>,
}

impl GlobSet {
    pub fn new(patterns: &[String]) -> AppResult<Self> {
        let mut compiled = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            compiled.push(GlobPattern::new(pattern)?);
        }
        Ok(Self { patterns: compiled })
    }

    pub fn matches(&self, path: &str) -> bool {
        self.patterns.iter().any(|pattern| pattern.matches(path))
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct PathFilter {
    include: Vec<GlobPattern>,
    exclude: Vec<GlobPattern>,
    pub include_is_whitelist: bool,
}

impl PathFilter {
    pub fn new(
        include: Vec<String>,
        exclude: Vec<String>,
        include_is_whitelist: bool,
    ) -> AppResult<Self> {
        Ok(Self {
            include: GlobSet::new(&include)?.patterns,
            exclude: GlobSet::new(&exclude)?.patterns,
            include_is_whitelist,
        })
    }

    pub fn keep(&self, relative: &str) -> bool {
        if relative == MANIFEST_FILE || relative.is_empty() || !is_safe_relative_path(relative) {
            return false;
        }
        if relative.split('/').any(|segment| segment == ".git") {
            return false;
        }
        let included = self.include.iter().any(|pattern| pattern.matches(relative));
        if self.include_is_whitelist {
            return included;
        }
        let excluded = self.exclude.iter().any(|pattern| pattern.matches(relative));
        included || !excluded
    }

    fn prune_dir(&self, relative: &str) -> bool {
        if self.include_is_whitelist {
            return false;
        }
        let excluded = self.exclude.iter().any(|pattern| pattern.matches(relative));
        let included = self.include.iter().any(|pattern| pattern.matches(relative));
        excluded && !included
    }
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    match GlobPattern::new(pattern) {
        Ok(compiled) => compiled.matches(path),
        Err(_) => false,
    }
}

fn compile_glob(pattern: &str) -> AppResult<Regex> {
    let mut regex = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                if index + 1 < chars.len() && chars[index + 1] == '*' {
                    if index + 2 < chars.len() && chars[index + 2] == '/' {
                        regex.push_str("(?:.*/)?");
                        index += 3;
                    } else {
                        regex.push_str(".*");
                        index += 2;
                    }
                } else {
                    regex.push_str("[^/]*");
                    index += 1;
                }
            }
            '?' => {
                regex.push_str("[^/]");
                index += 1;
            }
            other => {
                regex.push_str(&regex_syntax_escape(other));
                index += 1;
            }
        }
    }
    regex.push('$');
    Regex::new(&regex).map_err(|error| {
        AppError::new(format!(
            "Failed to compile glob pattern {:?}: {}",
            pattern, error
        ))
    })
}

fn regex_syntax_escape(ch: char) -> String {
    match ch {
        '.' | '+' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\' => {
            format!("\\{}", ch)
        }
        other => other.to_string(),
    }
}

pub fn scan_local(
    root: &Path,
    filter: &PathFilter,
    with_hash: bool,
) -> AppResult<BTreeMap<String, ManifestFile>> {
    let mut files = BTreeMap::new();
    if !root.exists() {
        return Err(AppError::new(format!(
            "Local root does not exist: {}",
            root.display()
        )));
    }
    walk_local(root, root, filter, with_hash, &mut files)?;
    Ok(files)
}

fn walk_local(
    root: &Path,
    current: &Path,
    filter: &PathFilter,
    with_hash: bool,
    files: &mut BTreeMap<String, ManifestFile>,
) -> AppResult<()> {
    let entries = fs::read_dir(current).map_err(|error| {
        AppError::new(format!(
            "Failed to read directory {}: {}",
            current.display(),
            error
        ))
    })?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let relative = relative_path(root, &path);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            if !filter.prune_dir(&relative) {
                walk_local(root, &path, filter, with_hash, files)?;
            }
        } else if metadata.is_file() && filter.keep(&relative) {
            files.insert(relative, manifest_file(&path, &metadata, with_hash)?);
        }
    }
    Ok(())
}

pub fn manifest_file(
    path: &Path,
    metadata: &fs::Metadata,
    with_hash: bool,
) -> AppResult<ManifestFile> {
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let sha256 = if with_hash {
        Some(hash_file(path)?)
    } else {
        None
    };
    Ok(ManifestFile {
        size: metadata.len(),
        mtime,
        sha256,
    })
}

pub fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|item| item.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitChanges {
    pub put: Vec<String>,
    pub deleted: Vec<String>,
    pub head: Option<String>,
}

pub fn git_changes(
    root: &Path,
    since: Option<&str>,
    all: bool,
    filter: &PathFilter,
) -> AppResult<GitChanges> {
    let mut puts = BTreeSet::new();
    let mut deletes = BTreeSet::new();
    if all {
        for path in split_nul(&git_output(root, &["ls-files", "-z"])?) {
            puts.insert(path);
        }
        for path in split_nul(&git_output(
            root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?) {
            puts.insert(path);
        }
    } else {
        if let Some(reference) = since {
            let range = format!("{}..HEAD", reference);
            for path in split_nul(&git_output(root, &["diff", "--name-only", "-z", &range])?) {
                puts.insert(path);
            }
            for path in split_nul(&git_output(
                root,
                &["diff", "--name-only", "-z", "--diff-filter=D", &range],
            )?) {
                deletes.insert(path);
            }
        }
        for path in split_nul(&git_output(root, &["diff", "--name-only", "-z", "HEAD"])?) {
            puts.insert(path);
        }
        for path in split_nul(&git_output(
            root,
            &["diff", "--name-only", "-z", "--diff-filter=D", "HEAD"],
        )?) {
            deletes.insert(path);
        }
        for path in split_nul(&git_output(
            root,
            &["diff", "--cached", "--name-only", "-z"],
        )?) {
            puts.insert(path);
        }
        for path in split_nul(&git_output(
            root,
            &["diff", "--cached", "--name-only", "-z", "--diff-filter=D"],
        )?) {
            deletes.insert(path);
        }
        for path in split_nul(&git_output(
            root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?) {
            puts.insert(path);
        }
    }

    let head = git_output(root, &["rev-parse", "--short", "HEAD"])
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .filter(|value| !value.is_empty());

    let put = puts
        .into_iter()
        .filter(|relative| filter.keep(relative))
        .filter(|relative| root.join(relative).is_file())
        .collect();
    let deleted = deletes
        .into_iter()
        .filter(|relative| filter.keep(relative))
        .collect();
    Ok(GitChanges { put, deleted, head })
}

fn git_output(root: &Path, args: &[&str]) -> AppResult<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| AppError::new(format!("Failed to run git: {}", error)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::new(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            root.display(),
            stderr.trim()
        )));
    }
    Ok(output.stdout)
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
        .map(|item| String::from_utf8_lossy(item).replace('\\', "/"))
        .collect()
}

pub fn parse_git_ls_tree(output: &str) -> BTreeMap<String, ManifestFile> {
    let mut files = BTreeMap::new();
    for line in output.lines() {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() < 4 || fields[1] != "blob" {
            continue;
        }
        let Ok(size) = fields[3].parse::<u64>() else {
            continue;
        };
        files.insert(
            path.to_string(),
            ManifestFile {
                size,
                mtime: 0,
                sha256: None,
            },
        );
    }
    files
}

pub fn git_ls_tree(root: &Path, reference: &str) -> AppResult<BTreeMap<String, ManifestFile>> {
    let output = git_output(root, &["ls-tree", "-r", "-l", reference])?;
    Ok(parse_git_ls_tree(&String::from_utf8_lossy(&output)))
}

pub fn diff_manifest(
    previous: &Manifest,
    current: &BTreeMap<String, ManifestFile>,
) -> ManifestDiff {
    let mut diff = ManifestDiff::default();
    for (path, file) in current {
        match previous.files.get(path) {
            None => diff.added.push(path.clone()),
            Some(old) if !same_file(old, file) => diff.modified.push(path.clone()),
            _ => {}
        }
    }
    for path in previous.files.keys() {
        if !current.contains_key(path) {
            diff.deleted.push(path.clone());
        }
    }
    diff
}

fn same_file(left: &ManifestFile, right: &ManifestFile) -> bool {
    if left.size != right.size {
        return false;
    }
    match (&left.sha256, &right.sha256) {
        (Some(a), Some(b)) => a == b,
        _ => mtime_matches(left.mtime, right.mtime),
    }
}

fn mtime_matches(left: u64, right: u64) -> bool {
    if left == right {
        return true;
    }
    [(left, right), (right, left)]
        .iter()
        .any(|(ms, secs)| match secs.checked_mul(1000) {
            Some(low) => *ms >= low && *ms < low + 1000,
            None => false,
        })
}

pub fn local_path(root: &Path, relative: &str) -> AppResult<PathBuf> {
    if !is_safe_relative_path(relative) {
        return Err(AppError::new(format!("Unsafe relative path: {}", relative)));
    }
    Ok(root.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn glob_matches_segments_and_subpaths() {
        assert!(glob_match("target", "target"));
        assert!(glob_match("target", "a/target/b"));
        assert!(glob_match("**/*.toml", "Cargo.toml"));
        assert!(glob_match("**/*.toml", "a/b/Cargo.toml"));
        assert!(!glob_match("**/*.toml", "a/b/main.rs"));
        assert!(glob_match("src/**", "src/a/b.rs"));
        assert!(!glob_match("src/**", "other/a.rs"));
        assert!(!glob_match("", "anything"));
    }

    #[test]
    fn filter_rejects_invalid_or_unsupported_globs() {
        assert!(PathFilter::new(vec!["[".to_string()], Vec::new(), false).is_err());
        assert!(PathFilter::new(Vec::new(), vec!["a{b".to_string()], false).is_err());
        assert!(PathFilter::new(vec![String::new()], Vec::new(), false).is_err());
        let filter = PathFilter::new(vec!["src/**".to_string()], Vec::new(), false).unwrap();
        assert!(filter.keep("src/a/b.rs"));
    }

    #[test]
    fn globset_compiles_once_and_matches_any_pattern() {
        let set = GlobSet::new(&["*.so".to_string(), "lib/**".to_string()]).unwrap();
        assert!(set.matches("a/b.so"));
        assert!(set.matches("lib/x/y"));
        assert!(!set.matches("lib.h"));
        assert!(GlobSet::default().is_empty());
        assert!(!GlobSet::default().matches("anything"));
    }

    #[test]
    fn scan_local_respects_excludes_and_builtins() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::write(dir.path().join("src/main.rs"), b"fn main() {}").unwrap();
        fs::write(dir.path().join("target/debug/app"), b"bin").unwrap();
        fs::write(dir.path().join(".git"), b"gitdir").unwrap();
        fs::write(dir.path().join(MANIFEST_FILE), b"{}").unwrap();

        let filter = PathFilter::new(Vec::new(), vec!["target".to_string()], false).unwrap();
        let files = scan_local(dir.path(), &filter, false).unwrap();
        assert!(files.contains_key("src/main.rs"));
        assert!(!files.contains_key("target/debug/app"));
        assert!(!files.contains_key(".git"));
        assert!(!files.contains_key(MANIFEST_FILE));
    }

    #[test]
    fn whitelist_include_only_keeps_matches() {
        let filter = PathFilter::new(vec!["*.so".to_string()], Vec::new(), true).unwrap();
        assert!(filter.keep("lib/a.so"));
        assert!(!filter.keep("lib/a.h"));
    }

    #[test]
    fn diff_reports_added_modified_deleted() {
        let mut previous = Manifest::default();
        previous.files.insert(
            "a".to_string(),
            ManifestFile {
                size: 1,
                mtime: 1,
                sha256: None,
            },
        );
        previous.files.insert(
            "b".to_string(),
            ManifestFile {
                size: 2,
                mtime: 1,
                sha256: None,
            },
        );
        let mut current = BTreeMap::new();
        current.insert(
            "a".to_string(),
            ManifestFile {
                size: 9,
                mtime: 1,
                sha256: None,
            },
        );
        current.insert(
            "c".to_string(),
            ManifestFile {
                size: 3,
                mtime: 1,
                sha256: None,
            },
        );
        let diff = diff_manifest(&previous, &current);
        assert_eq!(diff.modified, vec!["a"]);
        assert_eq!(diff.added, vec!["c"]);
        assert_eq!(diff.deleted, vec!["b"]);
    }

    #[test]
    fn mtime_matches_supports_legacy_second_precision() {
        assert!(mtime_matches(1_764_300_000_123, 1_764_300_000_123));
        assert!(mtime_matches(1_764_300_000_123, 1_764_300_000));
        assert!(mtime_matches(1_764_300_000, 1_764_300_000_123));
        assert!(mtime_matches(1_764_300_000, 1_764_300_000));
        assert!(mtime_matches(0, 0));
        assert!(!mtime_matches(1_764_300_000_100, 1_764_300_000_900));
        assert!(!mtime_matches(1_764_300_000, 1_764_300_001));
        assert!(!mtime_matches(0, 1_764_300_000_123));
    }

    #[test]
    fn parses_git_ls_tree_output() {
        let output = "100644 blob abcdef 12\tsrc/main.rs\n160000 commit deadbeef -\tsub\n";
        let files = parse_git_ls_tree(output);
        assert_eq!(files.get("src/main.rs").unwrap().size, 12);
        assert!(!files.contains_key("sub"));
    }
}
