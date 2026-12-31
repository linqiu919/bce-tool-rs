//! delete_branch_index tool implementation

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{error, info};

use crate::bce_http;
use crate::config::Config;
use crate::tools::search_context::ToolResult;
use crate::utils::project_detector::{default_branch, detect_git_workspace};

/// Tool definition for MCP
pub struct DeleteBranchIndexToolDef {
    pub name: &'static str,
    pub description: &'static str,
}

/// Static tool definition
pub static DELETE_BRANCH_INDEX_TOOL: DeleteBranchIndexToolDef = DeleteBranchIndexToolDef {
    name: "delete_branch_index",
    description: r#"Deletes the BCE index of ONE finished branch of a project, so it no longer takes up the user's storage. Only the index on the BCE server goes: local files, Git branches and worktrees are not touched, and other branches of the project keep their index.

## When to Use
- The user asks to clean up, remove or delete a branch's index / branch project in BCE
- The user asked you to clean up after a merged or abandoned branch

Do NOT call it on your own initiative, and never for a branch someone may still be working on: its next search would upload everything again.

Protected branches (main, master, develop, dev, test, staging, prod, release and similar), the repository's default branch, the branch checked out in project_root_path, a project's only branch and any project the user protected in the console are refused. Do not work around a refusal; tell the user what it says."#,
};

impl DeleteBranchIndexToolDef {
    pub fn get_input_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "project_root_path": {
                    "type": "string",
                    "description": "Absolute path to a checkout of the project that stays, usually the main one. Use forward slashes (/) as separators."
                },
                "name": {
                    "type": "string",
                    "description": "Project name as listed in the BCE console: normally the repository's folder name, also for branches used in a git worktree."
                },
                "branch": {
                    "type": "string",
                    "description": "Exact name of the branch whose index to delete, such as feat/login."
                }
            },
            "required": ["project_root_path", "name", "branch"]
        })
    }

    /// MCP hints: clients may ask the user before running a destructive tool.
    pub fn annotations() -> Value {
        json!({
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": true
        })
    }
}

/// Tool arguments
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteBranchIndexArgs {
    pub project_root_path: Option<String>,
    pub name: Option<String>,
    pub branch: Option<String>,
}

/// Delete branch index tool
pub struct DeleteBranchIndexTool {
    config: Arc<Config>,
}

#[derive(Debug, Default, Deserialize)]
struct DeleteResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: String,
    /// Branches the project does have, sent along with a 404.
    #[serde(default)]
    branches: Vec<String>,
}

impl DeleteBranchIndexTool {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    /// Execute the tool
    pub async fn execute(&self, args: DeleteBranchIndexArgs) -> ToolResult {
        let given = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let (Some(root), Some(name), Some(branch)) = (
            given(args.project_root_path),
            given(args.name),
            given(args.branch),
        ) else {
            return ToolResult {
                text: "Error: project_root_path, name and branch are required".to_string(),
            };
        };
        let root = PathBuf::from(root.replace('\\', "/"));
        if !root.is_dir() {
            return ToolResult {
                text: format!("Error: Project path is not a directory: {}", root.display()),
            };
        }
        match self.delete(&root, &name, &branch).await {
            Ok(text) => ToolResult { text },
            Err(e) => {
                error!("Branch index deletion failed: {}", e);
                ToolResult {
                    text: format!("Error: {}", e),
                }
            }
        }
    }

    /// Delete the index of (name, branch). `project_root` supplies the Git
    /// facts the server cannot know.
    pub async fn delete(&self, project_root: &Path, name: &str, branch: &str) -> Result<String> {
        if let Some(reason) = local_refusal(project_root, branch) {
            return Err(anyhow!(reason));
        }
        info!("Deleting the index of {} ({})", name, branch);
        let request = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?
            .post(format!("{}/branches/delete", self.config.base_url))
            .bearer_auth(&self.config.token)
            .json(&json!({ "name": name, "branch": branch }));
        let response = bce_http::send_retrying(request).await?;
        let status = response.status();
        let body = response.text().await?;
        outcome(status, &body, name, branch)
    }
}

/// Why this checkout says the branch must stay, if it does.
fn local_refusal(project_root: &Path, branch: &str) -> Option<String> {
    let git = detect_git_workspace(project_root)?;
    if git.branch == branch {
        return Some(format!(
            "branch {} is checked out in {}; its index is in use and was not deleted",
            branch,
            git.root.display()
        ));
    }
    if default_branch(project_root).as_deref() == Some(branch) {
        return Some(format!(
            "branch {} is the repository's default branch and is protected; it can only be deleted in the BCE console",
            branch
        ));
    }
    None
}

fn outcome(status: StatusCode, body: &str, name: &str, branch: &str) -> Result<String> {
    // A server without the endpoint answers in plain text (405).
    let Ok(parsed) = serde_json::from_str::<DeleteResponse>(body) else {
        if status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_FOUND {
            return Err(anyhow!(
                "this BCE server is too old to delete branch indexes; upgrade the server, or delete the branch in its console"
            ));
        }
        return Err(anyhow!(
            "unexpected answer from the BCE server: HTTP {}",
            status
        ));
    };
    if status.is_success() && parsed.ok {
        return Ok(format!(
            "Deleted the BCE index of {} ({}). Local files and Git branches were not touched.",
            name, branch
        ));
    }
    let mut message = if parsed.error.is_empty() {
        format!("HTTP {}", status)
    } else {
        parsed.error
    };
    if status == StatusCode::NOT_FOUND {
        message.push_str(&if parsed.branches.is_empty() {
            format!("; there is no project named {}", name)
        } else {
            format!(
                "; indexed branches of {}: {}",
                name,
                parsed.branches.join(", ")
            )
        });
    }
    Err(anyhow!(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn refuses_checked_out_and_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        fs::create_dir_all(git.join("refs/remotes/origin")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/feat/now\n").unwrap();
        fs::write(
            git.join("refs/remotes/origin/HEAD"),
            "ref: refs/remotes/origin/line/stable\n",
        )
        .unwrap();
        assert!(local_refusal(dir.path(), "feat/now")
            .unwrap()
            .contains("checked out"));
        assert!(local_refusal(dir.path(), "line/stable")
            .unwrap()
            .contains("default branch"));
        assert!(local_refusal(dir.path(), "feat/done").is_none());
    }

    #[test]
    fn explains_server_answers() {
        let run = |code: u16, body: &str| {
            outcome(StatusCode::from_u16(code).unwrap(), body, "app", "feat/x")
                .map_err(|e| e.to_string())
        };
        assert!(run(200, r#"{"ok":true}"#).unwrap().contains("app (feat/x)"));
        assert!(
            run(404, r#"{"error":"no index","branches":["main","feat/y"]}"#)
                .unwrap_err()
                .ends_with("indexed branches of app: main, feat/y")
        );
        assert!(run(403, r#"{"error":"branch main is protected"}"#)
            .unwrap_err()
            .contains("protected"));
        assert!(run(405, "method not allowed\n")
            .unwrap_err()
            .contains("too old"));
        // An HTML page with status 200 is no success.
        assert!(run(200, "<!doctype html>").is_err());
    }
}
