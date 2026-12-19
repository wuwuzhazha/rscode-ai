//! Shared AI model providers, following OpenIDEA's `ide-ai` catalog and `ide-agent/src/model_services.rs`: a
//! provider (service) has a base URL, an API key and models that each speak one protocol (OpenAI Responses, OpenAI
//! Chat Completions, Anthropic Messages with an API key or bearer token, Google Gemini). Models are discovered over
//! HTTP; compatible coding agents get the bound provider's endpoint, key and model injected at launch.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{AiConfig, OpenAiSettings};
use super::hidden_command;

/// The protocol a provider model speaks (`ide_ai::AiProtocol`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiProtocol {
    Responses,
    #[default]
    ChatCompletions,
    Anthropic,
    AnthropicBearer,
    Gemini,
}

impl AiProtocol {
    pub fn label(self) -> &'static str {
        match self {
            AiProtocol::Responses => "OpenAI Responses",
            AiProtocol::ChatCompletions => "OpenAI Chat Completions",
            AiProtocol::Anthropic => "Anthropic Messages",
            AiProtocol::AnthropicBearer => "Anthropic Messages (bearer)",
            AiProtocol::Gemini => "Google Gemini",
        }
    }
}

/// One model of a provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiModel {
    pub id: String,
    pub protocol: AiProtocol,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// A user-configured provider: base URL, key and model list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiService {
    pub id: String,
    pub name: String,
    pub preset: String,
    pub base_url: String,
    /// Protocol used for discovery and newly added models.
    pub protocol: AiProtocol,
    pub models: Vec<AiModel>,
    pub openai_path: String,
    pub anthropic_path: String,
    pub gemini_path: String,
    pub timeout_seconds: u32,
    pub api_key: Option<String>,
    pub has_key: bool,
}

impl Default for AiService {
    fn default() -> Self {
        AiService {
            id: String::new(),
            name: String::new(),
            preset: "custom".into(),
            base_url: String::new(),
            protocol: AiProtocol::default(),
            models: Vec::new(),
            openai_path: String::new(),
            anthropic_path: String::new(),
            gemini_path: String::new(),
            timeout_seconds: 12,
            api_key: None,
            has_key: false,
        }
    }
}

/// A provider model bound to a consumer: `chat` (the built-in chat) or `agent/<agent id>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiSelection {
    pub service_id: String,
    pub model: String,
    pub protocol: AiProtocol,
    /// Consumer-specific model slots on this service and protocol (Claude's opus/sonnet/haiku).
    pub overrides: BTreeMap<String, String>,
}

/// What a binding resolves to: the selected endpoint, key and model.
#[derive(Clone, PartialEq)]
pub struct ResolvedModel {
    pub base_url: String,
    pub model: String,
    pub protocol: AiProtocol,
    pub api_key: Option<String>,
    pub overrides: BTreeMap<String, String>,
}

impl std::fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedModel").field("protocol", &self.protocol).field("model", &self.model).finish_non_exhaustive()
    }
}

/// A provider preset (`servicePresets.ts`).
#[derive(Clone, Copy)]
pub struct ServicePreset {
    pub key: &'static str,
    pub brand: &'static str,
    pub protocol: AiProtocol,
    pub url: &'static str,
    pub openai_path: &'static str,
}

pub const PRESETS: &[ServicePreset] = &[
    ServicePreset { key: "newApi", brand: "New API", protocol: AiProtocol::ChatCompletions, url: "", openai_path: "/v1" },
    ServicePreset { key: "openai", brand: "OpenAI", protocol: AiProtocol::Responses, url: "https://api.openai.com/v1", openai_path: "" },
    ServicePreset { key: "anthropic", brand: "Anthropic", protocol: AiProtocol::Anthropic, url: "https://api.anthropic.com", openai_path: "" },
    ServicePreset { key: "gemini", brand: "Google Gemini", protocol: AiProtocol::Gemini, url: "https://generativelanguage.googleapis.com", openai_path: "" },
    ServicePreset { key: "deepseek", brand: "DeepSeek", protocol: AiProtocol::ChatCompletions, url: "https://api.deepseek.com/v1", openai_path: "" },
    ServicePreset { key: "openRouter", brand: "OpenRouter", protocol: AiProtocol::ChatCompletions, url: "https://openrouter.ai/api/v1", openai_path: "" },
    ServicePreset { key: "ollama", brand: "Ollama", protocol: AiProtocol::ChatCompletions, url: "http://localhost:11434/v1", openai_path: "" },
    ServicePreset { key: "lmStudio", brand: "LM Studio", protocol: AiProtocol::ChatCompletions, url: "http://localhost:1234/v1", openai_path: "" },
    ServicePreset { key: "vllm", brand: "vLLM", protocol: AiProtocol::ChatCompletions, url: "http://localhost:8000/v1", openai_path: "" },
    ServicePreset { key: "custom", brand: "Custom", protocol: AiProtocol::ChatCompletions, url: "", openai_path: "" },
];

