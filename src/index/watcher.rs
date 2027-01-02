//! Resident project sessions with OS file-watcher-driven background sync.
//!
//! Used by the long-lived MCP server so repeated `search_context` calls on a
//! warm project avoid full-tree `WalkDir` scans and pre-upload edits in the
//! background while the user/AI is working. One-shot CLI `--search` continues
//! to call `IndexManager` directly with zero resident overhead.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::index::manager::{
    has_skipped_ancestor, is_hard_skipped_relative_path, HierarchicalIgnore, ProcessedFile,
    ProcessedResult,
};
use crate::index::{Blob, IndexData, IndexManager, SearchOptions, MAX_PROJECT_BYTES};
use crate::utils::path_normalizer::{normalize_path, normalize_relative_path, RuntimeEnv};

/// Trailing debounce window before background sync flushes dirty paths.
const WATCH_DEBOUNCE_DELAY: Duration = Duration::from_millis(500);

/// Upper bound on debounce deferral under continuous file writes.
const WATCH_MAX_DEBOUNCE_WAIT: Duration = Duration::from_millis(2000);

/// How long files that failed to upload wait before they are tried again.
const UPLOAD_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Maximum number of concurrently watched projects kept warm in one MCP server.
const MAX_WATCHED_PROJECTS: usize = 16;

#[derive(Default)]
struct PendingChanges {
    paths: HashSet<PathBuf>,
    needs_full_rescan: bool,
}

impl PendingChanges {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && !self.needs_full_rescan
    }

    fn merge(&mut self, other: PendingChanges) {
        self.paths.extend(other.paths);
        self.needs_full_rescan |= other.needs_full_rescan;
    }
}

struct SyncState {
    initialized: bool,
    watcher_active: bool,
    index_data: Option<Arc<IndexData>>,
    ignore: HierarchicalIgnore,
    /// What failed to upload and when to try it again.
    retry: PendingChanges,
    retry_at: Instant,
    /// Kept alive for the lifetime of the session; dropped when the session is evicted.
    _watcher: Option<RecommendedWatcher>,
    bg_task: Option<JoinHandle<()>>,
}

struct SessionInner {
    manager: Arc<IndexManager>,
    pending: Arc<StdMutex<PendingChanges>>,
    notify: Arc<Notify>,
    sync_lock: AsyncMutex<SyncState>,
}

/// Long-lived indexing & watcher session for a single workspace root.
struct ProjectSession {
    inner: Arc<SessionInner>,
}

impl Drop for ProjectSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.sync_lock.try_lock() {
            if let Some(handle) = guard.bg_task.take() {
                handle.abort();
            }
            guard._watcher = None;
        }
    }
}

struct IncrementalPlan {
    updated_index: IndexData,
    new_blobs: Vec<Blob>,
    new_file_hashes: Vec<(String, Vec<String>)>,
    changed: bool,
    over_size_limit: bool,
}

impl SessionInner {
    fn new(manager: Arc<IndexManager>) -> Self {
        let project_root = manager.project_root().to_path_buf();
        Self {
            manager,
            pending: Arc::new(StdMutex::new(PendingChanges::default())),
            notify: Arc::new(Notify::new()),
            sync_lock: AsyncMutex::new(SyncState {
                initialized: false,
                watcher_active: false,
                index_data: None,
                ignore: HierarchicalIgnore::new(project_root),
                retry: PendingChanges::default(),
                retry_at: Instant::now(),
                _watcher: None,
                bg_task: None,
            }),
        }
    }

