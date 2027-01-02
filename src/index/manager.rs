//! Index manager - Core indexing and search logic

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use bincode::Options;
use encoding_rs::{GB18030, GBK, UTF_8, WINDOWS_1252};
use futures::stream::{FuturesUnordered, StreamExt};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rayon::prelude::*;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::bce_http;
use crate::config::Config;
use crate::http_logger::{self, HttpRequestLog, HttpResponseLog};
use crate::strategy::{AdaptiveStrategy, ErrorType};
use crate::utils::path_normalizer::{normalize_path, normalize_relative_path, RuntimeEnv};
use crate::utils::project_detector::{
    get_index_file_path, is_inside_git_repo, is_unknown_field_rejection,
    note_search_v2_unsupported, note_workspace_meta_unsupported, server_caps, workspace_report_for,
    GitMeta,
};
use crate::USER_AGENT;

/// Maximum blob size in bytes (128KB, aligned with official augment.mjs)
const MAX_BLOB_SIZE: usize = 128 * 1024;

/// Maximum batch size in bytes (1MB, aligned with official augment.mjs)
const MAX_BATCH_SIZE: usize = 1024 * 1024;

/// Longest a 429 is waited out. The per-minute limit ends within this; the daily
/// quota asks to wait until midnight, which fails the upload instead.
const MAX_RATE_LIMIT_WAIT_SECS: u64 = 60;

/// Maximum index size in bytes (256MB)
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total size of indexable project files (250MB).
/// The backend rejects projects larger than this, so we skip uploading
/// entirely and surface a clear notice to the AI model instead.
pub const MAX_PROJECT_BYTES: u64 = 250 * 1024 * 1024;

/// Below this many new blobs the missing-blob probe is skipped: a handful of
/// edited files is new content by definition and the round trip would only
/// add latency to the search that triggered the round.
const MISSING_PROBE_MIN_BLOBS: usize = 16;

/// Maximum blob names per `/blobs/missing` probe request.
/// Server enforces a 50,000 limit; 20,000 keeps payloads compact (~1.3MB)
/// while leaving ample headroom.
const MISSING_PROBE_BATCH_SIZE: usize = 20_000;

/// Maximum persisted checkpoint file size in bytes (64MB)
const MAX_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;

/// Current checkpoint cache format version
const CURRENT_CHECKPOINT_VERSION: u32 = 1;

/// Directory names skipped wholesale (exact match, case-insensitive).
/// Kept in sync with the server's `toolDirSkip`: the server never chunks or
/// retrieves these, so uploading them only burns quota.
const SKIP_DIR_NAMES: &[&str] = &[
    ".claude",
    ".cursor",
    ".windsurf",
    ".trae",
    ".roo",
    ".idea",
    ".vscode",
    ".vs",
    ".fleet",
    ".zed",
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "__pycache__",
    "site-packages",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
];

/// Whether a directory below the project root must be skipped without
/// descending into it. Runs before `.gitignore` / `.bceignore`, so negation
/// rules such as `!.claude/` cannot re-include it.
pub(crate) fn is_skipped_dir(path: &Path, project_root: &Path) -> bool {
    // The workspace root's own .git does not count
    if path == project_root {
        return false;
    }
    // Nested worktree or sub-clone (.git as file or directory): covers
    // .claude/worktrees/*, .worktrees/*, hand-made worktrees and sub-clones
    if path.join(".git").exists() {
        return true;
    }
    // Python virtualenv under any name (.venv-fetch, env, ...)
    if path.join("pyvenv.cfg").is_file() {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| SKIP_DIR_NAMES.iter().any(|d| name.eq_ignore_ascii_case(d)))
}

/// Whether a path lies below a directory the scan does not enter: a hard-skipped
/// one or a symbolic link, which may lead out of the project.
pub(crate) fn has_skipped_ancestor(abs_path: &Path, project_root: &Path) -> bool {
    let mut cur = abs_path.parent();
    while let Some(dir) = cur {
        if dir == project_root || !dir.starts_with(project_root) {
            break;
        }
        if is_skipped_dir(dir, project_root) || dir.is_symlink() {
            return true;
        }
        cur = dir.parent();
    }
    false
}

/// Fast path-only check (no filesystem I/O) used inside the OS file-watcher
/// callback to immediately drop noise from `.bce-tool` and hard-skipped
/// directories (such as `.git`, `node_modules`, `__pycache__`).
pub(crate) fn is_hard_skipped_relative_path(rel_path: &Path) -> bool {
    for comp in rel_path.components() {
        if let Some(name) = comp.as_os_str().to_str() {
            if name.eq_ignore_ascii_case(".bce-tool")
                || SKIP_DIR_NAMES.iter().any(|d| name.eq_ignore_ascii_case(d))
            {
                return true;
            }
        }
    }
    false
}

/// Hierarchical `.gitignore` / `.bceignore` rule cache keyed by directory
/// relative to `project_root` (`""` for root, `"a/b"` for subdirectories).
///
/// Within each directory, `.bceignore` is added after `.gitignore` so
/// `.bceignore` rules override `.gitignore` (including `!` negations).
/// Across directories, deeper rules take precedence over ancestor rules.
pub(crate) struct HierarchicalIgnore {
    project_root: PathBuf,
    /// `None` value records that the directory was checked and has no ignore files.
    dirs: HashMap<String, Option<Gitignore>>,
}

impl HierarchicalIgnore {
    pub(crate) fn new(project_root: PathBuf) -> Self {
        let mut this = Self {
            project_root,
            dirs: HashMap::new(),
        };
        this.load_dir_rel("");
        this
    }

    /// Ensure ignore files for `abs_dir` have been loaded into the cache.
    pub(crate) fn load_dir(&mut self, abs_dir: &Path) {
        let Ok(rel) = abs_dir.strip_prefix(&self.project_root) else {
            return;
        };
        let rel_key = normalize_relative_path(&rel.to_string_lossy());
        self.load_dir_rel(&rel_key);
    }

    /// Ensure ignore files for `project_root` and every ancestor directory
    /// between `project_root` and `abs_path` are loaded.
    pub(crate) fn ensure_ancestors_loaded(&mut self, abs_path: &Path) {
        let Ok(rel) = abs_path.strip_prefix(&self.project_root) else {
            return;
        };
        self.load_dir_rel("");
        let mut acc = String::new();
        if let Some(parent) = rel.parent() {
            for comp in parent.components() {
                let seg = comp.as_os_str().to_string_lossy();
                if seg.is_empty() {
                    continue;
                }
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(&seg);
                self.load_dir_rel(&acc);
            }
        }
    }

    fn load_dir_rel(&mut self, rel_dir: &str) {
        if self.dirs.contains_key(rel_dir) {
            return;
        }
        let abs_dir = if rel_dir.is_empty() {
            self.project_root.clone()
        } else {
            self.project_root.join(rel_dir)
        };
        let gi = build_dir_ignore_rules(&abs_dir);
        self.dirs.insert(rel_dir.to_string(), gi);
    }

    /// Check whether `rel_path` (normalized forward-slash relative path) is
    /// ignored by any loaded directory rule from deepest ancestor up to root.
    fn is_entry_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        // Walk candidate rule directories from deepest parent up to root "".
        let mut dir_opt = match rel_path.rfind('/') {
            Some(idx) => Some(&rel_path[..idx]),
            None => Some(""),
        };

        while let Some(dir) = dir_opt {
            if let Some(Some(gi)) = self.dirs.get(dir) {
                let rel_to_dir = if dir.is_empty() {
                    rel_path
                } else {
                    &rel_path[dir.len() + 1..]
                };
                let m = gi.matched(rel_to_dir, is_dir);
                if m.is_ignore() {
                    return true;
                }
                if m.is_whitelist() {
                    return false;
                }
            }

            if dir.is_empty() {
                dir_opt = None;
            } else {
                dir_opt = match dir.rfind('/') {
                    Some(idx) => Some(&dir[..idx]),
                    None => Some(""),
                };
            }
        }
        false
    }

    /// Check whether `rel_path` or any of its ancestor directories is ignored.
    /// Checking ancestors is essential for single-path watcher checks where
    /// parent directories were not pruned by a tree walk.
    pub(crate) fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        if rel_path.is_empty() {
            return false;
        }
        // Check each strict ancestor directory from shallowest to deepest
        for (idx, ch) in rel_path.char_indices() {
            if ch == '/' && self.is_entry_ignored(&rel_path[..idx], true) {
                return true;
            }
        }
        self.is_entry_ignored(rel_path, is_dir)
    }
}

fn build_dir_ignore_rules(abs_dir: &Path) -> Option<Gitignore> {
    let ignore_files = [".gitignore", ".bceignore"];
    let paths: Vec<_> = ignore_files
        .iter()
        .map(|f| abs_dir.join(f))
        .filter(|p| p.is_file())
        .collect();

    if paths.is_empty() {
        return None;
    }

    let mut builder = GitignoreBuilder::new(abs_dir);
    for path in &paths {
        if let Some(err) = builder.add(path) {
            warn!(
                "Error parsing {} (continuing with valid patterns): {}",
                path.display(),
                err
            );
        }
    }
    match builder.build() {
        Ok(gi) => Some(gi),
        Err(err) => {
            warn!("Failed to build ignore rules for {:?}: {}", abs_dir, err);
            None
        }
    }
}

/// AI-facing notice returned when the project's indexable content exceeds
/// `MAX_PROJECT_BYTES`, so the model understands why the tool is unavailable
/// and can explain it to the user instead of retrying blindly.
pub fn project_too_large_notice(path: &Path, total_bytes: u64) -> String {
    format!(
        "TOOL UNAVAILABLE: project at '{}' is too large to index: {:.1} MB of indexable files \
         exceeds the {} MB server-side limit.\n\
         Index upload has been skipped because the backend rejects projects over this size.\n\
         Please inform the user: this project exceeds the size limit, so codebase search and \
         prompt enhancement cannot be used here.\n\
         Suggested fixes: exclude large or generated directories (build artifacts, datasets, \
         vendored dependencies) via .gitignore or .bceignore in the project root, then retry.\n\
         Do not retry this tool until the indexable size has been reduced.",
        path.display(),
        total_bytes as f64 / (1024.0 * 1024.0),
        MAX_PROJECT_BYTES / (1024 * 1024)
    )
}

/// Current index format version
// v3: dropped the project_name field (now reported per-search instead of
// persisted). The index is bincode (not self-describing), so any layout
// change MUST bump this version — stale caches would otherwise deserialize
// misaligned.
const CURRENT_INDEX_VERSION: u32 = 3;

/// Generate a unique request ID
fn generate_request_id() -> String {
    Uuid::new_v4().to_string()
}

/// Blob data structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blob {
    pub path: String,
    pub content: String,
}

/// Index data structure (v3 format: mtime support, no persisted project name)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexData {
    /// Index format version
    pub version: u32,
    /// Configuration fingerprint for detecting chunking config changes
    pub config_hash: String,
    /// File entries, key is normalized relative path (forward slashes)
    pub entries: HashMap<String, FileEntry>,
}

