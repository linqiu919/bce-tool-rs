//! Project root detection utilities

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

use serde::Serialize;
use sha2::{Digest, Sha256};

/// Get the .bce-tool directory path for a project
/// Creates the directory if it doesn't exist
pub fn get_bce_dir(project_root: &Path) -> PathBuf {
    let bce_dir = project_root.join(".bce-tool");

    if !bce_dir.exists() {
        if let Err(e) = fs::create_dir_all(&bce_dir) {
            tracing::warn!("Failed to create .bce-tool directory: {}", e);
        } else {
            // Try to add .bce-tool to .gitignore
            add_to_gitignore(project_root);
        }
    }

    bce_dir
}

/// Add .bce-tool to .gitignore
fn add_to_gitignore(project_root: &Path) {
    let gitignore_path = project_root.join(".gitignore");

    let content = if gitignore_path.exists() {
        match fs::read_to_string(&gitignore_path) {
            Ok(c) => c,
            Err(_) => return,
        }
    } else {
        String::new()
    };

    // Check if already included
    if gitignore_has_bce_tool(&content) {
        return;
    }

    // Add .bce-tool to .gitignore
    let new_content = if content.ends_with('\n') || content.is_empty() {
        format!("{}.bce-tool/\n", content)
    } else {
        format!("{}\n.bce-tool/\n", content)
    };

    if let Err(e) = fs::write(&gitignore_path, new_content) {
        tracing::warn!("Failed to update .gitignore: {}", e);
    }
}

fn gitignore_has_bce_tool(content: &str) -> bool {
    content.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let entry = line.split('#').next().unwrap_or(line).trim();
        entry == ".bce-tool" || entry == ".bce-tool/"
    })
}

/// Get index file path
pub fn get_index_file_path(project_root: &Path) -> PathBuf {
    let bce_dir = get_bce_dir(project_root);
    bce_dir.join("index.bin")
}

/// Check whether a directory is inside a Git repository.
/// Walks up from `path` through its ancestors looking for a `.git` entry.
/// `.git` may be a directory (normal repo) or a file (worktree / submodule).
pub fn is_inside_git_repo(path: &Path) -> bool {
    path.ancestors().any(|p| p.join(".git").exists())
}

/// Git facts about a checkout, read straight from `.git` (no git binary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorkspace {
    /// Root of this checkout: the directory holding `.git`.
    pub root: PathBuf,
    /// Root of the main checkout: for a linked worktree the one it belongs to,
    /// otherwise the same as root.
    pub main_root: PathBuf,
    /// Folder name of the repository this checkout belongs to. For a linked
    /// worktree that is the main repository (`.git/worktrees/<x>` points
    /// back to it); otherwise the checkout itself.
    pub repo_name: String,
    /// Checked-out branch, or "HEAD" when detached.
    pub branch: String,
    /// True for a linked `git worktree` checkout (`.git` is a file carrying
    /// a `commondir` pointer); false for the main checkout and submodules.
    pub worktree: bool,
}

/// Locate the checkout containing `path` and read its branch / worktree
/// state. None outside git.
pub fn detect_git_workspace(path: &Path) -> Option<GitWorkspace> {
    let root = path.ancestors().find(|p| p.join(".git").exists())?;
    let dot_git = root.join(".git");
    let (git_dir, worktree, repo_root) = if dot_git.is_dir() {
        (dot_git, false, root.to_path_buf())
    } else {
        // `.git` file: "gitdir: <path>" — a linked worktree
        // (.git/worktrees/<x>) or a submodule (.git/modules/<x>). Only
        // worktrees carry a `commondir` pointer back to the main repository.
        let text = fs::read_to_string(&dot_git).ok()?;
        let target = text.trim().strip_prefix("gitdir:")?.trim();
        let git_dir = resolve_from(root, target);
        match fs::read_to_string(git_dir.join("commondir")) {
            Ok(common) => {
                let common_dir = resolve_from(&git_dir, common.trim());
                let main_root =
                    repo_root_of_git_dir(&common_dir).unwrap_or_else(|| root.to_path_buf());
                (git_dir, true, main_root)
            }
            Err(_) => (git_dir, false, root.to_path_buf()),
        }
    };
    let branch = fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|head| {
            head.trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string)
        })
        .unwrap_or_else(|| "HEAD".to_string());
    let mut repo_name = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(stem) = repo_name.strip_suffix(".git") {
        repo_name = stem.to_string();
    }
    Some(GitWorkspace {
        root: root.to_path_buf(),
        main_root: repo_root,
        repo_name,
        branch,
        worktree,
    })
}

