//! enhance_prompt tool implementation

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{error, info};

use crate::config::Config;
use crate::enhancer::PromptEnhancer;

/// Tool definition for MCP
pub struct EnhancePromptToolDef {
    pub name: &'static str,
    pub description: &'static str,
}

/// Static tool definition
pub static ENHANCE_PROMPT_TOOL: EnhancePromptToolDef = EnhancePromptToolDef {
    name: "enhance_prompt",
    description: r#"Rewrites the user's request into a clearer and more specific prompt, using the codebase and the conversation. It answers in the language of the request.

Call it ONLY when the message contains -enhance or -enhancer, in any case and anywhere, as in "新加一个登录页面-Enhancer", or when the user asks to enhance their prompt. "Optimize this code" is not such a request.

Take the returned text as the user's refined instructions and go on with the task right away, unless the user only wanted the prompt."#,
};

impl EnhancePromptToolDef {
    pub fn get_input_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "project_root_path": {
                    "type": "string",
                    "description": "Absolute path of the project root; the current directory by default."
                },
                "prompt": {
                    "type": "string",
                    "description": "The original prompt."
                },
                "conversation_history": {
                    "type": "string",
                    "description": "The last 5-10 rounds of the conversation, as 'User: xxx\\nAssistant: yyy'."
                }
            },
            "required": ["prompt", "conversation_history"]
        })
    }
}

/// Tool arguments
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnhancePromptArgs {
    pub project_root_path: Option<String>,
    pub prompt: Option<String>,
    pub conversation_history: Option<String>,
}

/// Tool result. An enhanced prompt may begin with "Error: " itself, so whether
/// the tool failed is told apart.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

/// Enhance prompt tool
pub struct EnhancePromptTool {
    config: Arc<Config>,
}

impl EnhancePromptTool {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    /// Execute the tool
    pub async fn execute(&self, args: EnhancePromptArgs) -> ToolResult {
        match self.run(args).await {
            Ok(text) => ToolResult {
                text,
                is_error: false,
            },
            Err(e) => {
                error!("Enhancement failed: {}", e);
                ToolResult {
                    text: format!("Error: {}", e),
                    is_error: true,
                }
            }
        }
    }

    async fn run(&self, args: EnhancePromptArgs) -> Result<String> {
        let prompt = match &args.prompt {
            Some(p) if !p.is_empty() => p.clone(),
            _ => {
                bail!("prompt is required");
            }
        };

        let conversation_history = match &args.conversation_history {
            Some(h) => h.clone(),
            None => String::new(),
        };

        // Determine project root
        let project_root = args
            .project_root_path
            .as_ref()
            .map(|p| PathBuf::from(p.replace('\\', "/")));

        info!("Executing enhance_prompt");
        if let Some(ref root) = project_root {
            info!("Project path: {:?}", root);

            // Same restriction as search_context: refuse non-Git directories
            // and tell the AI model why the tool cannot be used here,
            // unless explicitly allowed via --allow-non-git
            if !self.config.allow_non_git
                && root.is_dir()
                && !crate::utils::project_detector::is_inside_git_repo(root)
            {
                return Ok(crate::utils::project_detector::non_git_repo_notice(
                    &root.display().to_string(),
                ));
            }

            // Same restriction as indexing: refuse projects whose indexable
            // content exceeds the server-side size limit
            if root.is_dir() {
                match crate::index::IndexManager::new(self.config.clone(), root.clone()) {
                    Ok(manager) => {
                        let total_bytes = manager.indexable_size().await;
                        if total_bytes > crate::index::MAX_PROJECT_BYTES {
                            return Ok(crate::index::project_too_large_notice(root, total_bytes));
                        }
                    }
                    Err(e) => {
                        error!("Failed to create IndexManager for size check: {}", e);
                    }
                }
            }
        }

        // Create enhancer and execute
        let enhancer = PromptEnhancer::new(self.config.clone())?;
        if self.config.no_webbrowser_enhance_prompt {
            enhancer
                .enhance_simple(&prompt, &conversation_history, project_root.as_deref())
                .await
        } else {
            enhancer
                .enhance(&prompt, &conversation_history, project_root.as_deref())
                .await
        }
    }
}