impl IndexData {
    /// Get all blob hashes from all entries
    pub fn get_all_blob_hashes(&self) -> Vec<String> {
        self.entries
            .values()
            .flat_map(|e| e.blob_hashes.iter().cloned())
            .collect()
    }
}

/// Single file index entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// Modification time (seconds since UNIX epoch)
    pub mtime_secs: u64,
    /// Modification time (nanoseconds part, 0-999_999_999)
    pub mtime_nanos: u32,
    /// File size in bytes
    pub size: u64,
    /// Blob hashes produced by this file (large files may have multiple chunks)
    pub blob_hashes: Vec<String>,
}

/// Result of processing a single file
#[derive(Debug)]
pub(crate) struct ProcessedFile {
    /// Normalized relative path
    pub(crate) rel_path: String,
    /// Processing result
    pub(crate) result: ProcessedResult,
}

/// Processing result variants
#[derive(Debug)]
pub(crate) enum ProcessedResult {
    /// Cache hit - reuse existing entry
    Cached { entry: FileEntry },
    /// New or modified file - contains blobs to upload
    New { blobs: Vec<Blob>, entry: FileEntry },
}

/// Index result
#[derive(Debug, Clone)]
pub struct IndexResult {
    pub status: String,
    pub message: String,
    pub stats: Option<IndexStats>,
}

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub total_blobs: usize,
    pub existing_blobs: usize,
    pub new_blobs: usize,
    pub failed_batches: Option<usize>,
}

/// Batch upload request
#[derive(Debug, Serialize)]
struct BatchUploadRequest {
    blobs: Vec<Blob>,
    /// BCE extension: workspace identity (see `workspace_report`) so the
    /// console lists the project while its first upload is still running.
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<GitMeta>,
}

/// Batch upload response
#[derive(Debug, Deserialize)]
struct BatchUploadResponse {
    blob_names: Vec<String>,
}

/// Result of a single batch upload attempt
#[derive(Debug)]
struct BatchUploadResult {
    blob_names: Vec<String>,
    latency_ms: u64,
    error_type: Option<ErrorType>,
    success: bool,
    /// Uploading anything more is pointless for now.
    stop: bool,
}

/// Maximum number of `exclude_paths` entries accepted in a single search request.
pub const MAX_EXCLUDE_PATHS: usize = 100;

/// Optional search parameters shared by MCP `search_context` and CLI `--search`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchOptions {
    /// Cloud managed project ID (when set, searches hosted snapshot without local indexing).
    pub project_id: Option<String>,
    /// Output token budget mapped to `max_output_length` (0 or None = server default).
    pub max_tokens: Option<u32>,
    /// Optional logical relative path prefix filter (normalized, no `..`).
    pub path_prefix: Option<String>,
    /// Optional excluded logical relative paths (normalized, deduplicated, sorted, max 100).
    pub exclude_paths: Vec<String>,
}

/// Normalize a logical relative filter path (`\` -> `/`, strip leading `./` and
/// leading/trailing `/`, reject any `..` path segment). Returns `Ok(None)` for
/// empty / root-only inputs such as `""`, `"."`, or `"/"`.
pub fn normalize_filter_path(raw: &str) -> Result<Option<String>> {
    let normalized = raw.trim().replace('\\', "/");
    let mut parts = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(anyhow!(
                "Invalid filter path '{}': '..' path segment is not allowed",
                raw
            ));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

impl SearchOptions {
    /// Validate and normalize raw MCP / CLI search options.
    pub fn from_raw(
        project_id: Option<String>,
        max_tokens: Option<u32>,
        path_prefix: Option<String>,
        exclude_paths: Vec<String>,
    ) -> Result<Self> {
        let project_id = match project_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(anyhow!("project_id cannot be empty"));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };

        let path_prefix = match path_prefix {
            Some(raw) => normalize_filter_path(&raw)?,
            None => None,
        };

        if exclude_paths.len() > MAX_EXCLUDE_PATHS {
            return Err(anyhow!(
                "Too many exclude_paths: {} exceeds maximum of {}",
                exclude_paths.len(),
                MAX_EXCLUDE_PATHS
            ));
        }

        let mut cleaned_excludes = Vec::with_capacity(exclude_paths.len());
        for raw in exclude_paths {
            if let Some(p) = normalize_filter_path(&raw)? {
                cleaned_excludes.push(p);
            }
        }
        cleaned_excludes.sort_unstable();
        cleaned_excludes.dedup();
        if cleaned_excludes.len() > MAX_EXCLUDE_PATHS {
            return Err(anyhow!(
                "Too many exclude_paths: {} exceeds maximum of {}",
                cleaned_excludes.len(),
                MAX_EXCLUDE_PATHS
            ));
        }

        Ok(Self {
            project_id,
            max_tokens,
            path_prefix,
            exclude_paths: cleaned_excludes,
        })
    }

    pub(crate) fn max_output_length(&self) -> i32 {
        self.max_tokens
            .map(|n| n.min(i32::MAX as u32) as i32)
            .unwrap_or(0)
    }
}

/// Search request payload
#[derive(Debug, Serialize)]
struct SearchRequest {
    information_request: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    blobs: Option<BlobsPayload>,
    dialog: Vec<serde_json::Value>,
    max_output_length: i32,
    disable_codebase_retrieval: bool,
    enable_commit_retrieval: bool,
    /// BCE extension: project name and git block (branch + worktree flag),
    /// sent with every retrieval so the server archives the project under
    /// its real name and keeps sibling branches / worktrees apart.
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<GitMeta>,
    /// BCE extension: managed cloud project ID (mutually exclusive with blobs/project_name/git).
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    /// BCE v2 extension: optional logical path prefix filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    path_prefix: Option<String>,
    /// BCE v2 extension: optional excluded logical paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude_paths: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct BlobsPayload {
    checkpoint_id: Option<String>,
    added_blobs: Vec<String>,
    deleted_blobs: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CheckpointBlobsRequest {
    blobs: BlobsPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<GitMeta>,
}

#[derive(Debug, Deserialize)]
struct CheckpointBlobsResponse {
    #[serde(default)]
    checkpoint_id: Option<String>,
}

/// Server-acknowledged checkpoint state persisted separately from `index.bin`
/// so upgrading preserves existing v3 mtime caches and isolates checkpoints by
/// `base_url`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointState {
    version: u32,
    base_url: String,
    checkpoint_id: String,
    /// Sorted, deduplicated blob hashes corresponding to `checkpoint_id`
    blob_hashes: Vec<String>,
}

/// Machine-readable retrieval status returned by BCE servers (ignored by
/// legacy servers that omit the field).
#[derive(Debug, Deserialize, Default)]
struct RetrievalStatus {
    #[serde(default)]
    missing_blobs: usize,
}

/// Search response
#[derive(Debug, Deserialize)]
struct SearchResponse {
    formatted_retrieval: Option<String>,
    #[serde(default)]
    checkpoint_id: Option<String>,
    #[serde(default)]
    retrieval_status: Option<RetrievalStatus>,
}

enum SearchAttempt {
    Ok(SearchResponse),
    CheckpointGone,
}

/// Calculate configuration fingerprint for detecting index-affecting config changes
///
/// Note: Currently only max_lines_per_blob affects blob splitting and hash calculation.
/// If new config options affecting indexing are added, they must be included here.
fn calculate_config_hash(max_lines_per_blob: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"v1:");
    hasher.update(max_lines_per_blob.to_le_bytes());
    hex::encode(&hasher.finalize()[..8])
}

/// Index manager
pub struct IndexManager {
    project_root: PathBuf,
    base_url: String,
    token: String,
    text_extensions: HashSet<String>,
    text_filenames: HashSet<String>,
    max_lines_per_blob: usize,
    compiled_patterns: Vec<(String, Option<Regex>)>,
    index_file_path: PathBuf,
    checkpoint_file_path: PathBuf,
    checkpoint_endpoint_unsupported: AtomicBool,
    client: Client,
    runtime_env: RuntimeEnv,
    config_hash: String,
    retrieval_timeout_secs: u64,
    no_adaptive: bool,
    allow_non_git: bool,
    cli_overrides: crate::config::CliOverrides,
}

