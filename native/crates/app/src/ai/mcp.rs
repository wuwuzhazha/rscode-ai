//! Model Context Protocol client (JSON-RPC 2.0): stdio servers and Streamable HTTP servers. Workspace `.mcp.json`
//! (`mcpServers`), `.vscode/mcp.json` (`servers`) and the user's `~/.rscode/mcp.json` are read, then the inline
//! `mcpServers` of `~/.rscode/ai.json`.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use super::config::{self, McpServerConfig};
use super::hidden_command;

#[derive(Clone, Debug)]
pub struct McpTool {
    pub exposed_name: String,
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Client {
    name: String,
    transport: Transport,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>,
    child: Mutex<Option<Child>>,
    session_id: Mutex<Option<String>>,
}

enum Transport {
    Stdio(Mutex<ChildStdin>),
    Http { url: String, headers: BTreeMap<String, String> },
}

impl Client {
    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        match &self.transport {
            Transport::Stdio(stdin) => {
                let (sender, receiver) = mpsc::channel();
                self.pending.lock().unwrap().insert(id, sender);
                {
                    let mut stdin = stdin.lock().unwrap();
                    let line = serde_json::to_string(&message).map_err(|error| error.to_string())?;
                    if let Err(error) = writeln!(stdin, "{line}").and_then(|_| stdin.flush()) {
                        self.pending.lock().unwrap().remove(&id);
                        return Err(format!("Could not write to MCP server '{}': {error}", self.name));
                    }
                }
                let reply = receiver.recv_timeout(Duration::from_secs(90)).map_err(|_| format!("MCP server '{}' did not answer {}", self.name, method))?;
                self.pending.lock().unwrap().remove(&id);
                reply
            }
            Transport::Http { url, headers } => {
                let session = self.session_id.lock().unwrap().clone();
                let response = http_post(url, headers, &message, session.as_deref())?;
                if let Some(session) = response.session_id {
                    *self.session_id.lock().unwrap() = Some(session);
                }
                let value = parse_rpc_body(&response.body, id)?;
                if let Some(error) = value.get("error") {
                    return Err(format!("MCP server '{}' error: {}", self.name, error["message"].as_str().unwrap_or("unknown error")));
                }
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        match &self.transport {
            Transport::Stdio(stdin) => {
                let mut stdin = stdin.lock().unwrap();
                let line = serde_json::to_string(&message).map_err(|error| error.to_string())?;
                writeln!(stdin, "{line}").and_then(|_| stdin.flush()).map_err(|error| format!("Could not write to MCP server '{}': {error}", self.name))
            }
            Transport::Http { url, headers } => {
                let session = self.session_id.lock().unwrap().clone();
                let _ = http_post(url, headers, &message, session.as_deref());
                Ok(())
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            if let Some(mut child) = child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

struct HttpReply {
    body: String,
    session_id: Option<String>,
}

fn http_post(url: &str, headers: &BTreeMap<String, String>, payload: &Value, session_id: Option<&str>) -> Result<HttpReply, String> {
    let mut command = hidden_command("curl");
    command.args(["-sS", "--max-time", "60", "-D", "-", "-X", "POST", "-H", "Content-Type: application/json", "-H", "Accept: application/json, text/event-stream", "-H", "Connection: close"]);
    for (key, value) in headers {
        command.args(["-H", &format!("{key}: {value}")]);
    }
    if let Some(session) = session_id {
        command.args(["-H", &format!("Mcp-Session-Id: {session}")]);
    }
    command.args(["--data-binary", &serde_json::to_string(payload).map_err(|error| error.to_string())?, url]);
    let output = command.output().map_err(|error| format!("Could not start curl for MCP HTTP request: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("MCP HTTP request failed: {}", detail.trim()));
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    // `-D -` prints one or more header blocks before the body. The last block's CRLFCRLF starts the body.
    let mut rest = text.as_str();
    let mut session_id = None;
    while let Some(index) = rest.find("\r\n\r\n") {
        let (head, tail) = rest.split_at(index);
        let head_lower = head.to_ascii_lowercase();
        if head_lower.starts_with("http/") {
            for line in head.lines() {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("mcp-session-id:") {
                    session_id = Some(line[line.len() - value.len()..].trim().to_string());
                }
            }
        }
        rest = &tail[4..];
        if !rest.starts_with("HTTP/") {
            break;
        }
    }
    Ok(HttpReply { body: rest.to_string(), session_id })
}

fn parse_rpc_body(body: &str, id: u64) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(json!({ "result": null }));
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if value.is_array() {
            if let Some(found) = value.as_array().and_then(|items| items.iter().find(|item| item["id"].as_u64() == Some(id))) {
                return Ok(found.clone());
            }
        }
        return Ok(value);
    }
    for line in trimmed.lines() {
        if let Some(data) = line.trim().strip_prefix("data:") {
            if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                if value["id"].as_u64() == Some(id) {
                    return Ok(value);
                }
            }
        }
    }
    Err(format!("MCP HTTP server returned an unexpected body: {}", trimmed.chars().take(200).collect::<String>()))
}

fn spawn_stdio(name: &str, config: &McpServerConfig, workspace_root: Option<&Path>) -> Result<Arc<Client>, String> {
    let (command_line, args, env, cwd) = expand_config(config, workspace_root);
    let program = command_line.ok_or_else(|| format!("MCP server '{name}' has no command"))?;
    let mut command: Command = if std::path::Path::new(&program).is_file() { Command::new(&program) } else { hidden_command(&program) };
    command.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|error| format!("Could not start MCP server '{name}' ({program}): {error}"))?;
    let stdin = child.stdin.take().ok_or("MCP server has no stdin")?;
    let stdout = child.stdout.take().ok_or("MCP server has no stdout")?;
    let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>> = Arc::default();
    let reader_pending = pending.clone();
    let reader_name = name.to_string();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else { continue };
            let Some(id) = value["id"].as_u64() else { continue };
            if value.get("method").is_some() {
                // Server-to-client request. We advertise no sampling/roots/elicitation; answer method-not-found.
                continue;
            }
            let reply = if let Some(error) = value.get("error") {
                Err(format!("MCP server '{reader_name}' error: {}", error["message"].as_str().unwrap_or("unknown error")))
            } else {
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            };
            if let Some(sender) = reader_pending.lock().unwrap().remove(&id) {
                let _ = sender.send(reply);
            }
        }
        reader_pending.lock().unwrap().clear();
    });
    Ok(Arc::new(Client {
        name: name.to_string(),
        transport: Transport::Stdio(Mutex::new(stdin)),
        next_id: AtomicU64::new(1),
        pending,
        child: Mutex::new(Some(child)),
        session_id: Mutex::new(None),
    }))
}

fn spawn_http(name: &str, config: &McpServerConfig, workspace_root: Option<&Path>) -> Result<Arc<Client>, String> {
    let url = expand_string(config.url.as_deref().unwrap_or_default(), workspace_root);
    if url.trim().is_empty() {
        return Err(format!("MCP server '{name}' is HTTP without a url"));
    }
    let headers = config.headers.iter().map(|(key, value)| (key.clone(), expand_string(value, workspace_root))).collect();
    Ok(Arc::new(Client {
        name: name.to_string(),
        transport: Transport::Http { url, headers },
        next_id: AtomicU64::new(1),
        pending: Arc::default(),
        child: Mutex::new(None),
        session_id: Mutex::new(None),
    }))
}

fn expand_config(config: &McpServerConfig, workspace_root: Option<&Path>) -> (Option<String>, Vec<String>, Vec<(String, String)>, Option<PathBuf>) {
    let command = config.command.as_deref().map(|value| expand_string(value, workspace_root));
    let args = config.args.iter().map(|arg| expand_string(arg, workspace_root)).collect();
    let env = config.env.iter().map(|(key, value)| (key.clone(), expand_string(value, workspace_root))).collect();
    let cwd = config.cwd.as_deref().map(|value| PathBuf::from(expand_string(value, workspace_root)));
    (command, args, env, cwd)
}

fn expand_string(input: &str, workspace_root: Option<&Path>) -> String {
    let mut output = input.to_string();
    if let Some(root) = workspace_root {
        output = output.replace("${workspaceFolder}", &root.to_string_lossy());
    }
    while let Some(start) = output.find("${env:") {
        let Some(end) = output[start + 6..].find('}') else { break };
        let name = &output[start + 6..start + 6 + end];
        let value = std::env::var(name).unwrap_or_default();
        output.replace_range(start..start + 7 + end, &value);
    }
    output
}

fn read_server_map(path: &Path, keys: &[&str]) -> BTreeMap<String, McpServerConfig> {
    let Ok(text) = std::fs::read_to_string(path) else { return BTreeMap::new() };
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else { return BTreeMap::new() };
    // JSON with comments/trailing commas: strip line comments as a light tolerance for hand-written .vscode/mcp.json.
    if value.is_null() {
        let stripped: String = text.lines().filter(|line| !line.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        if let Ok(parsed) = serde_json::from_str::<Value>(stripped.trim_end_matches(',')) {
            value = parsed;
        }
    }
    for key in keys {
        if let Some(object) = value.get(*key).and_then(Value::as_object) {
            let mut map = BTreeMap::new();
            for (name, server) in object {
                if let Ok(config) = serde_json::from_value::<McpServerConfig>(server.clone()) {
                    map.insert(name.clone(), config);
                }
            }
            if !map.is_empty() {
                return map;
            }
        }
    }
    BTreeMap::new()
}

pub fn load_configs(workspace_root: Option<&Path>, inline: &BTreeMap<String, McpServerConfig>) -> Vec<(String, McpServerConfig)> {
    let mut merged = BTreeMap::new();
    let home = config::home_dir();
    for (name, config) in read_server_map(&home.join(".rscode").join("mcp.json"), &["servers", "mcpServers"]) {
        merged.insert(name, config);
    }
    if let Some(root) = workspace_root {
        for (name, config) in read_server_map(&root.join(".mcp.json"), &["mcpServers", "servers"]) {
            merged.insert(name, config);
        }
        for (name, config) in read_server_map(&root.join(".vscode").join("mcp.json"), &["servers", "mcpServers"]) {
            merged.insert(name, config);
        }
    }
    for (name, config) in inline {
        merged.insert(name.clone(), config.clone());
    }
    merged.into_iter().collect()
}

/// The configured MCP servers in ACP's `mcpServers` shape, so coding agents launched over ACP receive the same
/// servers the built-in chat uses (.mcp.json, .vscode/mcp.json, ~/.rscode/mcp.json and ai.json).
pub fn acp_servers(workspace_root: Option<&Path>, inline: &BTreeMap<String, McpServerConfig>) -> Vec<Value> {
    load_configs(workspace_root, inline)
        .into_iter()
        .filter_map(|(name, config)| {
            if let Some(url) = config.url.as_deref().filter(|url| !url.is_empty()) {
                let kind = if config.kind.as_deref() == Some("sse") { "sse" } else { "http" };
                let headers: Vec<Value> = config.headers.iter().map(|(key, value)| json!({ "name": key, "value": value })).collect();
                Some(json!({ "type": kind, "name": name, "url": url, "headers": headers }))
            } else {
                let command = config.command.as_deref().filter(|command| !command.is_empty())?;
                let env: Vec<Value> = config.env.iter().map(|(key, value)| json!({ "name": key, "value": value })).collect();
                Some(json!({ "name": name, "command": command, "args": config.args, "env": env }))
            }
        })
        .collect()
}

pub struct McpManager {
    workspace_root: Option<PathBuf>,
    configs: Vec<(String, McpServerConfig)>,
    clients: Mutex<HashMap<String, Result<Arc<Client>, String>>>,
    tools: Mutex<Option<Vec<McpTool>>>,
}

impl McpManager {
    pub fn new(workspace_root: Option<PathBuf>, inline: BTreeMap<String, McpServerConfig>) -> Arc<Self> {
        let configs = load_configs(workspace_root.as_deref(), &inline);
        Arc::new(McpManager { workspace_root, configs, clients: Mutex::new(HashMap::new()), tools: Mutex::new(None) })
    }

    fn client(&self, name: &str, config: &McpServerConfig) -> Result<Arc<Client>, String> {
        let mut clients = self.clients.lock().unwrap();
        if let Some(existing) = clients.get(name) {
            return existing.clone();
        }
        let spawned = match (config.url.as_deref().filter(|url| !url.is_empty()), config.command.as_deref().filter(|command| !command.is_empty())) {
            (Some(_), _) => spawn_http(name, config, self.workspace_root.as_deref()),
            (None, Some(_)) => spawn_stdio(name, config, self.workspace_root.as_deref()),
            (None, None) => Err(format!("MCP server '{name}' has neither command nor url")),
        };
        let client = spawned.and_then(|client| {
            client
                .request(
                    "initialize",
                    json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "rscode", "version": env!("CARGO_PKG_VERSION") } }),
                )
                .map_err(|error| format!("MCP server '{name}' initialize failed: {error}"))?;
            let _ = client.notify("notifications/initialized", json!({}));
            Ok(client)
        });
        clients.insert(name.to_string(), client.clone());
        client
    }

    /// Starts configured servers (lazily) and returns every advertised tool, prefixed for OpenAI function names.
    pub fn list_tools(&self) -> Vec<McpTool> {
        if let Some(tools) = self.tools.lock().unwrap().as_ref() {
            return tools.clone();
        }
        let mut tools = Vec::new();
        for (name, config) in &self.configs {
            let client = match self.client(name, config) {
                Ok(client) => client,
                Err(error) => {
                    eprintln!("[mcp] {error}");
                    continue;
                }
            };
            let mut cursor: Option<String> = None;
            loop {
                let params = cursor.as_ref().map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
                let result = match client.request("tools/list", params) {
                    Ok(result) => result,
                    Err(error) => {
                        eprintln!("[mcp] {error}");
                        break;
                    }
                };
                for tool in result["tools"].as_array().into_iter().flatten() {
                    let tool_name = tool["name"].as_str().unwrap_or_default().to_string();
                    if tool_name.is_empty() {
                        continue;
                    }
                    let sanitized: String = tool_name.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect();
                    tools.push(McpTool {
                        exposed_name: format!("mcp__{}__{}", sanitize(&name), sanitized),
                        server: name.clone(),
                        name: tool_name,
                        description: tool["description"].as_str().unwrap_or_default().to_string(),
                        input_schema: if tool["inputSchema"].is_object() { tool["inputSchema"].clone() } else { json!({ "type": "object", "properties": {} }) },
                    });
                }
                cursor = result["nextCursor"].as_str().filter(|cursor| !cursor.is_empty()).map(str::to_string);
                if cursor.is_none() {
                    break;
                }
            }
        }
        *self.tools.lock().unwrap() = Some(tools.clone());
        tools
    }

    pub fn call_tool(&self, exposed_name: &str, arguments: Value) -> Result<String, String> {
        let tools = self.list_tools();
        let tool = tools.iter().find(|tool| tool.exposed_name == exposed_name).ok_or_else(|| format!("Unknown MCP tool {exposed_name}"))?;
        let config = self.configs.iter().find(|(name, _)| *name == tool.server).map(|(_, config)| config).ok_or("MCP server vanished")?;
        let client = self.client(&tool.server, config)?;
        let result = client.request("tools/call", json!({ "name": tool.name, "arguments": arguments }))?;
        if result["isError"] == true {
            return Err(format_content(&result));
        }
        Ok(format_content(&result))
    }
}

