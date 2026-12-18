//! OpenAI-compatible Chat Completions client with streaming (SSE) and tool calls. HTTP runs through curl, which
//! Windows 10+ and macOS ship and the workbench already relies on for updates and extensions, so no TLS stack is added.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;

use serde_json::{Value, json};

use super::CancelHandle;
use super::config::OpenAiSettings;
use super::hidden_command;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug)]
pub enum StreamEvent {
    Content(String),
    Thinking(String),
    /// Error from the service or transport; the caller reports it and stops the turn.
    Error(String),
}

/// POSTs one chat completion and calls `emit` for every streamed text/thinking delta. Returns the complete tool calls
/// the model asked for (OpenAI streams their arguments in fragments, assembled here).
pub fn stream_chat(
    settings: &OpenAiSettings,
    model: &str,
    messages: &[Value],
    tools: &[Value],
    cancel: &CancelHandle,
    mut emit: impl FnMut(StreamEvent),
) -> Result<Vec<ToolCall>, String> {
    let base = settings.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("OpenAI-compatible Base URL is empty. Configure it with the AI: Configure Provider command.".into());
    }
    let url = if base.ends_with("/chat/completions") { base.to_string() } else { format!("{base}/chat/completions") };
    let mut body = json!({ "model": model, "messages": messages, "stream": true });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    if let Some(temperature) = settings.temperature {
        body["temperature"] = json!(temperature);
    }
    let payload = serde_json::to_vec(&body).map_err(|error| error.to_string())?;

    let mut command = hidden_command("curl");
    command.args(["-sS", "-N", "--fail-with-body", "-X", "POST", "-H", "Content-Type: application/json", "-H", "Accept: text/event-stream"]);
    let api_key = settings.api_key.trim();
    if !api_key.is_empty() {
        command.args(["-H", &format!("Authorization: Bearer {api_key}")]);
    }
    command.args(["--data-binary", "@-", &url]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("Could not start curl for the model request: {error}"))?;
    cancel.set_pid(Some(child.id()));
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(&payload) {
            cancel.set_pid(None);
            return Err(format!("Could not send the model request: {error}"));
        }
    }
    let stdout = child.stdout.take().ok_or("curl has no stdout")?;
    let mut stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    });

    let mut tool_builders: BTreeMap<usize, ToolCall> = BTreeMap::new();
    let mut errors: Vec<String> = Vec::new();
    let mut saw_stream = false;
    let mut finished = false;
    let mut non_stream_body = String::new();
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        if cancel.is_cancelled() {
            break;
        }
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(data) = trimmed.strip_prefix("data:") {
            saw_stream = true;
            let data = data.trim();
            if data == "[DONE]" {
                finished = true;
                break;
            }
            match serde_json::from_str::<Value>(data) {
                Ok(chunk) => handle_chunk(&chunk, &mut emit, &mut tool_builders, &mut errors),
                Err(_) => continue,
            }
        } else if trimmed.starts_with('{') && !saw_stream {
            non_stream_body.push_str(trimmed);
        }
    }
    if finished {
        // The stream is complete: do not wait on a server that keeps the HTTP connection alive.
        let _ = child.kill();
    }
    let status = child.wait().ok();
    cancel.set_pid(None);
    let stderr_text = stderr_reader.join().unwrap_or_default();
    if cancel.is_cancelled() {
        return Ok(tool_builders.into_values().collect());
    }
    if !saw_stream && !non_stream_body.is_empty() {
        if let Ok(value) = serde_json::from_str::<Value>(&non_stream_body) {
            handle_non_stream(&value, &mut emit, &mut tool_builders, &mut errors);
        }
    }
    if let Some(status) = status {
        if !finished && !status.success() && errors.is_empty() {
            let detail = if stderr_text.trim().is_empty() { format!("curl exited with {status}") } else { stderr_text.trim().to_string() };
            return Err(format!("Model request failed: {detail}"));
        }
    }
    if let Some(error) = errors.first() {
        return Err(error.clone());
    }
    Ok(tool_builders.into_values().collect())
}