/// Replaces a file as a whole. Every call has a temporary file of its own, as
/// several searches, or several processes, may write the same file.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    static WRITES: AtomicUsize = AtomicUsize::new(0);
    let unique = WRITES.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("bin.{}-{}.tmp", std::process::id(), unique));
    let written = fs::write(&tmp, bytes).and_then(|()| {
        // On Windows the target has to go first.
        #[cfg(windows)]
        if path.exists() {
            fs::remove_file(path)?;
        }
        fs::rename(&tmp, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

impl IndexManager {
    pub fn new(config: Arc<Config>, project_root: PathBuf) -> Result<Self> {
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;

        // Detect runtime environment for WSL support
        let runtime_env = RuntimeEnv::detect();

        // Normalize project root path
        let normalized = normalize_path(&project_root, runtime_env);
        let project_root = normalized.local;

        let index_file_path = get_index_file_path(&project_root);
        let checkpoint_file_path = index_file_path.with_file_name("checkpoint.bin");

        // Precompile exclude patterns to regex
        let compiled_patterns: Vec<(String, Option<Regex>)> = config
            .exclude_patterns
            .iter()
            .map(|pattern| {
                let regex_pattern = pattern
                    .replace('.', "\\.")
                    .replace('*', ".*")
                    .replace('?', ".");
                let regex = Regex::new(&format!("^{}$", regex_pattern)).ok();
                (pattern.clone(), regex)
            })
            .collect();

        let config_hash = calculate_config_hash(config.max_lines_per_blob);

        Ok(Self {
            project_root,
            base_url: config.base_url.clone(),
            token: config.token.clone(),
            text_extensions: config.text_extensions.clone(),
            text_filenames: config.text_filenames.clone(),
            max_lines_per_blob: config.max_lines_per_blob,
            compiled_patterns,
            index_file_path,
            checkpoint_file_path,
            checkpoint_endpoint_unsupported: AtomicBool::new(false),
            client,
            runtime_env,
            config_hash,
            retrieval_timeout_secs: config.retrieval_timeout_secs,
            no_adaptive: config.no_adaptive,
            allow_non_git: config.allow_non_git,
            cli_overrides: config.cli_overrides.clone(),
        })
    }

    /// Get the base URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Get the token
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Get the project root
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Get the runtime environment
    pub fn runtime_env(&self) -> RuntimeEnv {
        self.runtime_env
    }

    /// Get the config hash
    pub fn config_hash(&self) -> &str {
        &self.config_hash
    }

    /// Check whether a path should be excluded under hierarchical ignore rules
    /// and built-in skip/exclude patterns.
    pub(crate) fn should_exclude_with_ignore(
        &self,
        path: &Path,
        is_dir: bool,
        ignore: &mut HierarchicalIgnore,
    ) -> bool {
        ignore.ensure_ancestors_loaded(path);
        should_exclude_standalone(
            path,
            is_dir,
            &self.project_root,
            ignore,
            &self.compiled_patterns,
        )
    }

    /// The text of a file as it is indexed, None when the index leaves it out.
    /// Takes the path relative to the project root.
    pub(crate) fn indexed_text(&self, relative: &str) -> Option<String> {
        let path = self.project_root.join(relative);
        let mut ignore = HierarchicalIgnore::new(self.project_root.clone());
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file()
            || meta.len() > MAX_BLOB_SIZE as u64
            || !self.is_indexable_file(&path)
            || has_skipped_ancestor(&path, &self.project_root)
            || self.should_exclude_with_ignore(&path, false, &mut ignore)
        {
            return None;
        }
        let content = Self::read_file_with_encoding(&path).ok()?;
        (!Self::is_binary_content(&content)).then(|| Self::sanitize_content(&content))
    }

    /// Check whether a file matches configured indexable text extensions or filenames.
    pub(crate) fn is_indexable_file(&self, path: &Path) -> bool {
        is_indexable_file_standalone(path, &self.text_extensions, &self.text_filenames)
    }

    /// Process a single file against an existing `IndexData` (for incremental watcher sync).
    pub(crate) fn process_single_file(
        &self,
        path: &Path,
        old_index: &IndexData,
    ) -> Option<ProcessedFile> {
        process_file_standalone(
            path,
            old_index,
            &self.project_root,
            &self.text_extensions,
            &self.text_filenames,
            &self.compiled_patterns,
            self.max_lines_per_blob,
        )
    }

    /// Collect indexable files under `sub_dir` using an existing hierarchical ignore cache.
    pub(crate) fn collect_file_paths_in_dir(
        &self,
        sub_dir: &Path,
        ignore: &mut HierarchicalIgnore,
    ) -> Vec<PathBuf> {
        ignore.ensure_ancestors_loaded(sub_dir);
        WalkDir::new(sub_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let is_dir = e.file_type().is_dir();
                if should_exclude_standalone(
                    e.path(),
                    is_dir,
                    &self.project_root,
                    ignore,
                    &self.compiled_patterns,
                ) {
                    return false;
                }
                if is_dir {
                    ignore.load_dir(e.path());
                }
                true
            })
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter(|e| {
                is_indexable_file_standalone(e.path(), &self.text_extensions, &self.text_filenames)
            })
            .map(|e| e.into_path())
            .collect()
    }

    /// Probe missing blobs (when batch is large enough) and upload remaining blobs
    /// using the adaptive upload strategy. Returns `(uploaded_or_present_names, failed_batch_count)`.
    pub(crate) async fn upload_blobs_with_probe(&self, blobs: Vec<Blob>) -> (Vec<String>, usize) {
        let mut uploaded_blob_names: Vec<String> = Vec::new();
        let mut failed_batch_count: usize = 0;

        let (to_upload, present) = self.skip_present_blobs(blobs).await;
        uploaded_blob_names.extend(present);

        if !to_upload.is_empty() {
            let blobs_count = to_upload.len();
            let mut strategy =
                AdaptiveStrategy::new(blobs_count, self.cli_overrides.clone(), !self.no_adaptive);

            info!(
                "Uploading {} new chunks (adaptive: {}, initial concurrency: {}, timeout: {}s)",
                blobs_count,
                !self.no_adaptive,
                strategy.concurrency(),
                strategy.timeout_ms() / 1000
            );

            let (names, failed) = self.upload_blobs_adaptive(to_upload, &mut strategy).await;
            uploaded_blob_names.extend(names);
            failed_batch_count = failed;
        }

        (uploaded_blob_names, failed_batch_count)
    }

    /// Best-effort `POST /checkpoint-blobs` call used after background watcher
    /// syncs so the server advances the workspace snapshot before the next
    /// retrieval or `prompt-enhancer` call. Silently disables itself on 404/405
    /// for older servers.
    pub(crate) async fn sync_checkpoint(&self, index_data: &IndexData) {
        if self.checkpoint_endpoint_unsupported.load(Ordering::Relaxed) {
            return;
        }

        let current_blobs = Self::sorted_unique_blobs(index_data);
        if current_blobs.is_empty() {
            return;
        }

        let prev_ckpt = self.load_checkpoint();
        let initial_payload = Self::build_blobs_payload(&current_blobs, prev_ckpt.as_ref());

        // No blob delta against the already-confirmed checkpoint -> skip HTTP call.
        if initial_payload.checkpoint_id.is_some()
            && initial_payload.added_blobs.is_empty()
            && initial_payload.deleted_blobs.is_empty()
        {
            return;
        }

        let url = format!("{}/checkpoint-blobs", self.base_url);
        let ws = workspace_report_for(&self.base_url, &self.project_root);
        let mut payload = initial_payload;

        // At most two rounds: the second only when the server returns 410 Gone
        // for a stale checkpoint_id, in which case we retry once with full blobs.
        for round in 0..2 {
            let used_checkpoint = payload.checkpoint_id.is_some();
            let request = CheckpointBlobsRequest {
                blobs: payload,
                project_name: ws.project_name.clone(),
                git: ws.git.clone(),
            };

            let request_id = generate_request_id();
            let start_time = Instant::now();
            let http_request_log = if http_logger::is_enabled() {
                let request_body = serde_json::to_string(&request).ok();
                Some(HttpRequestLog {
                    method: "POST".to_string(),
                    url: url.clone(),
                    headers: http_logger::extract_headers_from_builder(
                        "application/json",
                        USER_AGENT,
                        &request_id,
                        bce_http::session_id(),
                        &self.token,
                    ),
                    body: request_body,
                })
            } else {
                None
            };

            let response = bce_http::send(bce_http::with_repo(
                self.client
                    .post(&url)
                    .timeout(Duration::from_secs(20))
                    .header("Content-Type", "application/json")
                    .header("User-Agent", USER_AGENT)
                    .header("x-request-id", &request_id)
                    .header("x-request-session-id", bce_http::session_id())
                    .header("Authorization", format!("Bearer {}", self.token))
                    .json(&request),
                Some(&self.project_root),
            ))
            .await;

            let duration_ms = start_time.elapsed().as_millis() as u64;

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    let response_headers = if http_logger::is_enabled() {
                        http_logger::extract_response_headers(&resp)
                    } else {
                        Vec::new()
                    };
                    let body_text = resp.text().await.unwrap_or_default();

                    if let Some(ref req_log) = http_request_log {
                        let response_log = HttpResponseLog {
                            status: status.as_u16(),
                            headers: response_headers,
                            body: Some(body_text.clone()),
                        };
                        let err_msg = (!status.is_success())
                            .then(|| format!("Checkpoint sync HTTP {}", status));
                        http_logger::log_request(
                            Some(&self.project_root),
                            req_log,
                            Some(&response_log),
                            duration_ms,
                            err_msg.as_deref(),
                        );
                    }

                    if status == reqwest::StatusCode::NOT_FOUND
                        || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
                    {
                        info!(
                            "Server does not expose /checkpoint-blobs ({}); checkpoints will advance on search",
                            status
                        );
                        self.checkpoint_endpoint_unsupported
                            .store(true, Ordering::Relaxed);
                        return;
                    }

                    if used_checkpoint && status == reqwest::StatusCode::GONE && round == 0 {
                        warn!(
                            "Checkpoint rejected (410 Gone) during background sync; retrying with full manifest"
                        );
                        self.clear_checkpoint();
                        payload = BlobsPayload {
                            checkpoint_id: None,
                            added_blobs: current_blobs.clone(),
                            deleted_blobs: Vec::new(),
                        };
                        continue;
                    }

                    if !status.is_success() {
                        warn!(
                            "Background checkpoint sync failed (HTTP {}): {}",
                            status, body_text
                        );
                        return;
                    }

                    if let Ok(parsed) = serde_json::from_str::<CheckpointBlobsResponse>(&body_text)
                    {
                        if let Some(new_ckpt_id) =
                            parsed.checkpoint_id.as_deref().filter(|id| !id.is_empty())
                        {
                            let next_state = CheckpointState {
                                version: CURRENT_CHECKPOINT_VERSION,
                                base_url: self.base_url.clone(),
                                checkpoint_id: new_ckpt_id.to_string(),
                                blob_hashes: current_blobs,
                            };
                            if let Err(e) = self.save_checkpoint(&next_state) {
                                warn!("Failed to persist background checkpoint state: {}", e);
                            } else {
                                info!("Background checkpoint advanced to {}", new_ckpt_id);
                            }
                        }
                    }
                    return;
                }
                Err(e) => {
                    if let Some(ref req_log) = http_request_log {
                        http_logger::log_request(
                            Some(&self.project_root),
                            req_log,
                            None,
                            duration_ms,
                            Some(&e.to_string()),
                        );
                    }
                    warn!("Background checkpoint sync request failed: {}", e);
                    return;
                }
            }
        }
    }

    /// Execute retrieval using an already-synced in-memory `IndexData` without
    /// rescanning the filesystem. Returns `(formatted_text, incomplete)` where
    /// `incomplete` says that the server lacks blobs of the index, which
    /// `heal_missing_blobs` uploads again.
    pub(crate) async fn search_with_index(
        &self,
        query: &str,
        index: &IndexData,
        options: &SearchOptions,
    ) -> Result<(String, bool)> {
        let current_blobs = Self::sorted_unique_blobs(index);
        if current_blobs.is_empty() {
            return Err(anyhow!("No blobs found after indexing"));
        }

        let prev_ckpt = self.load_checkpoint();
        let payload = Self::build_blobs_payload(&current_blobs, prev_ckpt.as_ref());

        if let Some(ref ckpt_id) = payload.checkpoint_id {
            info!(
                "Searching {} chunks via checkpoint {} (+{} / -{} delta)...",
                current_blobs.len(),
                ckpt_id,
                payload.added_blobs.len(),
                payload.deleted_blobs.len()
            );
        } else {
            info!(
                "Searching {} chunks (full manifest)...",
                current_blobs.len()
            );
        }

        let search_response = match self.execute_search_once(query, payload, options).await? {
            SearchAttempt::Ok(resp) => resp,
            SearchAttempt::CheckpointGone => {
                warn!("Server rejected checkpoint (410 Gone); falling back to full manifest");
                self.clear_checkpoint();
                let full_payload = BlobsPayload {
                    checkpoint_id: None,
                    added_blobs: current_blobs.clone(),
                    deleted_blobs: Vec::new(),
                };
                match self
                    .execute_search_once(query, full_payload, options)
                    .await?
                {
                    SearchAttempt::Ok(resp) => resp,
                    SearchAttempt::CheckpointGone => {
                        return Err(anyhow!(
                            "Search failed: server returned 410 Gone for full manifest"
                        ));
                    }
                }
            }
        };

        let missing_blobs = search_response
            .retrieval_status
            .as_ref()
            .map(|s| s.missing_blobs)
            .unwrap_or(0);

        if missing_blobs > 0 {
            warn!("Server reported {} missing blob(s)", missing_blobs);
        }

        if missing_blobs == 0 {
            if let Some(new_ckpt_id) = search_response
                .checkpoint_id
                .as_deref()
                .filter(|id| !id.is_empty())
            {
                let unchanged = prev_ckpt.as_ref().is_some_and(|p| {
                    p.checkpoint_id == new_ckpt_id && p.blob_hashes == current_blobs
                });
                if !unchanged {
                    let next_state = CheckpointState {
                        version: CURRENT_CHECKPOINT_VERSION,
                        base_url: self.base_url.clone(),
                        checkpoint_id: new_ckpt_id.to_string(),
                        blob_hashes: current_blobs,
                    };
                    if let Err(e) = self.save_checkpoint(&next_state) {
                        warn!("Failed to persist checkpoint state: {}", e);
                    }
                }
            }
        }

        let text = match search_response.formatted_retrieval {
            Some(result) if !result.is_empty() => {
                info!("Search complete");
                result
            }
            _ => {
                info!("No relevant code found");
                "No relevant code context found for your query.".to_string()
            }
        };

        Ok((text, missing_blobs > 0))
    }

    /// Simple pattern matching (supports * and ?) - kept for tests
    pub fn match_pattern(&self, s: &str, pattern: &str) -> bool {
        let regex_pattern = pattern
            .replace('.', "\\.")
            .replace('*', ".*")
            .replace('?', ".");
        if let Ok(regex) = Regex::new(&format!("^{}$", regex_pattern)) {
            regex.is_match(s)
        } else {
            false
        }
    }

    /// Load index data from file (bincode format)
    pub fn load_index(&self) -> IndexData {
        if !self.index_file_path.exists() {
            return IndexData::default();
        }

        let metadata = match fs::metadata(&self.index_file_path) {
            Ok(m) => m,
            Err(e) => {
                error!("Failed to stat index file: {}", e);
                return IndexData::default();
            }
        };

        if metadata.len() > MAX_INDEX_BYTES {
            warn!(
                "Index file too large ({} bytes), rebuilding",
                metadata.len()
            );
            return IndexData::default();
        }

        let bytes = match fs::read(&self.index_file_path) {
            Ok(b) => b,
            Err(e) => {
                error!("Failed to read index file: {}", e);
                return IndexData::default();
            }
        };

        let options = bincode::DefaultOptions::new().with_limit(bytes.len() as u64);
        match options.deserialize::<IndexData>(&bytes) {
            Ok(data) => {
                if data.version == CURRENT_INDEX_VERSION && data.config_hash == self.config_hash {
                    return data;
                }
                info!(
                    "Index version/config mismatch (v{} vs v{}, config {} vs {}), rebuilding",
                    data.version, CURRENT_INDEX_VERSION, data.config_hash, self.config_hash
                );
                IndexData::default()
            }
            Err(e) => {
                warn!("Failed to deserialize index: {}, rebuilding", e);
                IndexData::default()
            }
        }
    }

    /// Save index data to file (atomic write, bincode format)
    pub fn save_index(&self, data: &IndexData) -> Result<()> {
        let options = bincode::DefaultOptions::new().with_limit(MAX_INDEX_BYTES);
        let bytes = options.serialize(data)?;
        write_atomically(&self.index_file_path, &bytes)
    }

    /// Load persisted server checkpoint state for the current `base_url`
    fn load_checkpoint(&self) -> Option<CheckpointState> {
        if !self.checkpoint_file_path.exists() {
            return None;
        }
        let metadata = fs::metadata(&self.checkpoint_file_path).ok()?;
        if metadata.len() > MAX_CHECKPOINT_BYTES {
            warn!(
                "Checkpoint file too large ({} bytes), ignoring",
                metadata.len()
            );
            return None;
        }
        let bytes = fs::read(&self.checkpoint_file_path).ok()?;
        let options = bincode::DefaultOptions::new().with_limit(bytes.len() as u64);
        match options.deserialize::<CheckpointState>(&bytes) {
            Ok(state)
                if state.version == CURRENT_CHECKPOINT_VERSION
                    && state.base_url == self.base_url
                    && !state.checkpoint_id.is_empty() =>
            {
                Some(state)
            }
            Ok(_) => None,
            Err(e) => {
                warn!("Failed to deserialize checkpoint state: {}, ignoring", e);
                None
            }
        }
    }

    /// Persist server checkpoint state atomically
    fn save_checkpoint(&self, state: &CheckpointState) -> Result<()> {
        let options = bincode::DefaultOptions::new().with_limit(MAX_CHECKPOINT_BYTES);
        let bytes = options.serialize(state)?;
        write_atomically(&self.checkpoint_file_path, &bytes)
    }

    /// Remove persisted checkpoint state (e.g. on 410 Gone or self-heal)
    fn clear_checkpoint(&self) {
        if let Err(e) = fs::remove_file(&self.checkpoint_file_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("Failed to remove checkpoint state: {}", e);
            }
        }
    }

    /// Read file with encoding detection (avoids updating file access time on Windows)
    fn read_file_with_encoding(path: &Path) -> Result<String> {
        Self::decode_bytes_with_encoding(&Self::read_file_bytes(path)?)
    }

    /// Decode bytes with encoding detection (for use when bytes are already read)
    fn decode_bytes_with_encoding(bytes: &[u8]) -> Result<String> {
        let encodings = [UTF_8, GBK, GB18030, WINDOWS_1252];

        for encoding in encodings {
            let (content, _, had_errors) = encoding.decode(bytes);
            if !had_errors {
                let content_str = content.to_string();
                let replacement_count = content_str.matches('\u{FFFD}').count();
                let threshold = if content_str.len() < 100 {
                    5
                } else {
                    (content_str.len() as f64 * 0.05) as usize
                };

                if replacement_count <= threshold {
                    return Ok(content_str);
                }
            }
        }

        Ok(String::from_utf8_lossy(bytes).to_string())
    }

    /// Read file bytes
    fn read_file_bytes(path: &Path) -> Result<Vec<u8>> {
        Ok(fs::read(path)?)
    }

    /// Calculate blob name (SHA-256 hash)
    pub fn calculate_blob_name(path: &str, content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(path.as_bytes());
        hasher.update(content.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Sanitize content by removing problematic characters
    pub fn sanitize_content(content: &str) -> String {
        content
            .chars()
            .filter(|c| {
                // Keep printable characters, newlines, carriage returns, and tabs
                !matches!(*c, '\x00'..='\x08' | '\x0B' | '\x0C' | '\x0E'..='\x1F' | '\x7F')
            })
            .collect()
    }

    /// Check if content appears to be binary
    pub fn is_binary_content(content: &str) -> bool {
        let total_chars = content.chars().count();
        if total_chars == 0 {
            return false;
        }
        let non_printable: usize = content
            .chars()
            .filter(|c| matches!(*c, '\x00'..='\x08' | '\x0E'..='\x1F' | '\x7F'))
            .count();
        non_printable > total_chars / 10 // More than 10% non-printable
    }

    /// Split file content into blobs
    pub fn split_file_content(&self, file_path: &str, content: &str) -> Vec<Blob> {
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        // Guard against zero max_lines_per_blob to prevent div_ceil panic
        let max_lines = if self.max_lines_per_blob == 0 {
            800 // Use default value
        } else {
            self.max_lines_per_blob
        };

        if total_lines <= max_lines {
            return vec![Blob {
                path: file_path.to_string(),
                content: content.to_string(),
            }];
        }

        let num_chunks = total_lines.div_ceil(max_lines);
        let mut blobs = Vec::new();

        for chunk_idx in 0..num_chunks {
            let start_line = chunk_idx * max_lines;
            let end_line = (start_line + max_lines).min(total_lines);
            let chunk_lines: Vec<&str> = lines[start_line..end_line].to_vec();
            let chunk_content = chunk_lines.join("\n");
            let chunk_path = format!("{}#chunk{}of{}", file_path, chunk_idx + 1, num_chunks);

            blobs.push(Blob {
                path: chunk_path,
                content: chunk_content,
            });
        }

        blobs
    }

    /// Collect all text files
    pub fn collect_files(&self) -> Result<Vec<Blob>> {
        let mut blobs = Vec::new();
        let mut ignore = HierarchicalIgnore::new(self.project_root.clone());

        for entry in WalkDir::new(&self.project_root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let is_dir = e.file_type().is_dir();
                if should_exclude_standalone(
                    e.path(),
                    is_dir,
                    &self.project_root,
                    &ignore,
                    &self.compiled_patterns,
                ) {
                    return false;
                }
                if is_dir {
                    ignore.load_dir(e.path());
                }
                true
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!("Failed to access entry during directory walk: {}", e);
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.path();

            // Check if file should be included based on extension or filename
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();

            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_lowercase()))
                .unwrap_or_default();

            let is_known_filename = self.text_filenames.contains(filename);
            let is_known_extension = !ext.is_empty() && self.text_extensions.contains(&ext);

            if !is_known_filename && !is_known_extension {
                continue;
            }

            // Check file size before reading to avoid memory spikes
            match fs::metadata(path) {
                Ok(metadata) => {
                    if metadata.len() > MAX_BLOB_SIZE as u64 {
                        let relative_path = path
                            .strip_prefix(&self.project_root)
                            .unwrap_or(path)
                            .to_string_lossy();
                        warn!(
                            "Skipping large file (pre-check): {} ({}KB)",
                            relative_path,
                            metadata.len() / 1024
                        );
                        continue;
                    }
                }
                Err(e) => {
                    warn!("Failed to get metadata for {:?}: {}, skipping", path, e);
                    continue;
                }
            }

            // Read and process file
            let content = match Self::read_file_with_encoding(path) {
                Ok(c) => c,
                Err(e) => {
                    warn!("Failed to read file {:?}: {}", path, e);
                    continue;
                }
            };

            // Skip binary files
            if Self::is_binary_content(&content) {
                continue;
            }

            // Sanitize content
            let clean_content = Self::sanitize_content(&content);

            // Skip too large files
            if clean_content.len() > MAX_BLOB_SIZE {
                let relative_path = path
                    .strip_prefix(&self.project_root)
                    .unwrap_or(path)
                    .to_string_lossy();
                warn!(
                    "Skipping large file: {} ({}KB)",
                    relative_path,
                    clean_content.len() / 1024
                );
                continue;
            }

            let relative_path = normalize_relative_path(
                &path
                    .strip_prefix(&self.project_root)
                    .unwrap_or(path)
                    .to_string_lossy(),
            );

            let file_blobs = self.split_file_content(&relative_path, &clean_content);
            blobs.extend(file_blobs);
        }

        Ok(blobs)
    }

    /// Build batches that respect both count and size limits
    fn build_batches(&self, blobs: Vec<Blob>, max_blobs_per_batch: usize) -> Vec<Vec<Blob>> {
        let max_blobs_per_batch = max_blobs_per_batch.max(1);
        let mut batches = Vec::new();
        let mut current = Vec::new();
        let mut current_size = 0usize;

        for blob in blobs {
            let blob_size = blob.content.len() + blob.path.len();
            let would_exceed_size = current_size + blob_size > MAX_BATCH_SIZE;
            let would_exceed_count = current.len() >= max_blobs_per_batch;

            if !current.is_empty() && (would_exceed_size || would_exceed_count) {
                batches.push(current);
                current = Vec::new();
                current_size = 0;
            }

            current_size += blob_size;
            current.push(blob);
        }

        if !current.is_empty() {
            batches.push(current);
        }

        batches
    }

    /// Upload blobs with adaptive strategy
    async fn upload_blobs_adaptive(
        &self,
        blobs: Vec<Blob>,
        strategy: &mut AdaptiveStrategy,
    ) -> (Vec<String>, usize) {
        let batches = self.build_batches(blobs, strategy.batch_size());
        let total_batches = batches.len();
        let mut uploaded_blob_names: Vec<String> = Vec::new();
        let mut failed_batch_count: usize = 0;

        info!(
            "Uploading {} batches (adaptive: concurrency={}, timeout={}s)",
            total_batches,
            strategy.concurrency(),
            strategy.timeout_ms() / 1000
        );

        // Use a queue for pending batches and FuturesUnordered for active tasks
        let mut batch_queue: VecDeque<(usize, Vec<Blob>)> =
            batches.into_iter().enumerate().collect();
        let mut active_tasks = FuturesUnordered::new();

        // Helper to spawn a task
        let spawn_task = |index: usize,
                          batch: Vec<Blob>,
                          timeout_ms: u64,
                          client: Client,
                          base_url: String,
                          token: String,
                          project_root: PathBuf| {
            async move {
                let result = Self::upload_batch_internal(
                    &client,
                    &base_url,
                    &token,
                    &project_root,
                    &batch,
                    timeout_ms,
                )
                .await;
                (index, result)
            }
        };

        // Loop until all batches are processed
        while !batch_queue.is_empty() || !active_tasks.is_empty() {
            // 1. Fill active tasks up to current concurrency limit
            let current_concurrency = strategy.concurrency();
            while active_tasks.len() < current_concurrency && !batch_queue.is_empty() {
                if let Some((i, batch)) = batch_queue.pop_front() {
                    info!("Starting batch {}/{}...", i + 1, total_batches);
                    active_tasks.push(spawn_task(
                        i,
                        batch,
                        strategy.timeout_ms(),
                        self.client.clone(),
                        self.base_url.clone(),
                        self.token.clone(),
                        self.project_root.clone(),
                    ));
                }
            }

            // 2. Wait for the next task to complete
            if let Some((i, result)) = active_tasks.next().await {
                // 3. Record outcome and adjust strategy
                strategy.record_outcome(result.success, result.latency_ms, result.error_type);

                if result.success {
                    uploaded_blob_names.extend(result.blob_names);
                } else {
                    error!("Batch {} upload failed", i + 1);
                    failed_batch_count += 1;
                    if result.stop && !batch_queue.is_empty() {
                        warn!(
                            "Upload quota used up; skipping the remaining {} batches",
                            batch_queue.len()
                        );
                        failed_batch_count += batch_queue.len();
                        batch_queue.clear();
                    }
                }
            }
        }

        (uploaded_blob_names, failed_batch_count)
    }

    /// Internal batch upload with metrics (static method)
    async fn upload_batch_internal(
        client: &Client,
        base_url: &str,
        token: &str,
        project_root: &Path,
        blobs: &[Blob],
        timeout_ms: u64,
    ) -> BatchUploadResult {
        let batch_size: usize = blobs.iter().map(|b| b.content.len() + b.path.len()).sum();
        if batch_size > MAX_BATCH_SIZE {
            return BatchUploadResult {
                blob_names: Vec::new(),
                latency_ms: 0,
                error_type: Some(ErrorType::ClientError),
                success: false,
                stop: false,
            };
        }

        let url = format!("{}/batch-upload", base_url);
        let ws = workspace_report_for(base_url, project_root);
        let mut request = BatchUploadRequest {
            blobs: blobs.to_vec(),
            project_name: ws.project_name,
            git: ws.git,
        };

        let mut last_error_type = None;
        let mut total_latency_ms = 0u64;
        let max_retries = 3;

        for attempt in 0..max_retries {
            let request_body = if http_logger::is_enabled() {
                serde_json::to_string(&request).ok()
            } else {
                None
            };
            let request_id = generate_request_id();
            let start_time = Instant::now();

            let http_request_log = if http_logger::is_enabled() {
                Some(HttpRequestLog {
                    method: "POST".to_string(),
                    url: url.clone(),
                    headers: http_logger::extract_headers_from_builder(
                        "application/json",
                        USER_AGENT,
                        &request_id,
                        bce_http::session_id(),
                        token,
                    ),
                    body: request_body,
                })
            } else {
                None
            };

            let upload = client
                .post(&url)
                .timeout(Duration::from_millis(timeout_ms))
                .header("Content-Type", "application/json")
                .header("User-Agent", USER_AGENT)
                .header("x-request-id", &request_id)
                .header("x-request-session-id", bce_http::session_id())
                .header("Authorization", format!("Bearer {}", token))
                .json(&request);
            let upload = bce_http::with_repo(upload, Some(project_root));
            // The first try waits out a restarting server.
            let result = if attempt == 0 {
                bce_http::send_retrying(upload).await
            } else {
                bce_http::send(upload).await
            };

            let duration_ms = start_time.elapsed().as_millis() as u64;
            total_latency_ms += duration_ms;

            match result {
                Ok(response) => {
                    let status = response.status();
                    let response_headers = if http_logger::is_enabled() {
                        http_logger::extract_response_headers(&response)
                    } else {
                        Vec::new()
                    };

                    // Extract Retry-After header before consuming response
                    let retry_after = response
                        .headers()
                        .get("Retry-After")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(1);

                    if status == 401 || status == 403 {
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: status.as_u16(),
                                headers: response_headers,
                                body: Some("Auth error".to_string()),
                            };
                            http_logger::log_request(
                                Some(project_root),
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                None,
                            );
                        }
                        return BatchUploadResult {
                            blob_names: Vec::new(),
                            latency_ms: total_latency_ms,
                            error_type: Some(ErrorType::ClientError),
                            success: false,
                            stop: false,
                        };
                    }

                    if status == 400 {
                        let text = response.text().await.unwrap_or_default();
                        // A server older than the workspace fields rejects
                        // them as unknown JSON: resend the same batch bare.
                        let legacy = (request.git.is_some() || request.project_name.is_some())
                            && is_unknown_field_rejection(400, &text);
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: 400,
                                headers: response_headers,
                                body: Some(text),
                            };
                            http_logger::log_request(
                                Some(project_root),
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                None,
                            );
                        }
                        if legacy && attempt < max_retries - 1 {
                            warn!("Server predates workspace fields; retrying upload without them");
                            note_workspace_meta_unsupported(base_url);
                            request.project_name = None;
                            request.git = None;
                            continue;
                        }
                        return BatchUploadResult {
                            blob_names: Vec::new(),
                            latency_ms: total_latency_ms,
                            error_type: Some(ErrorType::ClientError),
                            success: false,
                            stop: false,
                        };
                    }

                    if status.is_success() {
                        let body_text = response.text().await.unwrap_or_default();
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: status.as_u16(),
                                headers: response_headers.clone(),
                                body: Some(body_text.clone()),
                            };
                            http_logger::log_request(
                                Some(project_root),
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                None,
                            );
                        }
                        if let Ok(resp) = serde_json::from_str::<BatchUploadResponse>(&body_text) {
                            return BatchUploadResult {
                                blob_names: resp.blob_names,
                                latency_ms: total_latency_ms,
                                error_type: None,
                                success: true,
                                stop: false,
                            };
                        }
                    }

                    let long_wait = status == 429 && retry_after > MAX_RATE_LIMIT_WAIT_SECS;
                    if status == 429 && !long_wait && attempt < max_retries - 1 {
                        let wait_time = retry_after * 1000;
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: status.as_u16(),
                                headers: response_headers.clone(),
                                body: None,
                            };
                            http_logger::log_request(
                                Some(project_root),
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                Some(&format!("Rate limited, retrying in {}ms", wait_time)),
                            );
                        }
                        warn!(
                            "Rate limited (attempt {}/{}), retrying in {}ms...",
                            attempt + 1,
                            max_retries,
                            wait_time
                        );
                        last_error_type = Some(ErrorType::RateLimit);
                        tokio::time::sleep(Duration::from_millis(wait_time)).await;
                        continue;
                    }

                    if status.is_server_error() && attempt < max_retries - 1 {
                        let wait_time = 1000 * (1 << attempt);
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: status.as_u16(),
                                headers: response_headers.clone(),
                                body: None,
                            };
                            http_logger::log_request(
                                Some(project_root),
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                Some(&format!("Server error, retrying in {}ms", wait_time)),
                            );
                        }
                        warn!(
                            "Server error (attempt {}/{}), retrying in {}ms...",
                            attempt + 1,
                            max_retries,
                            wait_time
                        );
                        last_error_type = Some(ErrorType::ServerError);
                        tokio::time::sleep(Duration::from_millis(wait_time)).await;
                        continue;
                    }

                    if let Some(ref req_log) = http_request_log {
                        let response_log = HttpResponseLog {
                            status: status.as_u16(),
                            headers: response_headers,
                            body: None,
                        };
                        http_logger::log_request(
                            Some(project_root),
                            req_log,
                            Some(&response_log),
                            duration_ms,
                            Some(&format!("HTTP error: {}", status)),
                        );
                    }

                    return BatchUploadResult {
                        blob_names: Vec::new(),
                        latency_ms: total_latency_ms,
                        error_type: if status == 429 {
                            Some(ErrorType::RateLimit)
                        } else if status.is_server_error() {
                            Some(ErrorType::ServerError)
                        } else {
                            Some(ErrorType::ClientError)
                        },
                        success: false,
                        stop: long_wait,
                    };
                }
                Err(e) => {
                    let error_msg = e.to_string();
                    let is_timeout =
                        error_msg.contains("timeout") || error_msg.contains("timed out");

                    if let Some(ref req_log) = http_request_log {
                        http_logger::log_request(
                            Some(project_root),
                            req_log,
                            None,
                            duration_ms,
                            Some(&error_msg),
                        );
                    }

                    if attempt < max_retries - 1 {
                        let wait_time = 1000 * (1 << attempt);
                        warn!(
                            "Request failed (attempt {}/{}): {}, retrying in {}ms...",
                            attempt + 1,
                            max_retries,
                            &error_msg,
                            wait_time
                        );
                        tokio::time::sleep(Duration::from_millis(wait_time)).await;
                    }

                    last_error_type = Some(if is_timeout {
                        ErrorType::Timeout
                    } else {
                        ErrorType::NetworkError
                    });
                }
            }
        }

        BatchUploadResult {
            blob_names: Vec::new(),
            latency_ms: total_latency_ms,
            error_type: last_error_type,
            success: false,
            stop: false,
        }
    }

    /// Total size in bytes of all files that would be indexed
    /// (applies the same exclude / text-file filters as indexing)
    pub async fn indexable_size(&self) -> u64 {
        let project_root = self.project_root.clone();
        let text_extensions = self.text_extensions.clone();
        let text_filenames = self.text_filenames.clone();
        let compiled_patterns = self.compiled_patterns.clone();

        tokio::task::spawn_blocking(move || {
            collect_file_paths_standalone(
                &project_root,
                &text_extensions,
                &text_filenames,
                &compiled_patterns,
            )
            .iter()
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
        })
        .await
        .unwrap_or(0)
    }

    /// Index the project with mtime caching and parallel processing
    pub async fn index_project(&self) -> IndexResult {
        info!("Starting project indexing: {:?}", self.project_root);

        // Refuse to index directories outside a Git repository to avoid
        // accidentally indexing non-project directories (e.g. Downloads),
        // unless explicitly allowed via --allow-non-git
        if !self.allow_non_git && !is_inside_git_repo(&self.project_root) {
            warn!(
                "Refusing to index non-git directory: {:?}",
                self.project_root
            );
            return IndexResult {
                status: "error".to_string(),
                message: format!(
                    "Project directory is not inside a Git repository: {}. \
                     Indexing is only allowed for Git repositories to avoid indexing \
                     non-project directories (e.g. Downloads). If this is a real project, \
                     run 'git init' in its root directory first.",
                    self.project_root.display()
                ),
                stats: None,
            };
        }

        // Step 1: Collect file paths (via spawn_blocking to avoid blocking async runtime)
        info!("Scanning files...");
        let project_root_scan = self.project_root.clone();
        let text_extensions_scan = self.text_extensions.clone();
        let text_filenames_scan = self.text_filenames.clone();
        let compiled_patterns_scan = self.compiled_patterns.clone();

        let (file_paths, total_bytes) = tokio::task::spawn_blocking(move || {
            let paths = collect_file_paths_standalone(
                &project_root_scan,
                &text_extensions_scan,
                &text_filenames_scan,
                &compiled_patterns_scan,
            );
            let total: u64 = paths
                .iter()
                .filter_map(|p| fs::metadata(p).ok())
                .map(|m| m.len())
                .sum();
            (paths, total)
        })
        .await
        .unwrap_or_else(|e| {
            error!("File scanning failed: {}", e);
            (Vec::new(), 0)
        });

        if file_paths.is_empty() {
            warn!("No indexable text files found");
            return IndexResult {
                status: "error".to_string(),
                message: "No text files found in project".to_string(),
                stats: None,
            };
        }

        // Refuse to upload projects whose indexable content exceeds the
        // server-side size limit
        if total_bytes > MAX_PROJECT_BYTES {
            warn!(
                "Project too large to index: {} bytes (limit {} bytes): {:?}",
                total_bytes, MAX_PROJECT_BYTES, self.project_root
            );
            return IndexResult {
                status: "error".to_string(),
                message: project_too_large_notice(&self.project_root, total_bytes),
                stats: None,
            };
        }

        info!(
            "Found {} files to process ({} bytes)",
            file_paths.len(),
            total_bytes
        );

        // Step 2: Load old index
        let old_index = self.load_index();

        // Step 3: Process files in parallel using rayon (via spawn_blocking)
        let old_index_arc = Arc::new(old_index);
        let project_root = self.project_root.clone();
        let text_extensions = self.text_extensions.clone();
        let text_filenames = self.text_filenames.clone();
        let compiled_patterns = self.compiled_patterns.clone();
        let max_lines_per_blob = self.max_lines_per_blob;

        let results: Vec<ProcessedFile> = tokio::task::spawn_blocking(move || {
            file_paths
                .par_iter()
                .filter_map(|path| {
                    // We need to inline the processing logic here since we can't capture &self
                    process_file_standalone(
                        path,
                        &old_index_arc,
                        &project_root,
                        &text_extensions,
                        &text_filenames,
                        &compiled_patterns,
                        max_lines_per_blob,
                    )
                })
                .collect()
        })
        .await
        .unwrap_or_else(|e| {
            error!("Parallel processing failed: {}", e);
            Vec::new()
        });

        if results.is_empty() {
            warn!("No files were successfully processed");
            return IndexResult {
                status: "error".to_string(),
                message: "No files could be processed".to_string(),
                stats: None,
            };
        }

        // Step 4: Build new index from results (not extend - ensures deleted files are removed)
        let mut new_index = IndexData {
            version: CURRENT_INDEX_VERSION,
            config_hash: self.config_hash.clone(),
            entries: HashMap::with_capacity(results.len()),
        };

        let mut cached_count = 0usize;
        let mut new_blobs: Vec<Blob> = Vec::new();
        // Blob hashes per newly processed file, used to detect files whose
        // upload (partially) failed so they are not recorded as indexed
        let mut new_file_hashes: Vec<(String, Vec<String>)> = Vec::new();

        for pf in results {
            match pf.result {
                ProcessedResult::Cached { entry } => {
                    cached_count += entry.blob_hashes.len();
                    new_index.entries.insert(pf.rel_path, entry);
                }
                ProcessedResult::New { blobs, entry } => {
                    new_file_hashes.push((pf.rel_path.clone(), entry.blob_hashes.clone()));
                    new_index.entries.insert(pf.rel_path, entry);
                    new_blobs.extend(blobs);
                }
            }
        }

        info!(
            "Incremental indexing: {} cached blobs, {} new blobs",
            cached_count,
            new_blobs.len()
        );

        // Step 5: Upload new blobs with adaptive strategy. A fresh clone or
        // worktree of an already-indexed repository has no local cache, yet
        // the server already holds nearly all of its content-addressed
        // blobs: one probe per round skips those instead of re-sending them.
        let (uploaded_blob_names, failed_batch_count) = if !new_blobs.is_empty() {
            self.upload_blobs_with_probe(new_blobs).await
        } else {
            info!("No new files to upload, using cached index");
            (Vec::new(), 0)
        };

        // Step 6: Files whose blobs did not all reach the server must NOT be
        // recorded as indexed. Dropping their entries makes the next round's
        // mtime check miss, so they are re-processed and re-uploaded
        // automatically. Otherwise the mtime cache would treat them as
        // uploaded forever and the server would silently miss their content.
        if failed_batch_count > 0 {
            let uploaded: HashSet<&String> = uploaded_blob_names.iter().collect();
            let mut dropped = 0usize;
            for (rel_path, hashes) in &new_file_hashes {
                if !hashes.iter().all(|hash| uploaded.contains(hash)) {
                    new_index.entries.remove(rel_path);
                    dropped += 1;
                }
            }
            if dropped > 0 {
                warn!(
                    "{} files failed to upload; they will be re-uploaded on the next indexing round",
                    dropped
                );
            }
        }

        // Step 7: Save new index (atomic write)
        let total_blobs = cached_count + uploaded_blob_names.len();
        let save_failed = if let Err(e) = self.save_index(&new_index) {
            error!("Failed to save index: {}", e);
            true
        } else {
            false
        };

        info!(
            "Indexing complete: {} files, {} total blobs",
            new_index.entries.len(),
            total_blobs
        );

        // Step 8: Determine result status
        let (status, message) = if save_failed {
            (
                "error".to_string(),
                format!(
                    "Failed to save index (indexed {} blobs, {} failed batches)",
                    total_blobs, failed_batch_count
                ),
            )
        } else if failed_batch_count > 0 {
            (
                "partial".to_string(),
                format!(
                    "Indexed {} blobs with {} failed batches (cached: {}, new: {})",
                    total_blobs,
                    failed_batch_count,
                    cached_count,
                    uploaded_blob_names.len()
                ),
            )
        } else {
            (
                "success".to_string(),
                format!(
                    "Indexed {} blobs (cached: {}, new: {})",
                    total_blobs,
                    cached_count,
                    uploaded_blob_names.len()
                ),
            )
        };

        IndexResult {
            status,
            message,
            stats: Some(IndexStats {
                total_blobs,
                existing_blobs: cached_count,
                new_blobs: uploaded_blob_names.len(),
                failed_batches: if failed_batch_count > 0 {
                    Some(failed_batch_count)
                } else {
                    None
                },
            }),
        }
    }

    /// Ask the server which of `blobs` it lacks and split them into
    /// (to_upload, already_present_names). Small rounds skip the probe (see
    /// MISSING_PROBE_MIN_BLOBS); any failure — network, or a server without
    /// the endpoint — falls back to uploading everything.
    async fn skip_present_blobs(&self, blobs: Vec<Blob>) -> (Vec<Blob>, Vec<String>) {
        if blobs.len() < MISSING_PROBE_MIN_BLOBS {
            return (blobs, Vec::new());
        }
        let names: Vec<String> = blobs
            .iter()
            .map(|b| Self::calculate_blob_name(&b.path, &b.content))
            .collect();
        let missing: HashSet<String> = match self.probe_missing(&names).await {
            Ok(missing) => missing.into_iter().collect(),
            Err(e) => {
                info!(
                    "Missing-blob probe unavailable ({}); uploading all {} blobs",
                    e,
                    blobs.len()
                );
                return (blobs, Vec::new());
            }
        };
        let mut to_upload = Vec::new();
        let mut present = Vec::new();
        for (blob, name) in blobs.into_iter().zip(names) {
            if missing.contains(&name) {
                to_upload.push(blob);
            } else {
                present.push(name);
            }
        }
        info!(
            "Server already holds {} of {} new blobs; uploading {}",
            present.len(),
            present.len() + to_upload.len(),
            to_upload.len()
        );
        (to_upload, present)
    }

    /// POST /blobs/missing: the subset of `names` the server does not hold.
    /// Automatically chunks large manifests so we stay well below the server's
    /// per-probe cap (50,000).
    async fn probe_missing(&self, names: &[String]) -> Result<Vec<String>> {
        #[derive(Serialize)]
        struct Probe<'a> {
            blob_names: &'a [String],
        }
        #[derive(Deserialize)]
        struct ProbeResponse {
            missing: Vec<String>,
        }
        let url = format!("{}/blobs/missing", self.base_url);
        let mut all_missing = Vec::new();

        for chunk in names.chunks(MISSING_PROBE_BATCH_SIZE) {
            let response = bce_http::send_retrying(
                self.client
                    .post(&url)
                    .timeout(Duration::from_secs(20))
                    .header("Content-Type", "application/json")
                    .header("User-Agent", USER_AGENT)
                    .header("x-request-id", generate_request_id())
                    .header("x-request-session-id", bce_http::session_id())
                    .header("Authorization", format!("Bearer {}", self.token))
                    .json(&Probe { blob_names: chunk }),
            )
            .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(anyhow!("HTTP {}", status));
            }
            all_missing.extend(response.json::<ProbeResponse>().await?.missing);
        }

        Ok(all_missing)
    }

    /// Collect sorted, deduplicated blob hashes from an `IndexData` snapshot.
    fn sorted_unique_blobs(index_data: &IndexData) -> Vec<String> {
        let mut blobs = index_data.get_all_blob_hashes();
        blobs.sort_unstable();
        blobs.dedup();
        blobs
    }

    /// Build a delta `BlobsPayload` against the last confirmed checkpoint when
    /// it is smaller than sending the full manifest; otherwise send full blobs.
    fn build_blobs_payload(
        current_blobs: &[String],
        prev: Option<&CheckpointState>,
    ) -> BlobsPayload {
        if let Some(prev) = prev {
            let prev_set: HashSet<&str> = prev.blob_hashes.iter().map(String::as_str).collect();
            let curr_set: HashSet<&str> = current_blobs.iter().map(String::as_str).collect();

            let added_blobs: Vec<String> = current_blobs
                .iter()
                .filter(|b| !prev_set.contains(b.as_str()))
                .cloned()
                .collect();
            let deleted_blobs: Vec<String> = prev
                .blob_hashes
                .iter()
                .filter(|b| !curr_set.contains(b.as_str()))
                .cloned()
                .collect();

            // When delta is at least as large as the full manifest (e.g. switching
            // to a very different branch), a fresh full payload is cheaper.
            if added_blobs.len() + deleted_blobs.len() < current_blobs.len() {
                return BlobsPayload {
                    checkpoint_id: Some(prev.checkpoint_id.clone()),
                    added_blobs,
                    deleted_blobs,
                };
            }
        }

        BlobsPayload {
            checkpoint_id: None,
            added_blobs: current_blobs.to_vec(),
            deleted_blobs: Vec::new(),
        }
    }

    /// Retrieval request for the current local workspace state.
    fn search_request(
        &self,
        query: &str,
        blobs: BlobsPayload,
        options: &SearchOptions,
    ) -> SearchRequest {
        let caps = server_caps(&self.base_url);
        let ws = workspace_report_for(&self.base_url, &self.project_root);
        let (path_prefix, exclude_paths) = if caps.supports_search_v2 {
            (
                options.path_prefix.clone(),
                (!options.exclude_paths.is_empty()).then(|| options.exclude_paths.clone()),
            )
        } else {
            (None, None)
        };
        SearchRequest {
            information_request: query.to_string(),
            blobs: Some(blobs),
            dialog: Vec::new(),
            max_output_length: options.max_output_length(),
            disable_codebase_retrieval: false,
            enable_commit_retrieval: false,
            project_name: ws.project_name,
            git: ws.git,
            project_id: None,
            path_prefix,
            exclude_paths,
        }
    }

    /// Execute one retrieval HTTP round (with tiered unknown-field fallback).
    async fn execute_search_once(
        &self,
        query: &str,
        blobs: BlobsPayload,
        options: &SearchOptions,
    ) -> Result<SearchAttempt> {
        let request = self.search_request(query, blobs, options);
        Self::send_search_request(
            &self.client,
            &self.base_url,
            &self.token,
            self.retrieval_timeout_secs,
            Some(&self.project_root),
            request,
        )
        .await
    }

    /// Shared retrieval HTTP sender with tiered 400 `unknown field` fallback:
    /// 1) Strip v2 filter fields (`path_prefix`/`exclude_paths`) while keeping
    ///    `project_name`/`git`/`max_output_length`/`project_id`.
    /// 2) Only if still rejected as unknown field, strip `project_name`/`git`.
    async fn send_search_request(
        client: &Client,
        base_url: &str,
        token: &str,
        retrieval_timeout_secs: u64,
        project_root: Option<&Path>,
        mut request: SearchRequest,
    ) -> Result<SearchAttempt> {
        let url = format!("{}/agents/codebase-retrieval", base_url);
        let used_checkpoint = request
            .blobs
            .as_ref()
            .is_some_and(|b| b.checkpoint_id.is_some());

        // Three passes at most:
        // attempt 0 -> initial request
        // attempt 1 -> fallback without v2 search filters (or workspace meta)
        // attempt 2 -> fallback without workspace meta (bare ACE request)
        for attempt in 0..3 {
            let request_id = generate_request_id();
            let start_time = Instant::now();

            // Lazy serialization: only serialize body if logging is enabled
            let http_request_log = if http_logger::is_enabled() {
                let request_body = serde_json::to_string(&request).ok();
                Some(HttpRequestLog {
                    method: "POST".to_string(),
                    url: url.clone(),
                    headers: http_logger::extract_headers_from_builder(
                        "application/json",
                        USER_AGENT,
                        &request_id,
                        bce_http::session_id(),
                        token,
                    ),
                    body: request_body,
                })
            } else {
                None
            };

            let response = bce_http::send_retrying(bce_http::with_repo(
                client
                    .post(&url)
                    .timeout(Duration::from_secs(retrieval_timeout_secs))
                    .header("Content-Type", "application/json")
                    .header("User-Agent", USER_AGENT)
                    .header("x-request-id", &request_id)
                    .header("x-request-session-id", bce_http::session_id())
                    .header("Authorization", format!("Bearer {}", token))
                    .json(&request),
                project_root,
            ))
            .await;

            let duration_ms = start_time.elapsed().as_millis() as u64;

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    let response_headers = if http_logger::is_enabled() {
                        http_logger::extract_response_headers(&resp)
                    } else {
                        Vec::new()
                    };

                    if !status.is_success() {
                        let text = resp.text().await.unwrap_or_default();
                        if let Some(ref req_log) = http_request_log {
                            let response_log = HttpResponseLog {
                                status: status.as_u16(),
                                headers: response_headers,
                                body: Some(text.clone()),
                            };
                            http_logger::log_request(
                                project_root,
                                req_log,
                                Some(&response_log),
                                duration_ms,
                                Some(&format!("Search failed: {} - {}", status, text)),
                            );
                        }
                        if used_checkpoint && status == reqwest::StatusCode::GONE {
                            return Ok(SearchAttempt::CheckpointGone);
                        }
                        if attempt < 2 && is_unknown_field_rejection(status.as_u16(), &text) {
                            if request.path_prefix.is_some() || request.exclude_paths.is_some() {
                                warn!("Server rejected v2 search filter fields (path_prefix/exclude_paths); retrying without them");
                                note_search_v2_unsupported(base_url);
                                request.path_prefix = None;
                                request.exclude_paths = None;
                                continue;
                            }
                            if request.git.is_some() || request.project_name.is_some() {
                                warn!("Server predates workspace fields; retrying search without them");
                                note_workspace_meta_unsupported(base_url);
                                request.project_name = None;
                                request.git = None;
                                continue;
                            }
                        }
                        return Err(anyhow!("Search failed: {} - {}", status, text));
                    }

                    let body_text = resp.text().await.unwrap_or_default();
                    if let Some(ref req_log) = http_request_log {
                        let response_log = HttpResponseLog {
                            status: status.as_u16(),
                            headers: response_headers,
                            body: Some(body_text.clone()),
                        };
                        http_logger::log_request(
                            project_root,
                            req_log,
                            Some(&response_log),
                            duration_ms,
                            None,
                        );
                    }

                    let search_response: SearchResponse = serde_json::from_str(&body_text)?;
                    return Ok(SearchAttempt::Ok(search_response));
                }
                Err(e) => {
                    let error_msg = e.to_string();
                    if let Some(ref req_log) = http_request_log {
                        http_logger::log_request(
                            project_root,
                            req_log,
                            None,
                            duration_ms,
                            Some(&error_msg),
                        );
                    }
                    return Err(anyhow!("Search request failed: {}", error_msg));
                }
            }
        }
        Err(anyhow!("Search failed: retries exhausted"))
    }

    /// Search a cloud managed project directly by `project_id` without scanning
    /// any local directory or touching `.bce-tool/`.
    pub async fn search_cloud_project(
        config: &Config,
        project_id: &str,
        query: &str,
        options: &SearchOptions,
    ) -> Result<String> {
        let project_id = project_id.trim();
        if project_id.is_empty() {
            return Err(anyhow!("project_id cannot be empty"));
        }

        info!("Searching cloud project '{}': {}", project_id, query);
        let client = Client::builder()
            .timeout(Duration::from_secs(config.retrieval_timeout_secs.max(30)))
            .build()?;

        let caps = server_caps(&config.base_url);
        let (path_prefix, exclude_paths) = if caps.supports_search_v2 {
            (
                options.path_prefix.clone(),
                (!options.exclude_paths.is_empty()).then(|| options.exclude_paths.clone()),
            )
        } else {
            (None, None)
        };

        let request = SearchRequest {
            information_request: query.to_string(),
            blobs: None,
            dialog: Vec::new(),
            max_output_length: options.max_output_length(),
            disable_codebase_retrieval: false,
            enable_commit_retrieval: false,
            project_name: None,
            git: None,
            project_id: Some(project_id.to_string()),
            path_prefix,
            exclude_paths,
        };

        let search_response = match Self::send_search_request(
            &client,
            &config.base_url,
            &config.token,
            config.retrieval_timeout_secs,
            None,
            request,
        )
        .await?
        {
            SearchAttempt::Ok(resp) => resp,
            SearchAttempt::CheckpointGone => {
                return Err(anyhow!(
                    "Search failed: unexpected 410 Gone for cloud project"
                ));
            }
        };

        let text = match search_response.formatted_retrieval {
            Some(result) if !result.is_empty() => {
                info!("Cloud search complete");
                result
            }
            _ => {
                info!("No relevant code found");
                "No relevant code context found for your query.".to_string()
            }
        };

        Ok(text)
    }

    /// Re-upload blobs reported missing by the server so stale local
    /// `index.bin` entries self-heal without manual intervention. False when
    /// some of them did not get there either.
    pub(crate) async fn heal_missing_blobs(&self, index: &IndexData) -> Result<bool> {
        self.clear_checkpoint();
        let mut index_data = self.load_index();

        match self.probe_missing(&Self::sorted_unique_blobs(index)).await {
            Ok(missing) if !missing.is_empty() => {
                let missing_set: HashSet<String> = missing.into_iter().collect();
                let before = index_data.entries.len();
                index_data
                    .entries
                    .retain(|_, entry| !entry.blob_hashes.iter().any(|h| missing_set.contains(h)));
                let evicted = before.saturating_sub(index_data.entries.len());
                warn!(
                    "Evicting {} stale file entries ({} missing blobs) from local index for re-upload",
                    evicted,
                    missing_set.len()
                );
            }
            Ok(_) => {
                warn!(
                    "Server reported missing blobs but probe returned none; clearing local index entries for full re-sync"
                );
                index_data.entries.clear();
            }
            Err(e) => {
                warn!(
                    "Missing-blob probe failed during self-heal ({}); clearing local index entries for full re-sync",
                    e
                );
                index_data.entries.clear();
            }
        }

        if let Err(e) = self.save_index(&index_data) {
            warn!("Failed to save trimmed index before self-heal: {}", e);
        }

        let reindex = self.index_project().await;
        if reindex.status == "error" {
            return Err(anyhow!(
                "Failed to re-index missing blobs: {}",
                reindex.message
            ));
        }
        Ok(reindex.status != "partial")
    }

    /// Search code context with default options
    pub async fn search_context(&self, query: &str) -> Result<String> {
        self.search_context_with_options(query, &SearchOptions::default())
            .await
    }

    /// Search code context with explicit retrieval options
    pub async fn search_context_with_options(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<String> {
        info!("Starting search: {}", query);

        // Auto-index first
        let index_result = self.index_project().await;
        if index_result.status == "error" {
            return Err(anyhow!("Failed to index project: {}", index_result.message));
        }
        if index_result.status == "partial" {
            warn!(
                "Indexing completed with some failures: {}",
                index_result.message
            );
        }

        let index_data = self.load_index();
        let (text, incomplete) = self.search_with_index(query, &index_data, options).await?;
        if !incomplete {
            return Ok(text);
        }
        if let Err(e) = self.heal_missing_blobs(&index_data).await {
            warn!(
                "Automatic self-heal failed ({}); returning server response",
                e
            );
            return Ok(text);
        }
        let (text, _) = self
            .search_with_index(query, &self.load_index(), options)
            .await?;
        Ok(text)
    }
}