    /// Start the OS file watcher and background debounce loop (idempotent).
    fn ensure_watcher_started(self: &Arc<Self>, state: &mut SyncState) {
        if state.watcher_active {
            return;
        }

        let project_root = self.manager.project_root().to_path_buf();
        let canonical_root = fs::canonicalize(&project_root).ok();
        let pending = self.pending.clone();
        let notify = self.notify.clone();

        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let event = match res {
                Ok(ev) => ev,
                Err(err) => {
                    warn!("File watcher error: {}", err);
                    if let Ok(mut p) = pending.lock() {
                        p.needs_full_rescan = true;
                    }
                    notify.notify_one();
                    return;
                }
            };

            // Linux also reports files being opened. Reading is no change, and a
            // scan opens every ignore file, which would set off the next scan.
            if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan() {
                return;
            }

            let mut should_wake = false;
            let Ok(mut p) = pending.lock() else {
                return;
            };

            if event.need_rescan() {
                p.needs_full_rescan = true;
                should_wake = true;
            }

            for raw_path in event.paths {
                let rel = raw_path
                    .strip_prefix(&project_root)
                    .or_else(|_| {
                        canonical_root
                            .as_ref()
                            .ok_or(())
                            .and_then(|cr| raw_path.strip_prefix(cr).map_err(|_| ()))
                    })
                    .ok();

                let Some(rel) = rel else {
                    continue;
                };

                if rel.as_os_str().is_empty() || is_hard_skipped_relative_path(rel) {
                    continue;
                }

                // Changes to `.gitignore` or `.bceignore` can include previously
                // skipped files or exclude previously indexed ones -> full rescan.
                if rel
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name == ".gitignore" || name == ".bceignore")
                {
                    p.needs_full_rescan = true;
                    should_wake = true;
                    continue;
                }

                p.paths.insert(project_root.join(rel));
                should_wake = true;
            }

