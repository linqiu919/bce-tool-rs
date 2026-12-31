//! load_rules tool implementation

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, error, info};

use crate::bce_http;
use crate::config::Config;
use crate::tools::search_context::ToolResult;
use crate::utils::project_detector::workspace_report;

/// Tool definition for MCP
pub struct LoadRulesToolDef {
    pub name: &'static str,
    pub description: &'static str,
}

/// Static tool definition
pub static LOAD_RULES_TOOL: LoadRulesToolDef = LoadRulesToolDef {
    name: "load_rules",
    description: r#"Loads the development rules that apply to what you are about to do: rules of the user's company, team, project and their own, kept in the BCE console.

## When to Use
- Before you write or change code, with the task in the user's words and the files you expect to touch
- Before you change a kind of file you have not touched in this session yet, such as a migration or an API definition
- When another tool lists a rule by its ID only, or the user names a rule or a checklist: pass its ID in ids

search_context already brings the rules for its question along, so there is no need to call this tool right after it for the same task.

Rules marked [must] have to be followed. If one of them conflicts with what the user asks for, tell the user instead of ignoring it."#,
};

impl LoadRulesToolDef {
    pub fn get_input_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "project_root_path": {
                    "type": "string",
                    "description": "Absolute path to the project root directory. Use forward slashes (/) as separators."
                },
                "task": {
                    "type": "string",
                    "description": "What you are about to do, in one or two sentences."
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files you expect to create or change, relative to the project root."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "IDs of rules to read in full, such as rule_1a2b3c."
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
}

/// Load rules tool
pub struct LoadRulesTool {
    config: Arc<Config>,
}

#[derive(Debug, Default, Deserialize)]
struct LoadResponse {
    rules: Option<String>,
    #[serde(default)]
    error: String,
}

#[derive(Debug, Deserialize)]
struct FeaturesResponse {
    features: Vec<String>,
}

const TOO_OLD: &str =
    "this BCE server does not have development rules yet; ask its administrator to upgrade it";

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
        let task = args.task.unwrap_or_default();
        match self
            .load(Some(&root), None, &task, &args.files, &args.ids)
            .await
        {
            Ok(text) if text.is_empty() => ToolResult {
                text: "No development rules apply here.".to_string(),
            },
            Ok(text) => ToolResult { text },
            Err(e) => {
                error!("Loading development rules failed: {}", e);
                ToolResult {
                    text: format!("Error: {}", e),
                }
            }
        }
    }

    /// The rules for a task in a workspace or a cloud project, empty when there
    /// are none.
    pub async fn load(
        &self,
        project_root: Option<&Path>,
        project_id: Option<&str>,
        task: &str,
        files: &[String],
        ids: &[String],
    ) -> Result<String> {
        info!("Loading development rules");
        let mut body = json!({ "task": task.trim(), "files": files, "ids": ids });
        let root = match project_id {
            Some(id) => {
                body["project_id"] = json!(id);
                None
            }
            None => project_root,
        };
        if let Some(root) = root {
            let report = workspace_report(root);
            body["project_name"] = json!(report.project_name.unwrap_or_default());
            if let Some(git) = report.git {
                body["git"] = serde_json::to_value(git)?;
            }
        }
        let request = Client::new()
            .post(format!("{}/rules/load", self.config.base_url))
            .timeout(Duration::from_secs(20))
            .header("x-request-session-id", bce_http::session_id())
            .bearer_auth(&self.config.token)
            .json(&body);
        let response = bce_http::send_retrying(bce_http::with_repo(request, root)).await?;
        let status = response.status();
        outcome(status, &response.text().await?)
    }
}

/// Whether the server has a feature. Asked once per process; a server that
/// cannot be reached right now is given the benefit of the doubt.
pub async fn server_has(config: &Config, feature: &str) -> bool {
    static ANSWER: OnceLock<Vec<String>> = OnceLock::new();
    if ANSWER.get().is_none() {
        match ask_features(config).await {
            Ok((status, body)) => {
                if let Some(features) = features_in(status, &body) {
                    let _ = ANSWER.set(features);
                }
            }
            Err(e) => debug!("could not ask the server for its features: {}", e),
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

fn outcome(status: StatusCode, body: &str) -> Result<String> {
    match serde_json::from_str::<LoadResponse>(body) {
        Ok(parsed) if status.is_success() => parsed.rules.ok_or_else(|| anyhow!(TOO_OLD)),
        Ok(parsed) if !parsed.error.is_empty() => Err(anyhow!(parsed.error)),
        _ if status.is_success()
            || status == StatusCode::NOT_FOUND
            || status == StatusCode::METHOD_NOT_ALLOWED =>
        {
            Err(anyhow!(TOO_OLD))
        }
        _ => Err(anyhow!(
            "unexpected answer from the BCE server: HTTP {}",
            status
        )),
    }
}