/// Standalone file processing function for use in parallel context
/// (cannot capture &self in spawn_blocking closure)
fn process_file_standalone(
    path: &Path,
    old_index: &IndexData,
    project_root: &Path,
    _text_extensions: &HashSet<String>,
    _text_filenames: &HashSet<String>,
    _compiled_patterns: &[(String, Option<Regex>)],
    max_lines_per_blob: usize,
) -> Option<ProcessedFile> {
    // Calculate relative path
    let rel_path = match path.strip_prefix(project_root) {
        Ok(p) => normalize_relative_path(&p.to_string_lossy()),
        Err(_) => return None,
    };

    // Helper to preserve old entry on transient errors
    let preserve_old = || -> Option<ProcessedFile> {
        old_index
            .entries
            .get(&rel_path)
            .map(|cached| ProcessedFile {
                rel_path: rel_path.clone(),
                result: ProcessedResult::Cached {
                    entry: cached.clone(),
                },
            })
    };

    // Get metadata
    // NotFound = file deleted, don't preserve; other errors = transient, preserve old entry
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return preserve_old(),
    };

    // Check file size before reading
    if metadata.len() > MAX_BLOB_SIZE as u64 {
        return None;
    }

    let mtime = match metadata.modified() {
        Ok(t) => t,
        Err(_) => return preserve_old(),
    };

    let duration = mtime.duration_since(UNIX_EPOCH).unwrap_or_default();
    let mtime_secs = duration.as_secs();
    let mtime_nanos = duration.subsec_nanos();
    let size = metadata.len();

    // Check cache
    // For high-precision filesystems (mtime_nanos != 0): use mtime+size for cache hit
    // For low-precision filesystems (mtime_nanos == 0): use mtime_secs+size, then verify by hash
    if let Some(cached) = old_index.entries.get(&rel_path) {
        if cached.mtime_secs == mtime_secs && cached.size == size && !cached.blob_hashes.is_empty()
        {
            // High precision: mtime_nanos match confirms cache hit
            if mtime_nanos != 0 && cached.mtime_nanos == mtime_nanos {
                return Some(ProcessedFile {
                    rel_path,
                    result: ProcessedResult::Cached {
                        entry: cached.clone(),
                    },
                });
            }
            // Low precision (mtime_nanos=0): read file, compute hash, compare with cached
            // If hash matches, it's a cache hit (avoid re-upload)
            if mtime_nanos == 0 {
                if let Ok(content) = IndexManager::read_file_with_encoding(path) {
                    if !IndexManager::is_binary_content(&content) {
                        let clean_content = IndexManager::sanitize_content(&content);
                        if clean_content.len() <= MAX_BLOB_SIZE {
                            let blobs = split_file_content_standalone(
                                &rel_path,
                                &clean_content,
                                max_lines_per_blob,
                            );
                            let new_hashes: Vec<String> = blobs
                                .iter()
                                .map(|b| IndexManager::calculate_blob_name(&b.path, &b.content))
                                .collect();
                            // Hash match = content unchanged, use cached entry with updated mtime
                            if new_hashes == cached.blob_hashes {
                                let updated_entry = FileEntry {
                                    mtime_secs,
                                    mtime_nanos: 0,
                                    size,
                                    blob_hashes: cached.blob_hashes.clone(),
                                };
                                return Some(ProcessedFile {
                                    rel_path,
                                    result: ProcessedResult::Cached {
                                        entry: updated_entry,
                                    },
                                });
                            }
                            // Hash mismatch = content changed, return as new
                            return Some(ProcessedFile {
                                rel_path,
                                result: ProcessedResult::New {
                                    blobs,
                                    entry: FileEntry {
                                        mtime_secs,
                                        mtime_nanos: 0,
                                        size,
                                        blob_hashes: new_hashes,
                                    },
                                },
                            });
                        }
                    }
                }
            }
        }
    }

    // Cache miss - read and process file
    // Try to read file; handle deletion that may occur between metadata check and read
    let content = match fs::read(path) {
        Ok(bytes) => {
            // Decode with encoding detection
            match IndexManager::decode_bytes_with_encoding(&bytes) {
                Ok(c) => c,
                Err(_) => return preserve_old(),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return preserve_old(), // Other read errors: preserve old entry
    };

    // Skip binary files
    if IndexManager::is_binary_content(&content) {
        return None;
    }

    let clean_content = IndexManager::sanitize_content(&content);

    if clean_content.len() > MAX_BLOB_SIZE {
        return None;
    }

    let blobs = split_file_content_standalone(&rel_path, &clean_content, max_lines_per_blob);
    let blob_hashes: Vec<String> = blobs
        .iter()
        .map(|b| IndexManager::calculate_blob_name(&b.path, &b.content))
        .collect();

    let entry = FileEntry {
        mtime_secs,
        mtime_nanos,
        size,
        blob_hashes,
    };

    // Content-hash dedup: if mtime/size drifted (e.g. git checkout, touch,
    // no-op save) but the chunk hashes match the previously uploaded entry,
    // refresh mtime locally and skip re-uploading.
    if let Some(cached) = old_index.entries.get(&rel_path) {
        if !entry.blob_hashes.is_empty() && cached.blob_hashes == entry.blob_hashes {
            return Some(ProcessedFile {
                rel_path,
                result: ProcessedResult::Cached { entry },
            });
        }
    }

    Some(ProcessedFile {
        rel_path,
        result: ProcessedResult::New { blobs, entry },
    })
}

/// Standalone file content splitting for use in parallel context
fn split_file_content_standalone(
    file_path: &str,
    content: &str,
    max_lines_per_blob: usize,
) -> Vec<Blob> {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();

    let max_lines = if max_lines_per_blob == 0 {
        800
    } else {
        max_lines_per_blob
    };

    if total_lines <= max_lines {
        return vec![Blob {
            path: file_path.to_string(),
            content: content.to_string(),
        }];
    }

    let num_chunks = total_lines.div_ceil(max_lines);
    let mut blobs = Vec::new();

    for chunk_idx in 0..num_chunks {
        let start_line = chunk_idx * max_lines;
        let end_line = (start_line + max_lines).min(total_lines);
        let chunk_lines: Vec<&str> = lines[start_line..end_line].to_vec();
        let chunk_content = chunk_lines.join("\n");
        let chunk_path = format!("{}#chunk{}of{}", file_path, chunk_idx + 1, num_chunks);

        blobs.push(Blob {
            path: chunk_path,
            content: chunk_content,
        });
    }

    blobs
}

/// Standalone file path collection for use in spawn_blocking
fn collect_file_paths_standalone(
    project_root: &Path,
    text_extensions: &HashSet<String>,
    text_filenames: &HashSet<String>,
    compiled_patterns: &[(String, Option<Regex>)],
) -> Vec<PathBuf> {
    let mut ignore = HierarchicalIgnore::new(project_root.to_path_buf());

    WalkDir::new(project_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let is_dir = e.file_type().is_dir();
            if should_exclude_standalone(e.path(), is_dir, project_root, &ignore, compiled_patterns)
            {
                return false;
            }
            if is_dir {
                ignore.load_dir(e.path());
            }
            true
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| is_indexable_file_standalone(e.path(), text_extensions, text_filenames))
        .map(|e| e.into_path())
        .collect()
}

/// Standalone exclude check for use in spawn_blocking
fn should_exclude_standalone(
    path: &Path,
    is_dir: bool,
    project_root: &Path,
    ignore: &HierarchicalIgnore,
    compiled_patterns: &[(String, Option<Regex>)],
) -> bool {
    let relative_path = match path.strip_prefix(project_root) {
        Ok(p) => p,
        Err(_) => {
            // Fail-closed: if we can't determine the relative path, exclude the file for safety
            // This can happen due to path normalization issues (e.g., Windows \\?\ prefixes)
            warn!(
                "Path prefix mismatch, excluding for safety: {:?} vs {:?}",
                path, project_root
            );
            return true;
        }
    };

    if is_dir && is_skipped_dir(path, project_root) {
        return true;
    }

    let path_str = normalize_relative_path(&relative_path.to_string_lossy());

    // Check hierarchical .gitignore / .bceignore
    if ignore.is_ignored(&path_str, is_dir) {
        return true;
    }

    // Check exclude patterns using precompiled regexes
    let path_parts: Vec<&str> = path_str.split('/').collect();
    for (pattern, compiled_regex) in compiled_patterns {
        if let Some(regex) = compiled_regex {
            // Check each path component
            for part in &path_parts {
                if regex.is_match(part) {
                    return true;
                }
            }
            // Check full path
            if regex.is_match(&path_str) {
                return true;
            }
        } else {
            // Fallback to string matching if regex failed to compile
            for part in &path_parts {
                if *part == pattern {
                    return true;
                }
            }
            if path_str == *pattern {
                return true;
            }
        }
    }

    false
}

/// Standalone indexable file check for use in spawn_blocking
fn is_indexable_file_standalone(
    path: &Path,
    text_extensions: &HashSet<String>,
    text_filenames: &HashSet<String>,
) -> bool {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();

    text_filenames.contains(filename) || (!ext.is_empty() && text_extensions.contains(&ext))
}