            drop(p);
            if should_wake {
                notify.notify_one();
            }
        });

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(err) => {
                warn!(
                    "Failed to initialize file watcher for {:?} ({}); falling back to on-demand scans",
                    self.manager.project_root(),
                    err
                );
                return;
            }
        };

        if let Err(err) = watcher.watch(self.manager.project_root(), RecursiveMode::Recursive) {
            warn!(
                "Failed to watch {:?} ({}); falling back to on-demand scans",
                self.manager.project_root(),
                err
            );
            return;
        }

        let weak_self = Arc::downgrade(self);
        let notify_bg = self.notify.clone();
        let bg_task = tokio::spawn(async move {
            loop {
                notify_bg.notified().await;
                let first_at = Instant::now();
                loop {
                    let remaining_max = WATCH_MAX_DEBOUNCE_WAIT.saturating_sub(first_at.elapsed());
                    if remaining_max.is_zero() {
                        break;
                    }
                    let wait = WATCH_DEBOUNCE_DELAY.min(remaining_max);
                    match tokio::time::timeout(wait, notify_bg.notified()).await {
                        Ok(()) => continue,
                        Err(_) => break,
                    }
                }

                let Some(strong) = weak_self.upgrade() else {
                    break;
                };
                strong.flush_background().await;
            }
        });

        state._watcher = Some(watcher);
        state.bg_task = Some(bg_task);
        state.watcher_active = true;
        info!(
            "Started real-time file watcher for {:?}",
            self.manager.project_root()
        );
    }

    fn stop_watcher(state: &mut SyncState) {
        if let Some(task) = state.bg_task.take() {
            task.abort();
        }
        state._watcher = None;
        state.watcher_active = false;
    }

    fn take_pending(&self) -> PendingChanges {
        self.pending
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default()
    }

    async fn flush_background(&self) {
        let mut state = self.sync_lock.lock().await;
        if !state.initialized {
            return;
        }
        match self.flush_pending_locked(&mut state).await {
            Ok(true) => {
                if let Some(ref index_data) = state.index_data {
                    self.manager.sync_checkpoint(index_data.as_ref()).await;
                }
            }
            Ok(false) => {}
            Err(err) => {
                warn!(
                    "Background sync failed for {:?}: {}",
                    self.manager.project_root(),
                    err
                );
            }
        }
    }

    /// Run a full `index_project` pass and populate in-memory session state.
    async fn run_full_index_locked(&self, state: &mut SyncState) -> Result<()> {
        // Clear any pending deltas since we are about to scan the entire workspace.
        let _ = self.take_pending();
        state.retry = PendingChanges::default();

        let index_result = self.manager.index_project().await;
        if index_result.status == "error" {
            state.initialized = false;
            return Err(anyhow!("Failed to index project: {}", index_result.message));
        }
        if index_result.status == "partial" {
            warn!(
                "Indexing completed with some failures: {}",
                index_result.message
            );
            Self::retry_all_later(state);
        }

        state.index_data = Some(Arc::new(self.manager.load_index()));
        state.ignore = HierarchicalIgnore::new(self.manager.project_root().to_path_buf());
        state.initialized = true;
        Ok(())
    }

    fn retry_all_later(state: &mut SyncState) {
        state.retry.needs_full_rescan = true;
        state.retry_at = Instant::now() + UPLOAD_RETRY_DELAY;
    }

    /// Flush all queued watcher paths against `state` while holding `sync_lock`.
    /// Returns `Ok(true)` when the indexed blob set may have changed and is
    /// eligible for a background `POST /checkpoint-blobs` advance.
    async fn flush_pending_locked(&self, state: &mut SyncState) -> Result<bool> {
        let mut pending = self.take_pending();
        if !state.retry.is_empty() && Instant::now() >= state.retry_at {
            pending.merge(std::mem::take(&mut state.retry));
        }
        if pending.is_empty() {
            return Ok(false);
        }

        if pending.needs_full_rescan || !state.initialized || state.index_data.is_none() {
            debug!(
                "Triggering full rescan for {:?} (rescan={}, initialized={})",
                self.manager.project_root(),
                pending.needs_full_rescan,
                state.initialized
            );
            self.run_full_index_locked(state).await?;
            return Ok(true);
        }

        let base_index = state
            .index_data
            .as_ref()
            .expect("checked is_some above")
            .as_ref()
            .clone();
        let manager = self.manager.clone();
        let dirty_paths: Vec<PathBuf> = pending.paths.into_iter().collect();
        let mut ignore = std::mem::replace(
            &mut state.ignore,
            HierarchicalIgnore::new(manager.project_root().to_path_buf()),
        );

        // Perform filesystem stat truth-verification, directory expansion, and
        // file hashing off the async reactor.
        let (plan, updated_ignore) = tokio::task::spawn_blocking(move || {
            let plan = build_incremental_plan(&manager, base_index, dirty_paths, &mut ignore);
            (plan, ignore)
        })
        .await
        .map_err(|e| anyhow!("Incremental sync task failed: {}", e))?;

        state.ignore = updated_ignore;

        if plan.over_size_limit {
            warn!(
                "Incremental sync detected workspace exceeding {}MB limit; deferring to full check",
                MAX_PROJECT_BYTES / (1024 * 1024)
            );
            state.initialized = false;
            return Ok(false);
        }

        let mut next_index = plan.updated_index;
        let mut changed = plan.changed;
        let mut failed_batches = 0usize;

        if !plan.new_blobs.is_empty() {
            let blob_count = plan.new_blobs.len();
            let (uploaded_names, failed) =
                self.manager.upload_blobs_with_probe(plan.new_blobs).await;
            failed_batches = failed;

            // Never record files whose blobs did not all upload (self-healing invariant).
            if failed_batches > 0 {
                let uploaded: HashSet<&String> = uploaded_names.iter().collect();
                let mut dropped = 0usize;
                for (rel_path, hashes) in &plan.new_file_hashes {
                    if !hashes.iter().all(|h| uploaded.contains(h)) {
                        next_index.entries.remove(rel_path);
                        state
                            .retry
                            .paths
                            .insert(self.manager.project_root().join(rel_path));
                        dropped += 1;
                    }
                }
                if dropped > 0 {
                    state.retry_at = Instant::now() + UPLOAD_RETRY_DELAY;
                    warn!(
                        "Real-time sync: {} file(s) failed to upload and will be tried again",
                        dropped
                    );
                }
            } else {
                info!(
                    "Real-time sync uploaded {} chunk(s) for {:?}",
                    blob_count,
                    self.manager.project_root()
                );
            }
            changed = true;
        }

        if changed {
            if let Err(err) = self.manager.save_index(&next_index) {
                warn!(
                    "Failed to persist updated index after incremental sync: {}",
                    err
                );
            }
            state.index_data = Some(Arc::new(next_index));
        }

        Ok(changed && failed_batches == 0)
    }

    /// Execute `search_context` using the warm session and incremental sync.
    async fn search_context_with_options(
        self: &Arc<Self>,
        query: &str,
        options: &SearchOptions,
    ) -> Result<String> {
        info!("Starting search (session): {}", query);

        let mut index_snapshot = {
            let mut state = self.sync_lock.lock().await;

            if !state.initialized {
                // Watching comes first, so that edits made during the scan count.
                self.ensure_watcher_started(&mut state);
                if let Err(err) = self.run_full_index_locked(&mut state).await {
                    Self::stop_watcher(&mut state);
                    return Err(err);
                }
            } else if !state.watcher_active {
                // Watcher failed to start on this OS/repo: degrade to on-demand full scan.
                self.run_full_index_locked(&mut state).await?;
            } else {
                let _ = self.flush_pending_locked(&mut state).await?;
                if !state.initialized {
                    self.run_full_index_locked(&mut state).await?;
                }
            }

            state
                .index_data
                .clone()
                .ok_or_else(|| anyhow!("No index data available after sync"))?
        };

        let mut healed = false;
        loop {
            // Run retrieval outside `sync_lock` so watcher events keep queuing freely.
            let (result, incomplete) = self
                .manager
                .search_with_index(query, index_snapshot.as_ref(), options)
                .await?;
            if !incomplete || healed {
                return Ok(result);
            }

            // Searches that run at the same time find the same blobs missing.
            // The first one uploads them, the others go on with its index.
            let mut state = self.sync_lock.lock().await;
            let current = match state.index_data.clone() {
                Some(current) if !Arc::ptr_eq(&current, &index_snapshot) => current,
                _ => {
                    match self.manager.heal_missing_blobs(&index_snapshot).await {
                        Ok(true) => {}
                        Ok(false) => Self::retry_all_later(&mut state),
                        Err(e) => {
                            warn!(
                                "Automatic self-heal failed ({}); returning server response",
                                e
                            );
                            return Ok(result);
                        }
                    }
                    healed = true;
                    let current = Arc::new(self.manager.load_index());
                    state.index_data = Some(current.clone());
                    state.initialized = true;
                    current
                }
            };
            index_snapshot = current;
        }
    }
}