pub fn preset(key: &str) -> Option<&'static ServicePreset> {
    PRESETS.iter().find(|preset| preset.key == key)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn new_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_nanos()).unwrap_or_default();
    format!("svc-{nanos:x}-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// A new provider from a preset (`newService` in servicePresets.ts).
pub fn new_service(preset_key: &str, name: &str) -> AiService {
    let preset = preset(preset_key).unwrap_or(&PRESETS[PRESETS.len() - 1]);
    AiService {
        id: new_id(),
        name: name.trim().to_string(),
        preset: preset.key.into(),
        base_url: preset.url.into(),
        protocol: preset.protocol,
        models: Vec::new(),
        openai_path: preset.openai_path.into(),
        anthropic_path: String::new(),
        gemini_path: String::new(),
        timeout_seconds: 12,
        api_key: None,
        has_key: false,
    }
}

impl AiService {
    /// The endpoint of `protocol`: the base URL plus that protocol's path prefix (`ide_ai::AiService::endpoint`).
    pub fn endpoint(&self, protocol: AiProtocol) -> String {
        let path = match protocol {
            AiProtocol::Anthropic | AiProtocol::AnthropicBearer => &self.anthropic_path,
            AiProtocol::Responses | AiProtocol::ChatCompletions => &self.openai_path,
            AiProtocol::Gemini => &self.gemini_path,
        }
        .trim_matches('/');
        let base = self.base_url.trim().trim_end_matches('/');
        if path.is_empty() { base.to_owned() } else { format!("{base}/{path}") }
    }

    /// HTTPS, or local HTTP without credentials, query or fragment; safe path prefixes; timeout 1..=120 seconds.
    pub fn validate(&self) -> Result<(), String> {
        let invalid = || "Use an HTTPS base URL or local HTTP without credentials, query or fragment".to_string();
        let url = url::Url::parse(self.base_url.trim()).map_err(|_| invalid())?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (url.scheme() == "http" && local))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || self.base_url.contains(['{', '}', '\\'])
            || self.base_url.chars().any(char::is_whitespace)
        {
            return Err(invalid());
        }
        for path in [&self.openai_path, &self.anthropic_path, &self.gemini_path] {
            if path.split('/').any(|part| matches!(part, "." | "..")) || !path.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte)) {
                return Err("Invalid API path".into());
            }
        }
        if !(1..=120).contains(&self.timeout_seconds) {
            return Err("Invalid provider timeout".into());
        }
        Ok(())
    }

    fn has_enabled(&self, id: &str, protocol: AiProtocol) -> bool {
        self.models.iter().any(|model| model.enabled && model.id == id && model.protocol == protocol)
    }

    /// Resolves `selection` against this provider (`AiCatalog::resolve`).
    pub fn resolve_selection(&self, selection: &AiSelection) -> Option<ResolvedModel> {
        let protocol = selection.protocol;
        if !self.has_enabled(&selection.model, protocol) || selection.overrides.values().any(|id| !self.has_enabled(id, protocol)) {
            return None;
        }
        Some(ResolvedModel {
            base_url: self.endpoint(protocol),
            model: selection.model.clone(),
            protocol,
            api_key: self.api_key.clone().filter(|key| !key.is_empty()),
            overrides: selection.overrides.clone(),
        })
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.contains(['{', '}']) && !id.chars().any(char::is_control) && !matches!(id, "." | "..")
}

