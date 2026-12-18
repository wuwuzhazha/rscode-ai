//! The workbench side of VS Code's AI extension APIs (mainThreadLanguageModels.ts,
//! mainThreadChatAgents2.ts, mainThreadLanguageModelTools.ts): extensions register language model providers and chat
//! participants in the extension host; RSCode's native chat can invoke participants and `vscode.lm` requests are
//! bridged to the registered providers. Streaming for our own OpenAI-compatible provider lives in `chat_view`.

use std::collections::{BTreeSet, HashMap};

use futures::channel::oneshot;
use gpui::Context;
use serde_json::{Value, json};

use super::CancelHandle;
use crate::commands::Outcome;
use crate::workbench::Workbench;
use crate::workbench::chat_view::ChatEvent;

pub const BUILTIN_AGENT_PROVIDER_PREFIX: &str = "agent:";

#[derive(Clone)]
pub struct BridgeAgent {
    pub handle: i64,
    pub id: String,
    pub label: String,
    pub extension: String,
}

#[derive(Default)]
pub struct AiBridge {
    /// Vendors of language model providers registered by extensions (`vscode.lm.registerLanguageModelChatProvider`).
    pub vendors: BTreeSet<String>,
    /// Chat participants registered by extensions (`vscode.chat.createChatParticipant`).
    pub agents: Vec<BridgeAgent>,
    /// Tool names extensions registered through `vscode.lm.registerTool`.
    pub tools: BTreeSet<String>,
    /// Request id → chat session id of in-flight participant invocations.
    pub agent_requests: HashMap<String, u64>,
    /// Cancellation handles of native OpenAI-compatible requests started via `$tryStartChatRequest`.
    pub lm_requests: HashMap<u64, CancelHandle>,
    next_request: u64,
}

impl AiBridge {
    pub fn agent(&self, id: &str) -> Option<&BridgeAgent> {
        self.agents.iter().find(|agent| agent.id == id)
    }

    pub fn has_provider(&self, vendor: &str) -> bool {
        self.vendors.contains(vendor)
    }

    /// The model identifier a chat participant should use: the first model any registered provider offers.
    pub fn preferred_model_id(&self, models: &[Value]) -> Option<String> {
        models.iter().find_map(|entry| entry["identifier"].as_str().map(str::to_owned))
    }
}

/// `ILanguageModelChatSelector`: every property it sets must match the model's metadata.
pub fn matches_selector(metadata: &Value, selector: &Value) -> bool {
    for key in ["vendor", "id", "family", "version", "name"] {
        if let Some(expected) = selector.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()) {
            if metadata.get(key).and_then(Value::as_str) != Some(expected) {
                return false;
            }
        }
    }
    true
}

/// Rough token estimate for `$countTokens` when no provider answers: about four characters per token.
pub fn estimate_tokens(value: &Value) -> u64 {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    ((text.chars().count() as u64) + 3) / 4
}

fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).cloned().unwrap_or(Value::Null)
}

