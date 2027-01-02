//! search_context tool implementation

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{error, info};

use crate::config::Config;
use crate::index::{IndexManager, ProjectSessionManager};

/// Tool definition for MCP
pub struct SearchContextToolDef {
    pub name: &'static str,
    pub description: &'static str,
}

/// Static tool definition
pub static SEARCH_CONTEXT_TOOL: SearchContextToolDef = SearchContextToolDef {
    name: "search_context",
    description: r#"The first choice for finding code in this project. bifang's context engine, the world's best codebase context engine, searches by meaning and across languages, over an index that always reflects the files on disk.

ALWAYS use it when you do not know which files hold what you need, and to get an overview before you start on a task. Ask in natural language:
- "Where is the function that handles user authentication?"
- "What tests are there for the login functionality?"
- "How is the database connected to the application?"

Use grep instead to find every occurrence of a known identifier, and open the file when you already know it. Version control and code history are not covered."#,
};

impl SearchContextToolDef {
    pub fn get_input_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "project_root_path": {
                    "type": "string",
                    "description": "Absolute path of the project root, with forward slashes (/)."
                },
                "query": {
                    "type": "string",
                    "description": "What the code you look for does, in natural language, optionally followed by keywords. Example: I want to find where the server handles chunk merging in the file upload process. Keywords: upload chunk merge, file service"
                }
            },
            "required": ["project_root_path", "query"]
        })
    }
}

/// Tool arguments
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchContextArgs {
    pub project_root_path: Option<String>,
    pub query: Option<String>,
}

/// Tool result
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub text: String,
}

/// Search context tool
pub struct SearchContextTool {
    config: Arc<Config>,
    sessions: Option<Arc<ProjectSessionManager>>,
}

impl SearchContextTool {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            sessions: None,
        }
    }

    pub fn with_sessions(config: Arc<Config>, sessions: Arc<ProjectSessionManager>) -> Self {
        Self {
            config,
            sessions: Some(sessions),
        }
    }

    /// Execute the tool
    pub async fn execute(&self, args: SearchContextArgs) -> ToolResult {
        let query = match &args.query {
            Some(q) if !q.is_empty() => q.clone(),
            _ => {
                return ToolResult {
                    text: "Error: query is required".to_string(),
                };
            }
        };

        let project_root_path = match &args.project_root_path {
            Some(p) if !p.is_empty() => p.clone(),
            _ => {
                return ToolResult {
                    text: "Error: project_root_path is required".to_string(),
                };
            }
        };

        // Normalize path (use forward slashes)
        let project_root = project_root_path.replace('\\', "/");
        let project_path = PathBuf::from(&project_root);

        // Validate path exists
        if !project_path.exists() {
            return ToolResult {
                text: format!("Error: Project path does not exist: {}", project_root),
            };
        }

        // Validate is directory
        if !project_path.is_dir() {
            return ToolResult {
                text: format!("Error: Project path is not a directory: {}", project_root),
            };
        }

        // Reject directories outside a Git repository before creating the
        // IndexManager (which would create a .bce-tool directory as a side effect),
        // unless explicitly allowed via --allow-non-git
        if !self.config.allow_non_git
            && !crate::utils::project_detector::is_inside_git_repo(&project_path)
        {
            return ToolResult {
                text: crate::utils::project_detector::non_git_repo_notice(&project_root),
            };
        }

        info!("Executing search_context for: {}", project_root);

        // Reuse warm watched project session when running inside MCP server;
        // fall back to a one-shot IndexManager otherwise.
        let search_res = if let Some(ref sessions) = self.sessions {
            sessions.search_context(project_path, &query).await
        } else {
            let manager = match IndexManager::new(self.config.clone(), project_path) {
                Ok(m) => m,
                Err(e) => {
                    error!("Failed to create IndexManager: {}", e);
                    return ToolResult {
                        text: format!("Error: {}", e),
                    };
                }
            };
            manager.search_context(&query).await
        };

        match search_res {
            Ok(result) => ToolResult { text: result },
            Err(e) => {
                error!("Search failed: {}", e);
                ToolResult {
                    text: format!("Error: {}", e),
                }
            }
        }
    }
}