/// Resolves a binding (`chat` or `agent/<id>`) to its provider and endpoint/key/model.
pub fn resolve_binding(config: &AiConfig, key: &str) -> Option<(AiService, ResolvedModel)> {
    let selection = config.bindings.get(key)?;
    let service = config.services.iter().find(|service| service.id == selection.service_id)?.clone();
    let resolved = service.resolve_selection(selection)?;
    Some((service, resolved))
}

/// Whether `service` (with a model of `protocol`) can back the agent whose base id is `base_id`
/// (`model_services.rs` `supports`).
pub fn supports_agent(base_id: &str, protocol: AiProtocol) -> bool {
    matches!(
        (base_id, protocol),
        ("claude", AiProtocol::Anthropic | AiProtocol::AnthropicBearer)
            | ("codex", AiProtocol::Responses)
            | ("gemini", AiProtocol::Gemini)
            | ("qwen", AiProtocol::ChatCompletions)
            | ("opencode", AiProtocol::ChatCompletions | AiProtocol::Responses | AiProtocol::Anthropic)
    )
}

/// Whether `service` is compatible with the agent whose base id is `base_id`.
pub fn agent_accepts_protocol(base_id: &str, protocol: AiProtocol) -> bool {
    supports_agent(base_id, protocol)
}

/// Injects a bound provider into an agent's launch environment/arguments (`model_services::configure`).
pub fn apply_launch_overrides(service: &ResolvedModel, base_id: &str, args: &mut Vec<String>, env: &mut BTreeMap<String, String>) -> Result<(), String> {
    if !supports_agent(base_id, service.protocol) || !service.overrides.keys().all(|slot| base_id == "claude" && matches!(slot.as_str(), "opus" | "sonnet" | "haiku")) {
        return Err("Unsupported provider for this agent".into());
    }
    let key = service.api_key.as_deref().unwrap_or_default();
    let url = service.base_url.trim_end_matches('/');
    let model = &service.model;
    let mut put = |name: &str, value: &str| {
        env.insert(name.to_string(), value.to_string());
    };
    match base_id {
        "claude" => {
            put("ANTHROPIC_BASE_URL", url);
            put("ANTHROPIC_MODEL", model);
            for (slot, value) in &service.overrides {
                put(&format!("ANTHROPIC_DEFAULT_{}_MODEL", slot.to_ascii_uppercase()), value);
            }
            put("ANTHROPIC_API_KEY", if service.protocol == AiProtocol::Anthropic { key } else { "" });
            put("ANTHROPIC_AUTH_TOKEN", if service.protocol == AiProtocol::AnthropicBearer { key } else { "" });
            put("CLAUDE_CODE_OAUTH_TOKEN", "");
        }
        "codex" => {
            // Codex's ACP adapter talks to `codex app-server`; point the built-in openai provider at the bound endpoint.
            put("OPENAI_BASE_URL", url);
            put("OPENAI_API_KEY", key);
            put("RSCODE_CODEX_MODEL", model);
            args.extend(["-c".into(), format!("model={}", toml_string(model))]);
        }
        "gemini" => {
            put("GOOGLE_GEMINI_BASE_URL", url);
            put("GEMINI_MODEL", model);
            put("GEMINI_API_KEY", key);
        }
        "qwen" => {
            put("OPENAI_BASE_URL", url);
            put("OPENAI_MODEL", model);
            put("OPENAI_API_KEY", key);
        }
        "opencode" => {
            let (npm, endpoint) = match service.protocol {
                AiProtocol::Anthropic => ("@ai-sdk/anthropic", format!("{url}/v1")),
                AiProtocol::Responses => ("@ai-sdk/openai", url.to_owned()),
                _ => ("@ai-sdk/openai-compatible", url.to_owned()),
            };
            let config = json!({
                "model": format!("rscode/{model}"),
                "provider": {"rscode": {
                    "npm": npm, "name": "RSCode",
                    "options": {"baseURL": endpoint, "apiKey": "{env:RSCODE_OPENCODE_API_KEY}"},
                    "models": {(model): {"name": model}}
                }}
            });
            put("RSCODE_OPENCODE_API_KEY", key);
            put("OPENCODE_CONFIG_CONTENT", &config.to_string());
        }
        _ => return Err("Unsupported provider".into()),
    }
    Ok(())
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{}\"", value.replace('"', "\\\"")))
}