/// The remote's default branch as `git clone` recorded it (origin/HEAD), with
/// linked worktrees resolved to their main repository. None when unknown.
pub fn default_branch(path: &Path) -> Option<String> {
    fs::read_to_string(shared_git_dir(path)?.join("refs/remotes/origin/HEAD"))
        .ok()?
        .trim()
        .strip_prefix("ref: refs/remotes/origin/")
        .map(str::to_string)
}

/// The git dir with the refs and config that all worktrees of a repository
/// share.
fn shared_git_dir(path: &Path) -> Option<PathBuf> {
    let root = path.ancestors().find(|p| p.join(".git").exists())?;
    let mut git_dir = root.join(".git");
    if !git_dir.is_dir() {
        let text = fs::read_to_string(&git_dir).ok()?;
        git_dir = resolve_from(root, text.trim().strip_prefix("gitdir:")?.trim());
        if let Ok(common) = fs::read_to_string(git_dir.join("commondir")) {
            git_dir = resolve_from(&git_dir, common.trim());
        }
    }
    Some(git_dir)
}

/// Fingerprint of the repository `path` belongs to, taken from the address of
/// its `origin` remote (or its first one). It lets the server recognize one
/// repository in every member's clone without learning the address.
pub fn repo_key(path: &Path) -> Option<String> {
    let config = fs::read_to_string(shared_git_dir(path)?.join("config")).ok()?;
    let mut remote = None;
    let mut first = None;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            remote = line
                .strip_prefix("[remote \"")
                .and_then(|rest| rest.split('"').next());
            continue;
        }
        let (Some(name), Some((key, value))) = (remote, line.split_once('=')) else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("url") {
            continue;
        }
        let url = value.trim().trim_matches('"');
        if name == "origin" {
            return repo_key_of(url);
        }
        first.get_or_insert(url);
    }
    repo_key_of(first?)
}

/// SHA-256 of a remote address without what differs between clones: "host/path"
/// in lower case, no protocol, user, port or ".git". The server computes the
/// same in internal/gitsync/repokey.go; keep both in step.
fn repo_key_of(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (host, path) = match remote.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => return None,
        Some((_, rest)) => {
            let (host, path) = rest.split_once('/')?;
            let host = host.rsplit('@').next()?;
            match host.rsplit_once(':') {
                Some((name, _)) if !host.ends_with(']') => (name, path),
                _ => (host, path),
            }
        }
        // The short form of ssh: [user@]host:path.
        None => {
            let (host, path) = remote.split_once(':')?;
            if host.contains(['/', '\\']) {
                return None;
            }
            (host.rsplit('@').next()?, path)
        }
    };
    let path = path.to_ascii_lowercase();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = path.trim_end_matches('/');
    // A one-letter host is a Windows drive.
    if host.len() < 2 || path.is_empty() {
        return None;
    }
    let name = format!("{}/{}", host.to_ascii_lowercase(), path);
    Some(hex::encode(Sha256::digest(name)))
}

/// Working tree a git dir belongs to: `<root>/.git` → `<root>`; a bare
/// repository (`repo.git`) is its own root.
fn repo_root_of_git_dir(git_dir: &Path) -> Option<PathBuf> {
    if git_dir.file_name().is_some_and(|n| n == ".git") {
        git_dir.parent().map(Path::to_path_buf)
    } else {
        Some(git_dir.to_path_buf())
    }
}

/// Resolve a possibly relative path against `base`, folding `.` and `..`
/// lexically (git writes `gitdir` / `commondir` pointers as relative paths).
fn resolve_from(base: &Path, target: &str) -> PathBuf {
    let target = Path::new(target);
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Git block attached to server requests. Its presence (not just its values)
/// tells the server the branch is tracked, so sibling branches and worktrees
/// of one repository are archived as separate console projects.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GitMeta {
    pub branch: String,
    pub worktree: bool,
}

/// Workspace identity a request reports: the project name the console lists
/// it under and, inside git, the git block.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceReport {
    pub project_name: Option<String>,
    pub git: Option<GitMeta>,
}

/// Per-server capability flags learned via graceful 400 unknown-field fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerApiCaps {
    /// Whether the server accepts `project_name` and `git` workspace metadata fields.
    pub supports_workspace_meta: bool,
    /// Whether the server accepts v2 search filter fields (`path_prefix`, `exclude_paths`).
    pub supports_search_v2: bool,
}

impl Default for ServerApiCaps {
    fn default() -> Self {
        Self {
            supports_workspace_meta: true,
            supports_search_v2: true,
        }
    }
}