/// Inspect dirty paths on disk (ignoring OS event kinds) and build the
/// incremental upload & index update plan. Like the full scan it does not follow
/// symbolic links.
fn build_incremental_plan(
    manager: &IndexManager,
    mut index_data: IndexData,
    dirty_paths: Vec<PathBuf>,
    ignore: &mut HierarchicalIgnore,
) -> IncrementalPlan {
    let project_root = manager.project_root();
    let mut candidate_files: HashSet<PathBuf> = HashSet::new();
    let mut changed = false;

    for abs_path in dirty_paths {
        let Ok(rel) = abs_path.strip_prefix(project_root) else {
            continue;
        };
        let rel_str = normalize_relative_path(&rel.to_string_lossy());
        if rel_str.is_empty() {
            continue;
        }

        // Skip if any ancestor below project_root is a hard-skipped directory
        // (e.g. nested worktree `.git` or virtualenv `pyvenv.cfg`).
        if has_skipped_ancestor(&abs_path, project_root) {
            if remove_path_or_prefix(&mut index_data, &rel_str) {
                changed = true;
            }
            continue;
        }

        match fs::symlink_metadata(&abs_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if remove_path_or_prefix(&mut index_data, &rel_str) {
                    changed = true;
                }
            }
            Err(_) => {
                // Transient stat error (e.g. file briefly locked): preserve existing entry.
            }
            Ok(meta) if meta.is_dir() => {
                if manager.should_exclude_with_ignore(&abs_path, true, ignore) {
                    if remove_path_or_prefix(&mut index_data, &rel_str) {
                        changed = true;
                    }
                    continue;
                }
                for f in manager.collect_file_paths_in_dir(&abs_path, ignore) {
                    candidate_files.insert(f);
                }
            }
            Ok(meta) if meta.is_file() => {
                candidate_files.insert(abs_path);
            }
            Ok(_) => {
                if remove_path_or_prefix(&mut index_data, &rel_str) {
                    changed = true;
                }
            }
        }
    }

    let mut new_blobs: Vec<Blob> = Vec::new();
    let mut new_file_hashes: Vec<(String, Vec<String>)> = Vec::new();

    for file_path in candidate_files {
        let Ok(rel) = file_path.strip_prefix(project_root) else {
            continue;
        };
        let rel_str = normalize_relative_path(&rel.to_string_lossy());

        if manager.should_exclude_with_ignore(&file_path, false, ignore)
            || !manager.is_indexable_file(&file_path)
        {
            if index_data.entries.remove(&rel_str).is_some() {
                changed = true;
            }
            continue;
        }

        match manager.process_single_file(&file_path, &index_data) {
            None => {
                if index_data.entries.remove(&rel_str).is_some() {
                    changed = true;
                }
            }
            Some(ProcessedFile {
                rel_path,
                result: ProcessedResult::Cached { entry },
            }) => {
                let mtime_changed = index_data.entries.get(&rel_path).is_none_or(|prev| {
                    prev.mtime_secs != entry.mtime_secs
                        || prev.mtime_nanos != entry.mtime_nanos
                        || prev.size != entry.size
                });
                if mtime_changed {
                    index_data.entries.insert(rel_path, entry);
                    changed = true;
                }
            }
            Some(ProcessedFile {
                rel_path,
                result: ProcessedResult::New { blobs, entry },
            }) => {
                new_file_hashes.push((rel_path.clone(), entry.blob_hashes.clone()));
                index_data.entries.insert(rel_path, entry);
                new_blobs.extend(blobs);
                changed = true;
            }
        }
    }

    let total_bytes: u64 = index_data.entries.values().map(|e| e.size).sum();
    let over_size_limit = total_bytes > MAX_PROJECT_BYTES;

    IncrementalPlan {
        updated_index: index_data,
        new_blobs,
        new_file_hashes,
        changed,
        over_size_limit,
    }
}

