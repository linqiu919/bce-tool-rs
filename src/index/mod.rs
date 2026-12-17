//! Index module

mod manager;
mod watcher;

pub use manager::{
    normalize_filter_path, project_too_large_notice, Blob, FileEntry, IndexData, IndexManager,
    IndexResult, IndexStats, SearchOptions, MAX_EXCLUDE_PATHS, MAX_PROJECT_BYTES,
};
pub use watcher::ProjectSessionManager;