/// Legacy process-wide fallback flag retained for compatibility with callers
/// that do not supply a `base_url`.
static LEGACY_SERVER: AtomicBool = AtomicBool::new(false);

fn server_caps_store() -> &'static RwLock<HashMap<String, ServerApiCaps>> {
    static CAPS: OnceLock<RwLock<HashMap<String, ServerApiCaps>>> = OnceLock::new();
    CAPS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn normalize_server_key(base_url: &str) -> &str {
    base_url.trim().trim_end_matches('/')
}

/// Query cached capability flags for `base_url` (defaults to all supported).
pub fn server_caps(base_url: &str) -> ServerApiCaps {
    let key = normalize_server_key(base_url);
    if !key.is_empty() {
        if let Ok(map) = server_caps_store().read() {
            if let Some(caps) = map.get(key) {
                return *caps;
            }
        }
    }
    let mut caps = ServerApiCaps::default();
    if LEGACY_SERVER.load(Ordering::Relaxed) {
        caps.supports_workspace_meta = false;
    }
    caps
}

/// Record that `base_url` rejected v2 search filter fields (`path_prefix` /
/// `exclude_paths`) while keeping workspace metadata enabled.
pub fn note_search_v2_unsupported(base_url: &str) {
    let key = normalize_server_key(base_url);
    if key.is_empty() {
        return;
    }
    if let Ok(mut map) = server_caps_store().write() {
        let entry = map.entry(key.to_string()).or_default();
        entry.supports_search_v2 = false;
    }
}

/// Record that `base_url` predates `project_name` / `git` workspace fields.
pub fn note_workspace_meta_unsupported(base_url: &str) {
    let key = normalize_server_key(base_url);
    if key.is_empty() {
        LEGACY_SERVER.store(true, Ordering::Relaxed);
        return;
    }
    if let Ok(mut map) = server_caps_store().write() {
        let entry = map.entry(key.to_string()).or_default();
        entry.supports_workspace_meta = false;
    }
}

/// Legacy compatibility helper: marks workspace metadata unsupported globally.
pub fn note_legacy_server() {
    LEGACY_SERVER.store(true, Ordering::Relaxed);
}

pub fn is_unknown_field_rejection(status: u16, body: &str) -> bool {
    status == 400 && body.contains("unknown field")
}

/// Compute what a request from `project_root` reports about its workspace for
/// a specific server `base_url`.
pub fn workspace_report_for(base_url: &str, project_root: &Path) -> WorkspaceReport {
    if !server_caps(base_url).supports_workspace_meta {
        return WorkspaceReport::default();
    }
    compute_workspace_report(project_root)
}

/// Compute what a request from `project_root` reports about its workspace.
/// A linked worktree is listed under the repository it belongs to rather
/// than its own (often throwaway) folder name; a sub-directory of a checkout
/// keeps its own folder name, as before.
pub fn workspace_report(project_root: &Path) -> WorkspaceReport {
    if LEGACY_SERVER.load(Ordering::Relaxed) {
        return WorkspaceReport::default();
    }
    compute_workspace_report(project_root)
}

fn compute_workspace_report(project_root: &Path) -> WorkspaceReport {
    let folder = project_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nonempty = |s: String| if s.is_empty() { None } else { Some(s) };
    match detect_git_workspace(project_root) {
        Some(git) => {
            let name = if git.worktree && git.root.as_path() == project_root {
                git.repo_name.clone()
            } else {
                folder
            };
            WorkspaceReport {
                project_name: nonempty(name),
                git: Some(GitMeta {
                    branch: git.branch,
                    worktree: git.worktree,
                }),
            }
        }
        None => WorkspaceReport {
            project_name: nonempty(folder),
            git: None,
        },
    }
}

/// AI-facing notice returned by MCP tools when the target directory is not
/// inside a Git repository, so the model understands why the tool is
/// unavailable and can explain it to the user instead of retrying blindly.
pub fn non_git_repo_notice(path: &str) -> String {
    format!(
        "TOOL UNAVAILABLE: '{}' is not managed by Git (no .git found in this directory or any parent).\n\
         bce-tool only works inside Git repositories, to avoid indexing personal folders (e.g. Downloads or Desktop).\n\
         Please inform the user: the current folder is not a Git repository, so codebase search and prompt enhancement cannot be used here.\n\
         Suggested fixes: run 'git init' in the project root if this is a real project, or reopen a Git-managed project directory.\n\
         Do not retry this tool on the same directory.",
        path
    )
}
