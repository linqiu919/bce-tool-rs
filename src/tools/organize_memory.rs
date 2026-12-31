//! `bce-tool --organize-memory`: goes through the suggestions for tidying up
//! the memories of the current project with the person at the terminal

use std::io::{stdin, stdout, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::tools::memory::MemoryTools;

const POLL: Duration = Duration::from_secs(3);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Found {
    status: String,
    can_decide: bool,
    suggestions: Vec<Suggestion>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Suggestion {
    id: String,
    action: String,
    reason: String,
    cause: String,
    before: Vec<Memory>,
    after: Vec<Memory>,
    rule: Option<Memory>,
}

/// A memory, or the rule it would become.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Memory {
    id: String,
    kind: String,
    title: String,
    body: String,
    reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Decided {
    done: Vec<String>,
    failed: Vec<Failed>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Failed {
    error: String,
}

/// Runs the dialog for the memories of the user, or of the project's team.
pub async fn organize_in_terminal(config: Arc<Config>, root: PathBuf, team: bool) -> Result<()> {
    // Nobody but a person may answer, as some of the memories tell agents what
    // to run.
    if !stdin().is_terminal() || !stdout().is_terminal() {
        bail!("--organize-memory asks questions, so it has to run in a terminal");
    }
    let tools = MemoryTools::new(config);
    let ask = |action: &str, ids: Value, keep: &str| {
        let mut body = json!({ "action": action, "team": team, "via": "cli" });
        if !ids.is_null() {
            body["ids"] = ids;
        }
        if !keep.is_empty() {
            body["keep"] = json!(keep);
        }
        body
    };
    let list = || async {
        let answer = tools
            .post("organize", &root, ask("list", Value::Null, ""), true)
            .await?;
        Ok::<Found, anyhow::Error>(serde_json::from_str(&answer)?)
    };

    let mut found = list().await?;
    if found.suggestions.is_empty() && found.status != "running" {
        tools
            .post("organize", &root, ask("start", Value::Null, ""), false)
            .await?;
        found.status = "running".to_string();
    }
    if found.status == "running" {
        println!("Looking through the memories...");
        while found.status == "running" {
            tokio::time::sleep(POLL).await;
            found = list().await?;
        }
    }
    if found.status == "failed" {
        println!("Not all memories could be looked at. The BCE console shows more.");
    }
    if found.suggestions.is_empty() {
        println!("There is nothing to tidy up.");
        return Ok(());
    }

    let total = found.suggestions.len();
    let mut applied = 0;
    for (i, suggestion) in found.suggestions.iter().enumerate() {
        println!("\n[{}/{}] {}", i + 1, total, headline(suggestion));
        show(suggestion);
        if !found.can_decide {
            continue;
        }
        let conflict = suggestion.action == "conflict";
        let question = if conflict {
            format!(
                "Which one holds? 1-{}, s = later, i = ignore, q = quit: ",
                suggestion.before.len()
            )
        } else {
            "Apply? y = yes, s = later, i = ignore, q = quit: ".to_string()
        };
        let (action, keep) = loop {
            match read_answer(&question)?.as_str() {
                "q" => {
                    println!("\n{} applied.", applied);
                    return Ok(());
                }
                "s" | "" => break ("", ""),
                "i" => break ("ignore", ""),
                "y" if !conflict => break ("apply", ""),
                n if conflict => {
                    let chosen = n
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| suggestion.before.get(n.checked_sub(1)?));
                    if let Some(memory) = chosen {
                        break ("apply", memory.id.as_str());
                    }
                }
                _ => {}
            }
        };
        if action.is_empty() {
            continue;
        }
        let answer = tools
            .post(
                "organize",
                &root,
                ask(action, json!([suggestion.id]), keep),
                false,
            )
            .await?;
        let decided: Decided = serde_json::from_str(&answer)?;
        if let Some(failed) = decided.failed.first() {
            println!("Not done: {}", plain(&failed.error));
        } else if action == "apply" {
            applied += decided.done.len();
        }
    }
    if applied > 0 {
        println!(
            "\n{} applied. This can be undone on the Memories page of the BCE console.",
            applied
        );
    } else if !found.can_decide {
        println!("\nOnly the team's owner and administrators can apply these.");
    }
    Ok(())
}

fn read_answer(question: &str) -> Result<String> {
    print!("{}", question);
    stdout().flush()?;
    let mut line = String::new();
    if stdin().read_line(&mut line)? == 0 {
        return Err(anyhow!("no answer"));
    }
    Ok(line.trim().to_lowercase())
}

fn headline(suggestion: &Suggestion) -> &'static str {
    match suggestion.action.as_str() {
        "merge" => "Merge these memories into one",
        "rewrite" => "Reword this memory",
        "split" => "Split this memory",
        "archive" => "Archive this memory",
        "conflict" => "These memories contradict each other",
        "rule" => "Turn this memory into a development rule",
        "share" => "Share this memory with the team",
        _ => "Suggestion",
    }
}

fn show(suggestion: &Suggestion) {
    if suggestion.cause == "unused" {
        println!("Nobody has used or confirmed it for a long time.");
    } else if !suggestion.reason.is_empty() {
        println!("{}", plain(&suggestion.reason));
    }
    for (i, memory) in suggestion.before.iter().enumerate() {
        print_memory(&format!("{}.", i + 1), memory);
    }
    for memory in suggestion.after.iter().chain(&suggestion.rule) {
        print_memory("=>", memory);
    }
}

fn print_memory(mark: &str, memory: &Memory) {
    let kind = if memory.kind.is_empty() {
        String::new()
    } else {
        format!("[{}] ", plain(&memory.kind))
    };
    println!("  {:<3}{}{}", mark, kind, plain(&memory.title));
    for line in memory.body.lines() {
        println!("     {}", plain(line));
    }
    if !memory.reason.is_empty() {
        println!("     Why: {}", plain(&memory.reason));
    }
}

/// Leaves out what could control the terminal or hide text.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
        .collect()
}
