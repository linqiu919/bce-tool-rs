//! What every request to the BCE server shares: it reports the client's
//! version, notes a newer release the server knows of, and can wait out a
//! server that is restarting.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;

use crate::config::Config;
use crate::utils::project_detector::{repo_key, workspace_report};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const VERSION_HEADER: &str = "X-BCE-Client-Version";
const REPO_HEADER: &str = "X-BCE-Repo";
const LATEST_HEADER: &str = "X-BCE-Client-Latest";

/// Waits between tries; an upgrade of the server takes a few seconds.
const RETRY_WAITS: [u64; 4] = [1, 2, 4, 5];

/// After waiting in vain, later requests do not wait again for this long.
const GIVE_UP_FOR: Duration = Duration::from_secs(60);

static GAVE_UP_AT: Mutex<Option<Instant>> = Mutex::new(None);
static LATEST: OnceLock<String> = OnceLock::new();
static NOTICE_GIVEN: AtomicBool = AtomicBool::new(false);

/// Identifies this process in every request, so the server knows what it has
/// already told the agent.
pub fn session_id() -> &'static str {
    static SESSION_ID: OnceLock<String> = OnceLock::new();
    SESSION_ID.get_or_init(|| Uuid::new_v4().to_string())
}

/// Tells the server which repository a request is about, see `repo_key`. A
/// server that does not know the header ignores it.
pub fn with_repo(request: RequestBuilder, project_root: Option<&Path>) -> RequestBuilder {
    match project_root.and_then(repo_key) {
        Some(key) => request.header(REPO_HEADER, key),
        None => request,
    }
}

/// Send one request to the BCE server.
pub async fn send(request: RequestBuilder) -> reqwest::Result<Response> {
    let response = request.header(VERSION_HEADER, VERSION).send().await?;
    if let Some(latest) = response
        .headers()
        .get(LATEST_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| is_newer(v, VERSION))
    {
        let _ = LATEST.set(latest.to_string());
    }
    Ok(response)
}

/// Like `send`, but tries again while the server cannot be reached. Only for
/// requests that may safely arrive twice.
pub async fn send_retrying(request: RequestBuilder) -> reqwest::Result<Response> {
    let gave_up = gave_up_at().is_some_and(|at| at.elapsed() < GIVE_UP_FOR);
    let waits: &[u64] = if gave_up { &[] } else { &RETRY_WAITS };
    for &wait in waits {
        let Some(copy) = request.try_clone() else {
            break;
        };
        let result = send(copy).await;
        if !is_interruption(&result) {
            *gave_up_at() = None;
            return result;
        }
        warn!("BCE server is not reachable, retrying in {}s...", wait);
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    let result = send(request).await;
    if !is_interruption(&result) {
        *gave_up_at() = None;
    } else if !gave_up {
        *gave_up_at() = Some(Instant::now());
    }
    result
}

fn gave_up_at() -> std::sync::MutexGuard<'static, Option<Instant>> {
    GAVE_UP_AT.lock().unwrap_or_else(|e| e.into_inner())
}

/// A dropped or refused connection, or a proxy without its backend. Timeouts
/// are not: the server is there, only slow. Nor is a 502 in JSON, by which the
/// server itself says that a model it asked has failed.
fn is_interruption(result: &reqwest::Result<Response>) -> bool {
    match result {
        Ok(response) => match response.status().as_u16() {
            502 => !response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("application/json")),
            status => matches!(status, 503 | 521 | 523),
        },
        Err(e) => !e.is_timeout() && (e.is_connect() || e.is_request()),
    }
}

/// What a server says that does not know a request.
pub const TOO_OLD: &str =
    "this BCE server does not support this yet; ask its administrator to upgrade it";

/// Sends a request about the project in root and returns the answer. Only what
/// changes nothing may be retried: the first attempt may have worked.
pub async fn post_project(
    config: &Config,
    path: &str,
    root: Option<&Path>,
    mut body: Value,
    retry: bool,
) -> anyhow::Result<Value> {
    if let Some(root) = root {
        let report = workspace_report(root);
        body["project_name"] = json!(report.project_name.unwrap_or_default());
        if let Some(git) = report.git {
            body["git"] = serde_json::to_value(git)?;
        }
    }
    let request = Client::new()
        .post(format!("{}{}", config.base_url, path))
        .timeout(Duration::from_secs(30))
        .header("x-request-session-id", session_id())
        .bearer_auth(&config.token)
        .json(&body);
    let request = with_repo(request, root);
    let response = if retry {
        send_retrying(request).await?
    } else {
        send(request).await?
    };
    let status = response.status();
    // Older servers answer unknown paths with their console page.
    let answer = serde_json::from_str::<Value>(&response.text().await?).unwrap_or_default();
    if status.is_success() {
        return Ok(answer);
    }
    match answer["error"].as_str() {
        Some(error) if !error.is_empty() => bail!("{}", error),
        _ if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED => {
            bail!(TOO_OLD)
        }
        _ => bail!("unexpected answer from the BCE server: HTTP {}", status),
    }
}

/// The text an answer of the server has under this name.
pub fn text_of(answer: &Value, name: &str) -> anyhow::Result<String> {
    answer[name]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!(TOO_OLD))
}

/// How to get the newer version, once per process.
pub fn take_update_notice() -> Option<String> {
    let latest = LATEST.get()?;
    if NOTICE_GIVEN.swap(true, Ordering::Relaxed) {
        return None;
    }
    Some(format!(
        "[bce-tool] Version {latest} is available (running {VERSION}). Please tell the user once: \
         to update, change `bce-tool` to `bce-tool@{latest}` in the MCP configuration and restart the client."
    ))
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Strictly `1.2.3`, since the text is shown to the agent.
fn parse_version(v: &str) -> Option<[u32; 3]> {
    if !v.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let parts: Vec<u32> = v
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    parts.try_into().ok()
}