fn auth_headers(service: &AiService, protocol: AiProtocol) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if matches!(protocol, AiProtocol::Anthropic | AiProtocol::AnthropicBearer) {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if let Some(key) = service.api_key.as_deref().filter(|key| !key.is_empty()) {
        match protocol {
            AiProtocol::Anthropic => headers.push(("x-api-key".into(), key.into())),
            AiProtocol::Gemini => headers.push(("x-goog-api-key".into(), key.into())),
            _ => headers.push(("Authorization".into(), format!("Bearer {key}"))),
        }
    }
    headers
}

fn http_json(method: &str, url: &str, headers: &[(String, String)], body: Option<&Value>, timeout_seconds: u32) -> Result<Value, String> {
    let mut command = hidden_command("curl");
    command.args(["-sS", "--fail-with-body", "-m", &timeout_seconds.max(1).to_string(), "-X", method, "-H", "Accept: application/json"]);
    for (name, value) in headers {
        command.args(["-H", &format!("{name}: {value}")]);
    }
    if body.is_some() {
        command.args(["-H", "Content-Type: application/json", "--data-binary", "@-"]);
    }
    command.arg(url).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("Could not start curl: {error}"))?;
    if let Some(body) = body
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(body.to_string().as_bytes());
    }
    let output = child.wait_with_output().map_err(|error| format!("Provider request failed: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stdout.is_empty() { stderr } else { stdout };
        let detail: String = detail.chars().take(400).collect();
        return Err(if detail.is_empty() { "Provider request failed".into() } else { detail });
    }
    serde_json::from_str(&stdout).map_err(|_| "Provider returned invalid JSON".into())
}

/// Lists the provider's models (`AiService::list_models`): `GET /models`, Anthropic's `/v1/models`, or Gemini's
/// `/v1beta/models`, authenticated with the protocol's key header.
pub fn list_models(service: &AiService) -> Result<Vec<String>, String> {
    service.validate()?;
    let endpoint = service.endpoint(service.protocol);
    let base = endpoint.trim_end_matches('/');
    let (url, list_key, field, prefix) = match service.protocol {
        AiProtocol::Anthropic | AiProtocol::AnthropicBearer => (format!("{base}/v1/models"), "data", "id", None),
        AiProtocol::Gemini => (format!("{base}/v1beta/models"), "models", "name", Some("models/")),
        _ => (format!("{base}/models"), "data", "id", None),
    };
    let value = http_json("GET", &url, &auth_headers(service, service.protocol), None, service.timeout_seconds)?;
    let list = value[list_key].as_array().ok_or("Invalid model list")?;
    let mut models: Vec<String> = list
        .iter()
        .filter_map(|model| model[field].as_str())
        .map(|id| prefix.and_then(|prefix| id.strip_prefix(prefix)).unwrap_or(id))
        .filter(|id| valid_id(id))
        .map(str::to_owned)
        .collect();
    models.sort();
    models.dedup();
    if models.is_empty() {
        return Err("The provider returned no models".into());
    }
    Ok(models)
}

/// Sends a short prompt to confirm the model answers (`AiService::test_model`).
pub fn test_model(service: &AiService, model: &AiModel) -> Result<(), String> {
    service.validate()?;
    if !valid_id(&model.id) || !service.models.contains(model) {
        return Err("Invalid model".into());
    }
    let base = service.endpoint(model.protocol);
    let prompt = "Reply OK";
    let messages = json!([{ "role": "user", "content": prompt }]);
    let (url, body, output) = match model.protocol {
        AiProtocol::Responses => (format!("{base}/responses"), json!({"model": model.id, "input": prompt, "max_output_tokens": 32, "store": false}), "output"),
        AiProtocol::ChatCompletions => (format!("{base}/chat/completions"), json!({"model": model.id, "messages": messages, "max_tokens": 16}), "choices"),
        AiProtocol::Anthropic | AiProtocol::AnthropicBearer => (format!("{base}/v1/messages"), json!({"model": model.id, "messages": messages, "max_tokens": 16}), "content"),
        AiProtocol::Gemini => {
            let mut url = url::Url::parse(&base).map_err(|_| "Invalid model".to_string())?;
            url.path_segments_mut().map_err(|_| "Invalid model".to_string())?.extend(["v1beta", "models", &format!("{}:generateContent", model.id)]);
            (url.to_string(), json!({"contents": [{"parts": [{"text": prompt}]}], "generationConfig": {"maxOutputTokens": 16}}), "candidates")
        }
    };
    let value = http_json("POST", &url, &auth_headers(service, model.protocol), Some(&body), service.timeout_seconds)?;
    if value[output].as_array().is_some_and(|items| !items.is_empty()) && value["error"].is_null() {
        Ok(())
    } else {
        Err("Invalid model response".into())
    }
}

