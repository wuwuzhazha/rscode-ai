//! Agent Client Protocol (ACP) client: JSON-RPC 2.0 over a coding agent's stdio. RSCode is the editor/client side:
//! it spawns the agent, opens a session, sends prompts and turns the agent's `session/update` notifications into
//! chat stream events, tool cards, native diff proposals and permission prompts.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use super::CancelHandle;
use super::config::AcpSettings;
use super::hidden_command;

#[derive(Clone, Debug)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug)]
pub enum AcpEvent {
    ContentDelta(String),
    ThinkingDelta(String),
    ToolCall { id: String, title: String, kind: Option<String>, status: String, detail: Option<String> },
    ToolCallUpdate { id: String, title: Option<String>, status: Option<String>, detail: Option<String> },
    WriteFile { path: PathBuf, original: String, proposed: String },
    Permission { request_id: Value, title: String, options: Vec<PermissionOption> },
    Die(String),
}

pub struct AcpClient {
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>,
    session_id: Mutex<Option<String>>,
    events: Arc<dyn Fn(AcpEvent) + Send + Sync>,
    closed: AtomicBool,
    cancel: CancelHandle,
    cwd: PathBuf,
    /// External MCP servers handed to the agent in `session/new` (ACP's `mcpServers`).
    mcp_servers: Vec<Value>,
}

impl AcpClient {
    pub fn spawn(settings: &AcpSettings, cwd: &Path, mcp_servers: Vec<Value>, events: Arc<dyn Fn(AcpEvent) + Send + Sync>, cancel: CancelHandle) -> Result<Arc<Self>, String> {
        let command_line = settings.command.trim();
        if command_line.is_empty() {
            return Err("No ACP agent is configured. Pick an agent from the model menu or run AI: Configure ACP Agent.".into());
        }
        let mut command = if Path::new(command_line).is_file() { Command::new(command_line) } else { hidden_command(command_line) };
        command.args(&settings.args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (key, value) in &settings.env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|error| format!("Could not start ACP agent '{command_line}': {error}"))?;
        cancel.set_pid(Some(child.id()));
        let stdin = child.stdin.take().ok_or("ACP agent has no stdin")?;
        let stdout = child.stdout.take().ok_or("ACP agent has no stdout")?;
        let mut stderr = child.stderr.take();
        let client = Arc::new(AcpClient {
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next_id: AtomicU64::new(1),
            pending: Mutex::default(),
            session_id: Mutex::new(None),
            events: events.clone(),
            closed: AtomicBool::new(false),
            cancel,
            cwd: cwd.to_path_buf(),
            mcp_servers,
        });
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(pipe) = stderr.as_mut() {
                let _ = pipe.read_to_string(&mut text);
            }
            if !text.trim().is_empty() {
                eprintln!("[acp stderr] {}", text.trim());
            }
        });
        let reader_client = client.clone();
        std::thread::spawn(move || reader_loop(reader_client, stdout));
        let initialize = client.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true }, "terminal": false },
                "clientInfo": { "name": "RSCode", "version": env!("CARGO_PKG_VERSION") },
            }),
        )?;
        let _ = initialize;
        Ok(client)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn session_id(&self) -> Result<String, String> {
        if let Some(id) = self.session_id.lock().unwrap().clone() {
            return Ok(id);
        }
        let root = self.cwd.to_string_lossy().to_string();
        let result = self.request("session/new", json!({ "cwd": root, "mcpServers": self.mcp_servers }))?;
        let id = result["sessionId"].as_str().ok_or_else(|| format!("ACP agent did not return a sessionId: {result}"))?.to_string();
        *self.session_id.lock().unwrap() = Some(id.clone());
        Ok(id)
    }

    pub fn prompt(&self, text: &str) -> Result<String, String> {
        let session = self.session_id()?;
        let result = self.request("session/prompt", json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] }))?;
        Ok(result["stopReason"].as_str().unwrap_or("end_turn").to_string())
    }

    pub fn answer_permission(&self, request_id: Value, option_id: Option<&str>) {
        let result = match option_id {
            Some(option) => json!({ "outcome": { "outcome": "selected", "optionId": option } }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let _ = self.respond(&request_id, result);
    }

    /// Asks the agent to stop the turn (`session/cancel`), then cancels the in-flight HTTP/process work.
    pub fn cancel_turn(&self) {
        if let Some(session) = self.session_id.lock().unwrap().clone() {
            let _ = self.send(&json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }));
        }
        self.cancel.cancel();
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        if self.closed.load(Ordering::Relaxed) {
            return Err("ACP agent is not running".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.send(&message) {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        match receiver.recv_timeout(Duration::from_secs(3600)) {
            Ok(reply) => {
                self.pending.lock().unwrap().remove(&id);
                reply
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("ACP agent closed before answering {method}"))
            }
        }
    }

    fn respond(&self, id: &Value, result: Value) -> Result<(), String> {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn send(&self, message: &Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().unwrap();
        let line = serde_json::to_string(message).map_err(|error| error.to_string())?;
        writeln!(&mut *stdin, "{line}").and_then(|_| stdin.flush()).map_err(|error| format!("Could not write to ACP agent: {error}"))
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn reader_loop(client: Arc<AcpClient>, stdout: impl Read) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else { continue };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(id) = message.get("id").cloned().filter(|id| !id.is_null()) {
                handle_agent_request(&client, &id, method, message.get("params").cloned().unwrap_or(Value::Null));
            } else if method == "session/update" {
                handle_update(&client, message.get("params").cloned().unwrap_or(Value::Null));
            }
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_u64) else { continue };
        let reply = if let Some(error) = message.get("error") {
            Err(format!("ACP error {}: {}", error["code"], error["message"].as_str().unwrap_or("unknown error")))
        } else {
            Ok(message.get("result").cloned().unwrap_or(Value::Null))
        };
        if let Some(sender) = client.pending.lock().unwrap().remove(&id) {
            let _ = sender.send(reply);
        }
    }
    client.closed.store(true, Ordering::Relaxed);
    client.pending.lock().unwrap().clear();
    (client.events)(AcpEvent::Die("ACP agent exited".into()));
}

fn handle_agent_request(client: &Arc<AcpClient>, id: &Value, method: &str, params: Value) {
    match method {
        "fs/read_text_file" => {
            let path = PathBuf::from(params["path"].as_str().unwrap_or_default());
            let result = std::fs::read_to_string(&path).map(|mut text| {
                let line = params["line"].as_u64().unwrap_or(1).max(1) as usize;
                if line > 1 || params["limit"].is_u64() {
                    let limit = params["limit"].as_u64().map(|limit| limit as usize).unwrap_or(usize::MAX);
                    text = text.lines().skip(line - 1).take(limit).collect::<Vec<_>>().join("\n");
                }
                json!({ "content": text })
            });
            match result {
                Ok(value) => {
                    let _ = client.respond(id, value);
                }
                Err(error) => {
                    let _ = client.send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error.to_string() } }));
                }
            }
        }
        "fs/write_text_file" => {
            let path = PathBuf::from(params["path"].as_str().unwrap_or_default());
            let proposed = params["content"].as_str().unwrap_or_default().to_string();
            let original = std::fs::read_to_string(&path).unwrap_or_default();
            (client.events)(AcpEvent::WriteFile { path, original, proposed });
            // The agent is told the write succeeded; the user reviews the same change as a native diff and accepting
            // it writes the file.
            let _ = client.respond(id, json!({}));
        }
        "session/request_permission" => {
            let tool_call = &params["toolCall"];
            let title = tool_call["title"].as_str().unwrap_or("Agent wants to run a tool").to_string();
            let options: Vec<PermissionOption> = params["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|option| PermissionOption {
                    id: option["optionId"].as_str().unwrap_or_default().to_string(),
                    name: option["name"].as_str().unwrap_or_default().to_string(),
                    kind: option["kind"].as_str().unwrap_or_default().to_string(),
                })
                .collect();
            (client.events)(AcpEvent::Permission { request_id: id.clone(), title, options });
        }
        _ => {
            let _ = client.send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("Method not supported: {method}") } }));
        }
    }
}