/// Remove either an exact file entry or every entry nested under a deleted directory.
fn remove_path_or_prefix(index_data: &mut IndexData, rel_str: &str) -> bool {
    let mut removed = index_data.entries.remove(rel_str).is_some();
    let prefix = format!("{}/", rel_str);
    let before = index_data.entries.len();
    index_data.entries.retain(|k, _| !k.starts_with(&prefix));
    if index_data.entries.len() < before {
        removed = true;
    }
    removed
}

struct SessionSlot {
    session: Arc<ProjectSession>,
    last_used: Instant,
}

/// Registry of warm `ProjectSession`s owned by a long-lived `McpServer`.
pub struct ProjectSessionManager {
    config: Arc<Config>,
    runtime_env: RuntimeEnv,
    sessions: AsyncMutex<HashMap<PathBuf, SessionSlot>>,
}

impl ProjectSessionManager {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            runtime_env: RuntimeEnv::detect(),
            sessions: AsyncMutex::new(HashMap::new()),
        }
    }

    async fn get_or_create(&self, project_root: PathBuf) -> Result<Arc<ProjectSession>> {
        let normalized = normalize_path(&project_root, self.runtime_env).local;
        let mut sessions = self.sessions.lock().await;

        if let Some(slot) = sessions.get_mut(&normalized) {
            slot.last_used = Instant::now();
            return Ok(slot.session.clone());
        }

        // Evict least-recently-used session when the watch pool is full.
        if sessions.len() >= MAX_WATCHED_PROJECTS {
            if let Some(lru_key) = sessions
                .iter()
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(k, _)| k.clone())
            {
                info!("Evicting LRU watched project session: {:?}", lru_key);
                sessions.remove(&lru_key);
            }
        }

        let manager = Arc::new(IndexManager::new(self.config.clone(), normalized.clone())?);
        let session = Arc::new(ProjectSession {
            inner: Arc::new(SessionInner::new(manager)),
        });
        sessions.insert(
            normalized,
            SessionSlot {
                session: session.clone(),
                last_used: Instant::now(),
            },
        );
        Ok(session)
    }

    /// Execute `search_context` for `project_root` using its warm watched session.
    pub async fn search_context(&self, project_root: PathBuf, query: &str) -> Result<String> {
        self.search_context_with_options(project_root, query, &SearchOptions::default())
            .await
    }

    /// Execute `search_context` with explicit retrieval options for `project_root`.
    pub async fn search_context_with_options(
        &self,
        project_root: PathBuf,
        query: &str,
        options: &SearchOptions,
    ) -> Result<String> {
        let session = self.get_or_create(project_root).await?;
        session
            .inner
            .search_context_with_options(query, options)
            .await
    }
}