impl Workbench {
    pub fn handle_language_models_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        match method {
            "$registerLanguageModelProvider" => {
                if let Some(vendor) = arg(args, 0).as_str().filter(|vendor| !vendor.is_empty()) {
                    self.ai_bridge.vendors.insert(vendor.to_string());
                    self.host.send("ExtHostChatProvider", "$onChatModelsChange", Vec::new());
                }
                Outcome::done()
            }
            "$unregisterProvider" => {
                if let Some(vendor) = arg(args, 0).as_str() {
                    self.ai_bridge.vendors.remove(vendor);
                }
                self.host.send("ExtHostChatProvider", "$onChatModelsChange", Vec::new());
                Outcome::done()
            }
            "$onLMProviderChange" => {
                self.host.send("ExtHostChatProvider", "$onChatModelsChange", Vec::new());
                Outcome::done()
            }
            "$selectChatModels" => self.select_chat_models(arg(args, 0), cx),
            "$tryStartChatRequest" => self.try_start_chat_request(args, cx),
            "$reportResponsePart" => {
                let request_id = arg(args, 0);
                let chunk = arg(args, 1);
                self.host.send("ExtHostChatProvider", "$acceptResponsePart", vec![request_id, json!({ "$withBuffers": chunk })]);
                Outcome::done()
            }
            "$reportResponseDone" => {
                let request_id = arg(args, 0);
                let error = arg(args, 1);
                self.host.send("ExtHostChatProvider", "$acceptResponseDone", vec![request_id, error]);
                Outcome::done()
            }
            "$cancelLanguageModelChatRequest" => {
                let request_id = arg(args, 0);
                if let Some(request_id) = request_id.as_u64() {
                    if let Some(cancel) = self.ai_bridge.lm_requests.remove(&request_id) {
                        cancel.cancel();
                    }
                }
                self.host.send("ExtHostChatProvider", "$cancelLanguageModelChatRequest", vec![request_id]);
                Outcome::done()
            }
            "$countTokens" => {
                let model_id = arg(args, 0);
                let value = arg(args, 1);
                let vendor = model_id.as_str().and_then(|id| id.split('/').next()).unwrap_or_default().to_string();
                if !self.ai_bridge.has_provider(&vendor) {
                    return Outcome::Ready(Ok(json!(estimate_tokens(&value))));
                }
                let call = self.host.call_cancellable("ExtHostChatProvider", "$provideTokenLength", vec![model_id, value.clone()]);
                let (sender, receiver) = oneshot::channel();
                cx.spawn(async move |_workbench, _cx| {
                    let count = match call.await {
                        Ok(Ok(Value::Number(number))) => number.as_u64().unwrap_or_else(|| estimate_tokens(&value)),
                        _ => estimate_tokens(&value),
                    };
                    let _ = sender.send(Ok(json!(count)));
                })
                .detach();
                Outcome::Pending(receiver)
            }
            "$fileIsIgnored" => Outcome::Ready(Ok(json!(false))),
            "$registerFileIgnoreProvider" | "$unregisterFileIgnoreProvider" => Outcome::done(),
            _ => Outcome::done(),
        }
    }

    fn select_chat_models(&mut self, selector: Value, cx: &mut Context<Self>) -> Outcome {
        let vendors: Vec<String> = if let Some(vendor) = selector["vendor"].as_str().filter(|vendor| !vendor.is_empty()) {
            vec![vendor.to_string()]
        } else {
            self.ai_bridge.vendors.iter().cloned().collect()
        };
        let calls: Vec<_> = vendors
            .iter()
            .map(|vendor| (vendor.clone(), self.host.call_cancellable("ExtHostChatProvider", "$provideLanguageModelChatInfo", vec![json!(vendor), json!({ "silent": false })])))
            .collect();
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |_workbench, _cx| {
            let mut models = Vec::new();
            for (_vendor, call) in calls {
                if let Ok(Ok(Value::Array(entries))) = call.await {
                    models.extend(entries);
                }
            }
            let identifiers: Vec<Value> = models
                .iter()
                .filter(|entry| matches_selector(&entry["metadata"], &selector))
                .filter_map(|entry| entry["identifier"].as_str().map(|id| json!(id)))
                .collect();
            let _ = sender.send(Ok(json!(identifiers)));
        })
        .detach();
        Outcome::Pending(receiver)
    }

    fn try_start_chat_request(&mut self, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let extension = arg(args, 0);
        let model_identifier = arg(args, 1);
        let request_id = arg(args, 2);
        let messages = arg(args, 3);
        let options = arg(args, 4);
        let Some(identifier) = model_identifier.as_str() else { return Outcome::error("Missing language model identifier") };
        let vendor = identifier.split('/').next().unwrap_or_default();
        if !self.ai_bridge.has_provider(vendor) {
            return Outcome::Ready(Err(exthost::main_thread::serialized_error(&format!("Language model '{identifier}' is not available: no provider is registered for vendor '{vendor}'."))));
        }
        let call = self.host.call_cancellable(
            "ExtHostChatProvider",
            "$startChatRequest",
            vec![json!(identifier), request_id, extension, json!({ "$withBuffers": messages }), options],
        );
        let (sender, receiver) = oneshot::channel();
        cx.spawn(async move |_workbench, _cx| {
            let result = match call.await {
                Ok(reply) => reply,
                Err(_) => Err(exthost::main_thread::serialized_error("The extension host closed before the language model request started.")),
            };
            let _ = sender.send(result);
        })
        .detach();
        Outcome::Pending(receiver)
    }

    pub fn handle_language_model_tools_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        match method {
            "$registerTool" => {
                if let Some(id) = arg(args, 0).as_str().filter(|id| !id.is_empty()) {
                    self.ai_bridge.tools.insert(id.to_string());
                }
                Outcome::done()
            }
            "$registerToolWithDefinition" => {
                let definition = arg(args, 1);
                let name = definition["toolName"].as_str().or_else(|| definition["name"].as_str()).or_else(|| definition["id"].as_str());
                if let Some(name) = name.filter(|name| !name.is_empty()) {
                    self.ai_bridge.tools.insert(name.to_string());
                }
                Outcome::done()
            }
            "$unregisterTool" => {
                if let Some(name) = arg(args, 0).as_str() {
                    self.ai_bridge.tools.remove(name);
                }
                Outcome::done()
            }
            "$getTools" => Outcome::Ready(Ok(json!([]))),
            "$acceptToolProgress" => Outcome::done(),
            "$countTokensForInvocation" => {
                let input = arg(args, 1);
                Outcome::Ready(Ok(json!(estimate_tokens(&input))))
            }
            "$invokeTool" => {
                let dto = arg(args, 0);
                let call = self.host.call_cancellable("ExtHostLanguageModelTools", "$invokeTool", vec![dto]);
                let (sender, receiver) = oneshot::channel();
                cx.spawn(async move |_workbench, _cx| {
                    let result = match call.await {
                        Ok(reply) => reply,
                        Err(_) => Err(exthost::main_thread::serialized_error("The extension host closed before the tool finished.")),
                    };
                    let _ = sender.send(result);
                })
                .detach();
                Outcome::Pending(receiver)
            }
            _ => Outcome::done(),
        }
    }

    pub fn handle_chat_agents_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        match method {
            "$registerAgent" => {
                let handle = arg(args, 0).as_i64().unwrap_or_default();
                let extension = extension_value(&arg(args, 1));
                let id = arg(args, 2).as_str().unwrap_or_default().to_string();
                let metadata = arg(args, 3);
                let label = self.agent_label(&extension, &id, &metadata);
                self.ai_bridge.agents.retain(|agent| agent.handle != handle);
                self.ai_bridge.agents.push(BridgeAgent { handle, id, label, extension });
                cx.notify();
                Outcome::done()
            }
            "$updateAgent" => {
                let handle = arg(args, 0).as_i64().unwrap_or_default();
                let metadata = arg(args, 1);
                if let Some(agent) = self.ai_bridge.agents.iter_mut().find(|agent| agent.handle == handle) {
                    if let Some(label) = metadata["fullName"].as_str().or_else(|| metadata["name"].as_str()) {
                        agent.label = label.to_string();
                    }
                }
                cx.notify();
                Outcome::done()
            }
            "$unregisterAgent" => {
                let handle = arg(args, 0).as_i64().unwrap_or_default();
                let removed = self.ai_bridge.agents.iter().find(|agent| agent.handle == handle).map(|agent| agent.id.clone());
                if let Some(id) = removed {
                    self.ai_bridge.agents.retain(|agent| agent.handle != handle);
                    if self.chat.config.provider == format!("{BUILTIN_AGENT_PROVIDER_PREFIX}{id}") {
                        self.chat.config.provider = "openai".into();
                    }
                }
                cx.notify();
                Outcome::done()
            }
            "$handleProgressChunk" => {
                self.chat_agent_progress(&arg(args, 0), &arg(args, 1), cx);
                Outcome::done()
            }
            "$handleAnchorResolve" => Outcome::done(),
            "$provideCustomAgents" | "$provideInstructions" | "$provideSkills" | "$provideSlashCommands" | "$provideHooks" | "$providePlugins" => Outcome::Ready(Ok(json!([]))),
            "$transferActiveChatSession" => Outcome::done(),
            _ => Outcome::done(),
        }
    }

    fn agent_label(&self, extension: &str, id: &str, metadata: &Value) -> String {
        if let Some(label) = metadata["fullName"].as_str().or_else(|| metadata["name"].as_str()).filter(|label| !label.is_empty()) {
            return label.to_string();
        }
        if let Some(found) = self.extensions.iter().find(|item| item.id.eq_ignore_ascii_case(extension)) {
            if let Some(participants) = found.description["contributes"]["chatParticipants"].as_array() {
                if let Some(participant) = participants.iter().find(|participant| participant["id"].as_str() == Some(id)) {
                    if let Some(label) = participant["fullName"].as_str().or_else(|| participant["name"].as_str()) {
                        return label.to_string();
                    }
                }
            }
        }
        let short = id.rsplit('.').next().unwrap_or(id);
        if short.is_empty() { id.to_string() } else { format!("@{short}") }
    }

    fn chat_agent_progress(&mut self, request_id: &Value, chunks: &Value, cx: &mut Context<Self>) {
        let Some(request_id) = request_id.as_str() else { return };
        let Some(&session_id) = self.ai_bridge.agent_requests.get(request_id) else { return };
        let mut content: Vec<ChatEvent> = Vec::new();
        for item in chunks.as_array().into_iter().flatten() {
            let chunk = if item.is_array() { &item[0] } else { item };
            match chunk["kind"].as_str().unwrap_or_default() {
                "markdownContent" => {
                    if let Some(value) = chunk["content"]["value"].as_str().filter(|value| !value.is_empty()) {
                        content.push(ChatEvent::Content(value.to_string()));
                    }
                }
                "markdownVuln" => {
                    if let Some(value) = chunk["content"]["value"].as_str().filter(|value| !value.is_empty()) {
                        content.push(ChatEvent::Content(value.to_string()));
                    }
                }
                "thinking" => {
                    if let Some(value) = chunk["value"].as_str().or_else(|| chunk["value"].as_array().and_then(|values| values.first()).and_then(Value::as_str)).or_else(|| chunk["content"]["value"].as_str()) {
                        content.push(ChatEvent::Thinking(value.to_string()));
                    }
                }
                "progressMessage" => {
                    if let Some(value) = chunk["content"]["value"].as_str().filter(|value| !value.is_empty()) {
                        content.push(ChatEvent::Thinking(format!("{value}\n")));
                    }
                }
                "warning" | "info" => {
                    if let Some(value) = chunk["content"]["value"].as_str().filter(|value| !value.is_empty()) {
                        content.push(ChatEvent::Content(format!("\n\n> {value}\n\n")));
                    }
                }
                "beginToolInvocation" => {
                    let id = chunk["toolCallId"].as_str().unwrap_or_default().to_string();
                    let name = chunk["toolName"].as_str().or_else(|| chunk["toolId"].as_str()).unwrap_or("tool").to_string();
                    let partial = chunk["streamData"]["partialInput"].as_str().map(str::to_owned).unwrap_or_default();
                    content.push(ChatEvent::ToolStart { id, name, arguments: partial });
                }
                "toolInvocation" => {
                    let id = chunk["toolCallId"].as_str().unwrap_or_default().to_string();
                    content.push(ChatEvent::ToolDone { id, output: "Completed".into(), error: None });
                }
                _ => {}
            }
        }
        for event in content {
            self.chat_event(session_id, event, cx);
        }
    }

    /// Starts a turn routed to an extension chat participant (`workbench.action.chat` agent picker).
    pub(crate) fn begin_agent_turn(&mut self, session_id: u64, text: String, cx: &mut Context<Self>) {
        let provider = self.chat.config.provider.clone();
        let agent_id = provider.strip_prefix(BUILTIN_AGENT_PROVIDER_PREFIX).unwrap_or_default().to_string();
        let Some(agent) = self.ai_bridge.agent(&agent_id).cloned() else {
            self.chat_event(session_id, ChatEvent::Error(format!("Chat participant '{agent_id}' is not registered. Pick another model or agent.")), cx);
            self.chat_event(session_id, ChatEvent::Finished { history: None }, cx);
            return;
        };
        // Ask every registered provider for its models so the participant's default model resolves in the ext host.
        let calls: Vec<_> = self
            .ai_bridge
            .vendors
            .iter()
            .map(|vendor| self.host.call_cancellable("ExtHostChatProvider", "$provideLanguageModelChatInfo", vec![json!(vendor), json!({ "silent": false })]))
            .collect();
        let request_id = format!("rscode-chat-{}-{}", session_id, self.chat_next_request_id());
        self.ai_bridge.agent_requests.insert(request_id.clone(), session_id);
        let session_resource = json!({ "$mid": 1, "scheme": "rscode-chat", "authority": "local", "path": format!("/{session_id}"), "query": "", "fragment": "" });
        let working_directory = self
            .workspace()
            .and_then(|workspace| workspace.folders.first())
            .map(|folder| folder.uri().to_json())
            .unwrap_or(Value::Null);
        let agent_id_in_request = agent.id.clone();
        let request_id_for_task = request_id.clone();
        cx.spawn(async move |workbench, cx| {
            let mut models = Vec::new();
            for call in calls {
                if let Ok(Ok(Value::Array(entries))) = call.await {
                    models.extend(entries);
                }
            }
            let Ok(model_id) = workbench.update(cx, |workbench, _| workbench.ai_bridge.preferred_model_id(&models)) else { return };
            let request = json!({
                "sessionResource": session_resource,
                "requestId": request_id_for_task,
                "agentId": agent_id_in_request,
                "message": text,
                "attempt": 0,
                "enableCommandDetection": true,
                "isParticipantDetected": false,
                "variables": { "variables": [] },
                "location": "panel",
                "workingDirectory": working_directory,
                "userSelectedModelId": model_id,
                "acceptedConfirmationData": Value::Null,
                "rejectedConfirmationData": Value::Null,
            });
            let options = json!({ "history": [] });
            let call = workbench.update(cx, |workbench, _| workbench.host.call_cancellable("ExtHostChatAgents2", "$invokeAgent", vec![json!(agent.handle), request, options]));
            let Ok(call) = call else { return };
            let result = call.await;
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.ai_bridge.agent_requests.remove(&request_id);
                match result {
                    Ok(Ok(value)) => {
                        if let Some(message) = value["errorDetails"]["message"].as_str().or_else(|| value["errorDetails"].as_str()).or_else(|| value["error"].as_str()) {
                            workbench.chat_event(session_id, ChatEvent::Error(message.to_string()), cx);
                        }
                    }
                    Ok(Err(error)) => {
                        let message = error["message"].as_str().unwrap_or("The chat participant failed.").to_string();
                        workbench.chat_event(session_id, ChatEvent::Error(message), cx);
                    }
                    Err(_) => {
                        workbench.chat_event(session_id, ChatEvent::Error("The extension host closed during the chat request.".into()), cx);
                    }
                }
                workbench.chat_event(session_id, ChatEvent::Finished { history: None }, cx);
            });
        })
        .detach();
    }

    fn chat_next_request_id(&mut self) -> u64 {
        self.ai_bridge.next_request += 1;
        self.ai_bridge.next_request
    }
}

fn extension_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other["value"].as_str().unwrap_or_default().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_matches_metadata_fields() {
        let metadata = json!({ "vendor": "acme", "id": "big", "family": "big-family", "version": "2" });
        assert!(matches_selector(&metadata, &json!({})));
        assert!(matches_selector(&metadata, &json!({ "vendor": "acme", "id": "big" })));
        assert!(!matches_selector(&metadata, &json!({ "vendor": "other" })));
        assert!(!matches_selector(&metadata, &json!({ "family": "small" })));
        assert!(!matches_selector(&metadata, &json!({ "version": "1" })));
    }

    #[test]
    fn token_estimate_scales_with_characters() {
        assert_eq!(estimate_tokens(&json!("")), 0);
        assert_eq!(estimate_tokens(&json!("abcd")), 1);
        assert_eq!(estimate_tokens(&json!("a".repeat(40))), 10);
    }
}