/// The provider settings the built-in chat uses: the model bound to `chat` when it speaks Chat Completions,
/// otherwise the OpenAI-compatible settings in `ai.json`.
pub fn chat_openai_settings(config: &AiConfig) -> (OpenAiSettings, String) {
    if let Some((service, resolved)) = resolve_binding(config, "chat")
        && resolved.protocol == AiProtocol::ChatCompletions
    {
        let settings = OpenAiSettings {
            base_url: service.endpoint(resolved.protocol),
            api_key: resolved.api_key.clone().unwrap_or_default(),
            model: resolved.model.clone(),
            models: config.openai.models.clone(),
            temperature: config.openai.temperature,
        };
        return (settings, resolved.model);
    }
    (config.openai.clone(), config.openai.model.clone())
}

/// The model name the built-in chat shows in its picker and response header.
pub fn chat_model_label(config: &AiConfig) -> String {
    let (_, model) = chat_openai_settings(config);
    if model.trim().is_empty() { "gpt-4o-mini".into() } else { model }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(protocol: AiProtocol) -> AiService {
        let mut service = new_service("custom", "Test");
        service.base_url = "https://example.org/v1".into();
        service.protocol = protocol;
        service.api_key = Some("test-key".into());
        service.timeout_seconds = 30;
        service
    }

    #[test]
    fn presets_match_openidea_service_presets() {
        let openai = new_service("openai", "OpenAI");
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(openai.protocol, AiProtocol::Responses);
        let new_api = new_service("newApi", "New API");
        assert_eq!(new_api.openai_path, "/v1");
        assert_eq!(new_api.protocol, AiProtocol::ChatCompletions);
        assert_eq!(new_service("anthropic", "A").endpoint(AiProtocol::Anthropic), "https://api.anthropic.com");
        assert_eq!(service(AiProtocol::ChatCompletions).endpoint(AiProtocol::ChatCompletions), "https://example.org/v1");
    }

    #[test]
    fn protocol_names_round_trip_in_camel_case() {
        assert_eq!(serde_json::to_string(&AiProtocol::ChatCompletions).unwrap(), "\"chatCompletions\"");
        assert_eq!(serde_json::to_string(&AiProtocol::AnthropicBearer).unwrap(), "\"anthropicBearer\"");
        let parsed: AiProtocol = serde_json::from_str("\"responses\"").unwrap();
        assert_eq!(parsed, AiProtocol::Responses);
    }

    #[test]
    fn validation_accepts_https_and_local_http_only() {
        let mut good = service(AiProtocol::ChatCompletions);
        good.timeout_seconds = 12;
        assert!(good.validate().is_ok());
        let mut local = good.clone();
        local.base_url = "http://localhost:11434/v1".into();
        assert!(local.validate().is_ok());
        let mut remote_http = good.clone();
        remote_http.base_url = "http://example.org/v1".into();
        assert!(remote_http.validate().is_err());
        let mut credentials = good.clone();
        credentials.base_url = "https://user:pw@example.org/v1".into();
        assert!(credentials.validate().is_err());
        let mut bad_path = good.clone();
        bad_path.openai_path = "../x".into();
        assert!(bad_path.validate().is_err());
        let mut bad_timeout = good;
        bad_timeout.timeout_seconds = 0;
        assert!(bad_timeout.validate().is_err());
    }

    #[test]
    fn selection_resolves_only_enabled_models_of_the_protocol() {
        let mut svc = service(AiProtocol::Responses);
        svc.models.push(AiModel { id: "gpt-5".into(), protocol: AiProtocol::Responses, enabled: true });
        svc.models.push(AiModel { id: "off".into(), protocol: AiProtocol::Responses, enabled: false });
        let selection = AiSelection { service_id: svc.id.clone(), model: "gpt-5".into(), protocol: AiProtocol::Responses, overrides: BTreeMap::new() };
        let resolved = svc.resolve_selection(&selection).unwrap();
        assert_eq!(resolved.base_url, "https://example.org/v1");
        assert_eq!(resolved.model, "gpt-5");
        assert_eq!(resolved.api_key.as_deref(), Some("test-key"));
        assert!(svc.resolve_selection(&AiSelection { model: "off".into(), ..selection.clone() }).is_none());
        assert!(svc.resolve_selection(&AiSelection { protocol: AiProtocol::Gemini, ..selection }).is_none());
    }

    #[test]
    fn launch_overrides_follow_the_agent_protocol_matrix() {
        let mut svc = service(AiProtocol::Anthropic);
        svc.models.push(AiModel { id: "claude-sonnet-4".into(), protocol: AiProtocol::Anthropic, enabled: true });
        let resolved = svc.resolve_selection(&AiSelection { service_id: svc.id.clone(), model: "claude-sonnet-4".into(), protocol: AiProtocol::Anthropic, overrides: BTreeMap::new() }).unwrap();
        let mut env = BTreeMap::new();
        let mut args = Vec::new();
        apply_launch_overrides(&resolved, "claude", &mut args, &mut env).unwrap();
        assert_eq!(env.get("ANTHROPIC_BASE_URL").map(String::as_str), Some("https://example.org/v1"));
        assert_eq!(env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("test-key"));
        assert_eq!(env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str), Some(""));
        assert!(apply_launch_overrides(&resolved, "gemini", &mut args, &mut env).is_err());
        // Qwen takes Chat Completions through OPENAI_* variables.
        let mut qwen_svc = service(AiProtocol::ChatCompletions);
        qwen_svc.models.push(AiModel { id: "qwen3-coder".into(), protocol: AiProtocol::ChatCompletions, enabled: true });
        let qwen = qwen_svc.resolve_selection(&AiSelection { service_id: qwen_svc.id.clone(), model: "qwen3-coder".into(), protocol: AiProtocol::ChatCompletions, overrides: BTreeMap::new() }).unwrap();
        let mut env = BTreeMap::new();
        apply_launch_overrides(&qwen, "qwen", &mut args, &mut env).unwrap();
        assert_eq!(env.get("OPENAI_BASE_URL").map(String::as_str), Some("https://example.org/v1"));
        assert_eq!(env.get("OPENAI_MODEL").map(String::as_str), Some("qwen3-coder"));
        // OpenCode gets its config through OPENCODE_CONFIG_CONTENT and the key only by env reference.
        let mut env = BTreeMap::new();
        apply_launch_overrides(&qwen, "opencode", &mut args, &mut env).unwrap();
        let config = env.get("OPENCODE_CONFIG_CONTENT").unwrap();
        assert!(!config.contains("test-key"));
        let value: Value = serde_json::from_str(config).unwrap();
        assert_eq!(value["model"], "rscode/qwen3-coder");
        assert_eq!(value["provider"]["rscode"]["npm"], "@ai-sdk/openai-compatible");
    }

    #[test]
    fn chat_binding_overrides_builtin_openai_settings() {
        let mut config = AiConfig::default();
        let mut svc = service(AiProtocol::ChatCompletions);
        svc.name = "Ollama".into();
        svc.base_url = "http://localhost:11434/v1".into();
        svc.api_key = None;
        svc.models.push(AiModel { id: "qwen3".into(), protocol: AiProtocol::ChatCompletions, enabled: true });
        let id = svc.id.clone();
        config.services.push(svc);
        config.bindings.insert("chat".into(), AiSelection { service_id: id, model: "qwen3".into(), protocol: AiProtocol::ChatCompletions, overrides: BTreeMap::new() });
        let (settings, model) = chat_openai_settings(&config);
        assert_eq!(model, "qwen3");
        assert_eq!(settings.base_url, "http://localhost:11434/v1");
        assert_eq!(settings.model, "qwen3");
        assert_eq!(chat_model_label(&config), "qwen3");
    }
}