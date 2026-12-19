# RSCode AI Chat

RSCode ships a native AI Chat panel in VS Code's **Secondary Side Bar** on the right of the editor (open it with `Ctrl+Alt+I`, **Chat: Open Chat** in the Command Palette, or the Secondary Side Bar layout toggle; the `×` in its header hides it again). It follows VS Code 1.151's Chat layout: a centered welcome (`chat-sparkle`, the mode title, the disclaimer), right-aligned user message bubbles, responses with an avatar header and a copy/thumbs footer, a collapsible **Thinking** section, collapsible tool call rows with an expandable output box, confirmation-style edit cards with **Accept** / **Reject** / **View Diff**, and an input box with **Add Context** (`+`), the **Agent** / **Ask** mode picker, the model/agent picker and the circular send/stop button.

The integration layer follows [OpenIDEA](https://github.com/l0ng-ai/openidea) (`ide-agent` + `ide-ai`): RSCode drives coding agents over the Agent Client Protocol (ACP) from a built-in / user-defined agent catalogue, and a shared list of AI providers (model services) whose models can be bound to agents (or to the built-in chat) and injected into the agent process at launch.

## Agents workspace

The right-hand **Agents** panel follows OpenIDEA's agent workspace instead of a plain chat box:

- **New Agent Task** — when the active task is empty the panel shows OpenIDEA's home composer: the hint `What should the agent do?`, the prompt box with the **Add Context** button, the mode chip (built-in chat), the model/agent picker, the send/stop button and the **where it works** row under the box. For coding agents in a Git repository the row offers **Local checkout** and **New worktree** plus a **Base: <branch>** picker (current branch and local branches). **New worktree** creates a worktree in `<project>.worktrees/<slug>` on a new branch `agent/<slug>` from the base branch and runs the agent inside it; the conversation header and task rows show the branch.
- **Task list** — the history button in the panel title toggles OpenIDEA's grouped task list: **Needs Input**, **Failed**, **Running**, **Stopped** and **Ready to Review** in attention order, with status icons, the worktree branch, task age and a **New Task** action. **Needs Input** means the last event is an unanswered permission request, **Failed** means the last response errored, **Running** is the streaming task and **Stopped** is a task cancelled with Stop.
- **Task conversation** — a task header with its title and worktree branch, the message timeline (user bubbles, assistant responses with copy/thumbs, collapsible **Thinking**, tool rows, permission request buttons and native diff edit cards), and the composer. Each task runs its own ACP session in its own working directory, so switching tasks never reuses another task's agent session.
- **Task history** — tasks are saved to `~/.rscode/tasks.json` per workspace when a prompt is sent, a turn finishes, an error or permission request arrives, a task is stopped or cleared. On the next launch the saved tasks are restored into the task list (transcript, worktree branch, agent label and status); continuing a restored task starts a fresh agent session.

## Coding agents

The model menu lists the coding agents from the catalogue. Built-in entries mirror OpenIDEA's built-in agent table:

| Agent | Launch command |
| --- | --- |
| Claude Code | `npx -y @agentclientprotocol/claude-agent-acp@0.97.0` |
| Codex | `npx -y @agentclientprotocol/codex-acp@2.3.0` |
| DeepSeek Harness | `dsh --profile acp` |
| Gemini CLI | `gemini --experimental-acp` |
| GitHub Copilot | `copilot --acp` |
| Cursor | `cursor-agent acp` |
| OpenCode | `opencode acp` |
| Qwen Code | `qwen --experimental-acp` |
| Qoder / Qoder CN | `qodercli --acp` / `qoderclicn --acp` |
| CodeBuddy Code | `codebuddy --acp` |
| Kimi CLI | `kimi acp` |
| Goose | `goose acp` |
| Auggie | `auggie --acp` |
| Kiro | `kiro-cli acp` |
| Mistral Vibe | `vibe-acp` |
| OMP | `omp acp` |
| Hermes Agent | `hermes acp` |
| Google Antigravity | `agy acp` |
| Jcode | `jcode acp` |

The model picker marks agents that are not on `PATH`, shows the provider bound to each agent, and shows the command line and sign-in hint as detail text. Selecting an agent (or clicking **Use** on its card in **AI Settings**) stores its id in `acp.agent`; RSCode spawns it over stdio JSON-RPC, runs the ACP `initialize` / `session/new` / `session/prompt` sequence, passes the configured MCP servers in `session/new` as ACP `mcpServers`, streams message and thinking chunks, shows tool calls, turns `session/request_permission` requests into option buttons, turns `fs/write_text_file` into native diff proposals, and sends `session/cancel` when stopped.

Custom agents live in `~/.rscode/agents/<id>.toml`, the same shape as OpenIDEA's agent files:

```toml
name = "My Agent"
command = "my-agent"
args = ["acp"]
additional_args = []
[env]
MY_VAR = "value"
```

An instance copies a built-in agent by setting `base` (for example `base = "claude"` with `[env] CLAUDE_CONFIG_DIR = "C:/Users/me/.claude-work"`); without a `command` it launches as the base does. A custom file with a built-in id replaces that built-in. The earlier hand-written command path (`acp.command` / `acp.args` / `acp.env`, or `RSCODE_ACP_AGENT`) still works when no agent id is selected; **AI Settings** shows it under Coding Agents with a **Clear** button.

## AI Settings

Configuration lives in a dedicated **AI Settings** editor page (the gear button in the Agents title bar, **AI Settings…** in the model picker, or `workbench.action.chat.openSettings`) instead of QuickPick forms. Like OpenIDEA's Agents settings, the page has a left navigation rail and a master-detail layout per page:

- **Coding Agents** — a searchable agent list split into **Built-in** and **Custom** with the active agent badge, and a detail pane for the selected agent: header with source/install/active badges and **Use**, **Duplicate** and (for custom agents) **Remove** actions; **CLI Version** (whether the executable is on `PATH`, the agent file path); **Sign In** hint; **Model** with the bound provider model and **Unbind**, plus chips for every compatible enabled provider model (clicking a chip binds or unbinds it); and **Launch** with the resolved command line, **Executable** override, **Additional arguments**, **Environment variables** (`NAME=value; OTHER=value`) and **Save Launch**. The left list footer has **Add Custom Agent…** which opens an inline form (Name, Agent ID, Executable, Arguments, Environment variables) and writes `~/.rscode/agents/<id>.toml`. Duplicating a built-in agent pre-fills a copy based on it; duplicating a custom file copies its command, arguments and environment. Launch overrides are stored per agent in `agents` in `~/.rscode/ai.json` and apply to new sessions.
- **Providers** (OpenIDEA's Model Services) — a searchable provider list with **Add Provider** and a detail editor for the selected provider: **Name**, **Base URL**, **API key** (a saved key is kept unless replaced; **Clear saved key** removes it), **Protocol** selector (OpenAI Responses, Chat Completions, Anthropic Messages, Anthropic bearer, Google Gemini), collapsible **Advanced** paths (OpenAI / Anthropic / Gemini path and test timeout), **Save Changes**, **Test Connection**, **Duplicate without API key**, **Remove Provider** (with inline confirmation; removing also drops bindings to that provider) and a **Models** section. Models can be added by ID, tested one by one (**Test model**), enabled or disabled, have their protocol cycled, and removed; a model in use by a binding cannot be changed or removed. The model ID field offers discovered IDs, and **Test Connection** lists models without sending a prompt. A footer note reminds: `Choose a provider and model in Coding Agents > Launch. Changes apply to new sessions.`
- **Built-in Chat** — base URL, API key and model of the built-in OpenAI-compatible endpoint, with **Save**. When a provider model is bound to Chat, the page shows the binding and an **Unbind** button.

**Add Provider** uses OpenIDEA's presets: New API, OpenAI, Anthropic, Google Gemini, DeepSeek, OpenRouter, Ollama, LM Studio, vLLM and Custom. For the New API preset it also accepts an optional **New API connection JSON** (`_type = "newapi_channel_conn"` with `url` and `key`, matching OpenIDEA's `parseNewApi`). Adding validates the endpoint (HTTPS, or local HTTP without credentials/query/fragment). **Test Connection** lists the provider's models (`GET /models`, Anthropic's `/v1/models`, or Gemini's `/v1beta/models`). Every model has a protocol: OpenAI Responses, OpenAI Chat Completions, Anthropic Messages (API key), Anthropic Messages (bearer token) or Google Gemini.

In the chat model picker, selecting a Chat Completions provider model binds it to Built-in Chat; selecting a model bound to an agent activates that agent, and selecting another protocol model binds it to the active agent when compatible (otherwise the model picker opens AI Settings). Bindings are:

| Consumer | Accepted protocols | What RSCode injects at launch |
| --- | --- | --- |
| Built-in Chat | OpenAI Chat Completions | the provider endpoint, key and model become the built-in chat's Chat Completions settings |
| Claude Code | Anthropic Messages / bearer | `ANTHROPIC_BASE_URL`, `ANTHROPIC_MODEL`, `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, optional `ANTHROPIC_DEFAULT_OPUS_MODEL` / `SONNET` / `HAIKU` overrides, and an empty `CLAUDE_CODE_OAUTH_TOKEN` |
| Codex | OpenAI Responses | `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `RSCODE_CODEX_MODEL` and a `-c model=…` argument |
| Gemini CLI | Google Gemini | `GOOGLE_GEMINI_BASE_URL`, `GEMINI_MODEL`, `GEMINI_API_KEY` |
| Qwen Code | OpenAI Chat Completions | `OPENAI_BASE_URL`, `OPENAI_MODEL`, `OPENAI_API_KEY` |
| OpenCode | Chat Completions / Responses / Anthropic | `OPENCODE_CONFIG_CONTENT` with a `rscode` provider (`@ai-sdk/openai-compatible`, `@ai-sdk/openai` or `@ai-sdk/anthropic`) and the key by env reference |

Bindings are stored as `chat` or `agent/<agent id>`. Only agents whose base id accepts the model's protocol can be bound; a compatible agent's bound provider overrides matching launch environment variables. Providers and bindings live in `~/.rscode/ai.json` alongside the built-in provider settings.

## Built-in OpenAI-compatible provider

Without any shared provider, the built-in chat streams Chat Completions over `curl` (SSE) and runs a tool loop with `read_file`, `list_files`, `search_files` and `propose_file_edit`, plus every tool exposed by configured MCP servers. **Agent** mode enables the tool loop; **Ask** mode answers without tools or edits.

Configure it in **AI Settings → Built-in Chat**, or with environment variables (which override the file):

| Variable | Purpose |
| --- | --- |
| `RSCODE_AI_BASE_URL` / `OPENAI_BASE_URL` | Base URL, e.g. `https://api.openai.com/v1` or a local endpoint |
| `RSCODE_AI_API_KEY` / `OPENAI_API_KEY` | Bearer token (may be empty for local endpoints) |
| `RSCODE_AI_MODEL` | Model name |
| `RSCODE_ACP_AGENT` | Hand-written ACP agent command line (clears any selected agent id) |

Settings are stored in `~/.rscode/ai.json`:

```json
{
  "provider": "openai",
  "openai": { "base_url": "https://api.openai.com/v1", "api_key": "", "model": "gpt-4o-mini", "models": ["gpt-4o-mini"] },
  "acp": { "agent": "", "command": "", "args": [], "env": {} },
  "services": [],
  "bindings": {},
  "mcp_servers": {},
  "agents": {}
}
```

## Native diffs

`propose_file_edit` (and ACP `fs/write_text_file`) never writes the file directly. The proposal appears in the chat as an edit card modeled on VS Code's confirmation widget, with the file, its relative path and `+added` / `-removed` line counts:

- Clicking the card or **View Diff** opens RSCode's native diff editor (`file` original against the `rscode-chat-edit` preview scheme).
- **Accept** applies the change through the workbench's workspace-edit pipeline, so it joins undo/redo and updates the open editor (marked dirty; save or auto-save writes it to disk) like any other edit. If the file changed on disk after the proposal, Accept refuses and asks you to re-ask or inspect the diff.
- **Reject** leaves the file untouched.

## MCP servers

Model Context Protocol servers (stdio and Streamable HTTP) are loaded from:

- `~/.rscode/mcp.json` (`servers` or `mcpServers`),
- `<workspace>/.mcp.json` (`mcpServers`),
- `<workspace>/.vscode/mcp.json` (`servers`),
- `mcp_servers` in `~/.rscode/ai.json`.

For the built-in chat their tools are listed automatically for the next turn with names like `mcp__<server>__<tool>`. For ACP agents the same servers are passed in `session/new` as ACP `mcpServers` (stdio: `name` / `command` / `args` / `env`; HTTP: `type` / `name` / `url` / `headers`). `${workspaceFolder}` and `${env:NAME}` expand in commands, arguments, env values and URLs.

## VS Code `lm` / chat / tools APIs

The workbench answers `MainThreadLanguageModels`, `MainThreadChatAgents2` and `MainThreadLanguageModelTools`:

- Language model providers registered by extensions through `vscode.lm.registerLanguageModelChatProvider` are listed through `$selectChatModels`, and `vscode.lm` chat requests are forwarded to the provider with the response streamed back to the caller.
- Chat participants registered through `vscode.chat.createChatParticipant` appear in the chat model menu as **Chat participants** and run from the native chat; their markdown, progress and tool-call progress render in the same message list.
- `vscode.lm.registerTool` / `invokeTool` calls are forwarded to the extension host.