fn handle_chunk(
    chunk: &Value,
    emit: &mut impl FnMut(StreamEvent),
    tools: &mut BTreeMap<usize, ToolCall>,
    errors: &mut Vec<String>,
) {
    if let Some(error) = chunk.get("error") {
        let message = error.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| error.to_string());
        errors.push(message.clone());
        emit(StreamEvent::Error(message));
        return;
    }
    let Some(choice) = chunk["choices"].as_array().and_then(|choices| choices.first()) else { return };
    if let Some(delta) = choice.get("delta") {
        if let Some(text) = delta_text(delta.get("content")) {
            emit(StreamEvent::Content(text));
        }
        let reasoning = delta.get("reasoning_content").or_else(|| delta.get("reasoning")).and_then(Value::as_str).unwrap_or_default();
        if !reasoning.is_empty() {
            emit(StreamEvent::Thinking(reasoning.to_string()));
        }
        for (position, call) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let index = call["index"].as_u64().map(|index| index as usize).unwrap_or(position);
            let entry = tools.entry(index).or_insert_with(|| ToolCall { id: String::new(), name: String::new(), arguments: String::new() });
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                entry.id = id.to_string();
            }
            if let Some(name) = call["function"]["name"].as_str().filter(|name| !name.is_empty()) {
                entry.name.push_str(name);
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                entry.arguments.push_str(arguments);
            }
        }
    }
    if let Some(message) = choice.get("message") {
        if let Some(text) = delta_text(message.get("content")) {
            emit(StreamEvent::Content(text));
        }
        for (position, call) in message["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let index = call["index"].as_u64().map(|index| index as usize).unwrap_or(position);
            tools.insert(
                index,
                ToolCall {
                    id: call["id"].as_str().unwrap_or_default().to_string(),
                    name: call["function"]["name"].as_str().unwrap_or_default().to_string(),
                    arguments: call["function"]["arguments"].as_str().unwrap_or_default().to_string(),
                },
            );
        }
    }
}

fn handle_non_stream(value: &Value, emit: &mut impl FnMut(StreamEvent), tools: &mut BTreeMap<usize, ToolCall>, errors: &mut Vec<String>) {
    if let Some(error) = value.get("error") {
        let message = error.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| error.to_string());
        errors.push(message.clone());
        emit(StreamEvent::Error(message));
        return;
    }
    if let Some(choice) = value["choices"].as_array().and_then(|choices| choices.first()) {
        handle_chunk(&json!({ "choices": [{ "message": choice["message"] }] }), emit, tools, errors);
    }
}

fn delta_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(parts) => {
            let text: String = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str).or_else(|| part.as_str()))
                .collect();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Tool definitions in OpenAI's `tools` format.
pub fn tool_schema(name: &str, description: &str, parameters: Value) -> Value {
    json!({ "type": "function", "function": { "name": name, "description": description, "parameters": parameters } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_assemble_text_thinking_and_tool_calls() {
        let mut content = String::new();
        let mut thinking = String::new();
        let mut tools = BTreeMap::new();
        let mut errors = Vec::new();
        let mut emit = |event: StreamEvent| match event {
            StreamEvent::Content(text) => content.push_str(&text),
            StreamEvent::Thinking(text) => thinking.push_str(&text),
            StreamEvent::Error(message) => errors.push(message),
        };
        handle_chunk(&json!({ "choices": [{ "delta": { "content": "Hel" } }] }), &mut emit, &mut tools, &mut Vec::new());
        handle_chunk(&json!({ "choices": [{ "delta": { "content": "lo", "reasoning_content": "hmm" } }] }), &mut emit, &mut tools, &mut Vec::new());
        handle_chunk(
            &json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call_1", "function": { "name": "read_", "arguments": "{\"path\":" } }] } }] }),
            &mut emit,
            &mut tools,
            &mut Vec::new(),
        );
        handle_chunk(
            &json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "name": "file", "arguments": "\"a.rs\"}" } }] } }] }),
            &mut emit,
            &mut tools,
            &mut Vec::new(),
        );
        assert_eq!(content, "Hello");
        assert_eq!(thinking, "hmm");
        let calls: Vec<ToolCall> = tools.into_values().collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments, "{\"path\":\"a.rs\"}");
        assert!(errors.is_empty());
    }

    #[test]
    fn non_stream_response_and_errors_are_understood() {
        let mut content = String::new();
        let mut tools = BTreeMap::new();
        let mut errors: Vec<String> = Vec::new();
        {
            let mut emit = |event: StreamEvent| match event {
                StreamEvent::Content(text) => content.push_str(&text),
                StreamEvent::Thinking(_) => {}
                StreamEvent::Error(message) => errors.push(message),
            };
            handle_non_stream(
                &json!({ "choices": [{ "message": { "content": "done", "tool_calls": [{ "id": "c", "function": { "name": "list_files", "arguments": "{}" } }] } }] }),
                &mut emit,
                &mut tools,
                &mut Vec::new(),
            );
        }
        assert_eq!(content, "done");
        assert_eq!(tools.values().next().map(|call| call.name.as_str()), Some("list_files"));
        {
            let mut emit = |event: StreamEvent| {
                if let StreamEvent::Error(message) = event {
                    errors.push(message);
                }
            };
            handle_chunk(&json!({ "error": { "message": "bad key" } }), &mut emit, &mut tools, &mut Vec::new());
        }
        assert_eq!(errors, vec!["bad key".to_string()]);
    }

    #[test]
    fn tool_schema_uses_function_format() {
        let schema = tool_schema("read_file", "Read a file", json!({ "type": "object" }));
        assert_eq!(schema["type"], "function");
        assert_eq!(schema["function"]["name"], "read_file");
        assert_eq!(schema["function"]["parameters"]["type"], "object");
    }
}
