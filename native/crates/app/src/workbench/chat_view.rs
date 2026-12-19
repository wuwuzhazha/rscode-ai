//! The built-in AI chat side bar view: sessions, streaming assistant messages rendered as markdown, tool cards,
//! native diff edit proposals with Accept/Reject, ACP permission prompts and a multiline composer. Background work
//! runs on std threads (or the ACP agent process) and streams `ChatEvent`s back to the GPUI foreground.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{AnyElement, ClickEvent, ClipboardItem, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, relative, transparent_black};
use serde_json::{Value, json};

use super::Workbench;
use super::bulk_text_edits::document_end;
use super::input_box_view::{InputId, InputLook, InputView};
use super::markdown_view::MarkdownStyle;
use crate::ai::CancelHandle;
use crate::ai::acp::{AcpClient, AcpEvent, PermissionOption};
use crate::ai::config::AiConfig;
use crate::ai::mcp::{McpManager, McpTool};
use crate::ai::openai::{StreamEvent, ToolCall};
use crate::commands::Outcome;
use crate::diff_editor::Side;
use crate::editor::{EditReason, Position, TextDocument, uri_value};
use crate::input_box::InputBox;
use crate::markdown::{Block, MarkdownString, parse};
use crate::quick_input::{Entry, Item, Kind, QuickInput};

/// The built-in side bar container of the Chat view.
pub const CHAT_CONTAINER: &str = "workbench.view.chat";
/// The preview scheme the proposed-edit side of the native diff editor reads from.
const CHAT_EDIT_SCHEME: &str = "rscode-chat-edit";
const NEW_CHAT_TITLE: &str = "New Chat";
const MAX_TOOL_OUTPUT_LINES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditState {
    Pending,
    Accepted,
    Rejected,
    Failed,
}

impl EditState {
    fn label(self) -> &'static str {
        match self {
            EditState::Pending => "Pending",
            EditState::Accepted => "Accepted",
            EditState::Rejected => "Rejected",
            EditState::Failed => "Failed",
        }
    }
}

/// The built-in chat modes, matching upstream's built-in `ChatMode` entries (chatModes.ts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatMode {
    Agent,
    Ask,
}

impl ChatMode {
    const ALL: [ChatMode; 2] = [ChatMode::Agent, ChatMode::Ask];

    fn label(self) -> &'static str {
        match self {
            ChatMode::Agent => "Agent",
            ChatMode::Ask => "Ask",
        }
    }

    fn description(self) -> &'static str {
        match self {
            ChatMode::Agent => "Describe what to build",
            ChatMode::Ask => "Explore and understand your code",
        }
    }

    fn welcome_title(self) -> &'static str {
        match self {
            ChatMode::Agent => "Build with Agent",
            ChatMode::Ask => "Ask about your code",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            ChatMode::Agent => "agent",
            ChatMode::Ask => "question",
        }
    }
}

pub enum ChatItem {
    User {
        text: String,
    },
    Assistant {
        text: String,
        thinking: String,
        live: bool,
    },
    Tool {
        id: String,
        name: String,
        arguments: String,
        output: Option<String>,
        error: Option<String>,
    },
    Edit {
        id: u64,
        path: PathBuf,
        original: String,
        proposed: String,
        state: EditState,
        error: Option<String>,
    },
    Error(String),
    Permission {
        request_id: Value,
        title: String,
        options: Vec<PermissionOption>,
        resolved: Option<String>,
    },
}

pub struct ChatSession {
    pub id: u64,
    pub title: String,
    pub items: Vec<ChatItem>,
    /// OpenAI-format conversation messages (without the system prompt), replayed on each turn.
    pub history: Vec<Value>,
    /// The task's working directory (a Git worktree for "New worktree" tasks); None means the workspace root.
    pub cwd: Option<PathBuf>,
    /// The worktree branch (agent/<task>) when the task works in a worktree.
    pub worktree_branch: Option<String>,
    /// The agent or model label this task was started with.
    pub agent_label: Option<String>,
    /// Whether the last turn was stopped by the user (OpenIDEA's "Stopped" task group).
    pub stopped: bool,
    /// A restored task whose last saved state waited for a permission answer.
    pub pending_input: bool,
    /// Whether this session was loaded from the task store (dropped when the workspace changes).
    pub restored: bool,
    pub created: std::time::SystemTime,
    pub updated: std::time::SystemTime,
}

impl ChatSession {
    fn new(id: u64) -> Self {
        let now = std::time::SystemTime::now();
        ChatSession { id, title: NEW_CHAT_TITLE.into(), items: Vec::new(), history: Vec::new(), cwd: None, worktree_branch: None, agent_label: None, stopped: false, pending_input: false, restored: false, created: now, updated: now }
    }

    /// The assistant bubble that receives the next content delta: the trailing one when it is still live, else a new one.
    fn open_assistant(&mut self) -> &mut ChatItem {
        if !matches!(self.items.last(), Some(ChatItem::Assistant { live: true, .. })) {
            self.finish_assistant();
            self.items.push(ChatItem::Assistant { text: String::new(), thinking: String::new(), live: true });
        }
        self.items.last_mut().expect("pushed or trailing assistant")
    }

    fn finish_assistant(&mut self) {
        if let Some(ChatItem::Assistant { live, .. }) = self.items.last_mut() {
            *live = false;
        }
    }
}

pub struct ChatView {
    pub composer: InputBox,
    pub view: InputView,
    pub focus: gpui::FocusHandle,
    pub sessions: Vec<ChatSession>,
    pub active: usize,
    pub next_session: u64,
    pub next_item: u64,
    pub config: AiConfig,
    /// The session id of the turn in flight, when one is streaming.
    pub streaming: Option<u64>,
    pub cancel: Option<CancelHandle>,
    /// The MCP manager keyed by the workspace root and inline config it was built from.
    mcp: Option<(Option<PathBuf>, Vec<(String, crate::ai::config::McpServerConfig)>, Arc<McpManager>)>,
    /// The running ACP agent client: its task session id, working directory and the client.
    acp_client: Arc<Mutex<Option<(u64, PathBuf, Arc<AcpClient>)>>>,
    pub scroll: ScrollHandle,
    /// The built-in chat mode (Agent or Ask).
    pub mode: ChatMode,
    /// Collapsible sections (thinking, tool output) the user expanded, keyed by session and item.
    pub expanded: HashSet<String>,
    /// Files attached to the next prompt from the Add Context picker.
    pub attachments: Vec<PathBuf>,
    /// Thumbs up / down state per response, keyed by `{session}:{index}`.
    pub feedback: HashMap<String, i8>,
    /// Whether the Agents panel occupies the secondary side bar (right) rather than a primary side bar container.
    pub auxiliary_active: bool,
    /// Whether the Agents tool window lists its tasks instead of showing the home/session view.
    pub show_tasks: bool,
    /// New Agent Task draft: work in a new Git worktree instead of the local checkout, and its base branch.
    pub new_worktree: bool,
    pub base_branch: Option<String>,
    /// Cached Git state of the workspace root for the New Task "where it works" row.
    repo: Option<(Option<PathBuf>, crate::ai::worktree::RepoInfo)>,
    /// Whether the saved tasks of the current workspace were loaded into `sessions`.
    tasks_checked: bool,
    tasks_root: Option<PathBuf>,
}

pub(crate) enum ChatEvent {
    Content(String),
    Thinking(String),
    AssistantDone,
    ToolStart { id: String, name: String, arguments: String },
    ToolDone { id: String, output: String, error: Option<String> },
    AcpToolStart { id: String, title: String, status: String, detail: Option<String> },
    AcpToolUpdate { id: String, title: Option<String>, status: Option<String>, detail: Option<String> },
    Edit { path: PathBuf, original: String, proposed: String },
    Error(String),
    AcpDied(String),
    Permission { request_id: Value, title: String, options: Vec<PermissionOption> },
    Finished { history: Option<Vec<Value>> },
}

impl ChatEvent {
    fn from_acp(event: AcpEvent) -> Self {
        match event {
            AcpEvent::ContentDelta(text) => ChatEvent::Content(text),
            AcpEvent::ThinkingDelta(text) => ChatEvent::Thinking(text),
            AcpEvent::ToolCall { id, title, kind, status, detail } => ChatEvent::AcpToolStart { id, title, status, detail: detail.or(kind) },
            AcpEvent::ToolCallUpdate { id, title, status, detail } => ChatEvent::AcpToolUpdate { id, title, status, detail },
            AcpEvent::WriteFile { path, original, proposed } => ChatEvent::Edit { path, original, proposed },
            AcpEvent::Permission { request_id, title, options } => ChatEvent::Permission { request_id, title, options },
            AcpEvent::Die(message) => ChatEvent::AcpDied(message),
        }
    }
}

fn workspace_root(workbench: &Workbench) -> Option<PathBuf> {
    workbench.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()).map(Path::to_path_buf)
}

fn system_prompt(root: Option<&Path>, mode: ChatMode) -> String {
    let root_line = root.map(|root| format!("The workspace root is {}.", root.display())).unwrap_or_else(|| "No workspace folder is open.".to_string());
    match mode {
        ChatMode::Ask => format!(
            "You are RSCode's built-in AI assistant, working inside the user's editor. {root_line}\n\
             Answer the user's questions about the workspace and code clearly and concisely in Markdown. \
             Do not modify files or propose edits in Ask mode. Put file paths in backticks."
        ),
        ChatMode::Agent => format!(
            "You are RSCode's built-in AI coding assistant, working inside the user's editor. {root_line}\n\
             Use read_file, list_files and search_files to inspect the project before answering questions about code. \
             When the user asks for a code change, call propose_file_edit with the complete new contents of the file. \
             The change opens as a native diff that the user accepts or rejects; you do not apply edits directly and must not claim an edit is applied until the user accepts it. \
             Prefer small, focused edits. Format answers as concise Markdown and put file paths in backticks."
        ),
    }
}

impl ChatView {
    pub fn new(cx: &mut Context<Workbench>) -> Self {
        let config = AiConfig::load();
        let mut view = ChatView {
            composer: InputBox::default(),
            view: InputView::default(),
            focus: cx.focus_handle(),
            sessions: Vec::new(),
            active: 0,
            next_session: 1,
            next_item: 1,
            config,
            streaming: None,
            cancel: None,
            mcp: None,
            acp_client: Arc::new(Mutex::new(None)),
            scroll: ScrollHandle::new(),
            mode: ChatMode::Agent,
            expanded: HashSet::new(),
            attachments: Vec::new(),
            feedback: HashMap::new(),
            auxiliary_active: true,
            show_tasks: false,
            new_worktree: false,
            base_branch: None,
            repo: None,
            tasks_checked: false,
            tasks_root: None,
        };
        view.push_session();
        view
    }

    /// Drops the running ACP agent process so the next turn launches it with fresh config or bindings.
    pub(crate) fn reset_acp_client(&self) {
        *self.acp_client.lock().unwrap() = None;
    }

    fn push_session(&mut self) {
        let id = self.next_session;
        self.next_session += 1;
        self.sessions.push(ChatSession::new(id));
        self.active = self.sessions.len() - 1;
        self.scroll.scroll_to_bottom();
    }

    pub fn active_session(&self) -> Option<&ChatSession> {
        self.sessions.get(self.active)
    }

    fn session(&self, id: u64) -> Option<&ChatSession> {
        self.sessions.iter().find(|session| session.id == id)
    }

