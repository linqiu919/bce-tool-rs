<div align="center">

<img src=".github/assets/bce-tool-logo.svg" alt="bce-tool" width="128" />

# bce-tool

**Fast, real-time MCP & CLI client for Better Context Engine.**

A Rust-powered codebase indexing, semantic search, and prompt enhancement client — native OS file watching, incremental checkpoint sync, and zero-scan hot retrievals for your AI coding assistant.

[![Rust](https://img.shields.io/badge/rust-1.91%2B-CE422B?logo=rust&logoColor=white)](Cargo.toml) [![npm](https://img.shields.io/npm/v/bce-tool?color=2BB8B2&logo=npm&logoColor=white)](https://www.npmjs.com/package/bce-tool) [![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-456067)](#overview) [![Server](https://img.shields.io/badge/server-Better%20Context%20Engine-2BB8B2)](https://github.com/linqiu919/better-context-engine) [![License](https://img.shields.io/badge/license-GPLv3%20%2F%20Commercial-555)](#license--attribution) [![Telegram](https://img.shields.io/badge/Telegram-group-26A5E4?logo=telegram&logoColor=white)](https://t.me/+b4fj3lJZBuEyZjQ9)

English · [简体中文](README-zh-CN.md)

<sub>Questions or suggestions? Click the <a href="https://t.me/+b4fj3lJZBuEyZjQ9">Telegram</a> icon to join our group and share your feedback.</sub>

<sub>Friends · <a href="https://linux.do">🐧 LinuxDO</a></sub>

[Features](#features) · [How it works](#how-it-works) · [Quick start](#quick-start) · [MCP integration](#mcp-integration) · [Tools](#tools) · [CLI & config](#cli--configuration) · [Exclusions](#exclusions--limits) · [Architecture](#architecture)

</div>

---

`bce-tool` is the companion Rust MCP server and one-shot CLI client for [Better Context Engine](https://github.com/linqiu919/better-context-engine) (and compatible ACE endpoints). It watches active workspaces in the background, uploads only changed content chunks, advances checkpoints automatically, and serves fresh codebase context to AI coding assistants with minimal latency.

> [!NOTE]
> By default, indexing, search, and prompt enhancement require the target directory to be inside a Git repository (pass `--allow-non-git` to opt out) and enforce a **250 MB** indexable project size limit to protect against accidentally uploading personal folders or massive generated datasets.

## Features

**Real-time indexing & sync**

- **Background file watcher** – In resident MCP mode, lazily attaches a native OS file watcher (`notify`: FSEvents / inotify / ReadDirectoryChangesW) per workspace (LRU cap 16) with 500 ms trailing / 2 s max debounce and `fs::metadata` truth checks.
- **Automatic checkpoint advancement** – After background uploads, calls `POST /checkpoint-blobs` to advance the server snapshot ahead of your next query or prompt enhancement (silently disables itself on older servers returning `404`/`405`).
- **Missing-blob probing & content-hash dedup** – Probes `POST /blobs/missing` in 20,000-name chunks before uploading large diffs, and skips re-uploads when `mtime` drifts (e.g. `git checkout` or `touch`) but chunk hashes are unchanged.
- **Adaptive uploads** – Parallel Rayon file processing paired with an AIMD sliding-window uploader that tunes concurrency and timeouts dynamically.

**Incremental retrieval & self-healing**

- **Checkpoint delta protocol** – Persists server-confirmed checkpoint state in `.bce-tool/checkpoint.bin` (isolated per `--base-url`), sending only `(checkpoint_id, added_blobs, deleted_blobs)` on retrieval instead of full manifests.
- **Automatic recovery** – Falls back to a full manifest automatically on `410 Gone`, self-heals ghost blobs when the server reports `retrieval_status.missing_blobs > 0`, and never caches files whose upload partially failed.

**Git-aware & safe filtering**

- **Branch & worktree awareness** – Reads `.git` directly (no git binary required) to report branch and worktree metadata; linked worktrees archive cleanly under the main repository name.
- **Hierarchical ignores & wholesale dir skips** – Supports nested `.gitignore` and `.bceignore` rules across subdirectories with automatic rescan on rule edits; skips nested `.git` repos, Python virtualenvs (`pyvenv.cfg`), and IDE/AI tool directories before ignore rules run.
- **Secret protection & multi-encoding** – Excludes private keys and certificates (`*.pem`, `*.key`, `id_rsa`, `id_ed25519`, etc.) by default; decodes UTF-8, GBK, GB18030, and Windows-1252 automatically.

**MCP & CLI versatility**

- **Full MCP stdio server** – JSON-RPC 2.0 with handshake negotiation up to `2025-11-25` and automatic line-delimited / LSP `Content-Length` framing detection.
- **One-shot CLI modes** – Run `--search <query>` (ideal for scripts and Agent Skills with no resident process; supports `--project-id` cloud queries without local clone, `--max-tokens`, `--path-prefix`, and `--exclude-path`), `--enhance-prompt`, `--load-rules`, `--organize-memory`, `--delete-branch`, or `--index-only`.
- **Multi-backend prompt enhancer** – Supports BCE/Augment, Claude, OpenAI, Gemini, and Codex endpoints, with an optional bilingual local Web UI (`--no-webbrowser-enhance-prompt` for terminal-only flows).

## Overview

| Item | Value |
| :--- | :--- |
| Implementation | Rust (Tokio, Rayon, rustls, notify) |
| npm package | [`bce-tool`](https://www.npmjs.com/package/bce-tool) (precompiled native binaries via `npx`) |
| Platforms | macOS Universal (x64 / arm64), Linux (x64 / arm64 musl), Windows (x64 / arm64) |
| Server | [Better Context Engine](https://github.com/linqiu919/better-context-engine) or any ACE-compatible server |
| MCP protocol | Handshake negotiation up to `2025-11-25` (`auto` / `lsp` / `line` framing) |
| Local cache | `.bce-tool/index.bin` (mtime + chunk hashes) & `.bce-tool/checkpoint.bin` (server checkpoint) |

## How it works

```mermaid
sequenceDiagram
  participant E as Editor / AI Edit
  participant W as bce-tool (MCP Session)
  participant S as BCE Server
  Note over W,S: First retrieval warms session & starts OS watcher
  E->>W: Save / delete file
  W->>W: 500ms debounce + stat verify + hash dedup
  W->>S: POST /batch-upload (changed chunks only)
  S-->>S: AST chunk + postings + background embeddings
  W->>S: POST /checkpoint-blobs (delta)
  S-->>W: new checkpoint_id (persisted in checkpoint.bin)
  Note over W,S: Next search_context call
  W->>S: POST /agents/codebase-retrieval (checkpoint_id, empty delta)
  S-->>W: curated code context
```

1. **First retrieval**: scans the workspace with hierarchical ignore rules, probes `/blobs/missing` for large diffs, uploads missing chunks via AIMD, stores the returned `checkpoint_id`, and lazily starts the OS file watcher.
2. **While you edit**: file changes are debounced (500 ms trailing / 2 s max), verified via `fs::metadata`, deduplicated by content hash, uploaded in the background, and committed to the server snapshot via `POST /checkpoint-blobs`.
3. **Subsequent retrievals**: flush any sub-500 ms pending paths (0 ms when quiet) and send only the checkpoint delta — skipping full-tree disk scans and letting the server take its O(1) archive fast path.
4. **Backward compatibility**: tiered per-host fallback when connected to older servers — strips optional search filters first while preserving workspace metadata, and gracefully disables `/checkpoint-blobs`, `/blobs/missing`, or workspace metadata fields when unsupported.

> [!TIP]
> Set `BCE_HTTP_LOG=1` to record full HTTP request/response diagnostics under `.bce-tool/` when debugging server integration or sync behavior.

## Quick start

### Via `npx` (recommended)

```bash
# Run as an MCP stdio server
npx -y bce-tool --base-url https://your-bce-server.example.com --token bce_your_token

# One-shot codebase search (no resident MCP server — great for scripts & Agent Skills)
npx -y bce-tool --base-url https://your-bce-server.example.com --token bce_your_token \
  --search "Where is authentication implemented?"

# Query a hosted cloud project directly without cloning (also works with restricted bcek_ tokens)
npx -y bce-tool --base-url https://your-bce-server.example.com --token bcek_your_token \
  --project-id mp_your_project_id --search "Where is authentication implemented?"
```

### Build from source

Requires **Rust 1.91+** (for `notify` and modern toolchain compatibility):

```bash
git clone https://github.com/linqiu919/bce-tool-rs.git
cd bce-tool-rs
cargo build --release
# Binary: target/release/bce-tool
```

## MCP integration

### Claude Code

```bash
claude mcp add-json bce-tool --scope user \
  '{"type":"stdio","command":"npx","args":["-y","bce-tool","--base-url","https://api.example.com","--token","your-token-here"],"env":{}}'
```

Optional tool auto-allow in `~/.claude/settings.json`:

```json
{
  "permissions": {
    "allow": [
      "mcp__bce-tool__search_context",
      "mcp__bce-tool__enhance_prompt"
    ]
  }
}
```

### Codex CLI

Add to `~/.codex/config.toml`:

```toml
[mcp_servers.bce-tool]
command = "npx"
args = ["-y", "bce-tool", "--base-url", "https://api.example.com", "--token", "your-token-here", "--transport", "lsp"]
env = { RUST_LOG = "info" }
startup_timeout_ms = 60000
```

### Claude Desktop / Cursor / generic MCP clients

```json
{
  "mcpServers": {
    "bce-tool": {
      "command": "npx",
      "args": [
        "-y",
        "bce-tool",
        "--base-url", "https://api.example.com",
        "--token", "your-token-here"
      ]
    }
  }
}
```

### OpenCode (terminal-only prompt enhancement)

Add `--no-webbrowser-enhance-prompt` so `enhance_prompt` returns directly to the agent without opening a browser review window:

```json
{
  "mcpServers": {
    "bce-tool": {
      "command": "npx",
      "args": [
        "-y",
        "bce-tool",
        "--base-url", "https://api.example.com",
        "--token", "your-token-here",
        "--no-webbrowser-enhance-prompt"
      ]
    }
  }
}
```

## Tools

### `search_context`

Semantic codebase search powered by natural-language descriptions.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root directory |
| `query` | `string` | Yes | Natural-language description of the behavior, flow, or logic to find |

### `enhance_prompt`

Refines user prompts using codebase context and recent conversation history. By default, opens a local bilingual Web UI for review before returning; pass `--no-webbrowser-enhance-prompt` to return the enhanced prompt directly.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `prompt` | `string` | Yes | Original user prompt to enhance |
| `conversation_history` | `string` | Yes | Recent exchanges (`User: ...\nAssistant: ...`) |
| `project_root_path` | `string` | No | Absolute path to the project root (defaults to current working directory) |

### `load_rules`

Loads the development rules that apply to a task: those of the company, the team, the project and the user, written in the BCE console. `search_context` already brings the rules for its question along; this tool is for the moment before changing code, or for reading one rule or checklist by its ID. It is hidden when the server does not have the feature.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `task` | `string` | No | What is about to be done, in one or two sentences |
| `files` | `string[]` | No | Files to be created or changed, relative to the project root |
| `ids` | `string[]` | No | IDs of rules to read in full |

To have the rules from the start of a session, run `bce-tool --base-url … --token … --load-rules` in your client's session start hook. It prints only the rules, and nothing when there are none.

### `save_rule`

Keeps a development rule the user stated, or changes one, so that later tasks are given it. Rules of the user and of their own projects apply at once. Rules of a team or the company are saved as drafts for somebody to publish in the BCE console, and published ones can only be changed there. When a similar rule exists, the tool lists it instead of saving a second one. Needs a personal `bce_` token; it is hidden when the server does not have the feature.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `scope` | `string` | New rules | `user`, `project`, `team` or `org` |
| `title` | `string` | New rules | The rule in one short sentence |
| `id` | `string` | No | ID of the rule to change; only the fields given change |
| `team` | `string` | No | Name of the team, when the user has several |
| `body`, `reason` | `string` | No | Details, and why the rule exists |
| `paths` | `string[]` | No | Globs of the files the rule is about |
| `topics` | `string[]` | No | Tasks the rule is about; without `paths` and `topics` it applies to every task |
| `trigger` | `string` | No | `always`, `topic`, `files` or `manual` (only when named) |
| `must` | `boolean` | No | Has to be followed, instead of recommended |
| `enabled` | `boolean` | No | Turns a rule of the user's own off or on |
| `force` | `boolean` | No | Save although similar rules exist |

### `recall_memory`

Looks up the memories of the current project: decisions, conventions, pitfalls and processes the code does not show. `search_context` already brings those for its question along. Without `query`, `files` and `ids` it gives an overview. The memory tools are hidden when the server does not have the feature or the user turned memories off.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `query` | `string` | No | What you want to know or are about to do |
| `files` | `string[]` | No | Files or folders the memories should be about |
| `ids` | `string[]` | No | IDs of memories to read in full |
| `kind` | `string` | No | `decision`, `convention`, `pitfall` or `process` |

### `save_memory`

Writes down something worth knowing about the project, or brings one of the user's memories up to date. A memory belongs to the user until they share it with the team in the BCE console. Processes and memories that contain commands or addresses are only used after the user confirms them there, and texts that look like they contain a password or key are refused. For the places named in `code` only hashes of the lines are sent, by which BCE notices when that code changes. Needs a personal `bce_` token.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `kind` | `string` | New memories | `decision`, `convention`, `pitfall` or `process` |
| `title` | `string` | New memories | The fact in one short sentence |
| `reason` | `string` | New memories | Why it is so, or how you know |
| `body` | `string` | No | What the title leaves out |
| `code` | `string[]` | No | Up to 5 places it is about, such as `src/pay/retry.go:40-62` |
| `id` | `string` | No | ID of the memory to change; only the fields given change |
| `share` | `boolean` | No | Suggest to the user to share it with the team |
| `force` | `boolean` | No | Save although similar memories exist |

### `flag_memory`

Reports whether a memory is still right. A personal memory flagged as outdated is not used any more until the user has looked at it; one of the team is only hidden from the user's own agents. Needs a personal `bce_` token.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `id` | `string` | Yes | ID of the memory |
| `verdict` | `string` | Yes | `outdated` or `correct` |
| `note` | `string` | For `outdated` | What is different now |

### `organize_memory`

Has the model set up on the BCE server look through the project's memories for duplicates, contradictions and what is out of date. It only suggests: the agent shows the suggestions and applies those you choose, and everything can be undone in the BCE console. Suggestions about team memories, and those with processes, commands or addresses, only you can apply, in the console or with `--organize-memory`. Hidden when no model is set up for it. Needs a personal `bce_` token.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to the project root |
| `action` | `string` | Yes | `start`, `list`, `apply` or `ignore` |
| `team` | `boolean` | No | The memories of the project's team instead of your own, for `start` and `list` |
| `ids` | `string[]` | For `apply` and `ignore` | The suggestions you chose |
| `keep` | `string` | For `apply` on a contradiction | ID of the memory that is right; the others are archived |

To decide in the terminal instead, run `bce-tool --base-url … --token … --organize-memory` in the project. It shows each suggestion with the memories before and after and asks what to do.

### `delete_branch_index`

Deletes the BCE index of one finished branch to free storage. Local files, Git branches and other branches' indexes are not touched. Long-lived branches (`main`, `dev`, `test`, `release` and similar), the default branch, the checked-out branch, a project's only branch and projects you protected in the console are refused; delete those in the console. Needs a personal `bce_` token and a BCE server that supports it.

| Parameter | Type | Required | Description |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | Yes | Absolute path to a checkout of the project that stays |
| `name` | `string` | Yes | Project name as listed in the console, normally the repository folder name |
| `branch` | `string` | Yes | Exact name of the branch whose index to delete |

<details>
<summary><b>Prompt enhancer backends & third-party provider examples</b></summary>

Select the backend via `PROMPT_ENHANCER_ENDPOINT` (`BCE_ENHANCER_ENDPOINT` is also supported as a fallback):

| Endpoint | Description | Default model / auth |
| :--- | :--- | :--- |
| `new` (default) | BCE / Augment `/prompt-enhancer` | Uses `--base-url` & `--token` |
| `old` | Legacy `/chat-stream` streaming endpoint | Uses `--base-url` & `--token` |
| `claude` | Anthropic `/v1/messages` | `claude-sonnet-5` (`PROMPT_ENHANCER_*`) |
| `openai` | OpenAI `/v1/chat/completions` | `gpt-5.6-luna` (`PROMPT_ENHANCER_*`) |
| `gemini` | Google `/v1beta/models/<model>:streamGenerateContent` | `gemini-3.7-flash` (`PROMPT_ENHANCER_*`) |
| `codex` | OpenAI Responses API `/v1/responses` | `gpt-5.6-luna` (`PROMPT_ENHANCER_*`) |

```bash
# One-shot third-party enhancement (Claude)
export PROMPT_ENHANCER_ENDPOINT=claude
export PROMPT_ENHANCER_BASE_URL=https://api.anthropic.com
export PROMPT_ENHANCER_TOKEN=your-anthropic-api-key
bce-tool --enhance-prompt "Add user authentication"

# Optionally inject BCE search_context into third-party enhancement
export PROMPT_ENHANCER_INCLUDE_SEARCH_CONTEXT=1
bce-tool --base-url https://api.example.com --token your-bce-token \
  --enhance-prompt "Add user authentication"
```

</details>

## CLI & configuration

### Arguments

| Argument | Default | Description |
| :--- | :--- | :--- |
| `--base-url` | — | API base URL (`http://` is preserved; `https://` is added when scheme is omitted). Optional only for one-shot `--enhance-prompt` with third-party endpoints |
| `--token` | — | Authentication token (`bce_...`). Optional only for one-shot `--enhance-prompt` with third-party endpoints |
| `--transport` | `auto` | MCP framing mode: `auto`, `lsp`, or `line` |
| `--search <query>` | — | One-shot search mode: index current directory (or query `--project-id`), print retrieval to stdout, exit |
| `--project-id <id>` | — | Cloud managed project ID for `--search` mode (skips local indexing & Git checks; works with `bcek_` tokens) |
| `--max-tokens <n>` | `0` | Optional output token budget for `--search` mode (`0` uses server default, capped by account settings) |
| `--path-prefix <dir>` | — | Restrict `--search` retrieval to a relative directory or file prefix (e.g. `internal/httpapi`) |
| `--exclude-path <path>` | — | Exclude a relative file or directory from `--search` results (repeatable, up to 100 entries) |
| `--delete-branch <branch>` | — | Delete this branch's BCE index, then exit (requires `--project-name`) |
| `--project-name <name>` | — | Project name for `--delete-branch`, as listed in the console |
| `--load-rules [task]` | — | Print the development rules for the current directory, then exit; without a task only those that always apply (works with `--project-id`) |
| `--file <path>` | — | File the task is about for `--load-rules`, relative to the project root (repeatable) |
| `--organize-memory` | `false` | Have the memories of the current project looked through and decide about each suggestion in the terminal, then exit |
| `--team` | `false` | The memories of the project's team instead of your own, for `--organize-memory` |
| `--index-only` | `false` | Index current directory and exit (no MCP server) |
| `--enhance-prompt <text>` | — | One-shot prompt enhancement to stdout, then exit |
| `--allow-non-git` | `false` | Allow indexing/searching directories outside a Git repository |
| `--max-lines-per-blob` | `800` | Maximum lines per blob chunk |
| `--retrieval-timeout` | `60` | Search retrieval HTTP timeout in seconds |
| `--upload-timeout` | adaptive | Fixed upload timeout in seconds (disables adaptive timeout) |
| `--upload-concurrency` | adaptive | Fixed upload concurrency (disables adaptive concurrency) |
| `--no-adaptive` | `false` | Disable AIMD adaptive upload strategy and use static scale heuristics |
| `--no-webbrowser-enhance-prompt` | `false` | Skip the local browser review UI and return enhanced prompts directly |
| `--webui-addr` | `127.0.0.1:0` | Custom bind address for the enhancer Web UI (warning: non-loopback exposes an unauthenticated UI) |
| `--force-xdg-open` | `false` | Use `xdg-open` instead of `explorer.exe` under WSL |

### Environment variables

| Variable | Description |
| :--- | :--- |
| `RUST_LOG` | Log level written to stderr (e.g. `info`, `debug`, `warn`) |
| `BCE_HTTP_LOG` | Set to `1` or `true` to log HTTP requests/responses under `.bce-tool/` |
| `PROMPT_ENHANCER` | Set to `disabled`, `false`, `0`, or `off` to hide and disable the `enhance_prompt` tool |
| `PROMPT_ENHANCER_ENDPOINT` | Enhancer backend: `new` (default), `old`, `claude`, `openai`, `gemini`, `codex` (`BCE_ENHANCER_ENDPOINT` fallback) |
| `PROMPT_ENHANCER_BASE_URL` | Base URL for third-party enhancer API |
| `PROMPT_ENHANCER_TOKEN` | API key for third-party enhancer API |
| `PROMPT_ENHANCER_MODEL` | Optional model override for third-party enhancer API |
| `PROMPT_ENHANCER_INCLUDE_SEARCH_CONTEXT` | Set to `1` / `true` / `yes` / `on` to inject `search_context` results into third-party enhancement |

<details>
<summary><b>AIMD adaptive upload strategy & scale heuristics</b></summary>

Uploads dynamically adjust concurrency (`1–8`) and timeout (`15s–180s`) using an AIMD controller backed by EWMA latency (`α = 0.2`) and a 20-request sliding success window:

1. **Warmup**: starts at concurrency `2` and jumps to the scale target once the first two batches succeed; falls back to `1` when most of the first batches fail.
2. **Additive increase**: success rate `> 95%` and healthy latency → `concurrency + 1`.
3. **Multiplicative decrease**: success rate `< 70%`, `429` rate limit, or high latency → halves concurrency and raises timeout by `50%`.

| Project scale | Blob count | Batch size | Target concurrency | Target timeout |
| :--- | :--- | :---: | :---: | :---: |
| Small | `< 100` | 10 | 2 | 30 s |
| Medium | `100–499` | 30 | 2 | 45 s |
| Large | `500–1999` | 50 | 3 | 60 s |
| Extra Large | `2000+` | 70 | 4 | 90 s |

</details>

## Exclusions & limits

- **Hierarchical ignore files**: supports `.gitignore` and `.bceignore` at both the project root and any subdirectory (deeper rules override ancestors; `.bceignore` overrides `.gitignore` within the same directory; editing ignore files triggers a full rescan automatically).
- **Wholesale skipped directories** (cannot be re-included via `!` negations): nested Git repos/worktrees (any subdirectory containing `.git`), Python virtualenvs (`pyvenv.cfg`), IDE/AI tool directories (`.claude`, `.cursor`, `.windsurf`, `.trae`, `.roo`, `.idea`, `.vscode`, `.vs`, `.fleet`, `.zed`), VCS dirs (`.git`, `.svn`, `.hg`), `node_modules`, `__pycache__`, `site-packages`, `.mypy_cache`, `.pytest_cache`, `.tox`.
- **Default excluded patterns**: build artifacts (`target`, `dist`, `build`, `.next`, ...), lock files, binaries/media/fonts/databases, `.bce-tool`, and **private keys / certificates** (`*.pem`, `*.key`, `*.pfx`, `*.p12`, `*.jks`, `*.keystore`, `*.pkcs12`, `*.crt`, `*.cer`, `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`).
- **Limits**: 250 MB indexable project cap · 128 KB per file · 1 MB per upload batch · 20,000 blob names per `/blobs/missing` probe batch · up to 16 concurrently watched warm projects per MCP process (LRU eviction).

## Architecture

```text
bce-tool-rs/
├── src/
│   ├── main.rs                    # CLI entry point (MCP / --search / --enhance-prompt / --load-rules / --organize-memory / --delete-branch / --index-only)
│   ├── lib.rs                     # Library exports & USER_AGENT
│   ├── config.rs                  # Config, extensions, default exclusions & scale strategies
│   ├── http_logger.rs             # Optional HTTP request/response logger (BCE_HTTP_LOG)
│   ├── index/
│   │   ├── mod.rs
│   │   ├── manager.rs             # Scanning, hierarchical ignore, chunking, checkpoint delta & self-heal
│   │   └── watcher.rs             # Resident ProjectSessionManager & notify-based background sync
│   ├── mcp/
│   │   ├── mod.rs
│   │   ├── server.rs              # MCP stdio JSON-RPC server & session lifecycle
│   │   └── types.rs               # Protocol types & handshake version negotiation
│   ├── enhancer/
│   │   ├── prompt_enhancer.rs     # Multi-backend prompt enhancement & search injection
│   │   ├── server.rs              # Local bilingual Web UI server
│   │   └── templates.rs           # Enhancement prompt templates
│   ├── service/                   # Augment, Claude, OpenAI, Gemini, Codex adapters
│   ├── strategy/                  # AIMD adaptive concurrency & EWMA metrics
│   ├── tools/                     # search_context, enhance_prompt, load_rules, save_rule, memory & delete_branch_index MCP tools
│   └── utils/                     # Git branch/worktree detection & WSL path normalization
└── tests/                         # Integration tests (460+ unit & integration tests)
```

### Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License & Attribution

This project is a fork of [ace-tool-rs](https://github.com/missdeer/ace-tool-rs) by [missdeer](https://github.com/missdeer), adapted as the `bce-tool` client for [Better Context Engine](https://github.com/linqiu919/better-context-engine). It inherits the upstream dual-license terms:

- **Non-commercial / personal use** — [GPL v3](LICENSE)
- **Commercial / workplace use** — requires a commercial license from the upstream author, see [LICENSE-COMMERCIAL](LICENSE-COMMERCIAL) (contact missdeer@gmail.com)

Modifications in this fork are Copyright (c) 2026 [linqiu919](https://github.com/linqiu919), released under the same terms.
