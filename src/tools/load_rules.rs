//! load_rules tool implementation

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{debug, error, info};

use crate::bce_http;
use crate::config::Config;
use crate::tools::search_context::ToolResult;

/// Tool definition for MCP
pub struct LoadRulesToolDef {
    pub name: &'static str,
    pub description: &'static str,
}

/// Static tool definition
pub static LOAD_RULES_TOOL: LoadRulesToolDef = LoadRulesToolDef {
    name: "load_rules",
    description: r#"Loads the development rules and project memories that go with what you are about to do. Rules come from the user, their team, their company and the project; memories say what the code does not show, such as why something is built that way.

Call it before you change code, with the task and the files you will change. Call it again before other kinds of files, after the conversation was compacted and in a subagent. What came along with search_context is enough to read code, not to change it.

Follow rules marked [must]; if one conflicts with what the user asks for, tell the user. Memories are for reference: where one disagrees with the code, trust the code."#,
};

impl LoadRulesToolDef {
    pub fn get_input_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "project_root_path": {
                    "type": "string",
                    "description": "Absolute path of the project root, with forward slashes (/)."
                },
                "task": {
                    "type": "string",
                    "description": "What you are about to do, in one or two sentences."
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files you will create or change, relative to the project root."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Rules and memories to read in full, such as rule_1a2b3c or mem_1a2b3c."
                },
                "all": {
                    "type": "boolean",
                    "description": "List the titles and IDs of all rules and memories instead, to find one to change or remove."
                }
            },
            "required": ["project_root_path"]
        })
    }

    pub fn annotations() -> Value {
        json!({ "readOnlyHint": true })
    }
}

/// Tool arguments
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoadRulesArgs {
    pub project_root_path: Option<String>,
    pub task: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub all: bool,
}

/// Load rules tool
pub struct LoadRulesTool {
    config: Arc<Config>,
}

#[derive(Debug, Deserialize)]
struct FeaturesResponse {
    features: Vec<String>,
}

/// Goes with the rules, as that is when an agent has their IDs at hand.
const KEEP_THEM_RIGHT: &str = "\n\nIf the user wants one of these rules changed, adds an exception or no longer wants it, call save_rule with its ID.";

impl LoadRulesTool {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    /// Whether the server has development rules.
    pub async fn supported(&self) -> bool {
        server_has(&self.config, "rules").await
    }

    /// Execute the tool
    pub async fn execute(&self, args: LoadRulesArgs) -> ToolResult {
        let root = args.project_root_path.unwrap_or_default();
        let root = PathBuf::from(root.trim().replace('\\', "/"));
        if root.as_os_str().is_empty() {
            return ToolResult {
                text: "Error: project_root_path is required".to_string(),
            };
        }
        if !root.is_dir() {
            return ToolResult {
                text: format!("Error: Project path is not a directory: {}", root.display()),
            };
        }
        let mut query = json!({
            "task": args.task.unwrap_or_default().trim(),
            "files": args.files,
            "ids": args.ids,
        });
        if args.all {
            query["all"] = json!(true);
        }
        match self.ask(Some(&root), query).await {
            Ok(text) if text.is_empty() => ToolResult {
                text: "No rules or memories go with this.".to_string(),
            },
            Ok(text) if args.all || !text.contains("<development_rules") => ToolResult { text },
            Ok(text) => ToolResult {
                text: format!("{}{}", text, KEEP_THEM_RIGHT),
            },
            Err(e) => {
                error!("Loading development rules failed: {}", e);
                ToolResult {
                    text: format!("Error: {}", e),
                }
            }
        }
    }

    /// The rules and memories for a task in a workspace or a cloud project, empty when there
    /// are none.
    pub async fn load(
        &self,
        project_root: Option<&Path>,
        project_id: Option<&str>,
        task: &str,
        files: &[String],
        ids: &[String],
    ) -> Result<String> {
        let mut query = json!({ "task": task.trim(), "files": files, "ids": ids });
        let root = match project_id {
            Some(id) => {
                query["project_id"] = json!(id);
                None
            }
            None => project_root,
        };
        self.ask(root, query).await
    }

    async fn ask(&self, root: Option<&Path>, query: Value) -> Result<String> {
        info!("Loading development rules");
        let answer = bce_http::post_project(&self.config, "/rules/load", root, query, true).await?;
        bce_http::text_of(&answer, "rules")
    }
}

/// How long a server that did not say what it supports is not asked again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(30);

/// Whether the server has a feature. Asked once per process; a server that
/// cannot be reached right now is given the benefit of the doubt.
pub async fn server_has(config: &Config, feature: &str) -> bool {
    static ANSWER: OnceLock<Vec<String>> = OnceLock::new();
    static ASKED_IN_VAIN: Mutex<Option<Instant>> = Mutex::const_new(None);
    if ANSWER.get().is_none() {
        // Held while asking, so that several who want to know ask only once.
        let mut in_vain = ASKED_IN_VAIN.lock().await;
        let lately = in_vain.is_some_and(|at| at.elapsed() < ASK_AGAIN_AFTER);
        if ANSWER.get().is_none() && !lately {
            match ask_features(config).await {
                Ok((status, body)) => {
                    if let Some(features) = features_in(status, &body) {
                        let _ = ANSWER.set(features);
                    }
                }
                Err(e) => debug!("could not ask the server for its features: {}", e),
            }
            *in_vain = Some(Instant::now());
        }
    }
    ANSWER
        .get()
        .is_none_or(|features| features.iter().any(|f| f == feature))
}

async fn ask_features(config: &Config) -> Result<(StatusCode, String)> {
    let request = Client::new()
        .get(format!("{}/features", config.base_url))
        .timeout(Duration::from_secs(2))
        .bearer_auth(&config.token);
    let response = bce_http::send(request).await?;
    Ok((response.status(), response.text().await?))
}

/// None when the answer says nothing about the server's features.
fn features_in(status: StatusCode, body: &str) -> Option<Vec<String>> {
    if status.is_success() {
        // Older servers answer unknown paths with their console page.
        let parsed = serde_json::from_str::<FeaturesResponse>(body);
        return Some(parsed.map(|f| f.features).unwrap_or_default());
    }
    let missing = status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED;
    missing.then(Vec::new)
}
