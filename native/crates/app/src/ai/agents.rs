//! Coding agents RSCode can launch, following OpenIDEA's agent layer (`ide-agent/src/provider.rs`): built-in CLI
//! agents plus user-defined agents from `~/.rscode/agents/<id>.toml`. Every agent is driven over the Agent Client
//! Protocol (ACP), and can be bound to a shared AI provider (see `services.rs`) that injects its endpoint, key and
//! model into the agent process at launch.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::config::{AcpSettings, AiConfig, home_dir};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSource {
    Builtin,
    Custom,
}

/// An agent definition and how to launch it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSpec {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// How to sign in when the agent reports it needs authentication.
    pub login_hint: String,
    /// The built-in agent a copy is an instance of (`None` for every other agent).
    pub base: Option<String>,
    pub source: AgentSource,
}

impl AgentSpec {
    /// The built-in id this agent is an instance of, or else its own id.
    pub fn base_id(&self) -> &str {
        self.base.as_deref().unwrap_or(&self.id)
    }

    pub fn command_line(&self) -> String {
        std::iter::once(self.command.as_str()).chain(self.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
    }
}

/// `(id, name, command line, sign-in hint)`, mirroring OpenIDEA's built-in agent table. Upstream drives Claude Code,
/// Codex and Copilot through native protocols; RSCode drives the same agents through their published ACP adapters.
const BUILTIN: &[(&str, &str, &[&str], &str)] = &[
    ("claude", "Claude Code", &["npx", "-y", "@agentclientprotocol/claude-agent-acp@0.97.0"], "Run `claude` in a terminal and sign in."),
    ("codex", "Codex", &["npx", "-y", "@agentclientprotocol/codex-acp@2.3.0"], "Run `codex login` in a terminal."),
    ("claude-acp", "Claude Code (ACP)", &["npx", "-y", "@agentclientprotocol/claude-agent-acp@0.97.0"], "Run `claude` in a terminal and sign in."),
    ("codex-acp", "Codex (ACP)", &["npx", "-y", "@agentclientprotocol/codex-acp@2.3.0"], "Run `codex login` in a terminal."),
    ("deepseek-harness", "DeepSeek Harness", &["dsh", "--profile", "acp"], "Run `dsh` in a terminal and sign in."),
    ("gemini", "Gemini CLI", &["gemini", "--experimental-acp"], "Run `gemini` in a terminal and sign in."),
    ("copilot", "GitHub Copilot", &["copilot", "--acp"], "Run `copilot login` in a terminal."),
    ("cursor", "Cursor", &["cursor-agent", "acp"], "Run `cursor-agent login` in a terminal."),
    ("opencode", "OpenCode", &["opencode", "acp"], "Run `opencode auth login` in a terminal."),
    ("qwen", "Qwen Code", &["qwen", "--experimental-acp"], "Run `qwen` in a terminal and sign in."),
    ("qoder", "Qoder", &["qodercli", "--acp"], "Run `qodercli login` in a terminal."),
    ("qodercn", "Qoder CN", &["qoderclicn", "--acp"], "Run `qoderclicn login` in a terminal."),
    ("codebuddy", "CodeBuddy Code", &["codebuddy", "--acp"], "Run `codebuddy` in a terminal and sign in."),
    ("kimi", "Kimi CLI", &["kimi", "acp"], "Run `kimi` in a terminal and sign in."),
    ("goose", "Goose", &["goose", "acp"], "Run `goose configure` in a terminal."),
    ("auggie", "Auggie", &["auggie", "--acp"], "Run `auggie login` in a terminal."),
    ("kiro", "Kiro", &["kiro-cli", "acp"], "Run `kiro-cli login` in a terminal."),
    ("vibe", "Mistral Vibe", &["vibe-acp"], "Run `vibe` in a terminal and sign in."),
    ("omp", "OMP", &["omp", "acp"], "Run `omp` in a terminal and sign in."),
    ("hermes", "Hermes Agent", &["hermes", "acp"], "Run `hermes model` in a terminal."),
    ("antigravity-acp", "Google Antigravity", &["agy", "acp"], "Run `agy acp --login` in a terminal."),
    ("jcode", "Jcode", &["jcode", "acp"], "Run `jcode login` in a terminal."),
];

fn builtins() -> Vec<AgentSpec> {
    BUILTIN
        .iter()
        .map(|(id, name, command, hint)| AgentSpec {
            id: (*id).into(),
            name: (*name).into(),
            command: command[0].into(),
            args: command[1..].iter().map(|arg| (*arg).to_owned()).collect(),
            env: BTreeMap::new(),
            login_hint: (*hint).into(),
            base: None,
            source: AgentSource::Builtin,
        })
        .collect()
}

/// The user's agent directory: `~/.rscode/agents`.
pub fn agents_dir() -> PathBuf {
    home_dir().join(".rscode").join("agents")
}

/// An agent file, `<config>/agents/<id>.toml`, the same shape as OpenIDEA's `CustomAgent`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// The built-in agent this one is an instance of; without a `command` it launches as the base does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    /// Accepted so agent files written for OpenIDEA load; RSCode drives every agent over ACP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional_args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registry: Option<toml::Value>,
}

