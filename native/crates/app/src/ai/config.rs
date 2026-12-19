use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::services::{AiSelection, AiService};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub models: Vec<String>,
    pub temperature: Option<f32>,
}

impl Default for OpenAiSettings {
    fn default() -> Self {
        let base_url = std::env::var("RSCODE_AI_BASE_URL").or_else(|_| std::env::var("OPENAI_BASE_URL")).unwrap_or_else(|_| "https://api.openai.com/v1".into());
        let api_key = std::env::var("RSCODE_AI_API_KEY").or_else(|_| std::env::var("OPENAI_API_KEY")).unwrap_or_default();
        let model = std::env::var("RSCODE_AI_MODEL").ok().filter(|model| !model.trim().is_empty()).unwrap_or_else(|| "gpt-4o-mini".into());
        OpenAiSettings { base_url, api_key, model: model.clone(), models: vec![model], temperature: None }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpSettings {
    /// Agent id from the built-in / `~/.rscode/agents` catalogue; empty launches `command` directly.
    pub agent: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
}

/// Per-agent launch overrides chosen in Agent Settings (OpenIDEA's Launch section): executable, extra arguments and
/// environment variables for a built-in or custom agent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    /// "openai" (default), "acp", or a built-in choice saved from the model picker.
    pub provider: String,
    pub openai: OpenAiSettings,
    pub acp: AcpSettings,
    /// Inline MCP servers, merged with the workspace and user MCP files.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Last ACP agent preset command when the user picked one.
    pub acp_preset: Option<String>,
    /// Shared AI providers (OpenIDEA model services): base URL, key and models per provider.
    pub services: Vec<AiService>,
    /// Provider models bound to consumers: `chat` (built-in chat) or `agent/<agent id>`.
    pub bindings: BTreeMap<String, AiSelection>,
    /// Changes whenever providers or bindings are saved.
    pub revision: String,
    /// Launch overrides per agent id (Coding Agents > Launch).
    pub agents: BTreeMap<String, AgentOverride>,
}

impl Default for AiConfig {
    fn default() -> Self {
        AiConfig {
            provider: "openai".into(),
            openai: OpenAiSettings::default(),
            acp: AcpSettings::default(),
            mcp_servers: BTreeMap::new(),
            acp_preset: None,
            services: Vec::new(),
            bindings: BTreeMap::new(),
            revision: String::new(),
            agents: BTreeMap::new(),
        }
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    home_dir().join(".rscode").join("ai.json")
}

impl AiConfig {
    pub fn load() -> Self {
        let mut config: AiConfig = std::fs::read_to_string(config_path()).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        // Environment wins over the file so scripts and CI can point at a local endpoint without editing config.
        if let Ok(value) = std::env::var("RSCODE_AI_BASE_URL").or_else(|_| std::env::var("OPENAI_BASE_URL")) {
            if !value.trim().is_empty() {
                config.openai.base_url = value;
            }
        }
        if let Ok(value) = std::env::var("RSCODE_AI_API_KEY").or_else(|_| std::env::var("OPENAI_API_KEY")) {
            if !value.trim().is_empty() {
                config.openai.api_key = value;
            }
        }
        if let Ok(value) = std::env::var("RSCODE_AI_MODEL") {
            if !value.trim().is_empty() {
                config.openai.model = value;
            }
        }
        if let Ok(value) = std::env::var("RSCODE_ACP_AGENT") {
            if !value.trim().is_empty() {
                config.acp.command = value;
                config.acp.agent.clear();
            }
        }
        if config.openai.model.trim().is_empty() {
            config.openai.model = "gpt-4o-mini".into();
        }
        if !config.openai.models.iter().any(|model| model == &config.openai.model) {
            config.openai.models.insert(0, config.openai.model.clone());
        }
        config
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut saved = self.clone();
        saved.revision = format!("{}-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|duration| duration.as_millis()).unwrap_or_default(), self.services.len() + self.bindings.len());
        let text = serde_json::to_string_pretty(&saved).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    }
}