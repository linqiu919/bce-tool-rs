//! `bce-tool --import-memory`: takes over what Claude Code has noted about the
//! current project on this computer

use std::fs;
use std::io::{stdin, stdout, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::config::Config;
use crate::tools::memory::MemoryTools;
use crate::tools::organize_memory::{plain, read_answer};
use crate::utils::project_detector::detect_git_workspace;

/// What the server takes.
const TITLE_MAX: usize = 80;
const BODY_MAX: usize = 500;
const REASON_MAX: usize = 300;
const BATCH: usize = 50;

/// How much of a note's text the list shows.
const PREVIEW: usize = 160;

struct Note {
    kind: &'static str,
    title: String,
    body: String,
    reason: String,
    /// Whether it was too long and lost its end.
    cut: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Answer {
    saved: usize,
    skipped: Vec<Skipped>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Skipped {
    title: String,
    reason: String,
}

/// Shows the notes and sends those the user picks. They all wait for the user
/// to confirm them in the console.
pub async fn import_in_terminal(config: Arc<Config>, root: PathBuf) -> Result<()> {
    // The notes may hold private things, so nobody but a person may answer.
    if !stdin().is_terminal() || !stdout().is_terminal() {
        bail!("--import-memory asks questions, so it has to run in a terminal");
    }
    let Some(dir) = notes_dir(&root) else {
        println!("Claude Code has no notes about this project on this computer.");
        return Ok(());
    };
    let notes = read_notes(&dir)?;
    if notes.is_empty() {
        println!(
            "There is nothing to import in {}.",
            plain(&dir.to_string_lossy())
        );
        return Ok(());
    }

    println!("Notes in {}:\n", plain(&dir.to_string_lossy()));
    for (i, note) in notes.iter().enumerate() {
        let cut = if note.cut { " (shortened)" } else { "" };
        println!(
            "{:>4}. [{}] {}{}",
            i + 1,
            note.kind,
            plain(&note.title),
            cut
        );
        // All of it is sent, so what the title does not show is shown as well.
        if !note.body.is_empty() && note.body != note.title {
            println!("      {}", plain(&fit(&note.body, PREVIEW)));
        }
    }
    println!(
        "\nThose you choose are sent to {} and wait there for you to confirm them. Leave out what is private.",
        plain(&config.base_url)
    );
    let chosen = loop {
        match read_answer("Import? y = all, numbers such as 1,3-5 = only these, q = quit: ")?
            .as_str()
        {
            "q" | "n" => return Ok(()),
            "y" => break (0..notes.len()).collect(),
            answer => {
                if let Some(chosen) = pick(answer, notes.len()) {
                    break chosen;
                }
            }
        }
    };

    let tools = MemoryTools::new(config);
    let mut saved = 0;
    for batch in chosen.chunks(BATCH) {
        let memories: Vec<_> = batch
            .iter()
            .map(|&i| {
                let note = &notes[i];
                json!({ "kind": note.kind, "title": note.title, "body": note.body, "reason": note.reason })
            })
            .collect();
        let answer = tools
            .post("import", &root, json!({ "memories": memories }), false)
            .await
            .and_then(|answer| Ok(serde_json::from_value::<Answer>(answer)?))
            .with_context(|| format!("{} imported before this", saved))?;
        saved += answer.saved;
        for skipped in answer.skipped {
            println!(
                "Not imported: {}: {}",
                plain(&skipped.title),
                plain(&skipped.reason)
            );
        }
    }
    println!("{} imported.", saved);
    if saved > 0 {
        println!("Agents get them once you have confirmed them under To check on the Memories page of the BCE console.");
    }
    Ok(())
}

/// Reads "1,3-5" as indexes into a list of this length.
fn pick(answer: &str, len: usize) -> Option<Vec<usize>> {
    let mut chosen = Vec::new();
    for part in answer
        .split([',', ' '])
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (from, to) = part.split_once('-').unwrap_or((part, part));
        let (from, to) = (from.parse::<usize>().ok()?, to.parse::<usize>().ok()?);
        if from == 0 || from > to || to > len {
            return None;
        }
        chosen.extend(from - 1..to);
    }
    chosen.sort_unstable();
    chosen.dedup();
    (!chosen.is_empty()).then_some(chosen)
}

/// Where Claude Code keeps its notes about the project: one folder for all
/// checkouts of a repository.
fn notes_dir(root: &Path) -> Option<PathBuf> {
    let base = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?)
            .join(".claude"),
    };
    let git = detect_git_workspace(root);
    let mut roots = vec![root];
    if let Some(git) = &git {
        roots = vec![&git.main_root, &git.root, root];
    }
    roots
        .into_iter()
        .map(|path| {
            let name: String = path
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            base.join("projects").join(name).join("memory")
        })
        .find(|dir| dir.is_dir())
}

fn read_notes(dir: &Path) -> Result<Vec<Note>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .filter(|path| path.file_name().is_some_and(|name| name != "MEMORY.md"))
        .collect();
    files.sort();
    Ok(files
        .iter()
        .filter_map(|path| {
            let text = fs::read_to_string(path).ok()?;
            parse_note(&path.file_name()?.to_string_lossy(), &text)
        })
        .collect())
}

/// Turns a note into a memory. None for notes about the user, which are not
/// about the project, and for empty ones.
fn parse_note(file: &str, text: &str) -> Option<Note> {
    let text = text.replace("\r\n", "\n");
    let (head, body) = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---"))
        .unwrap_or(("", &text));
    let field = |name: &str| {
        head.lines()
            .filter_map(|line| line.trim().split_once(':'))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.trim().trim_matches(['"', '\'']).to_string())
            .filter(|value| !value.is_empty())
    };
    let kind = match field("type").as_deref() {
        Some("user") => return None,
        Some("feedback") => "convention",
        Some("reference") => "process",
        _ => "decision",
    };

    let (mut rest, mut reason) = (Vec::new(), String::new());
    for paragraph in body.trim().split("\n\n") {
        match paragraph.trim().strip_prefix("**Why:**") {
            Some(why) if reason.is_empty() => {
                // What follows on the next lines may be how to apply it.
                let (why, more) = why.split_once("\n**").unwrap_or((why, ""));
                reason = why.trim().to_string();
                if !more.is_empty() {
                    rest.push(format!("**{}", more));
                }
            }
            _ => rest.push(paragraph.to_string()),
        }
    }
    let body = rest.join("\n\n");
    let title = field("description")
        .or_else(|| field("name"))
        .or_else(|| body.lines().next().map(str::to_string))
        .filter(|title| !title.trim().is_empty())?;
    if reason.is_empty() {
        reason = format!("Imported from the Claude Code note {}", file);
    }
    // A long title goes on in the text, where there is more room.
    let body = if longer(&title, TITLE_MAX) && !body.contains(title.as_str()) {
        format!("{}\n\n{}", title, body)
    } else {
        body
    };
    Some(Note {
        kind,
        cut: longer(&body, BODY_MAX) || longer(&reason, REASON_MAX),
        title: fit(&title, TITLE_MAX),
        body: fit(&body, BODY_MAX),
        reason: fit(&reason, REASON_MAX),
    })
}

fn longer(text: &str, max: usize) -> bool {
    text.trim().chars().count() > max
}

fn fit(text: &str, max: usize) -> String {
    let text = text.trim();
    if !longer(text, max) {
        return text.to_string();
    }
    let start: String = text.chars().take(max - 1).collect();
    format!("{}…", start.trim_end())
}