impl AgentFile {
    fn read(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let agent: AgentFile = toml::from_str(&text).map_err(|error| error.to_string())?;
        if agent.command.is_empty() && agent.base.is_none() {
            return Err("missing field `command`".into());
        }
        Ok(agent)
    }
}

/// Built-in agents, then the `*.toml` agents of the user's agents directory; a custom agent with a built-in id
/// replaces it. Instances of a built-in (`base`) are resolved last, against the built-in as its own file left it.
pub fn load() -> Vec<AgentSpec> {
    let builtins = builtins();
    let mut custom: Vec<AgentSpec> = Vec::new();
    let mut instances: Vec<(String, AgentFile)> = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(agents_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "toml"))
        .collect();
    files.sort();
    for path in files {
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned) else { continue };
        if !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            continue;
        }
        let file = match AgentFile::read(&path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        if let Some(base) = file.base.clone() {
            if builtins.iter().any(|builtin| builtin.id == id) || builtins.iter().all(|builtin| builtin.id != base) {
                continue;
            }
            instances.push((id, file));
            continue;
        }
        let Some(name) = file.name.clone().or_else(|| Some(id.clone())) else { continue };
        let spec = AgentSpec {
            id: id.clone(),
            name,
            command: file.command.clone(),
            args: file.args.iter().chain(file.additional_args.iter()).cloned().collect(),
            env: file.env.clone(),
            login_hint: format!("Run `{}` in a terminal and sign in.", file.command),
            base: None,
            source: AgentSource::Custom,
        };
        if let Some(existing) = custom.iter_mut().find(|agent| agent.id == id) {
            *existing = spec;
        } else {
            custom.push(spec);
        }
    }
    let mut specs: Vec<AgentSpec> = builtins
        .iter()
        .filter(|builtin| !custom.iter().any(|agent| agent.id == builtin.id))
        .cloned()
        .chain(custom.iter().cloned())
        .collect();
    for (id, file) in instances {
        let Some(base) = builtins.iter().find(|builtin| builtin.id == file.base.clone().unwrap_or_default()) else { continue };
        let mut env = base.env.clone();
        env.extend(file.env.clone());
        let command = if file.command.is_empty() { base.command.clone() } else { file.command.clone() };
        let mut args = if file.command.is_empty() && file.args.is_empty() { base.args.clone() } else { file.args.clone() };
        args.extend(file.additional_args.clone());
        specs.push(AgentSpec {
            id: id.clone(),
            name: file.name.clone().unwrap_or_else(|| format!("{} ({id})", base.name)),
            command,
            args,
            env,
            login_hint: base.login_hint.clone(),
            base: Some(base.id.clone()),
            source: AgentSource::Custom,
        });
    }
    specs
}

