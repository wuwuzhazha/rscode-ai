# RSCode AI Chat

RSCode ships a native AI chat side bar view (the `comment-discussion` icon in the activity bar, or **Chat: Open Chat** in the Command Palette / `Ctrl+Alt+I`). It supports three provider paths behind one UI:

## OpenAI-compatible provider (default)

Streams Chat Completions over `curl` (SSE) and runs a built-in tool loop with `read_file`, `list_files`, `search_files` and `propose_file_edit`, plus every tool exposed by configured MCP servers.

Configure it with **Chat: Configure OpenAI-compatible Provider…** in the chat model menu, or with environment variables (which override the file):

| Variable | Purpose |
| --- | --- |
| `RSCODE_AI_BASE_URL` / `OPENAI_BASE_URL` | Base URL, e.g. `https://api.openai.com/v1` or a local endpoint |
| `RSCODE_AI_API_KEY` / `OPENAI_API_KEY` | Bearer token (may be empty for local endpoints) |
| `RSCODE_AI_MODEL` | Model name |

Settings are stored in `~/.rscode/ai.json`:

```json
{
  "provider": "openai",
  "openai": { "base_url": "https://api.openai.com/v1", "api_key": "", "model": "gpt-4o-mini", "models": ["gpt-4o-mini"] },
  "acp": { "command": "", "args": [], "env": {} },
  "mcp_servers": {}
}
```

## Native diffs

`propose_file_edit` (and ACP `fs/write_text_file`) never writes the file directly. The proposal appears as an edit card in the chat with **View Diff**, **Accept** and **Reject**:

- **View Diff** opens RSCode's native diff editor (`file` original against the `rscode-chat-edit` preview scheme).
- **Accept** applies the change through the workbench's workspace-edit pipeline, so it joins undo/redo and updates the open editor (marked dirty; save or auto-save writes it to disk) like any other edit. If the file changed on disk after the proposal, Accept refuses and asks you to re-ask or inspect the diff.
- **Reject** leaves the file untouched.

## MCP servers

Model Context Protocol servers (stdio and Streamable HTTP) are loaded from:

- `~/.rscode/mcp.json` (`servers` or `mcpServers`),
- `<workspace>/.mcp.json` (`mcpServers`),
- `<workspace>/.vscode/mcp.json` (`servers`),
- `mcp_servers` in `~/.rscode/ai.json`.

Their tools are listed automatically for the next chat turn with names like `mcp__<server>__<tool>`. `${workspaceFolder}` and `${env:NAME}` expand in commands, arguments, env values and URLs.

## ACP coding agents

Pick **Configure ACP agent…** in the model menu and enter the agent command line (for example `npx @zed-industries/claude-code-acp`), or set `RSCODE_ACP_AGENT`. RSCode spawns the agent over stdio JSON-RPC, initializes the Agent Client Protocol session, streams agent message/thinking chunks, shows tool call cards, turns `session/request_permission` requests into option buttons, and converts `fs/write_text_file` into native diff proposals.

## VS Code `lm` / chat / tools APIs

The workbench answers `MainThreadLanguageModels`, `MainThreadChatAgents2` and `MainThreadLanguageModelTools`:

- Language model providers registered by extensions through `vscode.lm.registerLanguageModelChatProvider` are listed through `$selectChatModels`, and `vscode.lm` chat requests are forwarded to the provider with the response streamed back to the caller.
- Chat participants registered through `vscode.chat.createChatParticipant` appear in the chat model menu as **Chat participants** and run from the native chat; their markdown, progress and tool-call progress render in the same message list.
- `vscode.lm.registerTool` / `invokeTool` calls are forwarded to the extension host.