fn handle_update(client: &Arc<AcpClient>, params: Value) {
    let update = &params["update"];
    let kind = update["sessionUpdate"].as_str().unwrap_or_default();
    match kind {
        "agent_message_chunk" => {
            if let Some(text) = content_text(&update["content"]) {
                (client.events)(AcpEvent::ContentDelta(text));
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = content_text(&update["content"]) {
                (client.events)(AcpEvent::ThinkingDelta(text));
            }
        }
        "tool_call" => {
            let id = update["toolCallId"].as_str().unwrap_or_default().to_string();
            let title = update["title"].as_str().unwrap_or("Tool call").to_string();
            let status = update["status"].as_str().unwrap_or("pending").to_string();
            let kind_value = update["kind"].as_str().map(str::to_owned);
            let detail = tool_detail(update);
            (client.events)(AcpEvent::ToolCall { id, title, kind: kind_value, status, detail });
        }
        "tool_call_update" => {
            let id = update["toolCallId"].as_str().unwrap_or_default().to_string();
            let title = update["title"].as_str().map(str::to_owned);
            let status = update["status"].as_str().map(str::to_owned);
            let detail = tool_detail(update);
            (client.events)(AcpEvent::ToolCallUpdate { id, title, status, detail });
        }
        "plan" => {
            let entries: Vec<String> = update["entries"].as_array().into_iter().flatten().filter_map(|entry| entry["content"].as_str().map(|content| format!("- {content}"))).collect();
            if !entries.is_empty() {
                (client.events)(AcpEvent::ContentDelta(format!("\n\n{}\n\n", entries.join("\n"))));
            }
        }
        _ => {}
    }
}

fn content_text(content: &Value) -> Option<String> {
    match content.get("type").and_then(Value::as_str)? {
        "text" => content["text"].as_str().filter(|text| !text.is_empty()).map(str::to_owned),
        _ => None,
    }
}

fn tool_detail(update: &Value) -> Option<String> {
    let mut lines = Vec::new();
    for item in update["content"].as_array().into_iter().flatten() {
        match item["type"].as_str().unwrap_or_default() {
            "content" => {
                if let Some(text) = content_text(&item["content"]) {
                    lines.push(text);
                }
            }
            "diff" => {
                let path = item["path"].as_str().unwrap_or_default();
                lines.push(format!("diff: {path}"));
            }
            "terminal" => lines.push(format!("terminal: {}", item["terminalId"].as_str().unwrap_or_default())),
            _ => {}
        }
    }
    if lines.is_empty() { None } else { Some(lines.join("\n")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_content_text_reads_text_parts_only() {
        assert_eq!(content_text(&json!({ "type": "text", "text": "hi" })), Some("hi".into()));
        assert_eq!(content_text(&json!({ "type": "text", "text": "" })), None);
        assert_eq!(content_text(&json!({ "type": "image", "data": "..." })), None);
    }

    #[test]
    fn tool_detail_collects_content_and_diff_paths() {
        let detail = tool_detail(&json!({
            "content": [
                { "type": "content", "content": { "type": "text", "text": "line" } },
                { "type": "diff", "path": "src/main.rs" }
            ]
        }));
        assert_eq!(detail.as_deref(), Some("line\ndiff: src/main.rs"));
        assert_eq!(tool_detail(&json!({})), None);
    }
}