/// Looks up one agent by id.
pub fn find(id: &str) -> Option<AgentSpec> {
    load().into_iter().find(|agent| agent.id == id)
}

/// Whether the agent's executable is available (an absolute/existing path, or found on `PATH`).
pub fn is_installed(spec: &AgentSpec) -> bool {
    executable_on_path(&spec.command).is_some()
}

fn executable_on_path(command: &str) -> Option<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let path = Path::new(command);
    if path.is_absolute() || command.contains('/') || command.contains('\\') {
        return path.is_file().then(|| path.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").ok().map(|value| value.split(';').map(|ext| ext.to_ascii_lowercase()).filter(|ext| !ext.is_empty()).collect()).unwrap_or_else(|| vec![".exe".into(), ".cmd".into(), ".bat".into(), ".com".into()])
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) && Path::new(command).extension().is_none() {
            for extension in &extensions {
                let candidate = dir.join(format!("{command}{extension}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// A launch resolved from an agent spec plus the provider bound to it.
pub fn launch_settings(config: &AiConfig, spec: &AgentSpec) -> AcpSettings {
    let mut command = spec.command.clone();
    let mut env = spec.env.clone();
    let mut args = spec.args.clone();
    if let Some(overrides) = config.agents.get(&spec.id) {
        if let Some(custom) = overrides.command.as_deref().map(str::trim).filter(|custom| !custom.is_empty()) {
            command = custom.to_string();
        }
        args.extend(overrides.additional_args.iter().cloned());
        for (key, value) in &overrides.env {
            env.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in &config.acp.env {
        env.insert(key.clone(), value.clone());
    }
    args.extend(config.acp.args.clone());
    if let Some((_, resolved)) = super::services::resolve_binding(config, &format!("agent/{}", spec.id)) {
        let _ = super::services::apply_launch_overrides(&resolved, spec.base_id(), &mut args, &mut env);
    }
    AcpSettings { command, args, env, agent: spec.id.clone() }
}

/// The ACP launch settings for the active selection: the chosen agent (built-in or from `~/.rscode/agents`), with
/// its bound provider's endpoint, key and model injected, or the hand-written command when no agent is selected.
pub fn acp_settings(config: &AiConfig) -> AcpSettings {
    let id = config.acp.agent.trim();
    if id.is_empty() {
        return config.acp.clone();
    }
    match find(id) {
        Some(spec) => launch_settings(config, &spec),
        None => config.acp.clone(),
    }
}

/// Clears the manual command fields when an agent from the catalogue is chosen, so the two launch paths never mix.
pub fn select_agent(config: &mut AiConfig, id: &str) {
    config.provider = "acp".into();
    config.acp.agent = id.to_string();
    config.acp.command.clear();
    config.acp.args.clear();
    config.acp.env.clear();
    config.acp_preset = None;
}

/// A custom agent entered in Agent Settings (OpenIDEA CustomAgentInput): written to ~/.rscode/agents/<id>.toml.
#[derive(Clone, Debug, Default)]
pub struct CustomAgentInput {
    pub id: String,
    pub name: String,
    /// An optional built-in agent id this agent is an instance of.
    pub base: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Splits an argument string on whitespace, honoring single and double quotes (OpenIDEA parseArgs).
pub fn split_args(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut quote: Option<char> = None;
    for ch in text.trim().chars() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.get_or_insert_with(String::new).push(ch);
            }
        } else if ch == '"' || ch == '\u{27}' {
            quote = Some(ch);
            current.get_or_insert_with(String::new);
        } else if ch.is_whitespace() {
            if let Some(token) = current.take() {
                out.push(token);
            }
        } else {
            current.get_or_insert_with(String::new).push(ch);
        }
    }
    if quote.is_some() {
        return Err("Close the quoted argument before applying.".into());
    }
    if let Some(token) = current {
        out.push(token);
    }
    Ok(out)
}

/// Formats arguments so split_args reads them back (OpenIDEA formatArgs).
pub fn format_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty() && arg.chars().all(|ch| ch.is_alphanumeric() || "_./:=@%+,-".contains(ch)) {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\u{27}', "'\u{22}'\u{22}'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses `NAME=value; OTHER=value` pairs (or one per line) into environment variables.
pub fn parse_env(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    for line in text.split([';', '\n']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("Expected NAME=value: {line}"));
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') || key.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
            return Err(format!("Expected NAME=value: {line}"));
        }
        env.insert(key.to_string(), value.trim().to_string());
    }
    Ok(env)
}

pub fn format_env(env: &BTreeMap<String, String>) -> String {
    env.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join("; ")
}

/// Writes a custom agent file to ~/.rscode/agents/<id>.toml.
pub fn save_custom_agent(input: &CustomAgentInput) -> Result<String, String> {
    let id = input.id.trim();
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
        return Err("Agent id may use letters, digits, '-' and '_'.".into());
    }
    let base = input.base.trim();
    if input.command.trim().is_empty() && base.is_empty() {
        return Err("Enter a command, or a base agent id to copy the launch of.".into());
    }
    if !base.is_empty() && builtins().iter().all(|builtin| builtin.id != base) {
        return Err(format!("Unknown base agent '{base}'."));
    }
    let file = AgentFile {
        name: Some(if input.name.trim().is_empty() { id.to_string() } else { input.name.trim().to_string() }),
        base: (!base.is_empty()).then(|| base.to_string()),
        driver: Some("acp".into()),
        command: input.command.trim().to_string(),
        args: input.args.clone(),
        additional_args: Vec::new(),
        env: input.env.clone(),
        registry: None,
    };
    let text = toml::to_string_pretty(&file).map_err(|error| error.to_string())?;
    let dir = agents_dir();
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join(format!("{id}.toml")), text).map_err(|error| error.to_string())?;
    Ok(id.to_string())
}

/// Removes a custom agent file from ~/.rscode/agents.
pub fn remove_custom_agent(id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
        return Err("Invalid agent id.".into());
    }
    let path = agents_dir().join(format!("{id}.toml"));
    if !path.is_file() {
        return Err(format!("No custom agent file for '{id}'."));
    }
    std::fs::remove_file(path).map_err(|error| error.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_agents_cover_the_openidea_catalogue_and_have_unique_ids() {
        let specs = builtins();
        assert!(specs.len() >= 20);
        let mut ids: Vec<&str> = specs.iter().map(|spec| spec.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), specs.len());
        let gemini = specs.iter().find(|spec| spec.id == "gemini").unwrap();
        assert_eq!(gemini.command_line(), "gemini --experimental-acp");
        let claude = specs.iter().find(|spec| spec.id == "claude").unwrap();
        assert_eq!(claude.base_id(), "claude");
        assert!(claude.login_hint.contains("claude"));
    }

    #[test]
    fn agent_files_parse_like_openidea_custom_agents() {
        let file: AgentFile = toml::from_str("name = \"My OMP\"\ncommand = \"/opt/my tools/omp\"\nargs = [\"acp\", \"--manual\"]\n[env]\nKEEP = \"value\"\n").unwrap();
        assert_eq!(file.name.as_deref(), Some("My OMP"));
        assert_eq!(file.args, vec!["acp".to_string(), "--manual".to_string()]);
        assert_eq!(file.env.get("KEEP").map(String::as_str), Some("value"));
        let copy: AgentFile = toml::from_str("base = \"claude\"\nname = \"Claude Work\"\n[env]\nCLAUDE_CONFIG_DIR = \"/home/me/.claude-work\"\n").unwrap();
        assert_eq!(copy.base.as_deref(), Some("claude"));
        assert!(copy.command.is_empty());
        let legacy: AgentFile = toml::from_str("name = \"Mine\"\ndriver = \"acp\"\ncommand = \"/opt/mine\"\nargs = [\"acp\"]\n").unwrap();
        assert_eq!(legacy.command, "/opt/mine");
        assert!(toml::from_str::<AgentFile>("command = \"x\"\nunknown = 1\n").is_err());
    }

    #[test]
    fn launch_settings_apply_bound_provider_for_compatible_agents() {
        use super::super::services::{AiModel, AiProtocol, AiSelection, AiService};
        let mut config = AiConfig::default();
        let service = AiService {
            id: "svc-1".into(),
            name: "Anthropic".into(),
            preset: "anthropic".into(),
            base_url: "https://api.example.com".into(),
            protocol: AiProtocol::Anthropic,
            models: vec![AiModel { id: "claude-sonnet-4".into(), protocol: AiProtocol::Anthropic, enabled: true }],
            openai_path: String::new(),
            anthropic_path: String::new(),
            gemini_path: String::new(),
            timeout_seconds: 30,
            api_key: Some("test-key".into()),
            has_key: true,
        };
        config.services.push(service);
        config.bindings.insert("agent/claude".into(), AiSelection { service_id: "svc-1".into(), model: "claude-sonnet-4".into(), protocol: AiProtocol::Anthropic, overrides: BTreeMap::new() });
        let spec = find("claude").unwrap();
        let launch = launch_settings(&config, &spec);
        assert_eq!(launch.env.get("ANTHROPIC_BASE_URL").map(String::as_str), Some("https://api.example.com"));
        assert_eq!(launch.env.get("ANTHROPIC_MODEL").map(String::as_str), Some("claude-sonnet-4"));
        assert_eq!(launch.env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("test-key"));
        assert_eq!(launch.env.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str), Some(""));
        // An incompatible protocol does not attach to the agent.
        config.bindings.insert("agent/claude".into(), AiSelection { service_id: "svc-1".into(), model: "claude-sonnet-4".into(), protocol: AiProtocol::Gemini, overrides: BTreeMap::new() });
        let launch = launch_settings(&config, &spec);
        assert!(!launch.env.contains_key("ANTHROPIC_BASE_URL"));
    }

    #[test]
    fn launch_overrides_apply_command_args_and_env() {
        let mut config = AiConfig::default();
        config.agents.insert(
            "claude".into(),
            super::super::config::AgentOverride {
                command: Some("/opt/claude-wrapper".into()),
                additional_args: vec!["--verbose".into(), "two words".into()],
                env: BTreeMap::from([("CLAUDE_CONFIG_DIR".to_string(), "/tmp/claude-work".to_string())]),
            },
        );
        let spec = find("claude").unwrap();
        let launch = launch_settings(&config, &spec);
        assert_eq!(launch.command, "/opt/claude-wrapper");
        assert!(launch.args.ends_with(&["--verbose".to_string(), "two words".to_string()]));
        assert_eq!(launch.env.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some("/tmp/claude-work"));
    }

    #[test]
    fn argument_and_env_parsing_round_trip() {
        let args = split_args("--acp --label 'two words' \"quoted value\"").unwrap();
        assert_eq!(args, vec!["--acp".to_string(), "--label".to_string(), "two words".to_string(), "quoted value".to_string()]);
        let formatted = format_args(&args);
        assert_eq!(split_args(&formatted).unwrap(), args);
        assert!(split_args("--flag 'unterminated").is_err());
        let env = parse_env("A=1; B=two words\n# comment\nC=x=y").unwrap();
        assert_eq!(env.get("A").map(String::as_str), Some("1"));
        assert_eq!(env.get("B").map(String::as_str), Some("two words"));
        assert_eq!(env.get("C").map(String::as_str), Some("x=y"));
        assert_eq!(parse_env(&format_env(&env)).unwrap(), env);
        assert!(parse_env("1BAD=value").is_err());
        assert!(parse_env("NO_EQUALS").is_err());
    }
}