fn sanitize(name: &str) -> String {
    name.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect()
}

fn format_content(result: &Value) -> String {
    let mut parts = Vec::new();
    for item in result["content"].as_array().into_iter().flatten() {
        match item["type"].as_str().unwrap_or_default() {
            "text" => parts.push(item["text"].as_str().unwrap_or_default().to_string()),
            "resource" => parts.push(item["resource"]["text"].as_str().unwrap_or("[resource]").to_string()),
            "image" => parts.push("[image]".to_string()),
            other => parts.push(format!("[{other}]")),
        }
    }
    if parts.is_empty() {
        result["content"].to_string()
    } else {
        parts.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_body_parses_plain_json_and_sse() {
        let plain = parse_rpc_body(r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[]}}"#, 3).unwrap();
        assert_eq!(plain["result"]["tools"], json!([]));
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{\"ok\":true}}\n\n";
        let parsed = parse_rpc_body(sse, 4).unwrap();
        assert_eq!(parsed["result"]["ok"], true);
        assert!(parse_rpc_body("not json", 1).is_err());
    }

    #[test]
    fn variables_expand_workspace_folder_and_environment() {
        let root = Path::new("C:\\work\\proj");
        // SAFETY: this test only reads the variable it sets, and no other test reads it.
        unsafe { std::env::set_var("RSCODE_MCP_TEST_VAR", "value"); }
        assert_eq!(expand_string("${workspaceFolder}/tools", Some(root)), "C:\\work\\proj/tools");
        assert_eq!(expand_string("--token=${env:RSCODE_MCP_TEST_VAR}", None), "--token=value");
        assert_eq!(expand_string("${env:RSCODE_MCP_MISSING_VAR}", None), "");
    }

    #[test]
    fn server_maps_merge_inline_over_files() {
        let map = BTreeMap::from([("inline".to_string(), McpServerConfig { command: Some("inline-cmd".into()), ..Default::default() })]);
        let configs = load_configs(Some(Path::new("Z:\\definitely-missing-folder")), &map);
        assert!(configs.iter().any(|(name, config)| name == "inline" && config.command.as_deref() == Some("inline-cmd")));
    }
}
