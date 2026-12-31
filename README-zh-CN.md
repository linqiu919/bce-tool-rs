<div align="center">

<img src=".github/assets/bce-tool-logo.svg" alt="bce-tool" width="128" />

# bce-tool

**面向 Better Context Engine 的高性能实时 MCP 与 CLI 客户端。**

使用 Rust 编写的代码库索引、语义检索与提示词增强客户端：原生文件实时监听、增量 checkpoint 同步，让 AI 编程助手零扫盘获取最新代码上下文。

[![Rust](https://img.shields.io/badge/rust-1.91%2B-CE422B?logo=rust&logoColor=white)](Cargo.toml) [![npm](https://img.shields.io/npm/v/bce-tool?color=2BB8B2&logo=npm&logoColor=white)](https://www.npmjs.com/package/bce-tool) [![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-456067)](#概览) [![Server](https://img.shields.io/badge/server-Better%20Context%20Engine-2BB8B2)](https://github.com/linqiu919/better-context-engine) [![License](https://img.shields.io/badge/license-GPLv3%20%2F%20Commercial-555)](#许可证与致谢) [![Telegram](https://img.shields.io/badge/Telegram-group-26A5E4?logo=telegram&logoColor=white)](https://t.me/+b4fj3lJZBuEyZjQ9)

[English](README.md) · 简体中文

<sub>遇到问题或有建议？点击 <a href="https://t.me/+b4fj3lJZBuEyZjQ9">Telegram</a> 图标加入群组反馈。</sub>

<sub>友链 · <a href="https://linux.do">🐧 LinuxDO</a></sub>

[特性](#特性) · [工作原理](#工作原理) · [快速开始](#快速开始) · [MCP 集成](#mcp-集成) · [可用工具](#可用工具) · [CLI 与配置](#cli-与配置) · [排除规则与限制](#排除规则与限制) · [架构](#架构)

</div>

---

`bce-tool` 是 [Better Context Engine](https://github.com/linqiu919/better-context-engine)（及兼容 ACE 协议服务端）的配套 Rust 客户端，同时提供常驻 MCP 服务器与一次性 CLI 模式。它会在后台实时监听活跃工作区的文件变动，仅增量上传差异内容并自动推进服务端快照，大幅降低检索延迟。

> [!NOTE]
> 默认情况下，索引、检索与提示词增强要求目标目录位于 Git 仓库内（可通过 `--allow-non-git` 放开），并对可索引文件施加 **250 MB** 体积上限，以防止误上传个人目录（如 Downloads）或超大生成数据。

## 特性

**实时索引与同步**

- **后台文件监听** – MCP 常驻模式下按项目懒启动原生 OS 文件监听（`notify`：macOS FSEvents / Linux inotify / Windows ReadDirectoryChangesW，最多保活 16 个热项目按 LRU 淘汰），支持 500 ms 尾防抖 / 2 s 上限与 `fs::metadata` 验真。
- **自动推进快照** – 后台完成增量上传后自动调用 `POST /checkpoint-blobs` 推进服务端快照，让下一次检索、提示词增强与控制台实时同步（遇不支持该端点的旧服务端 `404`/`405` 自动静默降级）。
- **探缺上传与内容去重** – 大批量改动先分批请求 `POST /blobs/missing`（每批 20,000）仅传差异；`mtime` 漂移（如 `git checkout`、`touch`）但内容 Hash 未变时直接跳过重传。
- **自适应并发上传** – Rayon 多线程扫描处理，配合 AIMD 滑动窗口动态调节并发度与超时。

**增量检索与自动自愈**

- **增量 Checkpoint 协议** – 在 `.bce-tool/checkpoint.bin`（按 `--base-url` 隔离）持久化服务端已确认的快照，检索时仅发 `(checkpoint_id, added_blobs, deleted_blobs)` 差量而非全量清单。
- **故障自愈** – 遇 `410 Gone` 自动清空缓存回退全量；服务端返回 `retrieval_status.missing_blobs > 0` 时自动探缺补传并重搜，告别手工删 `.bce-tool/index.bin`；上传失败的文件绝不写入本地缓存。

**Git 感知与安全过滤**

- **分支与 Worktree 识别** – 直接解析 `.git`（无需调用 `git` 命令）上报分支与 worktree 信息，linked worktree 自动归属主仓库名并独立归档。
- **层级忽略与前置跳过** – 支持根目录及任意子目录的 `.gitignore` / `.bceignore` 规则与编辑热更新；在忽略规则之前整目录跳过嵌套 `.git` 仓库、Python 虚拟环境（`pyvenv.cfg`）及常见 IDE / AI 工具与缓存目录。
- **敏感文件保护与多编码** – 默认排除私钥与证书文件（`*.pem`、`*.key`、`id_rsa`、`id_ed25519` 等）；自动识别 UTF-8、GBK、GB18030、Windows-1252 编码。

**多形态接入**

- **完整 MCP 协议** – 基于 stdio 的 JSON-RPC 2.0，握手版本协商至 `2025-11-25`，自动检测行分隔 JSON 与 LSP `Content-Length` 帧格式。
- **一次性 CLI 模式** – 支持 `--search <query>`（无常驻进程，适合脚本与 Agent Skill；支持 `--project-id` 免本地 clone 直查云端项目、`--max-tokens`、`--path-prefix` 与 `--exclude-path`）、`--enhance-prompt`、`--load-rules`、`--organize-memory`、`--delete-branch` 与 `--index-only`。
- **多端点提示词增强** – 支持 BCE / Augment、Claude、OpenAI、Gemini、Codex，内置中英双语本地 Web UI（加 `--no-webbrowser-enhance-prompt` 可纯终端直出）。

## 概览

| 项目 | 说明 |
| :--- | :--- |
| 技术栈 | Rust（Tokio、Rayon、rustls、notify） |
| npm 包 | [`bce-tool`](https://www.npmjs.com/package/bce-tool)（`npx` 自动拉取对应平台预编译二进制） |
| 支持平台 | macOS Universal（x64 / arm64）、Linux（x64 / arm64 musl）、Windows（x64 / arm64） |
| 配套服务端 | [Better Context Engine](https://github.com/linqiu919/better-context-engine) 或任意 ACE 兼容服务端 |
| MCP 协议 | 握手协商最高 `2025-11-25`（`auto` / `lsp` / `line` 帧格式） |
| 本地缓存 | `.bce-tool/index.bin`（mtime + 分块哈希）与 `.bce-tool/checkpoint.bin`（服务端快照状态） |

## 工作原理

```mermaid
sequenceDiagram
  participant E as 编辑器 / AI 修改文件
  participant W as bce-tool（MCP 常驻会话）
  participant S as BCE 服务端
  Note over W,S: 首次检索建立热会话并懒启动 OS 文件监听
  E->>W: 保存 / 删除文件
  W->>W: 500ms 防抖 + stat 验真 + 同 Hash 去重
  W->>S: POST /batch-upload（仅传差异分块）
  S-->>S: AST 分块 + 词法倒排 + 后台向量嵌入
  W->>S: POST /checkpoint-blobs（增量推进）
  S-->>W: 返回新 checkpoint_id（持久化至 checkpoint.bin）
  Note over W,S: 后续调用 search_context
  W->>S: POST /agents/codebase-retrieval（checkpoint_id + 空差量）
  S-->>W: 返回精选代码上下文
```

1. **首次检索**：按层级忽略规则扫描工作区，批量改动先探 `/blobs/missing`，再以 AIMD 上传差异分块，记录服务端返回的 `checkpoint_id` 并懒启动文件监听。
2. **后台实时同步**：文件保存或删除经 500 ms 尾防抖（连续写入最长 2 s）合并，统一 `fs::metadata` 验真、按内容 Hash 去重，在后台完成增量上传并调用 `POST /checkpoint-blobs` 推进快照。
3. **热检索零扫盘**：后续 `search_context` 仅短 flush 尚未到期的极小脏队列（无改动时 0 ms），直接以最新 `checkpoint_id` 与空差量发检索，命中服务端 O(1) 归档快路径。
4. **旧服务端兼容**：按服务端地址分级降级——遇旧版拒收新过滤字段时先仅剥离过滤参数并保留工作区元数据，仅在仍不兼容时再降级关闭工作区元数据或 `/checkpoint-blobs`、`/blobs/missing`。

> [!TIP]
> 排查接入或同步行为时，可设置 `BCE_HTTP_LOG=1`，客户端会将完整 HTTP 请求与响应日志写入 `.bce-tool/` 目录。

## 快速开始

### 通过 `npx` 运行（推荐）

```bash
# 以 MCP stdio 服务器模式运行
npx -y bce-tool --base-url https://your-bce-server.example.com --token bce_your_token

# 一次性代码检索模式（无常驻进程，适合脚本与 Agent Skill）
npx -y bce-tool --base-url https://your-bce-server.example.com --token bce_your_token \
  --search "用户认证逻辑在哪里实现？"

# 免本地 clone 直接检索云端托管项目（兼容 bcek_ 受限令牌）
npx -y bce-tool --base-url https://your-bce-server.example.com --token bcek_your_token \
  --project-id mp_your_project_id --search "用户认证逻辑在哪里实现？"
```

### 从源码构建

需要 **Rust 1.91+** 工具链：

```bash
git clone https://github.com/linqiu919/bce-tool-rs.git
cd bce-tool-rs
cargo build --release
# 产物路径：target/release/bce-tool
```

## MCP 集成

### Claude Code

```bash
claude mcp add-json bce-tool --scope user \
  '{"type":"stdio","command":"npx","args":["-y","bce-tool","--base-url","https://api.example.com","--token","your-token-here"],"env":{}}'
```

可选在 `~/.claude/settings.json` 中放行工具权限：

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

添加到 `~/.codex/config.toml`：

```toml
[mcp_servers.bce-tool]
command = "npx"
args = ["-y", "bce-tool", "--base-url", "https://api.example.com", "--token", "your-token-here", "--transport", "lsp"]
env = { RUST_LOG = "info" }
startup_timeout_ms = 60000
```

### Claude Desktop / Cursor / 通用 MCP 客户端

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

### OpenCode（纯终端无浏览器模式）

加上 `--no-webbrowser-enhance-prompt`，让 `enhance_prompt` 直接把增强后的提示词交回 Agent，无需弹浏览器确认：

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

## 可用工具

### `search_context`

使用自然语言描述进行跨语言代码语义检索。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `query` | `string` | 是 | 要查找的功能、流程或逻辑的自然语言描述 |

### `enhance_prompt`

结合代码库上下文与近期对话历史增强用户提示词。默认启动本地双语 Web UI 供审阅后发送；加 `--no-webbrowser-enhance-prompt` 可直接返回文本结果。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `prompt` | `string` | 是 | 原始提示词 |
| `conversation_history` | `string` | 是 | 近期对话历史（`User: ...\nAssistant: ...`） |
| `project_root_path` | `string` | 否 | 项目根目录绝对路径（默认当前工作目录） |

### `load_rules`

按当前任务取出适用的开发规则：公司、团队、项目和个人在 BCE 控制台里写的规则。`search_context` 的结果里已经带上与问题相关的规则，这个工具用于动手改代码之前，或按编号读取某一条规则、清单。服务端没有这项功能时不显示。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `task` | `string` | 否 | 准备做什么，一两句话 |
| `files` | `string[]` | 否 | 准备新建或修改的文件，相对项目根目录 |
| `ids` | `string[]` | 否 | 要读取全文的规则编号 |

想在会话一开始就带上规则，可以在客户端的会话开始钩子里运行 `bce-tool --base-url … --token … --load-rules`，它只把规则输出到 stdout，没有规则时不输出。

### `save_rule`

把用户说的开发规则记到 BCE，或修改已有的规则，之后的任务会自动带上。个人规则和自己项目的规则立即生效；团队和公司的规则先存为草稿，由有权限的人在 BCE 控制台发布，已发布的也只能在控制台修改。已有相近的规则时会列出来，不重复保存。需要个人令牌（`bce_`）；服务端没有这项功能时不显示。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `scope` | `string` | 新建时 | `user` 个人、`project` 项目、`team` 团队、`org` 公司 |
| `title` | `string` | 新建时 | 用一句短话写出规则 |
| `id` | `string` | 否 | 要修改的规则编号，只改传入的字段 |
| `team` | `string` | 否 | 团队名称，用户有多个团队时使用 |
| `body`、`reason` | `string` | 否 | 细节，以及为什么有这条规则 |
| `paths` | `string[]` | 否 | 规则针对的文件通配符 |
| `topics` | `string[]` | 否 | 规则针对的任务；`paths` 和 `topics` 都不写时每次都带上 |
| `trigger` | `string` | 否 | `always` 每次、`topic` 按任务、`files` 按文件、`manual` 点名时 |
| `must` | `boolean` | 否 | 必须遵守，默认为建议 |
| `enabled` | `boolean` | 否 | 关闭或重新启用自己的规则 |
| `force` | `boolean` | 否 | 有相近规则时仍然保存 |

### `recall_memory`

查询当前项目的记忆：代码里看不出来的决定、约定、踩过的坑和操作流程。`search_context` 已经会带上与问题有关的记忆。`query`、`files`、`ids` 都不传时给出概览。服务端没有这项功能，或用户关闭了记忆时，记忆工具都不显示。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `query` | `string` | 否 | 想了解什么，或准备做什么 |
| `files` | `string[]` | 否 | 与哪些文件或目录有关 |
| `ids` | `string[]` | 否 | 要读取全文的记忆编号 |
| `kind` | `string` | 否 | `decision` 决定、`convention` 约定、`pitfall` 踩坑、`process` 流程 |

### `save_memory`

记下一条关于项目的知识，或更新用户自己的记忆。记忆先归用户个人，在 BCE 控制台分享后才归团队。流程类以及含命令或网址的记忆，要用户在控制台确认后才会使用；疑似含有密码或密钥的内容会被拒绝。`code` 指明的位置只发送每行内容的哈希，BCE 靠它发现代码有没有变动。需要个人令牌（`bce_`）。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `kind` | `string` | 新建时 | `decision`、`convention`、`pitfall` 或 `process` |
| `title` | `string` | 新建时 | 用一句短话写出内容 |
| `reason` | `string` | 新建时 | 为什么这样，或如何得知 |
| `body` | `string` | 否 | 标题没写到的细节 |
| `code` | `string[]` | 否 | 有关的代码位置，最多 5 处，例如 `src/pay/retry.go:40-62` |
| `id` | `string` | 否 | 要更新的记忆编号，只改传入的字段 |
| `share` | `boolean` | 否 | 建议用户分享给团队 |
| `force` | `boolean` | 否 | 有相近记忆时仍然保存 |

### `flag_memory`

反馈一条记忆是否仍然正确。个人记忆标为过时后停止使用，等用户处理；团队记忆只对用户自己的智能体停用。需要个人令牌（`bce_`）。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `id` | `string` | 是 | 记忆编号 |
| `verdict` | `string` | 是 | `outdated` 已过时，`correct` 仍然正确 |
| `note` | `string` | 标为过时时 | 现在有什么不同 |

### `organize_memory`

让 BCE 服务端配置的模型检查项目记忆，找出重复、矛盾和过时的内容。它只给建议：智能体把建议列给你看，只采用你选中的，采用后可以在控制台撤销。涉及团队记忆，或包含操作流程、命令、网址的建议，只能由你自己在控制台或用 `--organize-memory` 采用。服务端没有可用的整理模型时不显示。需要个人令牌（`bce_`）。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 项目根目录绝对路径 |
| `action` | `string` | 是 | `start` 开始整理，`list` 查看建议，`apply` 采用，`ignore` 忽略 |
| `team` | `boolean` | 否 | 整理或查看项目所属团队的记忆，默认是你自己的 |
| `ids` | `string[]` | 采用和忽略时 | 你选中的建议编号 |
| `keep` | `string` | 采用矛盾类建议时 | 以哪条记忆为准，其余归档 |

想在终端里处理，可以在项目目录运行 `bce-tool --base-url … --token … --organize-memory`，它会逐条显示整理前后的内容并询问怎么处理。

### `delete_branch_index`

删除一个已完成分支的 BCE 索引，释放存储空间。不影响本地文件、Git 分支和其他分支的索引。`main`、`dev`、`test`、`release` 等长期分支、默认分支、当前检出的分支、项目仅剩的一个分支和你在控制台设为受保护的项目会被拒绝，需要时请在控制台删除。需要个人令牌（`bce_`）和支持该接口的 BCE 服务端。

| 参数 | 类型 | 必需 | 说明 |
| :--- | :--- | :---: | :--- |
| `project_root_path` | `string` | 是 | 会保留下来的项目目录的绝对路径 |
| `name` | `string` | 是 | 控制台显示的项目名，一般是仓库文件夹名 |
| `branch` | `string` | 是 | 要删除索引的分支全名 |

<details>
<summary><b>提示词增强多后端与第三方模型配置示例</b></summary>

通过 `PROMPT_ENHANCER_ENDPOINT` 切换后端（同时兼容 `BCE_ENHANCER_ENDPOINT` 回退）：

| 端点 | 说明 | 默认模型 / 鉴权 |
| :--- | :--- | :--- |
| `new`（默认） | BCE / Augment `/prompt-enhancer` | 复用 `--base-url` 与 `--token` |
| `old` | 旧版 `/chat-stream` 流式端点 | 复用 `--base-url` 与 `--token` |
| `claude` | Anthropic `/v1/messages` | `claude-sonnet-5`（`PROMPT_ENHANCER_*`） |
| `openai` | OpenAI `/v1/chat/completions` | `gpt-5.6-luna`（`PROMPT_ENHANCER_*`） |
| `gemini` | Google `/v1beta/models/<model>:streamGenerateContent` | `gemini-3.7-flash`（`PROMPT_ENHANCER_*`） |
| `codex` | OpenAI Responses API `/v1/responses` | `gpt-5.6-luna`（`PROMPT_ENHANCER_*`） |

```bash
# 单次使用第三方端点（以 Claude 为例）
export PROMPT_ENHANCER_ENDPOINT=claude
export PROMPT_ENHANCER_BASE_URL=https://api.anthropic.com
export PROMPT_ENHANCER_TOKEN=your-anthropic-api-key
bce-tool --enhance-prompt "添加用户认证功能"

# 在第三方增强前注入 BCE search_context 检索上下文
export PROMPT_ENHANCER_INCLUDE_SEARCH_CONTEXT=1
bce-tool --base-url https://api.example.com --token your-bce-token \
  --enhance-prompt "添加用户认证功能"
```

</details>

## CLI 与配置

### 命令行参数

| 参数 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `--base-url` | — | 服务端 API 地址（显式 `http://` 原样保留，省略协议时自动补 `https://`）；第三方 `--enhance-prompt` 单次模式可选 |
| `--token` | — | 认证令牌（`bce_...`）；第三方 `--enhance-prompt` 单次模式可选 |
| `--transport` | `auto` | MCP 帧格式：`auto`、`lsp`、`line` |
| `--search <query>` | — | 一次性检索模式：索引当前目录（或指定 `--project-id` 查云端项目），输出结果到 stdout 后退出 |
| `--project-id <id>` | — | `--search` 模式指定云端托管项目 ID（跳过本地扫盘与 Git 检查，兼容 `bcek_` 受限令牌） |
| `--max-tokens <n>` | `0` | `--search` 模式可选输出 Token 预算（`0` 使用服务端默认，受账户上限约束） |
| `--path-prefix <dir>` | — | `--search` 模式将检索范围限定到指定相对目录或文件前缀（如 `internal/httpapi`） |
| `--exclude-path <path>` | — | `--search` 模式排除已读文件或目录（可重复传入，最多 100 条） |
| `--delete-branch <branch>` | — | 删除该分支的 BCE 索引后退出（须同时指定 `--project-name`） |
| `--project-name <name>` | — | `--delete-branch` 对应的项目名，与控制台显示的一致 |
| `--load-rules [task]` | — | 输出当前目录适用的开发规则后退出；不写任务时只给每次都带的规则（可配合 `--project-id`） |
| `--file <path>` | — | `--load-rules` 涉及的文件，相对项目根目录（可重复传入） |
| `--organize-memory` | `false` | 整理当前项目的记忆，在终端逐条确认后退出 |
| `--team` | `false` | `--organize-memory` 整理团队的记忆，默认是你自己的 |
| `--index-only` | `false` | 仅索引当前目录并退出（不启 MCP 服务） |
| `--enhance-prompt <text>` | — | 一次性增强提示词输出到 stdout 后退出 |
| `--allow-non-git` | `false` | 允许对非 Git 仓库目录执行索引/检索/增强 |
| `--max-lines-per-blob` | `800` | 单个 blob 分块最大行数 |
| `--retrieval-timeout` | `60` | 检索请求超时时间（秒） |
| `--upload-timeout` | 自适应 | 固定上传超时（秒），禁用自适应超时 |
| `--upload-concurrency` | 自适应 | 固定上传并发度，禁用自适应并发 |
| `--no-adaptive` | `false` | 关闭 AIMD 自适应策略，改用静态规模启发式参数 |
| `--no-webbrowser-enhance-prompt` | `false` | 关闭提示增强本地浏览器审阅界面，直接返回结果 |
| `--webui-addr` | `127.0.0.1:0` | 自定义提示增强 Web UI 监听地址（注意：绑定非回环地址会对外暴露无鉴权页面） |
| `--force-xdg-open` | `false` | WSL 环境下强制使用 `xdg-open` 打开浏览器 |

### 环境变量

| 变量 | 说明 |
| :--- | :--- |
| `RUST_LOG` | 输出到 stderr 的日志级别（如 `info`、`debug`、`warn`） |
| `BCE_HTTP_LOG` | 设为 `1` 或 `true` 时，将 HTTP 请求/响应日志写入 `.bce-tool/` |
| `PROMPT_ENHANCER` | 设为 `disabled`、`false`、`0` 或 `off` 时隐藏并禁用 `enhance_prompt` 工具 |
| `PROMPT_ENHANCER_ENDPOINT` | 增强端点：`new`（默认）、`old`、`claude`、`openai`、`gemini`、`codex`（兼容 `BCE_ENHANCER_ENDPOINT`） |
| `PROMPT_ENHANCER_BASE_URL` | 第三方提示增强 API 地址 |
| `PROMPT_ENHANCER_TOKEN` | 第三方提示增强 API 密钥 |
| `PROMPT_ENHANCER_MODEL` | 可选覆盖第三方增强模型名称 |
| `PROMPT_ENHANCER_INCLUDE_SEARCH_CONTEXT` | 设为 `1` / `true` / `yes` / `on` 时，在第三方增强前注入 `search_context` 结果 |

<details>
<summary><b>AIMD 自适应上传策略与规模参数</b></summary>

上传模块基于 EWMA 延迟（`α = 0.2`）与 20 次滑动成功率窗口，在并发 `1–8`、超时 `15s–180s` 范围内动态调参：

1. **预热**：从并发 `2` 起步，前两批成功后即跃升至规模目标并发；前几批多数失败时退回 `1`。
2. **加性增加**：成功率 `> 95%` 且延迟健康 → 并发 `+1`。
3. **乘性减少**：成功率 `< 70%`、触发 `429` 限流或延迟劣化 → 并发减半、超时增加 `50%`。

| 项目规模 | Blob 数 | 批大小 | 目标并发 | 目标超时 |
| :--- | :--- | :---: | :---: | :---: |
| 小型 | `< 100` | 10 | 2 | 30 s |
| 中型 | `100–499` | 30 | 2 | 45 s |
| 大型 | `500–1999` | 50 | 3 | 60 s |
| 超大型 | `2000+` | 70 | 4 | 90 s |

</details>

## 排除规则与限制

- **层级忽略文件**：支持项目根目录及任意子目录的 `.gitignore` 和 `.bceignore`（子目录规则优先于父目录，同目录内 `.bceignore` 覆盖 `.gitignore`；修改忽略文件自动触发全量重扫）。
- **整目录前置跳过**（无法被 `!` 规则反向包含）：嵌套 Git 仓库/worktree（含子 `.git`）、Python 虚拟环境（含 `pyvenv.cfg`）、IDE / AI 工具目录（`.claude`、`.cursor`、`.windsurf`、`.trae`、`.roo`、`.idea`、`.vscode`、`.vs`、`.fleet`、`.zed`）、VCS 目录（`.git`、`.svn`、`.hg`）、`node_modules`、`__pycache__`、`site-packages`、`.mypy_cache`、`.pytest_cache`、`.tox`。
- **默认排除模式**：构建产物（`target`、`dist`、`build`、`.next` 等）、锁文件、二进制/媒体/字体/数据库、`.bce-tool`，以及**私钥与证书文件**（`*.pem`、`*.key`、`*.pfx`、`*.p12`、`*.jks`、`*.keystore`、`*.pkcs12`、`*.crt`、`*.cer`、`id_rsa`、`id_ed25519`、`id_ecdsa`、`id_dsa`）。
- **额度与边界**：可索引总大小上限 250 MB · 单文件上限 128 KB · 单次上传批次上限 1 MB · `/blobs/missing` 单批 20,000 · 单个 MCP 进程最多保活 16 个监听项目（LRU 淘汰）。

## 架构

```text
bce-tool-rs/
├── src/
│   ├── main.rs                    # CLI 入口（MCP / --search / --enhance-prompt / --load-rules / --organize-memory / --delete-branch / --index-only）
│   ├── lib.rs                     # 库导出与 USER_AGENT
│   ├── config.rs                  # 配置、文本扩展名、默认排除规则与规模策略
│   ├── http_logger.rs             # 可选 HTTP 请求/响应日志（BCE_HTTP_LOG）
│   ├── index/
│   │   ├── mod.rs
│   │   ├── manager.rs             # 扫描、层级忽略、分块、增量 checkpoint 与自愈
│   │   └── watcher.rs             # 常驻 ProjectSessionManager 与 notify 后台实时同步
│   ├── mcp/
│   │   ├── mod.rs
│   │   ├── server.rs              # MCP stdio JSON-RPC 服务端与会话管理
│   │   └── types.rs               # 协议类型与握手版本协商
│   ├── enhancer/
│   │   ├── prompt_enhancer.rs     # 多后端提示词增强与上下文注入
│   │   ├── server.rs              # 本地双语 Web UI 服务器
│   │   └── templates.rs           # 增强提示词模板
│   ├── service/                   # Augment、Claude、OpenAI、Gemini、Codex 适配
│   ├── strategy/                  # AIMD 自适应并发与 EWMA 指标
│   ├── tools/                     # search_context、enhance_prompt、load_rules、save_rule、记忆与 delete_branch_index MCP 工具
│   └── utils/                     # Git 分支/worktree 识别与 WSL 路径规范化
└── tests/                         # 集成测试（460+ 单元测试与集成测试）
```

### 开发

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## 许可证与致谢

本项目是 [missdeer](https://github.com/missdeer) 的 [ace-tool-rs](https://github.com/missdeer/ace-tool-rs) 的衍生项目，适配为 [Better Context Engine](https://github.com/linqiu919/better-context-engine) 的 `bce-tool` 客户端，沿用上游的双许可条款：

- **非商业 / 个人用途** —— [GPL v3](LICENSE)
- **商业 / 工作场景用途** —— 需向上游作者获取商业授权，见 [LICENSE-COMMERCIAL](LICENSE-COMMERCIAL)（联系 missdeer@gmail.com）

本衍生项目的修改部分版权归 [linqiu919](https://github.com/linqiu919) 所有（2026），以相同条款发布。