    fn session_mut(&mut self, id: u64) -> Option<&mut ChatSession> {
        self.sessions.iter_mut().find(|session| session.id == id)
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

}

impl Workbench {
    pub(super) fn register_chat_commands(&mut self) {
        self.commands.register("workbench.action.chat.open", |workbench, args, window, cx| {
            let query = args.first().and_then(|arg| match arg {
                Value::String(text) => Some(text.clone()),
                Value::Object(map) => map.get("query").and_then(Value::as_str).map(str::to_owned),
                _ => None,
            });
            workbench.chat_open(window, cx);
            if let Some(query) = query {
                workbench.chat.composer.set_value(query);
                workbench.blink_caret(InputId::Chat, window, cx);
                cx.notify();
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.newChat", |workbench, _, window, cx| {
            workbench.chat_new(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.new", |workbench, _, window, cx| {
            workbench.chat_new(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.cancel", |workbench, _, _, cx| {
            workbench.chat_stop(cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.stop", |workbench, _, _, cx| {
            workbench.chat_stop(cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.clear", |workbench, _, _, cx| {
            workbench.chat_clear(cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.focus", |workbench, _, window, cx| {
            workbench.chat_open(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.configureProvider", |workbench, _, window, cx| {
            workbench.open_ai_settings(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.configureAcp", |workbench, _, window, cx| {
            workbench.open_ai_settings(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.openSettings", |workbench, _, window, cx| {
            workbench.open_ai_settings(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.selectModel", |workbench, _, window, cx| {
            workbench.chat_show_model_picker(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.openModelPicker", |workbench, _, window, cx| {
            workbench.chat_show_model_picker(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.viewDiff", |workbench, args, window, cx| {
            if let Some(id) = args.first().and_then(Value::as_u64) {
                workbench.chat_view_edit_by_id(id, window, cx);
            }
            Outcome::done()
        });
    }

    pub(super) fn chat_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Chat lives in VS Code's Secondary Side Bar (Auxiliary Bar), on the right of the editor.
        self.chat.auxiliary_active = true;
        self.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, false, cx);
        window.focus(&self.chat.focus, cx);
        self.blink_caret(InputId::Chat, window, cx);
        self.chat.scroll.scroll_to_bottom();
        self.chat_refresh_repo(cx);
        cx.notify();
    }

    /// Opens the New Agent Task page (OpenIDEA HomeEditor): a fresh draft task in the home view.
    pub(super) fn chat_new(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.chat_stop(cx);
        *self.chat.acp_client.lock().unwrap() = None;
        self.chat.composer = InputBox::default();
        self.chat.view.reset();
        self.chat.attachments.clear();
        self.chat.show_tasks = false;
        self.chat.new_worktree = false;
        self.chat.base_branch = None;
        self.chat.push_session();
        self.chat_refresh_repo(cx);
        cx.notify();
    }

    /// Called once when the workbench is built: detects Git state and loads saved tasks so the Agents panel
    /// (visible at startup) shows the New worktree option and task history without waiting for a command.
    pub(crate) fn chat_bootstrap(&mut self, cx: &mut Context<Self>) {
        self.chat_refresh_repo(cx);
    }

    /// Caches whether the workspace root is a Git repository, its current branch and its local branches.
    fn chat_refresh_repo(&mut self, cx: &mut Context<Self>) {
        let root = workspace_root(self);
        let info = root.as_deref().map_or_else(crate::ai::worktree::RepoInfo::default, crate::ai::worktree::repo_info);
        if !info.is_git {
            self.chat.new_worktree = false;
            self.chat.base_branch = None;
        }
        self.chat.repo = root.map(|root| (Some(root), info));
        self.chat_tasks_sync(cx);
        cx.notify();
    }

    /// Loads the saved tasks of the current workspace once per workspace (OpenIDEA's task history): the task
    /// store lives in `~/.rscode/tasks.json`, so tasks survive restarts. Restored tasks are read-only history
    /// until continued with a fresh agent session.
    fn chat_tasks_sync(&mut self, cx: &mut Context<Self>) {
        let root = workspace_root(self);
        if self.chat.tasks_checked && self.chat.tasks_root == root {
            return;
        }
        self.chat.tasks_checked = true;
        self.chat.tasks_root = root.clone();
        let before = self.chat.sessions.len();
        self.chat.sessions.retain(|session| !session.restored);
        if self.chat.sessions.len() != before && self.chat.active >= self.chat.sessions.len() {
            self.chat.active = self.chat.sessions.len().saturating_sub(1);
        }
        if self.chat.sessions.is_empty() {
            self.chat.push_session();
        }
        if let Some(root) = root.as_deref() {
            let store = crate::ai::tasks::load();
            if let Some(tasks) = store.workspaces.get(&crate::ai::tasks::root_key(root)) {
                for task in tasks {
                    let mut session = ChatSession::new(task.id);
                    session.restored = true;
                    session.title = task.title.clone();
                    session.cwd = task.cwd.clone().map(PathBuf::from);
                    session.worktree_branch = task.worktree_branch.clone();
                    session.agent_label = task.agent_label.clone();
                    session.stopped = task.stopped;
                    session.pending_input = task.needs_input;
                    session.created = crate::ai::tasks::from_ms(task.created_ms);
                    session.updated = crate::ai::tasks::from_ms(task.updated_ms);
                    for (index, message) in task.messages.iter().enumerate() {
                        match message.role.as_str() {
                            "user" => session.items.push(ChatItem::User { text: message.text.clone() }),
                            "assistant" => session.items.push(ChatItem::Assistant { text: message.text.clone(), thinking: String::new(), live: false }),
                            "error" => session.items.push(ChatItem::Error(message.text.clone())),
                            _ => session.items.push(ChatItem::Tool { id: format!("stored-{}-{index}", task.id), name: "Activity".into(), arguments: String::new(), output: Some(message.text.clone()), error: None }),
                        }
                    }
                    self.chat.next_session = self.chat.next_session.max(session.id + 1);
                    self.chat.sessions.push(session);
                }
            }
        }
        cx.notify();
    }

    /// Writes every non-empty task of this workspace to the task store.
    fn chat_tasks_save(&self) {
        let Some(root) = workspace_root(self) else { return };
        let mut tasks = Vec::new();
        for session in &self.chat.sessions {
            if session.items.is_empty() {
                continue;
            }
            let mut messages = Vec::new();
            for item in &session.items {
                match item {
                    ChatItem::User { text } => messages.push(crate::ai::tasks::StoredMessage { role: "user".into(), text: text.clone() }),
                    ChatItem::Assistant { text, .. } => {
                        if !text.trim().is_empty() {
                            messages.push(crate::ai::tasks::StoredMessage { role: "assistant".into(), text: text.clone() });
                        }
                    }
                    ChatItem::Tool { name, arguments, output, error, .. } => {
                        let mut text = name.clone();
                        if !arguments.trim().is_empty() {
                            text = format!("{text}: {}", arguments.trim());
                        }
                        if let Some(output) = output.as_deref().map(str::trim).filter(|output| !output.is_empty()) {
                            text = format!("{text}\n{}", output.chars().take(4000).collect::<String>());
                        }
                        if let Some(error) = error {
                            text = format!("{text}\nError: {error}");
                        }
                        messages.push(crate::ai::tasks::StoredMessage { role: "tool".into(), text });
                    }
                    ChatItem::Edit { path, state, .. } => messages.push(crate::ai::tasks::StoredMessage { role: "tool".into(), text: format!("Edited {} ({})", path.display(), state.label()) }),
                    ChatItem::Error(text) => messages.push(crate::ai::tasks::StoredMessage { role: "error".into(), text: text.clone() }),
                    ChatItem::Permission { title, resolved, .. } => messages.push(crate::ai::tasks::StoredMessage { role: "tool".into(), text: format!("Permission: {title}{}", if resolved.is_some() { " (answered)" } else { "" }) }),
                }
            }
            tasks.push(crate::ai::tasks::StoredTask {
                id: session.id,
                title: session.title.clone(),
                cwd: session.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
                worktree_branch: session.worktree_branch.clone(),
                agent_label: session.agent_label.clone(),
                created_ms: crate::ai::tasks::time_ms(session.created),
                updated_ms: crate::ai::tasks::time_ms(session.updated),
                messages,
                stopped: session.stopped,
                needs_input: session.pending_input || task_needs_input(session),
                failed: task_failed(session),
            });
        }
        crate::ai::tasks::save_workspace(&root, tasks);
    }

    /// Lets the user pick the branch a New worktree task starts from (OpenIDEA's branch picker).
    fn chat_pick_base_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.chat.repo.as_ref().map(|(_, info)| info.clone()).unwrap_or_default();
        if info.branches.is_empty() {
            self.notify_error("This repository has no local branches to start a worktree from.");
            return;
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select the base branch for the new worktree".into());
        input.match_on_description = true;
        let current = self.chat.base_branch.clone().or_else(|| info.current.clone());
        let items = info
            .branches
            .iter()
            .enumerate()
            .map(|(index, branch)| {
                let selected = current.as_deref() == Some(branch.as_str());
                let description = if info.current.as_deref() == Some(branch.as_str()) { "Current branch" } else { "Branch" };
                Entry::Item(Item { handle: index as i64, label: branch.clone(), description: Some(description.into()), icon: Some("git-branch".into()), picked: selected, ..Item::default() })
            })
            .collect();
        input.set_items(items);
        if let Some(active) = info.branches.iter().position(|branch| current.as_deref() == Some(branch.as_str())) {
            input.set_active_items(&[active as i64]);
        }
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(branch) = value.as_i64().and_then(|index| info.branches.get(index as usize)).cloned() else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.chat.base_branch = Some(branch);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn chat_clear(&mut self, cx: &mut Context<Self>) {
        self.chat_stop(cx);
        if let Some(session) = self.chat.sessions.get_mut(self.chat.active) {
            session.items.clear();
            session.history.clear();
            session.title = NEW_CHAT_TITLE.into();
        }
        self.chat_tasks_save();
        cx.notify();
    }

    pub(super) fn chat_stop(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.chat.cancel.take() {
            cancel.cancel();
        }
        if let Ok(mut guard) = self.chat.acp_client.lock() {
            if let Some((_, _, client)) = guard.take() {
                client.cancel_turn();
            }
        }
        if let Some(session_id) = self.chat.streaming.take() {
            self.ai_bridge.agent_requests.retain(|_, owner| *owner != session_id);
            if let Some(session) = self.chat.session_mut(session_id) {
                session.finish_assistant();
                session.stopped = true;
            }
            self.chat_tasks_save();
        }
        cx.notify();
    }

    fn ensure_mcp(&mut self) -> Arc<McpManager> {
        let root = workspace_root(self);
        let inline: Vec<(String, crate::ai::config::McpServerConfig)> = self.chat.config.mcp_servers.iter().map(|(name, config)| (name.clone(), config.clone())).collect();
        let reusable = self.chat.mcp.as_ref().is_some_and(|(key_root, key_inline, _)| *key_root == root && *key_inline == inline);
        if let Some((_, _, manager)) = self.chat.mcp.as_ref().filter(|_| reusable) {
            return manager.clone();
        }
        let manager = McpManager::new(root.clone(), self.chat.config.mcp_servers.clone());
        self.chat.mcp = Some((root, inline, manager.clone()));
        manager
    }

    pub(super) fn chat_submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.chat.is_streaming() {
            return;
        }
        let text = self.chat.composer.value.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session_id) = self.chat.active_session().map(|session| session.id) else { return };
        // OpenIDEA's "New worktree": a fresh task can run in its own Git worktree on a branch agent/<task>, leaving
        // the user's checkout untouched.
        if self.chat.active_session().is_some_and(|session| session.items.is_empty()) && self.chat.new_worktree {
            let Some(root) = workspace_root(self) else {
                self.notify_error("Open a folder before starting a task in a new worktree.");
                return;
            };
            let base = self.chat.base_branch.clone();
            match crate::ai::worktree::create(&root, &text, base.as_deref()) {
                Ok((dir, branch)) => {
                    if let Some(session) = self.chat.session_mut(session_id) {
                        session.cwd = Some(dir);
                        session.worktree_branch = Some(branch);
                    }
                }
                Err(error) => {
                    self.notify_error(format!("Could not create the worktree: {error}"));
                    return;
                }
            }
        }
        let agent_label = self.chat_respondent_label();
        self.chat.composer = InputBox::default();
        self.chat.view.reset();
        self.chat.show_tasks = false;
        let now = std::time::SystemTime::now();
        if let Some(session) = self.chat.session_mut(session_id) {
            if session.title == NEW_CHAT_TITLE {
                let title: String = text.lines().next().unwrap_or_default().trim().chars().take(42).collect();
                if !title.is_empty() {
                    session.title = if text.chars().count() > 42 { format!("{title}…") } else { title };
                }
            }
            if session.agent_label.is_none() {
                session.agent_label = Some(agent_label);
            }
            session.updated = now;
            session.stopped = false;
            session.pending_input = false;
            session.items.push(ChatItem::User { text: text.clone() });
        }
        self.chat_tasks_save();
        self.chat.scroll.scroll_to_bottom();
        cx.notify();
        self.begin_chat_turn(session_id, text, cx);
    }

    fn begin_chat_turn(&mut self, session_id: u64, text: String, cx: &mut Context<Self>) {
        let attachments_context = self.chat_attachments_context();
        self.chat.attachments.clear();
        if self.chat.config.provider.starts_with(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX) {
            self.begin_agent_turn(session_id, text, cx);
            return;
        }
        let cancel = CancelHandle::new();
        self.chat.cancel = Some(cancel.clone());
        self.chat.streaming = Some(session_id);
        let (tx, mut rx) = unbounded::<ChatEvent>();
        if self.chat.config.provider == "acp" {
            let config = self.chat.config.clone();
            let workspace = workspace_root(self);
            // A "New worktree" task runs the agent in its worktree; otherwise in the workspace root.
            let root = self.chat.session(session_id).and_then(|session| session.cwd.clone()).or_else(|| workspace.clone()).or_else(|| std::env::current_dir().ok()).unwrap_or_else(crate::ai::config::home_dir);
            // OpenIDEA's launch layer: built-in / custom agent spec, per-agent launch overrides, with the bound provider's env/config injected.
            let launch = crate::ai::agents::acp_settings(&config);
            let mcp_servers = crate::ai::mcp::acp_servers(workspace.as_deref(), &config.mcp_servers);
            let slot = self.chat.acp_client.clone();
            let tx_thread = tx.clone();
            let events_tx = tx.clone();
            let events = Arc::new(move |event: AcpEvent| {
                let _ = events_tx.unbounded_send(ChatEvent::from_acp(event));
            });
            let owner = session_id;
            let workdir = root.clone();
            std::thread::spawn(move || {
                let result = (|| -> Result<(), String> {
                    let client = {
                        let mut guard = slot.lock().unwrap();
                        let reusable = guard.as_ref().filter(|(session, dir, client)| *session == owner && *dir == workdir && !client.is_closed()).map(|(_, _, client)| client.clone());
                        match reusable {
                            Some(client) => client,
                            None => {
                                // Each task has its own ACP session and working directory, so a new task never reuses another task's agent session.
                                if let Some((_, _, old)) = guard.take() {
                                    old.cancel_turn();
                                }
                                let client = AcpClient::spawn(&launch, &root, mcp_servers, events, cancel.clone())?;
                                *guard = Some((owner, workdir, client.clone()));
                                client
                            }
                        }
                    };
                    client.session_id()?;
                    client.prompt(&text)?;
                    Ok(())
                })();
                if let Err(error) = result {
                    let _ = tx_thread.unbounded_send(ChatEvent::Error(error));
                }
                let _ = tx_thread.unbounded_send(ChatEvent::Finished { history: None });
            });
        } else {
            let mut config = self.chat.config.clone();
            let (settings, _) = crate::ai::services::chat_openai_settings(&config);
            config.openai = settings;
            let root = self.chat.session(session_id).and_then(|session| session.cwd.clone()).or_else(|| workspace_root(self));
            let context = format!("{}{}", self.chat_active_file_context(), attachments_context);
            let history = self.chat.session(session_id).map(|session| session.history.clone()).unwrap_or_default();
            let mode = self.chat.mode;
            let mcp = self.ensure_mcp();
            std::thread::spawn(move || run_openai_turn(config, root, context, history, text, mode, mcp, cancel, tx));
        }
        cx.spawn(async move |workbench, cx| {
            while let Some(event) = rx.next().await {
                let finished = matches!(event, ChatEvent::Finished { .. });
                if workbench.update(cx, |workbench, cx| workbench.chat_event(session_id, event, cx)).is_err() {
                    break;
                }
                if finished {
                    break;
                }
            }
        })
        .detach();
    }

    /// Context attached to the prompt from the active editor: the file and either the selection or the whole text.
    fn chat_active_file_context(&self) -> String {
        let Some(editor) = self.editors.active() else { return String::new() };
        let (path, text, selected) = {
            let document = editor.document();
            if document.scheme != "file" || document.lines.is_empty() {
                return String::new();
            }
            let path = document.path.clone();
            let text = document.lines.join(document.eol);
            let selected = editor.selections.first().and_then(|selection| {
                if selection.start() == selection.end() {
                    return None;
                }
                let lines = &document.lines;
                let start_line = selection.start().line.min(lines.len().saturating_sub(1));
                let end_line = selection.end().line.min(lines.len().saturating_sub(1));
                let mut picked: Vec<String> = lines[start_line..=end_line].to_vec();
                if let Some(first) = picked.first_mut() {
                    let first_text: String = first.chars().skip(selection.start().column).collect();
                    *first = first_text;
                }
                if let Some(last) = picked.last_mut() {
                    let truncated: String = if start_line == end_line {
                        last.chars().take(selection.end().column.saturating_sub(selection.start().column)).collect()
                    } else {
                        last.chars().take(selection.end().column).collect()
                    };
                    *last = truncated;
                }
                Some(picked.join("\n"))
            });
            (path, text, selected)
        };
        let root = workspace_root(self);
        let relative = relative_display_path(&path, root.as_deref());
        let body = match selected {
            Some(selection) => format!("Selection in `{relative}`:\n```\n{selection}\n```"),
            None if text.len() > 60_000 => format!("The active editor is `{relative}`; the file is too large to attach in full."),
            None => format!("The active editor is `{relative}`. Its current contents:\n```\n{text}\n```"),
        };
        format!("\n\n[Editor context]\n{body}")
    }

    pub(crate) fn chat_event(&mut self, session_id: u64, event: ChatEvent, cx: &mut Context<Self>) {
        let cancelled = self.chat.cancel.as_ref().is_some_and(CancelHandle::is_cancelled);
        let is_finished = matches!(&event, ChatEvent::Finished { .. });
        let Some(session) = self.chat.session_mut(session_id) else { return };
        let mut persist = false;
        match event {
            ChatEvent::Content(delta) => match session.open_assistant() {
                ChatItem::Assistant { text, .. } => text.push_str(&delta),
                _ => {}
            },
            ChatEvent::Thinking(delta) => match session.open_assistant() {
                ChatItem::Assistant { thinking, .. } => {
                    thinking.push_str(&delta);
                    if !thinking.ends_with('\n') && delta.ends_with('\n') {
                        // keep the deltas verbatim
                    }
                }
                _ => {}
            },
            ChatEvent::AssistantDone => session.finish_assistant(),
            ChatEvent::ToolStart { id, name, arguments } => {
                session.finish_assistant();
                session.items.push(ChatItem::Tool { id, name, arguments, output: None, error: None });
            }
            ChatEvent::ToolDone { id, output, error } => {
                if let Some(ChatItem::Tool { output: out, error: err, .. }) = session.items.iter_mut().rev().find(|item| matches!(item, ChatItem::Tool { id: tool_id, .. } if *tool_id == id)) {
                    *out = Some(output);
                    *err = error;
                }
            }
            ChatEvent::AcpToolStart { id, title, status, detail } => {
                session.finish_assistant();
                let error = (status == "failed").then(|| "Tool call failed".to_string());
                session.items.push(ChatItem::Tool { id, name: title, arguments: detail.unwrap_or_default(), output: None, error });
            }
            ChatEvent::AcpToolUpdate { id, title, status, detail } => {
                if let Some(ChatItem::Tool { name, arguments, output, error, .. }) = session.items.iter_mut().rev().find(|item| matches!(item, ChatItem::Tool { id: tool_id, .. } if *tool_id == id)) {
                    if let Some(title) = title {
                        *name = title;
                    }
                    if let Some(detail) = detail {
                        *arguments = detail;
                    }
                    if let Some(status) = status {
                        match status.as_str() {
                            "completed" => {
                                if output.is_none() {
                                    *output = Some("Completed".into());
                                }
                            }
                            "failed" => *error = Some("Tool call failed".into()),
                            _ => {}
                        }
                    }
                }
            }
            ChatEvent::Edit { path, original, proposed } => {
                session.finish_assistant();
                let id = self.chat.next_item;
                self.chat.next_item += 1;
                if let Some(session) = self.chat.session_mut(session_id) {
                    session.items.push(ChatItem::Edit { id, path, original, proposed, state: EditState::Pending, error: None });
                }
            }
            ChatEvent::Error(message) => {
                session.finish_assistant();
                session.items.push(ChatItem::Error(message));
                persist = true;
            }
            ChatEvent::AcpDied(message) => {
                session.finish_assistant();
                if !cancelled {
                    session.items.push(ChatItem::Error(message));
                }
                persist = true;
            }
            ChatEvent::Permission { request_id, title, options } => {
                session.pending_input = true;
                session.items.push(ChatItem::Permission { request_id, title, options, resolved: None });
                persist = true;
            }
            ChatEvent::Finished { history } => {
                session.finish_assistant();
                if let Some(history) = history {
                    session.history = history;
                }
                session.updated = std::time::SystemTime::now();
                persist = true;
            }
        }
        if is_finished && self.chat.streaming == Some(session_id) {
            self.chat.streaming = None;
            self.chat.cancel = None;
        }
        if persist {
            self.chat_tasks_save();
        }
        self.chat.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn find_chat_edit(&self, session_id: u64, edit_id: u64) -> Option<(PathBuf, String, String)> {
        let session = self.chat.session(session_id)?;
        session.items.iter().find_map(|item| match item {
            ChatItem::Edit { id, path, original, proposed, .. } if *id == edit_id => Some((path.clone(), original.clone(), proposed.clone())),
            _ => None,
        })
    }

    fn find_chat_edit_anywhere(&self, edit_id: u64) -> Option<(u64, PathBuf, String, String)> {
        for session in &self.chat.sessions {
            for item in &session.items {
                if let ChatItem::Edit { id, path, original, proposed, .. } = item
                    && *id == edit_id
                {
                    return Some((session.id, path.clone(), original.clone(), proposed.clone()));
                }
            }
        }
        None
    }

    fn chat_edit_state(&self, session_id: u64, edit_id: u64) -> Option<EditState> {
        let session = self.chat.session(session_id)?;
        session.items.iter().find_map(|item| match item {
            ChatItem::Edit { id, state, .. } if *id == edit_id => Some(*state),
            _ => None,
        })
    }

    fn set_chat_edit_state(&mut self, session_id: u64, edit_id: u64, state: EditState, error: Option<String>) {
        if let Some(session) = self.chat.session_mut(session_id) {
            for item in session.items.iter_mut() {
                if let ChatItem::Edit { id, state: item_state, error: item_error, .. } = item
                    && *id == edit_id
                {
                    *item_state = state;
                    *item_error = error;
                    break;
                }
            }
        }
    }

    /// The preview model of `path` with `text`, replaced whole on each open (the native diff's modified side).
    fn set_chat_preview_model(&mut self, path: &Path, text: &str, cx: &mut Context<Self>) {
        match self.editors.model_mut(CHAT_EDIT_SCHEME, path) {
            Some(model) => {
                let end = document_end(&model.document().lines);
                drop(model.execute_edits(vec![(Position::new(0, 0), end, text.to_string(), true)], None, EditReason::ApplyEdits));
            }
            None => {
                let document = TextDocument::from_text(CHAT_EDIT_SCHEME, path, text, "utf8".into(), None, &self.languages, &self.settings.lock().unwrap());
                self.editors.open_model(document);
                self.editors_changed(cx);
            }
        }
    }

    pub(super) fn chat_view_edit_by_id(&mut self, edit_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, path, original, proposed)) = self.find_chat_edit_anywhere(edit_id) else { return };
        let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let modified_path = PathBuf::from(format!("/chat-edit-{edit_id}/{file_name}"));
        self.set_chat_preview_model(&modified_path, &proposed, cx);
        // Both sides of the diff read models the workbench holds: the original is the open editor's text or the
        // file as it is on disk now, the modified is the proposed text.
        let original_text = self
            .editors
            .model("file", &path)
            .map(|model| {
                let document = model.document();
                document.lines.join(document.eol)
            })
            .unwrap_or_else(|| std::fs::read_to_string(&path).unwrap_or(original.clone()));
        let original_path = PathBuf::from(format!("/chat-orig-{edit_id}/{file_name}"));
        self.set_chat_preview_model(&original_path, &original_text, cx);
        let original_side = Side { scheme: CHAT_EDIT_SCHEME.into(), path: original_path };
        let modified = Side { scheme: CHAT_EDIT_SCHEME.into(), path: modified_path };
        self.show_diff_editor(original_side, modified, Some(format!("{file_name} (Chat Edit)")), None, &json!({ "preserveFocus": true }), window, cx);
    }

    fn chat_accept_edit(&mut self, session_id: u64, edit_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_edit_state(session_id, edit_id) != Some(EditState::Pending) {
            return;
        }
        let Some((path, original, proposed)) = self.find_chat_edit(session_id, edit_id) else { return };
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current != original {
            self.set_chat_edit_state(session_id, edit_id, EditState::Failed, Some("The file changed after this edit was proposed. Ask again or view the diff to compare.".into()));
            cx.notify();
            return;
        }
        let dto = json!({
            "edits": [{
                "resource": uri_value("file", &path),
                "textEdit": { "range": Value::Null, "text": proposed }
            }]
        });
        cx.spawn_in(window, async move |workbench, cx| {
            let result = super::rename::apply_workspace_edit(&workbench, cx, &dto, Some("Chat Edit")).await;
            let _ = workbench.update(cx, |workbench, cx| {
                match result {
                    Ok(()) => workbench.set_chat_edit_state(session_id, edit_id, EditState::Accepted, None),
                    Err(error) => workbench.set_chat_edit_state(session_id, edit_id, EditState::Failed, Some(error)),
                }
                workbench.chat.scroll.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    fn chat_reject_edit(&mut self, session_id: u64, edit_id: u64, cx: &mut Context<Self>) {
        if self.chat_edit_state(session_id, edit_id) == Some(EditState::Pending) {
            self.set_chat_edit_state(session_id, edit_id, EditState::Rejected, None);
            cx.notify();
        }
    }

    fn chat_answer_permission(&mut self, session_id: u64, request_id: &Value, option_id: Option<&str>, label: &str, cx: &mut Context<Self>) {
        if let Ok(guard) = self.chat.acp_client.lock() {
            if let Some((_, _, client)) = guard.as_ref() {
                client.answer_permission(request_id.clone(), option_id);
            }
        }
        if let Some(session) = self.chat.session_mut(session_id) {
            for item in session.items.iter_mut().rev() {
                if let ChatItem::Permission { request_id: rid, resolved, .. } = item
                    && rid == request_id
                {
                    *resolved = Some(label.to_string());
                    break;
                }
            }
            session.pending_input = false;
        }
        self.chat_tasks_save();
        cx.notify();
    }

    fn chat_show_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.chat.config.clone();
        let catalogue = crate::ai::agents::load();
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select a model or agent".into());
        input.match_on_description = true;
        let mut items = Vec::new();
        let (_, active_chat_model) = crate::ai::services::chat_openai_settings(&config);
        for (index, model) in config.openai.models.iter().enumerate().take(900) {
            let current = config.provider == "openai" && !config.bindings.contains_key("chat") && active_chat_model == *model;
            let description = if current { "Built-in Chat · current" } else { "Built-in Chat" };
            items.push(Entry::Item(Item { handle: index as i64, label: model.clone(), description: Some(description.into()), detail: Some(config.openai.base_url.clone()), icon: Some("sparkle".into()), picked: current, ..Item::default() }));
        }
        if config.provider == "openai"
            && let Some((service, resolved)) = crate::ai::services::resolve_binding(&config, "chat")
        {
            items.push(Entry::Item(Item { handle: 900, label: resolved.model.clone(), description: Some(format!("{} · Built-in Chat · current", service.name)), detail: Some(service.base_url.clone()), icon: Some("sparkle".into()), picked: true, ..Item::default() }));
        }
        for (index, spec) in catalogue.iter().enumerate().take(1000) {
            let current = config.provider == "acp" && config.acp.agent == spec.id;
            let installed = crate::ai::agents::is_installed(spec);
            let mut description = if current { "Coding Agent · current".to_string() } else { "Coding Agent".to_string() };
            if let Some((service, resolved)) = crate::ai::services::resolve_binding(&config, &format!("agent/{}", spec.id)) {
                description.push_str(&format!(" · {} / {}", service.name, resolved.model));
            } else if !installed {
                description.push_str(" · not found on PATH");
            }
            items.push(Entry::Item(Item {
                handle: 3000 + index as i64,
                label: spec.name.clone(),
                description: Some(description),
                detail: Some(format!("{} · {}", spec.command_line(), spec.login_hint)),
                icon: Some(if installed { "robot".into() } else { "warning".into() }),
                picked: current,
                ..Item::default()
            }));
        }
        if config.acp.agent.trim().is_empty() && !config.acp.command.trim().is_empty() {
            let current = config.provider == "acp";
            items.push(Entry::Item(Item { handle: 1000, label: format!("ACP: {}", config.acp.command), description: Some(if current { "Agent Client Protocol · current".into() } else { "Agent Client Protocol".into() }), icon: Some("robot".into()), picked: current, ..Item::default() }));
        }
        let agents = self.ai_bridge.agents.clone();
        for (index, agent) in agents.iter().enumerate().take(1000) {
            let current = config.provider == format!("{}{}", crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX, agent.id);
            let description = if current { format!("Chat participant · {} · current", agent.extension) } else { format!("Chat participant · {}", agent.extension) };
            items.push(Entry::Item(Item { handle: 2000 + index as i64, label: agent.label.clone(), description: Some(description), icon: Some("comment-discussion".into()), picked: current, ..Item::default() }));
        }
        for (service_index, service) in config.services.iter().enumerate().take(100) {
            for (model_index, model) in service.models.iter().enumerate().take(1000) {
                if !model.enabled {
                    continue;
                }
                let chat_bound = config.bindings.get("chat").is_some_and(|selection| selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol);
                let agent_names: Vec<String> = config
                    .bindings
                    .iter()
                    .filter(|(key, selection)| key.starts_with("agent/") && selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol)
                    .map(|(key, _)| key.trim_start_matches("agent/").to_string())
                    .collect();
                let mut description = format!("{} · {}", service.name, model.protocol.label());
                if chat_bound {
                    description.push_str(" · Chat");
                }
                if !agent_names.is_empty() {
                    description.push_str(&format!(" · {}", agent_names.join(", ")));
                }
                let current = chat_bound || (config.provider == "acp" && agent_names.iter().any(|agent| *agent == config.acp.agent));
                items.push(Entry::Item(Item {
                    handle: 10000 + service_index as i64 * 1000 + model_index as i64,
                    label: model.id.clone(),
                    description: Some(description),
                    detail: Some(service.base_url.clone()),
                    icon: Some("settings-gear".into()),
                    picked: current,
                    ..Item::default()
                }));
            }
        }
        items.push(Entry::Item(Item { handle: 5004, label: "AI Settings…".into(), description: Some("Providers, models, bindings, built-in chat endpoint and coding agents".into()), icon: Some("settings-gear".into()), ..Item::default() }));
        input.set_items(items);
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(handle) = value.as_i64() else { return };
            match handle {
                900 => {}
                0..900 => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(model) = workbench.chat.config.openai.models.get(handle as usize).cloned() {
                            workbench.chat.config.openai.model = model;
                            workbench.chat.config.provider = "openai".into();
                            workbench.chat.config.bindings.remove("chat");
                            workbench.save_chat_config(cx);
                        }
                    });
                }
                1000 => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.chat.config.provider = "acp".into();
                        workbench.chat.config.acp.agent.clear();
                        workbench.save_chat_config(cx);
                    });
                }
                handle if (2000..3000).contains(&handle) => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(agent) = workbench.ai_bridge.agents.get((handle - 2000) as usize).cloned() {
                            workbench.chat.config.provider = format!("{}{}", crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX, agent.id);
                            workbench.save_chat_config(cx);
                        }
                    });
                }
                handle if (3000..4000).contains(&handle) => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(spec) = catalogue.get((handle - 3000) as usize) {
                            crate::ai::agents::select_agent(&mut workbench.chat.config, &spec.id);
                            workbench.chat.reset_acp_client();
                            workbench.save_chat_config(cx);
                        }
                    });
                }
                5004 => {
                    let _ = workbench.update_in(cx, |workbench, window, cx| workbench.open_ai_settings(window, cx));
                }
                handle if handle >= 10000 => {
                    let offset = (handle - 10000) as usize;
                    let service_index = offset / 1000;
                    let model_index = offset % 1000;
                    let message = workbench
                        .update_in(cx, |workbench, window, cx| {
                            let Some(service) = workbench.chat.config.services.get(service_index).cloned() else { return None };
                            let Some(model) = service.models.get(model_index).cloned() else { return None };
                            let selection = crate::ai::services::AiSelection { service_id: service.id.clone(), model: model.id.clone(), protocol: model.protocol, overrides: std::collections::BTreeMap::new() };
                            if model.protocol == crate::ai::services::AiProtocol::ChatCompletions {
                                workbench.chat.config.bindings.insert("chat".into(), selection);
                                workbench.chat.config.provider = "openai".into();
                                workbench.chat.reset_acp_client();
                                workbench.save_chat_config(cx);
                                return None;
                            }
                            // Non-chat protocols target a coding agent: prefer an agent already bound to this model, else the active agent when compatible.
                            let bound_agent = workbench
                                .chat
                                .config
                                .bindings
                                .iter()
                                .find(|(key, existing)| key.starts_with("agent/") && existing.service_id == service.id && existing.model == model.id && existing.protocol == model.protocol)
                                .map(|(key, _)| key.trim_start_matches("agent/").to_string());
                            if let Some(agent_id) = bound_agent
                                && let Some(spec) = crate::ai::agents::find(&agent_id)
                                && crate::ai::services::agent_accepts_protocol(spec.base_id(), model.protocol)
                            {
                                crate::ai::agents::select_agent(&mut workbench.chat.config, &agent_id);
                                workbench.chat.reset_acp_client();
                                workbench.save_chat_config(cx);
                                return None;
                            }
                            let active_agent = workbench.chat.config.acp.agent.trim().to_string();
                            if let Some(spec) = crate::ai::agents::find(&active_agent)
                                && crate::ai::services::agent_accepts_protocol(spec.base_id(), model.protocol)
                            {
                                workbench.chat.config.bindings.insert(format!("agent/{active_agent}"), selection);
                                crate::ai::agents::select_agent(&mut workbench.chat.config, &active_agent);
                                workbench.chat.reset_acp_client();
                                workbench.save_chat_config(cx);
                                return None;
                            }
                            workbench.open_ai_settings(window, cx);
                            Some(format!("{} cannot back Built-in Chat. Bind it to a compatible coding agent in AI Settings.", model.id))
                        })
                        .ok()
                        .flatten();
                    if let Some(message) = message {
                        let _ = workbench.update(cx, |workbench, _cx| workbench.notify_error(message));
                    }
                }
                _ => {}
            }
        })
        .detach();
    }

    pub(super) fn save_chat_config(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.chat.config.save() {
            self.notify_error(format!("Could not save AI settings: {error}"));
        }
        cx.notify();
    }

    fn chat_foreground(&self) -> gpui::Rgba {
        self.foreground_or("sideBar.foreground")
    }

    fn chat_muted(&self) -> gpui::Rgba {
        self.theme.color("descriptionForeground").unwrap_or_else(|| self.chat_foreground().opacity(0.7))
    }

    fn chat_icon_color(&self) -> gpui::Rgba {
        self.theme.color("icon.foreground").unwrap_or_else(|| self.chat_foreground())
    }

    fn chat_border(&self) -> gpui::Rgba {
        self.theme.color("chat.requestBorder").unwrap_or_else(|| self.chat_foreground().opacity(0.1))
    }

    /// chat.requestBubbleBackground: editorSelectionBackground at 40% (chatColors.ts).
    fn chat_bubble_background(&self) -> gpui::Rgba {
        self.theme.color("chat.requestBubbleBackground").unwrap_or_else(|| self.color("editor.selectionBackground").opacity(0.4))
    }

    /// The name beside a response: the provider model, the coding agent, or the extension chat participant.
    fn chat_respondent_label(&self) -> String {
        let provider = self.chat.config.provider.as_str();
        if provider == "acp" {
            let agent = self.chat.config.acp.agent.trim();
            if !agent.is_empty() {
                return crate::ai::agents::find(agent).map(|spec| spec.name).unwrap_or_else(|| agent.to_string());
            }
            let command = self.chat.config.acp.command.trim();
            if command.is_empty() { "ACP agent".into() } else { format!("ACP · {command}") }
        } else if let Some(id) = provider.strip_prefix(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX) {
            self.ai_bridge.agents.iter().find(|agent| agent.id == id).map(|agent| agent.label.clone()).unwrap_or_else(|| "Chat participant".into())
        } else {
            crate::ai::services::chat_model_label(&self.chat.config)
        }
    }

    fn chat_placeholder(&self) -> String {
        let provider = self.chat.config.provider.as_str();
        if provider == "acp" || provider.starts_with(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX) {
            format!("Chat with {}", self.chat_respondent_label())
        } else {
            self.chat.mode.description().to_string()
        }
    }

    /// The contents of the files attached through Add Context, appended to the next prompt.
    fn chat_attachments_context(&self) -> String {
        if self.chat.attachments.is_empty() {
            return String::new();
        }
        let root = workspace_root(self);
        let mut context = String::from("\n\n[Attached files]");
        for path in &self.chat.attachments {
            let label = relative_display_path(path, root.as_deref());
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    let language = path.extension().and_then(|extension| extension.to_str()).unwrap_or("");
                    let text: String = if text.len() > 60_000 { text.chars().take(60_000).collect() } else { text };
                    context.push_str(&format!("\n\n`{label}`:\n```{language}\n{text}\n```"));
                }
                Err(_) => context.push_str(&format!("\n\n`{label}`: (unreadable)")),
            }
        }
        context
    }

    fn chat_show_attach_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut paths: Vec<PathBuf> = Vec::new();
        let collect = |editors: &[crate::editor::OpenEditor], paths: &mut Vec<PathBuf>| {
            for editor in editors {
                let document = editor.document();
                if document.scheme == "file" && !paths.contains(&document.path) {
                    paths.push(document.path.clone());
                }
            }
        };
        collect(&self.editors.editors, &mut paths);
        for group in &self.editors.other_groups {
            collect(&group.editors, &mut paths);
        }
        if paths.is_empty() {
            self.notify_error("Open a file in the editor first to attach it as context.".to_string());
            return;
        }
        let root = workspace_root(self);
        let attachments = self.chat.attachments.clone();
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Add Context".into());
        let items = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let label = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string_lossy().into_owned());
                let description = relative_display_path(path, root.as_deref());
                let picked = attachments.contains(path);
                Entry::Item(Item { handle: index as i64, label, description: Some(description), icon: Some("file".into()), picked, ..Item::default() })
            })
            .collect();
        input.set_items(items);
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(handle) = value.as_i64() else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                if let Some(path) = paths.get(handle as usize) {
                    if let Some(position) = workbench.chat.attachments.iter().position(|attached| attached == path) {
                        workbench.chat.attachments.remove(position);
                    } else {
                        workbench.chat.attachments.push(path.clone());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The agent/mode picker of the chat input toolbar (ModePickerActionItem).
    fn chat_show_mode_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.chat.mode;
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Pick Agent".into());
        let items = ChatMode::ALL
            .iter()
            .enumerate()
            .map(|(index, mode)| Entry::Item(Item { handle: index as i64, label: mode.label().into(), description: Some(mode.description().into()), icon: Some(mode.icon().into()), picked: *mode == current, ..Item::default() }))
            .collect();
        input.set_items(items);
        if let Some(active) = ChatMode::ALL.iter().position(|mode| *mode == current) {
            input.set_active_items(&[active as i64]);
        }
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(handle) = value.as_i64() else { return };
            if let Some(mode) = ChatMode::ALL.get(handle as usize).copied() {
                let _ = workbench.update(cx, |workbench, cx| {
                    workbench.chat.mode = mode;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn chat_side_bar(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let foreground = self.chat_foreground();
        let title = self.side_bar_title_text("Agents".into()).child(self.chat_title_actions(cx));
        let empty = self.chat.active_session().is_none_or(|session| session.items.is_empty());
        let mut body = div().flex_1().min_h_0().w_full().max_w(px(950.)).mx_auto().flex().flex_col();
        if self.chat.show_tasks {
            body = body.child(self.chat_task_list(cx));
        } else if empty {
            body = body.child(self.chat_home(window, cx));
        } else {
            body = body.child(self.chat_session_header()).child(self.chat_messages(cx)).child(self.chat_composer(window, cx));
        }
        self.side_bar_frame().text_color(foreground).child(title).child(body)
    }

    /// OpenIDEA's docked New Agent Task page: the hint line above the composer, then where the task works.
    fn chat_home(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = self.chat_muted();
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .justify_end()
            .pb(px(2.))
            .child(div().px(px(16.)).pb(px(8.)).text_size(px(12.)).text_color(muted).child("What should the agent do?"))
            .child(self.chat_composer(window, cx))
            .child(self.chat_where_row(cx))
            .into_any_element()
    }

    fn chat_where_chip(&self, id: &'static str, label: String, icon: Option<&'static str>, selected: bool, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let foreground = self.chat_foreground();
        let muted = self.chat_muted();
        let hover = self.color("toolbar.hoverBackground");
        let selected_bg = self.theme.color("badge.background").unwrap_or_else(|| foreground.opacity(0.1));
        let color = if selected { foreground } else { muted };
        div()
            .id(id)
            .flex_none()
            .h(px(22.))
            .px(px(4.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .when(selected, |chip| chip.bg(selected_bg))
            .hover(move |style| style.bg(hover))
            .text_size(px(12.))
            .text_color(color)
            .when_some(icon, |chip, icon| chip.child(self.icon(icon, 14., 12., color)))
            .child(label)
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    /// The quiet line under the New Agent Task composer: the project folder, Local checkout / New worktree, and the base branch.
    fn chat_where_row(&self, cx: &mut Context<Self>) -> Div {
        let muted = self.chat_muted();
        let root = workspace_root(self);
        let folder = root.as_ref().and_then(|root| root.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "No folder".into());
        let is_agent = self.chat.config.provider == "acp" || self.chat.config.provider.starts_with(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX);
        let info = self.chat.repo.as_ref().map(|(_, info)| info.clone()).unwrap_or_default();
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(2.))
            .px(px(8.))
            .pt(px(2.))
            .flex_none()
            .text_size(px(12.))
            .text_color(muted)
            .child(div().flex().items_center().gap(px(4.)).h(px(22.)).px(px(2.)).child(self.icon("folder", 14., 12., muted)).child(folder));
        if is_agent && info.is_git {
            row = row
                .child(self.chat_where_chip("chat-where-local", "Local checkout".into(), None, !self.chat.new_worktree, cx, |workbench, _window, cx| {
                    workbench.chat.new_worktree = false;
                    cx.notify();
                }))
                .child(self.chat_where_chip("chat-where-worktree", "New worktree".into(), Some("git-branch"), self.chat.new_worktree, cx, |workbench, _window, cx| {
                    workbench.chat.new_worktree = true;
                    cx.notify();
                }));
            if self.chat.new_worktree {
                let base = self.chat.base_branch.clone().or_else(|| info.current.clone()).unwrap_or_else(|| "HEAD".into());
                row = row.child(self.chat_where_chip("chat-where-base", format!("Base: {base}"), Some("git-branch"), false, cx, |workbench, window, cx| workbench.chat_pick_base_branch(window, cx)));
            }
        } else if is_agent {
            row = row.child(self.chat_where_chip("chat-where-local", "Local checkout".into(), None, true, cx, |_workbench, _window, _cx| {}));
        }
        row
    }

    /// The docked bar above a task conversation (OpenIDEA's dockedBar title): task title and its worktree branch.
    fn chat_session_header(&self) -> Div {
        let muted = self.chat_muted();
        let foreground = self.chat_foreground();
        let Some(session) = self.chat.active_session() else { return div().flex_none(); };
        let mut bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(28.))
            .px(px(12.))
            .border_b_1()
            .border_color(self.chat_border())
            .child(self.icon("comment-discussion", 16., 13., muted))
            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(session.title.clone()));
        if let Some(branch) = &session.worktree_branch {
            bar = bar.child(div().flex_none().flex().items_center().gap(px(3.)).text_size(px(11.)).text_color(muted).child(self.icon("git-branch", 12., 11., muted)).child(branch.clone()));
        }
        bar
    }

    fn chat_icon_button(&self, id: &'static str, icon: &'static str, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let color = self.chat_icon_color();
        let hover = self.color("toolbar.hoverBackground");
        div()
            .id(id)
            .flex_none()
            .size(px(22.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(self.icon(icon, 22., 16., color))
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn chat_title_actions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .pr(px(4.))
            .child(self.chat_icon_button("chat-new-session", "add", cx, |workbench, window, cx| workbench.chat_new(window, cx)))
            .child(self.chat_icon_button("chat-session-history", "history", cx, |workbench, _window, cx| {
                workbench.chat.show_tasks = !workbench.chat.show_tasks;
                cx.notify();
            }))
            .child(self.chat_icon_button("chat-provider-settings", "settings-gear", cx, |workbench, window, cx| workbench.open_ai_settings(window, cx)))
            .child(self.chat_icon_button("chat-close-panel", "close", cx, |workbench, _window, cx| workbench.set_part_hidden(crate::workbench::layout::Part::AuxiliaryBar, true, cx)))
    }

    fn chat_messages(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(session) = self.chat.active_session() else { return div().flex_1().min_h_0().into_any_element(); };
        let mut column = div().flex().flex_col().w_full().pb(px(8.));
        for (index, item) in session.items.iter().enumerate() {
            column = column.child(self.chat_item_view(session, index, item, cx));
        }
        div().id("chat-messages").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.chat.scroll).child(column).into_any_element()
    }

    /// OpenIDEA's task list: the Agents tool window's sessions grouped by status (In Progress, Needs Input, Done).
    fn chat_task_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let foreground = self.chat_foreground();
        let muted = self.chat_muted();
        let hover = self.color("toolbar.hoverBackground");
        let link = self.color("textLink.foreground");
        let mut list = div().flex().flex_col().w_full();
        list = list.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(12.))
                .pt(px(8.))
                .pb(px(4.))
                .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child("Agent sessions"))
                .child(
                    div()
                        .id("chat-tasks-new")
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .h(px(22.))
                        .px(px(6.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .text_size(px(12.))
                        .text_color(link)
                        .child(self.icon("add", 14., 12., link))
                        .child("New Task")
                        .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_new(window, cx))),
                ),
        );
        let mut tasks: Vec<(usize, &ChatSession)> = self.chat.sessions.iter().enumerate().filter(|(_, session)| !session.items.is_empty()).collect();
        tasks.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
        let needs: Vec<(usize, &ChatSession)> = tasks.iter().copied().filter(|(_, session)| self.chat.streaming != Some(session.id) && task_needs_input(session)).collect();
        let failed: Vec<(usize, &ChatSession)> = tasks.iter().copied().filter(|(_, session)| self.chat.streaming != Some(session.id) && !task_needs_input(session) && task_failed(session)).collect();
        let running: Vec<(usize, &ChatSession)> = tasks.iter().copied().filter(|(_, session)| self.chat.streaming == Some(session.id)).collect();
        let stopped: Vec<(usize, &ChatSession)> = tasks.iter().copied().filter(|(_, session)| self.chat.streaming != Some(session.id) && !task_needs_input(session) && !task_failed(session) && session.stopped).collect();
        let ready: Vec<(usize, &ChatSession)> = tasks.iter().copied().filter(|(_, session)| self.chat.streaming != Some(session.id) && !task_needs_input(session) && !task_failed(session) && !session.stopped).collect();
        let has_tasks = !tasks.is_empty();
        // OpenIDEA's task groups in attention order: what waits for the user comes first.
        for (label, group, tone) in [("Needs Input", needs, "warning"), ("Failed", failed, "danger"), ("Running", running, "running"), ("Stopped", stopped, "stopped"), ("Ready to Review", ready, "ready")] {
            if group.is_empty() {
                continue;
            }
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(12.))
                    .pt(px(10.))
                    .pb(px(2.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child(label)
                    .child(div().font_weight(FontWeight::NORMAL).child(group.len().to_string())),
            );
            for (index, session) in group {
                let selected = self.chat.active == index && !self.chat.show_tasks;
                let urgent = matches!(tone, "warning" | "danger");
                let status_color = match tone {
                    "warning" => self.color("list.warningForeground"),
                    "danger" => self.color("errorForeground"),
                    "running" => self.foreground_or("icon.foreground"),
                    "stopped" => muted,
                    _ => self.theme.color("testing.iconPassed").unwrap_or(muted),
                };
                let status: AnyElement = match tone {
                    "warning" => self.icon("question", 16., 13., status_color).into_any_element(),
                    "danger" => self.icon("error", 16., 13., status_color).into_any_element(),
                    "running" => div().size(px(16.)).flex_none().flex().items_center().justify_center().child(self.badge_icon("loading~spin", 12., status_color)).into_any_element(),
                    "stopped" => self.icon("stop-circle", 16., 13., status_color).into_any_element(),
                    _ => self.icon("check", 16., 13., status_color).into_any_element(),
                };
                let mut info = div().flex_1().min_w_0().flex().flex_col().gap(px(1.)).child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.))
                        .text_color(foreground)
                        .when(urgent || tone == "running", |title| title.font_weight(FontWeight::SEMIBOLD))
                        .child(session.title.clone()),
                );
                if let Some(branch) = &session.worktree_branch {
                    info = info.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(muted)
                            .child(self.icon("git-branch", 12., 11., muted))
                            .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(branch.clone())),
                    );
                }
                let row = div()
                    .id(("chat-task", session.id as usize))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_h(px(30.))
                    .flex_none()
                    .py(px(3.))
                    .px(px(12.))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(hover))
                    .hover(move |style| style.bg(hover))
                    .child(status)
                    .child(info)
                    .child(div().flex_none().text_size(px(11.)).text_color(muted).child(task_age(session)))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| {
                        if index < workbench.chat.sessions.len() {
                            workbench.chat.active = index;
                            workbench.chat.show_tasks = false;
                            workbench.chat.scroll.scroll_to_bottom();
                            cx.notify();
                        }
                    }));
                list = list.child(row);
            }
        }        let body = if has_tasks {
            list.into_any_element()
        } else {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .pb(px(48.))
                .child(div().text_size(px(13.)).text_color(muted).child("No agent tasks yet"))
                .child(
                    div()
                        .id("chat-tasks-empty-new")
                        .cursor_pointer()
                        .text_size(px(13.))
                        .text_color(link)
                        .hover(move |style| style.opacity(0.8))
                        .child("New Task…")
                        .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_new(window, cx))),
                )
                .into_any_element()
        };
        div().id("chat-task-list").flex_1().min_h_0().overflow_y_scroll().child(body).into_any_element()
    }
    fn chat_item_view(&self, session: &ChatSession, index: usize, item: &ChatItem, cx: &mut Context<Self>) -> AnyElement {
        let session_id = session.id;
        match item {
            ChatItem::User { text } => {
                let foreground = self.chat_foreground();
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .w_full()
                    .px(px(16.))
                    .pt(px(8.))
                    .pb(px(2.))
                    .child(
                        div()
                            .max_w(relative(0.9))
                            .rounded(px(6.))
                            .bg(self.chat_bubble_background())
                            .px(px(12.))
                            .py(px(8.))
                            .text_size(px(13.))
                            .line_height(px(19.5))
                            .text_color(foreground)
                            .whitespace_normal()
                            .child(text.clone()),
                    )
                    .into_any_element()
            }
            ChatItem::Assistant { text, thinking, live } => {
                let foreground = self.chat_foreground();
                let muted = self.chat_muted();
                let items = &session.items;
                let continuation = response_has_prior_items(items, index);
                let ends = response_ends_at(items, index);
                let later_response = items[index + 1..].iter().any(|later| matches!(later, ChatItem::Assistant { .. }));
                let group: SharedString = format!("chat-response-{session_id}-{index}").into();
                let mut column = div()
                    .id(("chat-response", session_id as usize * 1000 + index))
                    .group(group.clone())
                    .flex()
                    .flex_col()
                    .w_full()
                    .px(px(16.))
                    .pt(px(if continuation { 0. } else { 10. }))
                    .pb(px(4.));
                if !continuation {
                    let provider = self.chat.config.provider.as_str();
                    let avatar_icon = if provider == "acp" || provider.starts_with(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX) { "robot" } else { "chat-sparkle" };
                    let avatar_bg = self.theme.color("chat.avatarBackground").unwrap_or_else(|| self.color("editorWidget.background"));
                    let avatar_fg = self.theme.color("chat.avatarForeground").unwrap_or(foreground);
                    column = column.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .mb(px(8.))
                            .child(
                                div()
                                    .size(px(24.))
                                    .flex_none()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(self.chat_border())
                                    .bg(avatar_bg)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(self.icon(avatar_icon, 24., 15., avatar_fg)),
                            )
                            .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(self.chat_respondent_label())),
                    );
                }
                if !thinking.trim().is_empty() {
                    let key = format!("thinking:{session_id}:{index}");
                    let expanded = self.chat.expanded.contains(&key);
                    let hover = self.color("toolbar.hoverBackground");
                    let mut thought_box = div().flex().flex_col().w_full().mb(px(8.)).child(
                        div()
                            .id(SharedString::from(key.clone()))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .h(px(20.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| {
                                let key = key.clone();
                                if !workbench.chat.expanded.remove(&key) {
                                    workbench.chat.expanded.insert(key);
                                }
                                cx.notify();
                            }))
                            .child(self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 16., 12., muted))
                            .child(div().text_size(px(12.)).text_color(muted).child("Thinking")),
                    );
                    if expanded {
                        let mut thought = div().flex().flex_col().gap(px(2.)).mt(px(2.)).ml(px(6.)).pl(px(10.)).border_l_1().border_color(self.chat_border());
                        for line in thinking.lines().take(80) {
                            thought = thought.child(div().text_size(px(12.)).line_height(px(18.)).text_color(muted).child(line.to_string()));
                        }
                        thought_box = thought_box.child(thought);
                    }
                    column = column.child(thought_box);
                }
                if !text.trim().is_empty() {
                    let trusted = Value::Bool(false);
                    let markdown = MarkdownString { value: text.as_str(), is_trusted: &trusted, support_theme_icons: false };
                    let blocks: Vec<Block> = parse(&markdown);
                    let style = MarkdownStyle {
                        font_size: 13.,
                        line_height: 19.5,
                        foreground,
                        link_foreground: self.color("textLink.foreground"),
                        action_handler: None,
                        code_foreground: Some(self.color("textPreformat.foreground")),
                        code_background: None,
                        selectable: false,
                        code_font: None,
                    };
                    column = column.child(self.markdown_blocks(&format!("chat-msg-{session_id}-{index}"), &blocks, style, "", cx));
                }
                if *live {
                    let spinner = div().size(px(16.)).flex_none().flex().items_center().justify_center().child(self.badge_icon("loading~spin", 12., muted));
                    column = column.child(div().flex().items_center().gap(px(6.)).mt(px(2.)).text_size(px(12.)).text_color(muted).child(spinner).child("Working..."));
                } else if ends && !text.trim().is_empty() {
                    let key = format!("{session_id}:{index}");
                    let feedback = self.chat.feedback.get(&key).copied().unwrap_or(0);
                    let icon_color = self.chat_icon_color();
                    let copy_text = text.clone();
                    let copy = self
                        .chat_footer_button(("chat-copy", session_id as usize * 1000 + index), "copy", false, icon_color, cx, move |_workbench, _window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        });
                    let up = self.chat_feedback_button(("chat-thumbs-up", session_id as usize * 1000 + index), "thumbsup", feedback == 1, key.clone(), 1, cx);
                    let down = self.chat_feedback_button(("chat-thumbs-down", session_id as usize * 1000 + index), "thumbsdown", feedback == -1, key, -1, cx);
                    let mut footer = div().flex().items_center().gap(px(4.)).mt(px(2.)).child(copy).child(up).child(down);
                    if later_response {
                        footer = footer.invisible().group_hover(group.clone(), |footer| footer.visible());
                    }
                    column = column.child(footer);
                }
                column.into_any_element()
            }
            ChatItem::Tool { id, name, arguments, output, error } => {
                let row_key = format!("tool:{session_id}:{id}");
                let expanded = self.chat.expanded.contains(&row_key);
                let failed = error.is_some();
                let running = output.is_none() && !failed;
                let muted = self.chat_muted();
                let error_color = self.color("errorForeground");
                let icon_color = if failed { error_color } else { muted };
                let status: AnyElement = if running {
                    self.badge_icon("loading~spin", 12., icon_color)
                } else {
                    self.icon(if failed { "error" } else { "check" }, 16., 12., icon_color).into_any_element()
                };
                let (title, detail) = tool_display(name, arguments);
                let hover = self.color("toolbar.hoverBackground");
                let toggle_key = row_key.clone();
                let mut column = div()
                    .relative()
                    .w_full()
                    .px(px(16.))
                    .py(px(3.))
                    .child(div().absolute().left(px(16.)).top(px(6.)).child(status))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pl(px(24.))
                            .child(
                                div()
                                    .id(SharedString::from(row_key))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .min_h(px(22.))
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(hover))
                                    .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| {
                                        let key = toggle_key.clone();
                                        if !workbench.chat.expanded.remove(&key) {
                                            workbench.chat.expanded.insert(key);
                                        }
                                        cx.notify();
                                    }))
                                    .child(div().flex_none().text_size(px(13.)).text_color(if failed { error_color } else { muted }).child(title))
                                    .when(!detail.is_empty(), |row| row.child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(12.)).text_color(muted).child(detail)))
                                    .child(self.icon(if expanded { "chevron-down" } else { "chevron-right" }, 16., 12., muted).flex_none()),
                            ),
                    );
                if expanded {
                    let body_text = match (error, output) {
                        (Some(error), _) => Some(error.clone()),
                        (None, Some(output)) if !output.trim().is_empty() => Some(output.clone()),
                        _ => None,
                    };
                    if let Some(output) = body_text {
                        let is_error = error.is_some();
                        column = column.child(
                            div().w_full().pl(px(24.)).mt(px(4.)).mb(px(6.)).child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(self.chat_border())
                                    .bg(self.color("editor.background"))
                                    .child(
                                        div()
                                            .px(px(12.))
                                            .py(px(8.))
                                            .bg(self.color("editorWidget.background"))
                                            .border_b_1()
                                            .border_color(self.chat_border())
                                            .text_size(px(13.))
                                            .text_color(if is_error { error_color } else { self.chat_foreground() })
                                            .child(if is_error { "Error" } else { "Output" }),
                                    )
                                    .child(self.chat_code_block(&output, self.chat_foreground())),
                            ),
                        );
                    }
                }
                column.into_any_element()
            }
            ChatItem::Edit { id, path, original, proposed, state, error } => {
                let edit_id = *id;
                let foreground = self.chat_foreground();
                let muted = self.chat_muted();
                let border = self.chat_border();
                let error_color = self.color("errorForeground");
                let relative = relative_display_path(path, workspace_root(self).as_deref());
                let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| relative.clone());
                let (added, removed) = line_change_counts(original, proposed);
                let state_color = match state {
                    EditState::Pending | EditState::Rejected => muted,
                    EditState::Accepted => self.theme.color("testing.iconPassed").unwrap_or_else(|| self.color("textLink.foreground")),
                    EditState::Failed => error_color,
                };
                let added_color = self.theme.color("chat.linesAddedForeground").unwrap_or_else(|| self.theme.color("testing.iconPassed").unwrap_or_else(|| self.color("textLink.foreground")));
                let removed_color = self.theme.color("chat.linesRemovedForeground").unwrap_or_else(|| error_color);
                let hover = self.color("toolbar.hoverBackground");
                let summary = div()
                    .id(("chat-edit-view", edit_id as usize))
                    .w_full()
                    .overflow_hidden()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| workbench.chat_view_edit_by_id(edit_id, window, cx)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(10.))
                            .py(px(8.))
                            .child(self.icon("file", 16., 16., foreground))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(1.))
                                    .child(div().text_size(px(13.)).text_color(foreground).overflow_hidden().whitespace_nowrap().text_ellipsis().child(file_name))
                                    .child(div().text_size(px(11.)).text_color(muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(relative.clone())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_none()
                                    .text_size(px(12.))
                                    .child(div().text_color(added_color).child(format!("+{added}")))
                                    .child(div().text_color(removed_color).child(format!("-{removed}"))),
                            ),
                    );
                let mut card = div().flex().flex_col().gap(px(8.)).w_full().child(summary);
                if *state == EditState::Pending {
                    let accept = self.chat_button(("chat-edit-accept", edit_id as usize), "Accept".into(), None, true, cx, move |workbench, window, cx| workbench.chat_accept_edit(session_id, edit_id, window, cx));
                    let reject = self.chat_button(("chat-edit-reject", edit_id as usize), "Reject".into(), None, false, cx, move |workbench, _window, cx| workbench.chat_reject_edit(session_id, edit_id, cx));
                    let view = self.chat_button(("chat-edit-diff", edit_id as usize), "View Diff".into(), Some("diff"), false, cx, move |workbench, window, cx| workbench.chat_view_edit_by_id(edit_id, window, cx));
                    card = card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .flex_wrap()
                            .child(div().flex().items_center().gap(px(8.)).child(accept).child(reject))
                            .child(view),
                    );
                }
                if let Some(error) = error {
                    card = card.child(div().text_size(px(12.)).line_height(px(18.)).text_color(error_color).whitespace_normal().child(error.clone()));
                }
                let gutter_icon = if *state == EditState::Failed { "error" } else { "edit" };
                let gutter_color = if *state == EditState::Failed { error_color } else { muted };
                div()
                    .relative()
                    .w_full()
                    .px(px(16.))
                    .py(px(6.))
                    .child(div().absolute().left(px(16.)).top(px(11.)).child(self.icon(gutter_icon, 16., 12., gutter_color)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pl(px(24.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .mb(px(4.))
                                    .child(div().flex_1().min_w_0().text_size(px(13.)).text_color(muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(format!("Edit {relative}")))
                                    .when(*state != EditState::Pending, |row| row.child(div().flex_none().text_size(px(12.)).text_color(state_color).child(state.label()))),
                            )
                            .child(card),
                    )
                    .into_any_element()
            }
            ChatItem::Error(message) => {
                let error_color = self.color("errorForeground");
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .w_full()
                    .px(px(16.))
                    .py(px(6.))
                    .child(self.icon("error", 16., 14., error_color))
                    .child(div().flex_1().min_w_0().text_size(px(13.)).line_height(px(19.5)).text_color(error_color).whitespace_normal().child(message.clone()))
                    .into_any_element()
            }
            ChatItem::Permission { request_id, title, options, resolved } => {
                let foreground = self.chat_foreground();
                let muted = self.chat_muted();
                let border = self.chat_border();
                let mut column = div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .px(px(16.))
                    .py(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .mb(px(4.))
                            .text_size(px(13.))
                            .text_color(muted)
                            .child(self.icon("shield", 16., 12., muted))
                            .child("Permission requested"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .w_full()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(border)
                            .px(px(10.))
                            .py(px(8.))
                            .child(div().text_size(px(13.)).text_color(foreground).whitespace_normal().child(title.clone()))
                            .when_some(resolved.clone(), |card, resolved| card.child(div().text_size(px(12.)).text_color(muted).child(format!("Answered: {resolved}")))),
                    );
                if resolved.is_none() {
                    let mut row = div().flex().items_center().gap(px(8.)).flex_wrap();
                    for (option_index, option) in options.iter().enumerate() {
                        let primary = option.kind.starts_with("allow");
                        let option_id = option.id.clone();
                        let option_label = option.name.clone();
                        let request = request_id.clone();
                        let button = self.chat_button(("chat-permission", index * 31 + option_index), option.name.clone().into(), None, primary, cx, move |workbench, _window, cx| {
                            workbench.chat_answer_permission(session_id, &request, Some(&option_id), &option_label, cx);
                        });
                        row = row.child(button);
                    }
                    let request = request_id.clone();
                    let cancel = self.chat_button(("chat-permission-cancel", index), "Cancel".into(), None, false, cx, move |workbench, _window, cx| {
                        workbench.chat_answer_permission(session_id, &request, None, "Cancelled", cx);
                    });
                    column = column.child(div().flex().items_center().gap(px(8.)).flex_wrap().child(row).child(cancel));
                }
                column.into_any_element()
            }
        }
    }

    fn chat_code_block(&self, output: &str, color: gpui::Rgba) -> Div {
        let lines: Vec<&str> = output.lines().collect();
        let shown = lines.len().min(MAX_TOOL_OUTPUT_LINES);
        let mut block = div().flex().flex_col().gap(px(1.)).w_full().px(px(12.)).py(px(10.)).font_family("Menlo").text_size(px(12.)).line_height(px(18.)).text_color(color);
        for line in &lines[..shown] {
            block = block.child(div().w_full().whitespace_normal().child(line.to_string()));
        }
        if lines.len() > shown {
            block = block.child(div().opacity(0.7).italic().child(format!("… {} more lines", lines.len() - shown)));
        }
        block
    }

    /// A `.monaco-text-button`: 4px 8px padding, 4px radius, 12px text (button.css).
    fn chat_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: SharedString,
        icon: Option<&'static str>,
        primary: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
    ) -> Stateful<Div> {
        let foreground = if primary {
            self.theme.color("button.foreground").unwrap_or_else(|| self.chat_foreground())
        } else {
            self.theme.color("button.secondaryForeground").unwrap_or_else(|| self.chat_foreground())
        };
        let (background, hover) = if primary {
            (self.color("button.background"), self.color("button.hoverBackground"))
        } else {
            (self.color("button.secondaryBackground"), self.color("button.secondaryHoverBackground"))
        };
        let mut button = div()
            .id(id)
            .h(px(26.))
            .px(px(9.))
            .rounded(px(4.))
            .border_1()
            .border_color(transparent_black())
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .flex_none()
            .cursor_pointer()
            .bg(background)
            .text_color(foreground)
            .text_size(px(12.))
            .line_height(px(16.))
            .hover(move |style| style.bg(hover));
        if let Some(icon) = icon {
            button = button.child(self.icon(icon, 14., 13., foreground));
        }
        button.child(label).on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn chat_footer_button(
        &self,
        id: impl Into<gpui::ElementId>,
        icon: &'static str,
        active: bool,
        color: gpui::Rgba,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
    ) -> Stateful<Div> {
        let hover = self.color("toolbar.hoverBackground");
        let tint = if active { self.color("textLink.foreground") } else { color };
        div()
            .id(id)
            .size(px(22.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(self.icon(icon, 22., 14., tint))
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn chat_feedback_button(
        &self,
        id: impl Into<gpui::ElementId>,
        icon: &'static str,
        active: bool,
        key: String,
        value: i8,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let color = self.chat_icon_color();
        self.chat_footer_button(id, icon, active, color, cx, move |workbench, _window, cx| {
            let key = key.clone();
            if workbench.chat.feedback.get(&key).copied() == Some(value) {
                workbench.chat.feedback.remove(&key);
            } else {
                workbench.chat.feedback.insert(key, value);
            }
            cx.notify();
        })
    }

    fn chat_composer(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let foreground = self.chat_foreground();
        let icon_color = self.chat_icon_color();
        let muted = self.chat_muted();
        let focused = self.input_focus(InputId::Chat).is_focused(window);
        let border = if focused { self.color("focusBorder") } else { self.color("input.border") };
        let lines = self.chat.composer.value.lines().count().max(1);
        let input_height = 26. + (lines.saturating_sub(1).min(5)) as f32 * 19.;
        let streaming = self.chat.is_streaming();
        let empty = self.chat.composer.value.trim().is_empty();
        let hover = self.color("toolbar.hoverBackground");

        let mut attachments = div().flex().flex_wrap().gap(px(4.)).mt(px(6.));
        for (attach_index, path) in self.chat.attachments.iter().enumerate() {
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string_lossy().into_owned());
            let path_for_remove = path.clone();
            attachments = attachments.child(
                div()
                    .h(px(18.))
                    .max_w_full()
                    .overflow_hidden()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(self.chat_border())
                    .pl(px(4.))
                    .pr(px(1.))
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .child(self.icon("file", 12., 11., muted))
                    .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.)).line_height(px(16.)).text_color(foreground).child(name))
                    .child(
                        div()
                            .id(("chat-attachment-remove", attach_index))
                            .flex_none()
                            .size(px(16.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| {
                                let path = path_for_remove.clone();
                                workbench.chat.attachments.retain(|attached| *attached != path);
                                cx.notify();
                            }))
                            .child(self.icon("close", 16., 10., muted)),
                    ),
            );
        }

        let attach_button = div()
            .id("chat-attach-context")
            .flex_none()
            .size(px(22.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_show_attach_picker(window, cx)))
            .child(self.icon("add", 22., 14., icon_color));
        let mut left_toolbar = div().flex().items_center().gap(px(4.)).flex_1().min_w_0().overflow_hidden().child(attach_button);

        let show_mode = self.chat.config.provider == "openai";
        if show_mode {
            let mode = self.chat.mode;
            left_toolbar = left_toolbar.child(
                div()
                    .id("chat-mode-chip")
                    .flex_none()
                    .h(px(22.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_show_mode_picker(window, cx)))
                    .when(mode == ChatMode::Ask, |chip| chip.child(self.icon("question", 16., 12., icon_color)).child(div().w(px(4.))))
                    .child(div().text_size(px(13.)).text_color(icon_color).child(mode.label()))
                    .child(self.icon("chevron-down", 16., 12., icon_color).ml(px(4.)).opacity(0.75)),
            );
        }

        let provider = self.chat_respondent_label();
        let provider_is_agent = self.chat.config.provider == "acp" || self.chat.config.provider.starts_with(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX);
        let mut model_chip = div()
            .id("chat-model-chip")
            .flex_none()
            .max_w(px(220.))
            .min_w_0()
            .h(px(22.))
            .px(px(6.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_show_model_picker(window, cx)));
        if provider_is_agent {
            model_chip = model_chip.child(self.icon("robot", 16., 12., icon_color)).child(div().w(px(4.)));
        }
        model_chip = model_chip
            .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(13.)).text_color(icon_color).child(provider))
            .child(self.icon("chevron-down", 16., 12., icon_color).ml(px(4.)).opacity(0.75));
        left_toolbar = left_toolbar.child(model_chip);

        let execute = if streaming {
            let foreground = self.chat_foreground();
            div()
                .id("chat-stop")
                .flex_none()
                .size(px(22.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(|workbench, _: &ClickEvent, _window, cx| workbench.chat_stop(cx)))
                .child(self.icon("stop-circle", 22., 16., foreground))
        } else if empty {
            div()
                .id("chat-send")
                .flex_none()
                .size(px(22.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .child(self.icon("arrow-up", 22., 14., self.color("disabledForeground")))
        } else {
            let button_foreground = self.theme.color("button.foreground").unwrap_or_else(|| self.chat_foreground());
            let button_hover = self.color("button.hoverBackground");
            div()
                .id("chat-send")
                .flex_none()
                .size(px(22.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(self.color("button.background"))
                .hover(move |style| style.bg(button_hover))
                .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_submit(window, cx)))
                .child(self.icon("arrow-up", 22., 14., button_foreground))
        };

        let placeholder = self.chat_placeholder();
        div()
            .flex_none()
            .w_full()
            .px(px(12.))
            .pt(px(4.))
            .pb(px(8.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .overflow_hidden()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .px(px(6.))
                    .pb(px(6.))
                    .when(!self.chat.attachments.is_empty(), |container| container.child(attachments))
                    .child(
                        div()
                            .w_full()
                            .h(px(input_height))
                            .pl(px(4.))
                            .pt(px(4.))
                            .child(self.input_text(InputId::Chat, InputLook { password: false, placeholder: Some(placeholder), focused }, cx)),
                    )
                    .child(div().flex().items_center().gap(px(2.)).mt(px(4.)).child(left_toolbar).child(execute)),
            )
    }
}

/// Whether the item at `index` continues a response that already started in this turn (so it gets no second avatar).
fn response_has_prior_items(items: &[ChatItem], index: usize) -> bool {
    for item in items[..index].iter().rev() {
        match item {
            ChatItem::User { .. } | ChatItem::Error(_) | ChatItem::Permission { .. } => return false,
            ChatItem::Assistant { .. } | ChatItem::Tool { .. } | ChatItem::Edit { .. } => return true,
        }
    }
    false
}

/// Whether no more assistant content follows this item in the same turn: the response's footer goes here.
fn response_ends_at(items: &[ChatItem], index: usize) -> bool {
    !items[index + 1..].iter().any(|item| matches!(item, ChatItem::Assistant { .. } | ChatItem::Tool { .. } | ChatItem::Edit { .. }))
}

/// Added and removed line counts between two versions: common prefix and suffix are trimmed first.
fn line_change_counts(original: &str, proposed: &str) -> (usize, usize) {
    let old: Vec<&str> = original.lines().collect();
    let new: Vec<&str> = proposed.lines().collect();
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix && suffix < new.len() - prefix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    (new.len() - prefix - suffix, old.len() - prefix - suffix)
}

/// A tool invocation's title and one-line detail: built-in tools read as phrases, MCP and ACP tools keep their name/title.
fn tool_display(name: &str, arguments: &str) -> (String, String) {
    let parsed = serde_json::from_str::<Value>(arguments).ok();
    let field = |key: &str| parsed.as_ref().and_then(|value| value.get(key)).and_then(Value::as_str).map(str::to_owned);
    match name {
        "read_file" => ("Read file".into(), field("path").unwrap_or_else(|| tool_summary(arguments))),
        "list_files" => ("List files".into(), field("path").unwrap_or_default()),
        "search_files" => ("Search files".into(), field("query").or_else(|| field("pattern")).unwrap_or_else(|| tool_summary(arguments))),
        "propose_file_edit" => ("Edit file".into(), field("path").unwrap_or_default()),
        other => {
            let title = if other.starts_with("mcp__") { other.rsplit("__").next().unwrap_or(other).to_string() } else { other.to_string() };
            let detail = field("path").or_else(|| field("query")).unwrap_or_else(|| tool_summary(arguments));
            (title, detail)
        }
    }
}
fn tool_summary(arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let single_line: String = trimmed.chars().map(|ch| if ch == '\n' { ' ' } else { ch }).collect();
    single_line.chars().take(90).collect()
}

fn relative_display_path(path: &Path, root: Option<&Path>) -> String {
    root.filter(|root| path.starts_with(root)).and_then(|root| path.strip_prefix(root).ok()).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// Splits an agent command line into the program and its arguments, honoring quotes.
/// A task waits for the user when its last event is a permission request (OpenIDEA's "Needs Input" group).
fn task_needs_input(session: &ChatSession) -> bool {
    if session.pending_input {
        return true;
    }
    session.items.iter().rev().find_map(|item| match item {
        ChatItem::Permission { resolved, .. } => Some(resolved.is_none()),
        ChatItem::Assistant { .. } | ChatItem::Error { .. } => Some(false),
        _ => None,
    }).unwrap_or(false)
}

/// A task failed when its last consequential event is an error (OpenIDEA's "Failed" group).
fn task_failed(session: &ChatSession) -> bool {
    session.items.iter().rev().find_map(|item| match item {
        ChatItem::Error(_) => Some(true),
        ChatItem::Assistant { .. } => Some(false),
        _ => None,
    }).unwrap_or(false)
}

/// The task's age in the task list: minutes, hours or days since its last update.
fn task_age(session: &ChatSession) -> String {
    let seconds = std::time::SystemTime::now().duration_since(session.updated).map(|d| d.as_secs()).unwrap_or(0);
    if seconds < 60 {
        "now".into()
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

#[cfg(test)]
pub fn split_command_line(input: &str) -> (String, Vec<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    match parts.split_first() {
        Some((command, args)) => (command.clone(), args.to_vec()),
        None => (String::new(), Vec::new()),
    }
}

fn run_openai_turn(config: AiConfig, root: Option<PathBuf>, context: String, history: Vec<Value>, prompt: String, mode: ChatMode, mcp: Arc<McpManager>, cancel: CancelHandle, tx: UnboundedSender<ChatEvent>) {
    let model = if config.openai.model.trim().is_empty() { "gpt-4o-mini".to_string() } else { config.openai.model.clone() };
    let mut messages: Vec<Value> = Vec::new();
    messages.push(json!({ "role": "system", "content": system_prompt(root.as_deref(), mode) }));
    for message in history {
        if message["role"] != "system" {
            messages.push(message);
        }
    }
    let user_content = if context.is_empty() { prompt } else { format!("{prompt}{context}") };
    messages.push(json!({ "role": "user", "content": user_content }));

    let (mcp_tools, tools): (Vec<McpTool>, Vec<Value>) = if mode == ChatMode::Agent {
        let mcp_tools: Vec<McpTool> = mcp.list_tools();
        let mut tools = crate::ai::tools::builtin_tools();
        for tool in &mcp_tools {
            let description = if tool.description.is_empty() { format!("MCP tool {} from server {}", tool.name, tool.server) } else { format!("[MCP: {}] {}", tool.server, tool.description) };
            tools.push(crate::ai::openai::tool_schema(&tool.exposed_name, &description, tool.input_schema.clone()));
        }
        (mcp_tools, tools)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut rounds = 0usize;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let mut content = String::new();
        let tx_stream = tx.clone();
        let result = crate::ai::openai::stream_chat(&config.openai, &model, &messages, &tools, &cancel, |event| {
            let chat_event = match event {
                StreamEvent::Content(text) => {
                    content.push_str(&text);
                    ChatEvent::Content(text)
                }
                StreamEvent::Thinking(text) => ChatEvent::Thinking(text),
                StreamEvent::Error(message) => ChatEvent::Error(message),
            };
            let _ = tx_stream.unbounded_send(chat_event);
        });
        match result {
            Ok(calls) => {
                let calls: Vec<ToolCall> = calls.into_iter().filter(|call| !call.name.trim().is_empty()).collect();
                let mut assistant = json!({ "role": "assistant", "content": content });
                if !calls.is_empty() {
                    let encoded: Vec<Value> = calls
                        .iter()
                        .enumerate()
                        .map(|(index, call)| {
                            let id = if call.id.is_empty() { format!("call_{rounds}_{index}") } else { call.id.clone() };
                            json!({ "id": id, "type": "function", "function": { "name": call.name, "arguments": call.arguments } })
                        })
                        .collect();
                    assistant["tool_calls"] = Value::Array(encoded);
                }
                messages.push(assistant);
                if calls.is_empty() || cancel.is_cancelled() {
                    break;
                }
                let _ = tx.unbounded_send(ChatEvent::AssistantDone);
                for (index, call) in calls.iter().enumerate() {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let id = if call.id.is_empty() { format!("call_{rounds}_{index}") } else { call.id.clone() };
                    let _ = tx.unbounded_send(ChatEvent::ToolStart { id: id.clone(), name: call.name.clone(), arguments: call.arguments.clone() });
                    let args = crate::ai::tools::parse_arguments(&call.arguments);
                    let outcome = match mcp_tools.iter().find(|tool| tool.exposed_name == call.name) {
                        Some(tool) => mcp.call_tool(&tool.exposed_name, args).map(|output| crate::ai::tools::ToolOutcome { output, edit: None }),
                        None => crate::ai::tools::execute_builtin(&call.name, &call.arguments, root.as_deref()),
                    };
                    match outcome {
                        Ok(outcome) => {
                            if let Some(edit) = outcome.edit {
                                let _ = tx.unbounded_send(ChatEvent::Edit { path: edit.path, original: edit.original, proposed: edit.proposed });
                            }
                            let _ = tx.unbounded_send(ChatEvent::ToolDone { id: id.clone(), output: outcome.output.clone(), error: None });
                            messages.push(json!({ "role": "tool", "tool_call_id": id, "content": outcome.output }));
                        }
                        Err(error) => {
                            let _ = tx.unbounded_send(ChatEvent::ToolDone { id: id.clone(), output: String::new(), error: Some(error.clone()) });
                            messages.push(json!({ "role": "tool", "tool_call_id": id, "content": format!("Error: {error}") }));
                        }
                    }
                }
            }
            Err(error) => {
                let _ = tx.unbounded_send(ChatEvent::Error(error));
                break;
            }
        }
        rounds += 1;
        if rounds >= 16 {
            let _ = tx.unbounded_send(ChatEvent::Error("Stopped after 16 tool rounds to avoid an endless loop.".into()));
            break;
        }
    }
    let stored: Vec<Value> = messages.into_iter().filter(|message| message["role"] != "system").collect();
    let _ = tx.unbounded_send(ChatEvent::Finished { history: Some(stored) });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_splits_quoted_arguments() {
        assert_eq!(split_command_line("npx @zed-industries/claude-code-acp"), ("npx".into(), vec!["@zed-industries/claude-code-acp".into()]));
        assert_eq!(split_command_line("\"C:\\Program Files\\agent.exe\" --flag 'two words'"), ("C:\\Program Files\\agent.exe".into(), vec!["--flag".into(), "two words".into()]));
        assert_eq!(split_command_line("   "), (String::new(), Vec::new()));
    }

    #[test]
    fn relative_paths_are_forward_slashed() {
        let root = Path::new("C:\\work\\proj");
        assert_eq!(relative_display_path(Path::new("C:\\work\\proj\\src\\main.rs"), Some(root)), "src/main.rs");
        assert_eq!(relative_display_path(Path::new("D:\\other\\file.txt"), Some(root)), "D:/other/file.txt");
    }

    #[test]
    fn tool_summaries_collapse_newlines() {
        assert_eq!(tool_summary("{\n  \"path\": \"src/main.rs\"\n}"), "{   \"path\": \"src/main.rs\" }");
        assert_eq!(tool_summary("   "), "");
    }
}