//! The built-in AI chat side bar view: sessions, streaming assistant messages rendered as markdown, tool cards,
//! native diff edit proposals with Accept/Reject, ACP permission prompts and a multiline composer. Background work
//! runs on std threads (or the ACP agent process) and streams `ChatEvent`s back to the GPUI foreground.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, ScrollHandle, Stateful, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px};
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
}

impl ChatSession {
    fn new(id: u64) -> Self {
        ChatSession { id, title: NEW_CHAT_TITLE.into(), items: Vec::new(), history: Vec::new() }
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
    acp_client: Arc<Mutex<Option<Arc<AcpClient>>>>,
    pub scroll: ScrollHandle,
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

fn system_prompt(root: Option<&Path>) -> String {
    let root_line = root.map(|root| format!("The workspace root is {}.", root.display())).unwrap_or_else(|| "No workspace folder is open.".to_string());
    format!(
        "You are RSCode's built-in AI coding assistant, working inside the user's editor. {root_line}\n\
         Use read_file, list_files and search_files to inspect the project before answering questions about code. \
         When the user asks for a code change, call propose_file_edit with the complete new contents of the file. \
         The change opens as a native diff that the user accepts or rejects; you do not apply edits directly and must not claim an edit is applied until the user accepts it. \
         Prefer small, focused edits. Format answers as concise Markdown and put file paths in backticks."
    )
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
        };
        view.push_session();
        view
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

    pub fn provider_label(&self) -> String {
        if self.config.provider == "acp" {
            let command = self.config.acp.command.trim();
            if command.is_empty() { "ACP agent".into() } else { format!("ACP · {command}") }
        } else {
            self.config.openai.model.clone()
        }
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
            workbench.chat_configure_provider(window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.chat.configureAcp", |workbench, _, window, cx| {
            workbench.chat_configure_acp(window, cx);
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
        self.show_view_container(CHAT_CONTAINER, cx);
        window.focus(&self.chat.focus, cx);
        self.blink_caret(InputId::Chat, window, cx);
        self.chat.scroll.scroll_to_bottom();
        cx.notify();
    }

    pub(super) fn chat_new(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.chat_stop(cx);
        *self.chat.acp_client.lock().unwrap() = None;
        self.chat.composer = InputBox::default();
        self.chat.view.reset();
        self.chat.push_session();
        cx.notify();
    }

    pub(super) fn chat_clear(&mut self, cx: &mut Context<Self>) {
        self.chat_stop(cx);
        if let Some(session) = self.chat.sessions.get_mut(self.chat.active) {
            session.items.clear();
            session.history.clear();
            session.title = NEW_CHAT_TITLE.into();
        }
        cx.notify();
    }

    pub(super) fn chat_stop(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.chat.cancel.take() {
            cancel.cancel();
        }
        if let Ok(mut guard) = self.chat.acp_client.lock() {
            if let Some(client) = guard.take() {
                client.cancel_turn();
            }
        }
        if let Some(session_id) = self.chat.streaming.take() {
            self.ai_bridge.agent_requests.retain(|_, owner| *owner != session_id);
            if let Some(session) = self.chat.session_mut(session_id) {
                session.finish_assistant();
            }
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
        self.chat.composer = InputBox::default();
        self.chat.view.reset();
        if let Some(session) = self.chat.session_mut(session_id) {
            if session.title == NEW_CHAT_TITLE {
                let title: String = text.lines().next().unwrap_or_default().trim().chars().take(42).collect();
                if !title.is_empty() {
                    session.title = if text.chars().count() > 42 { format!("{title}…") } else { title };
                }
            }
            session.items.push(ChatItem::User { text: text.clone() });
        }
        self.chat.scroll.scroll_to_bottom();
        cx.notify();
        self.begin_chat_turn(session_id, text, cx);
    }

    fn begin_chat_turn(&mut self, session_id: u64, text: String, cx: &mut Context<Self>) {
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
            let root = workspace_root(self).or_else(|| std::env::current_dir().ok()).unwrap_or_else(crate::ai::config::home_dir);
            let slot = self.chat.acp_client.clone();
            let tx_thread = tx.clone();
            let events_tx = tx.clone();
            let events = Arc::new(move |event: AcpEvent| {
                let _ = events_tx.unbounded_send(ChatEvent::from_acp(event));
            });
            std::thread::spawn(move || {
                let result = (|| -> Result<(), String> {
                    let client = {
                        let mut guard = slot.lock().unwrap();
                        match guard.as_ref().filter(|client| !client.is_closed()) {
                            Some(client) => client.clone(),
                            None => {
                                let client = AcpClient::spawn(&config.acp, &root, events, cancel.clone())?;
                                *guard = Some(client.clone());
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
            let config = self.chat.config.clone();
            let root = workspace_root(self);
            let context = self.chat_active_file_context();
            let history = self.chat.session(session_id).map(|session| session.history.clone()).unwrap_or_default();
            let mcp = self.ensure_mcp();
            std::thread::spawn(move || run_openai_turn(config, root, context, history, text, mcp, cancel, tx));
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
        let Some(session) = self.chat.session_mut(session_id) else { return };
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
            }
            ChatEvent::AcpDied(message) => {
                session.finish_assistant();
                if !cancelled {
                    session.items.push(ChatItem::Error(message));
                }
            }
            ChatEvent::Permission { request_id, title, options } => {
                session.items.push(ChatItem::Permission { request_id, title, options, resolved: None });
            }
            ChatEvent::Finished { history } => {
                session.finish_assistant();
                if let Some(history) = history {
                    session.history = history;
                }
                if self.chat.streaming == Some(session_id) {
                    self.chat.streaming = None;
                    self.chat.cancel = None;
                }
            }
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
            if let Some(client) = guard.as_ref() {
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
        }
        cx.notify();
    }

    fn chat_show_session_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select a chat session".into());
        let mut items: Vec<Entry> = self
            .chat
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| {
                let description = if session.items.is_empty() { "Empty".to_string() } else { format!("{} messages", session.items.len()) };
                Entry::Item(Item { handle: index as i64, label: session.title.clone(), description: Some(description), icon: Some("comment-discussion".into()), ..Item::default() })
            })
            .collect();
        items.push(Entry::Item(Item { handle: -1, label: "New Chat".into(), description: Some("Start a new conversation".into()), icon: Some("add".into()), ..Item::default() }));
        input.set_items(items);
        input.set_active_items(&[self.chat.active as i64]);
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(handle) = value.as_i64() else { return };
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                if handle == -1 {
                    workbench.chat_new(window, cx);
                } else if (handle as usize) < workbench.chat.sessions.len() {
                    workbench.chat.active = handle as usize;
                    workbench.chat.scroll.scroll_to_bottom();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn chat_show_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.chat.config.clone();
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select a model or agent".into());
        input.match_on_description = true;
        let mut items = Vec::new();
        for (index, model) in config.openai.models.iter().enumerate() {
            let current = config.provider != "acp" && config.openai.model == *model;
            let description = if current { "OpenAI-compatible · current" } else { "OpenAI-compatible" };
            items.push(Entry::Item(Item { handle: index as i64, label: model.clone(), description: Some(description.into()), detail: Some(config.openai.base_url.clone()), icon: Some("sparkle".into()), ..Item::default() }));
        }
        let acp_label = if config.acp.command.trim().is_empty() { "ACP agent…".to_string() } else { format!("ACP: {}", config.acp.command) };
        let acp_description = if config.provider == "acp" { "Agent Client Protocol · current" } else { "Agent Client Protocol" };
        items.push(Entry::Item(Item { handle: 1000, label: acp_label, description: Some(acp_description.into()), icon: Some("robot".into()), ..Item::default() }));
        let agents = self.ai_bridge.agents.clone();
        for (index, agent) in agents.iter().enumerate() {
            let current = config.provider == format!("{}{}", crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX, agent.id);
            let description = if current { format!("Chat participant · {} · current", agent.extension) } else { format!("Chat participant · {}", agent.extension) };
            items.push(Entry::Item(Item { handle: 2000 + index as i64, label: agent.label.clone(), description: Some(description), icon: Some("comment-discussion".into()), ..Item::default() }));
        }
        items.push(Entry::Item(Item { handle: 1001, label: "Add model…".into(), description: Some("Add a model name to the OpenAI-compatible provider".into()), icon: Some("add".into()), ..Item::default() }));
        items.push(Entry::Item(Item { handle: 1002, label: "Configure OpenAI-compatible provider…".into(), description: Some("Base URL, API key and model".into()), icon: Some("settings-gear".into()), ..Item::default() }));
        items.push(Entry::Item(Item { handle: 1003, label: "Configure ACP agent…".into(), description: Some("Command line of a coding agent that speaks Agent Client Protocol".into()), icon: Some("settings-gear".into()), ..Item::default() }));
        input.set_items(items);
        let receiver = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(handle) = value.as_i64() else { return };
            match handle {
                1000 => {
                    let _ = workbench.update_in(cx, |workbench, window, cx| {
                        if workbench.chat.config.acp.command.trim().is_empty() {
                            workbench.chat_configure_acp(window, cx);
                        } else {
                            workbench.chat.config.provider = "acp".into();
                            workbench.save_chat_config(cx);
                            cx.notify();
                        }
                    });
                }
                1001 => {
                    let model = workbench.update_in(cx, |workbench, window, cx| {
                        let mut input = QuickInput::new(0, Kind::InputBox);
                        input.title = Some("Add Model".into());
                        input.prompt = Some("Model name".into());
                        input.placeholder = Some("for example gpt-4o-mini".into());
                        workbench.ask_input(input, window, cx)
                    });
                    let Ok(model) = model else { return };
                    let Ok(Ok(value)) = model.await else { return };
                    let Some(model) = value.as_str().map(|model| model.trim().to_string()).filter(|model| !model.is_empty()) else { return };
                    let _ = workbench.update(cx, |workbench, cx| {
                        if !workbench.chat.config.openai.models.iter().any(|known| known == &model) {
                            workbench.chat.config.openai.models.push(model.clone());
                        }
                        workbench.chat.config.openai.model = model;
                        workbench.chat.config.provider = "openai".into();
                        workbench.save_chat_config(cx);
                        cx.notify();
                    });
                }
                1002 => {
                    let _ = workbench.update_in(cx, |workbench, window, cx| workbench.chat_configure_provider(window, cx));
                }
                1003 => {
                    let _ = workbench.update_in(cx, |workbench, window, cx| workbench.chat_configure_acp(window, cx));
                }
                handle if handle >= 2000 => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(agent) = workbench.ai_bridge.agents.get((handle - 2000) as usize).cloned() {
                            workbench.chat.config.provider = format!("{}{}", crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX, agent.id);
                            workbench.save_chat_config(cx);
                        }
                    });
                }
                index if index >= 0 => {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if let Some(model) = workbench.chat.config.openai.models.get(index as usize).cloned() {
                            workbench.chat.config.openai.model = model;
                            workbench.chat.config.provider = "openai".into();
                            workbench.save_chat_config(cx);
                            cx.notify();
                        }
                    });
                }
                _ => {}
            }
        })
        .detach();
    }

    fn save_chat_config(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.chat.config.save() {
            self.notify_error(format!("Could not save AI settings: {error}"));
        }
        cx.notify();
    }

    pub(super) fn chat_configure_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.chat.config.openai.clone();
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.title = Some("Configure OpenAI-compatible Provider".into());
        input.step = Some(1);
        input.total_steps = Some(3);
        input.prompt = Some("Base URL (for example https://api.openai.com/v1)".into());
        input.placeholder = Some("https://api.openai.com/v1".into());
        input.input_box.set_value(current.base_url.clone());
        input.value_selection = None;
        let first = self.ask_input(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = first.await else { return };
            let Some(base_url) = value.as_str().map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) else { return };
            let second = workbench.update_in(cx, |workbench, window, cx| {
                workbench.chat.config.openai.base_url = base_url.clone();
                let mut input = QuickInput::new(0, Kind::InputBox);
                input.title = Some("Configure OpenAI-compatible Provider".into());
                input.step = Some(2);
                input.total_steps = Some(3);
                input.prompt = Some("API key (leave empty for a local endpoint that needs none)".into());
                input.password = true;
                input.input_box.set_value(workbench.chat.config.openai.api_key.clone());
                input.value_selection = None;
                workbench.ask_input(input, window, cx)
            });
            let Ok(second) = second else { return };
            let Ok(Ok(value)) = second.await else { return };
            let api_key = value.as_str().map(|value| value.trim().to_string()).unwrap_or_default();
            let third = workbench.update_in(cx, |workbench, window, cx| {
                workbench.chat.config.openai.api_key = api_key.clone();
                let mut input = QuickInput::new(0, Kind::InputBox);
                input.title = Some("Configure OpenAI-compatible Provider".into());
                input.step = Some(3);
                input.total_steps = Some(3);
                input.prompt = Some("Model name".into());
                input.placeholder = Some("gpt-4o-mini".into());
                input.input_box.set_value(workbench.chat.config.openai.model.clone());
                input.value_selection = None;
                workbench.ask_input(input, window, cx)
            });
            let Ok(third) = third else { return };
            let Ok(Ok(value)) = third.await else { return };
            let Some(model) = value.as_str().map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) else { return };
            let _ = workbench.update(cx, |workbench, cx| {
                let config = &mut workbench.chat.config;
                config.provider = "openai".into();
                config.openai.model = model.clone();
                if !config.openai.models.iter().any(|known| known == &model) {
                    config.openai.models.push(model);
                }
                workbench.save_chat_config(cx);
            });
        })
        .detach();
    }

    pub(super) fn chat_configure_acp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = if self.chat.config.acp.args.is_empty() { self.chat.config.acp.command.clone() } else { format!("{} {}", self.chat.config.acp.command, self.chat.config.acp.args.join(" ")) };
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.title = Some("Configure ACP Agent".into());
        input.prompt = Some("Agent command line (for example npx @zed-industries/claude-code-acp)".into());
        input.placeholder = Some("agent command and arguments".into());
        input.input_box.set_value(current);
        input.value_selection = None;
        let receiver = self.ask_input(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Ok(Ok(value)) = receiver.await else { return };
            let Some(command_line) = value.as_str().map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned) else { return };
            let (command, args) = split_command_line(&command_line);
            let _ = workbench.update(cx, |workbench, cx| {
                workbench.chat.config.acp.command = command;
                workbench.chat.config.acp.args = args;
                workbench.chat.config.acp_preset = Some(command_line);
                workbench.chat.config.provider = "acp".into();
                *workbench.chat.acp_client.lock().unwrap() = None;
                workbench.save_chat_config(cx);
            });
        })
        .detach();
    }

    // ---------- rendering ----------

    pub(super) fn chat_side_bar(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let foreground = self.foreground_or("sideBar.foreground");
        let title = self.side_bar_title_text("Chat".into()).child(self.chat_title_actions(cx));
        self.side_bar_frame()
            .text_color(foreground)
            .child(title)
            .child(self.chat_session_bar(cx))
            .child(self.chat_messages(cx))
            .child(self.chat_composer(window, cx))
    }

    fn chat_icon_button(&self, id: &'static str, icon: &'static str, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let foreground = self.foreground_or("sideBar.foreground");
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
            .child(self.icon(icon, 22., 16., foreground))
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn chat_title_actions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .items_center()
            .gap(px(2.))
            .pr(px(4.))
            .child(self.chat_icon_button("chat-new-session", "add", cx, |workbench, window, cx| workbench.chat_new(window, cx)))
            .child(self.chat_icon_button("chat-provider-settings", "settings-gear", cx, |workbench, window, cx| workbench.chat_configure_provider(window, cx)))
    }

    fn chat_session_bar(&self, cx: &mut Context<Self>) -> Div {
        let title = self.chat.active_session().map(|session| session.title.clone()).unwrap_or_else(|| NEW_CHAT_TITLE.into());
        let hover = self.color("toolbar.hoverBackground");
        let foreground = self.foreground_or("sideBar.foreground");
        let count = self.chat.sessions.len();
        div()
            .flex_none()
            .px(px(8.))
            .pb(px(4.))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .id("chat-session-picker")
                    .flex_1()
                    .min_w_0()
                    .h(px(22.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_show_session_picker(window, cx)))
                    .child(self.icon("history", 16., 13., foreground))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.5)).child(title))
                    .child(self.icon("chevron-down", 16., 12., foreground)),
            )
            .child(div().flex_none().text_size(px(10.5)).opacity(0.6).child(format!("{count} sessions")))
    }

    fn chat_messages(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(session) = self.chat.active_session() else { return div().flex_1().min_h_0().into_any_element(); };
        let session_id = session.id;
        let mut column = div().flex().flex_col().gap(px(10.)).p(px(10.)).w_full();
        if session.items.is_empty() {
            column = column.child(self.chat_welcome(cx));
        } else {
            for (index, item) in session.items.iter().enumerate() {
                column = column.child(self.chat_item_view(session_id, index, item, cx));
            }
        }
        div().id("chat-messages").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.chat.scroll).child(column).into_any_element()
    }

    fn chat_welcome(&self, cx: &mut Context<Self>) -> Div {
        let foreground = self.foreground_or("sideBar.foreground");
        let muted = foreground.opacity(0.7);
        let icon_color = self.color("textLink.foreground");
        let suggestions = ["Explain the open file", "Find and fix a bug in this workspace", "Add tests for the active file"];
        let mut buttons = div().flex().flex_col().gap(px(6.)).w_full();
        for suggestion in suggestions {
            let label: gpui::SharedString = suggestion.into();
            buttons = buttons.child(
                div()
                    .id(gpui::SharedString::from(format!("chat-suggestion-{suggestion}")))
                    .w_full()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(self.color("editorWidget.border"))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .hover(|style| style.bg(self.color("list.hoverBackground")))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                        workbench.chat.composer.set_value(label.to_string());
                        workbench.chat_open(window, cx);
                        workbench.chat_submit(window, cx);
                    }))
                    .child(suggestion.to_string()),
            );
        }
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .pt(px(18.))
            .px(px(4.))
            .child(self.icon("comment-discussion", 36., 28., icon_color))
            .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child("Ask RSCode"))
            .child(div().text_size(px(11.5)).line_height(px(17.)).text_color(muted).text_center().child("Chat with an OpenAI-compatible model, an MCP tool server or an ACP coding agent. Proposed edits open in the native diff editor."))
            .child(buttons)
    }

    fn chat_label(&self, text: &str) -> Div {
        div().text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD).opacity(0.65).child(text.to_string())
    }

    fn chat_item_view(&self, session_id: u64, index: usize, item: &ChatItem, cx: &mut Context<Self>) -> AnyElement {
        match item {
            ChatItem::User { text } => {
                let background = self.color("input.background");
                let foreground = self.foreground_or("foreground");
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .w_full()
                    .child(div().self_end().child(self.chat_label("You")))
                    .child(div().w_full().rounded(px(8.)).bg(background).px(px(10.)).py(px(6.)).text_size(px(13.)).line_height(px(19.)).text_color(foreground).whitespace_normal().child(text.clone()))
                    .into_any_element()
            }
            ChatItem::Assistant { text, thinking, live } => {
                let foreground = self.foreground_or("foreground");
                let muted = foreground.opacity(0.7);
                let mut column = div().flex().flex_col().gap(px(5.)).w_full().child(self.chat_label("RSCode"));
                if !thinking.trim().is_empty() {
                    let mut thought = div().flex().flex_col().gap(px(2.)).pl(px(8.)).border_l_2().border_color(self.color("editorWidget.border"));
                    for line in thinking.lines().take(40) {
                        thought = thought.child(div().text_size(px(11.)).line_height(px(16.)).text_color(muted).italic().child(line.to_string()));
                    }
                    column = column.child(div().flex().flex_col().gap(px(2.)).child(self.chat_label("Thinking")).child(thought));
                }
                if !text.trim().is_empty() {
                    let trusted = Value::Bool(false);
                    let markdown = MarkdownString { value: text.as_str(), is_trusted: &trusted, support_theme_icons: false };
                    let blocks: Vec<Block> = parse(&markdown);
                    let style = MarkdownStyle {
                        font_size: 13.,
                        line_height: 20.,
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
                    column = column.child(div().text_size(px(11.)).text_color(muted).child(if text.is_empty() && thinking.is_empty() { "Waiting for response…" } else { "…" }));
                }
                column.into_any_element()
            }
            ChatItem::Tool { id, name, arguments, output, error } => {
                let _ = id;
                let background = self.color("editorWidget.background");
                let border = self.color("editorWidget.border");
                let foreground = self.foreground_or("foreground");
                let muted = foreground.opacity(0.72);
                let status = if error.is_some() { "failed" } else if output.is_none() { "running" } else { "done" };
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(background)
                    .p(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .min_w_0()
                                    .child(self.icon(tool_icon(name), 14., 13., muted))
                                    .child(div().flex_none().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(name.clone()))
                                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.)).text_color(muted).child(tool_summary(arguments))),
                            )
                            .child(div().flex_none().text_size(px(10.5)).text_color(if error.is_some() { self.color("errorForeground") } else { muted }).child(status)),
                    );
                if let Some(error) = error {
                    card = card.child(div().text_size(px(11.5)).text_color(self.color("errorForeground")).whitespace_normal().child(error.clone()));
                } else if let Some(output) = output {
                    card = card.child(self.chat_mono_block(output, muted));
                }
                card.into_any_element()
            }
            ChatItem::Edit { id, path, original, proposed, state, error } => {
                let edit_id = *id;
                let background = self.color("editorWidget.background");
                let border = self.theme.color("editorWidget.border").unwrap_or_else(|| self.color("foreground")).opacity(0.35);
                let foreground = self.foreground_or("foreground");
                let muted = foreground.opacity(0.72);
                let relative = relative_display_path(path, workspace_root(self).as_deref());
                let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| relative.clone());
                let old_lines = original.lines().count().max(1) as i64;
                let new_lines = proposed.lines().count().max(1) as i64;
                let diff = new_lines - old_lines;
                let summary = match diff {
                    0 => format!("{old_lines} lines"),
                    delta if delta > 0 => format!("+{delta} lines"),
                    delta => format!("{delta} lines"),
                };
                let state_color = match state {
                    EditState::Pending => self.color("textLink.foreground"),
                    EditState::Accepted => self.theme.color("testing.iconPassed").unwrap_or_else(|| self.color("textLink.foreground")),
                    EditState::Rejected | EditState::Failed => self.color("errorForeground"),
                };
                let file_path = path.clone();
                let view_button = {
                    let file_path_clone = file_path.clone();
                    div()
                        .id(("chat-edit-view", edit_id as usize))
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .flex_none()
                        .cursor_pointer()
                        .bg(self.color("button.secondaryBackground"))
                        .text_color(self.theme.color("button.secondaryForeground").unwrap_or(foreground))
                        .text_size(px(11.5))
                        .hover({
                            let hover = self.color("button.secondaryHoverBackground");
                            move |style| style.bg(hover)
                        })
                        .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                            let _ = file_path_clone;
                            workbench.chat_view_edit_by_id(edit_id, window, cx);
                        }))
                        .child(self.icon("diff", 14., 13., self.theme.color("button.secondaryForeground").unwrap_or(foreground)))
                        .child("View Diff")
                };
                let mut actions = div().flex().items_center().gap(px(5.)).flex_wrap();
                actions = actions.child(view_button);
                if *state == EditState::Pending {
                    let label: gpui::SharedString = "Accept".into();
                    actions = actions.child(self.chat_text_button(("chat-edit-accept", edit_id as usize), label, true, cx, move |workbench, window, cx| workbench.chat_accept_edit(session_id, edit_id, window, cx)));
                    let label: gpui::SharedString = "Reject".into();
                    actions = actions.child(self.chat_text_button(("chat-edit-reject", edit_id as usize), label, false, cx, move |workbench, _, cx| workbench.chat_reject_edit(session_id, edit_id, cx)));
                }
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w_full()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(background)
                    .p(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .min_w_0()
                                    .child(self.icon("file", 14., 13., muted))
                                    .child(div().flex_none().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(file_name))
                                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.)).text_color(muted).child(relative)),
                            )
                            .child(div().flex_none().text_size(px(10.5)).text_color(state_color).child(state.label())),
                    )
                    .child(div().text_size(px(11.)).text_color(muted).child(format!("Proposed edit · {summary}")));
                if let Some(error) = error {
                    card = card.child(div().text_size(px(11.5)).text_color(self.color("errorForeground")).whitespace_normal().child(error.clone()));
                }
                if *state == EditState::Pending || *state == EditState::Accepted {
                    card = card.child(actions);
                }
                card.into_any_element()
            }
            ChatItem::Error(message) => {
                let color = self.color("errorForeground");
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.))
                    .w_full()
                    .rounded(px(6.))
                    .p(px(8.))
                    .border_1()
                    .border_color(color)
                    .child(self.icon("error", 16., 14., color))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(17.)).text_color(color).whitespace_normal().child(message.clone()))
                    .into_any_element()
            }
            ChatItem::Permission { request_id, title, options, resolved } => {
                let background = self.color("editorWidget.background");
                let border = self.color("focusBorder");
                let foreground = self.foreground_or("foreground");
                let muted = foreground.opacity(0.72);
                let mut card = div().flex().flex_col().gap(px(6.)).w_full().rounded(px(6.)).border_1().border_color(border).bg(background).p(px(8.));
                card = card.child(self.chat_label("Permission requested")).child(div().text_size(px(12.5)).text_color(foreground).whitespace_normal().child(title.clone()));
                match resolved {
                    Some(resolved) => {
                        card = card.child(div().text_size(px(11.5)).text_color(muted).child(format!("Answered: {resolved}")));
                    }
                    None => {
                        let mut buttons = div().flex().items_center().gap(px(5.)).flex_wrap();
                        for (option_index, option) in options.iter().enumerate() {
                            let primary = option.kind.starts_with("allow");
                            let option_id = option.id.clone();
                            let label: gpui::SharedString = option.name.clone().into();
                            let request = request_id.clone();
                            let option_label = option.name.clone();
                            buttons = buttons.child(self.chat_text_button(("chat-permission", index * 31 + option_index), label, primary, cx, move |workbench, _, cx| {
                                workbench.chat_answer_permission(session_id, &request, Some(&option_id), &option_label, cx);
                            }));
                        }
                        let request = request_id.clone();
                        let label: gpui::SharedString = "Cancel".into();
                        buttons = buttons.child(self.chat_text_button(("chat-permission-cancel", index), label, false, cx, move |workbench, _, cx| {
                            workbench.chat_answer_permission(session_id, &request, None, "Cancelled", cx);
                        }));
                        card = card.child(buttons);
                    }
                }
                card.into_any_element()
            }
        }
    }

    fn chat_mono_block(&self, output: &str, color: gpui::Rgba) -> Div {
        let lines: Vec<&str> = output.lines().collect();
        let shown = lines.len().min(MAX_TOOL_OUTPUT_LINES);
        let mut block = div().flex().flex_col().gap(px(1.)).w_full().rounded(px(4.)).px(px(6.)).py(px(4.)).bg(self.color("textCodeBlock.background")).font_family("Menlo").text_size(px(11.)).line_height(px(15.)).text_color(color);
        for line in &lines[..shown] {
            block = block.child(div().w_full().whitespace_normal().child(line.to_string()));
        }
        if lines.len() > shown {
            block = block.child(div().opacity(0.7).italic().child(format!("… {} more lines", lines.len() - shown)));
        }
        block
    }

    fn chat_text_button(&self, id: impl Into<gpui::ElementId>, label: gpui::SharedString, primary: bool, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let (background, foreground, hover) = if primary {
            (self.color("button.background"), self.theme.color("button.foreground").unwrap_or_else(|| self.foreground_or("foreground")), self.color("button.hoverBackground"))
        } else {
            (self.color("button.secondaryBackground"), self.theme.color("button.secondaryForeground").unwrap_or_else(|| self.foreground_or("foreground")), self.color("button.secondaryHoverBackground"))
        };
        div()
            .id(id)
            .h(px(22.))
            .px(px(9.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .flex_none()
            .bg(background)
            .text_color(foreground)
            .text_size(px(11.5))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(label)
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn chat_composer(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let foreground = self.foreground_or("foreground");
        let muted = foreground.opacity(0.7);
        let focused = self.input_focus(InputId::Chat).is_focused(window);
        let border = if focused { self.color("focusBorder") } else { self.theme.color("input.border").unwrap_or_else(|| self.color("editorWidget.border")) };
        let lines = self.chat.composer.value.lines().count().max(1);
        let input_height = 26. + (lines.saturating_sub(1).min(5)) as f32 * 19.;
        let streaming = self.chat.is_streaming();
        let empty = self.chat.composer.value.trim().is_empty();
        let active_file = self.editors.active().filter(|editor| editor.document().scheme == "file").map(|editor| {
            let document = editor.document();
            let name = document.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "Untitled".into());
            (name, document.path.clone())
        });
        let mut context_row = div().flex().items_center().gap(px(5.)).flex_wrap();
        if let Some((name, _)) = &active_file {
            context_row = context_row.child(
                div()
                    .flex_none()
                    .h(px(20.))
                    .px(px(6.))
                    .rounded(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .bg(self.color("badge.background"))
                    .text_color(self.color("badge.foreground"))
                    .text_size(px(10.5))
                    .child(self.icon("file", 12., 11., self.color("badge.foreground")))
                    .child(name.clone()),
            );
        }
        let provider = match self.chat.config.provider.strip_prefix(crate::ai::bridge::BUILTIN_AGENT_PROVIDER_PREFIX) {
            Some(agent_id) => self.ai_bridge.agent(agent_id).map(|agent| agent.label.clone()).unwrap_or_else(|| format!("@{agent_id}")),
            None => self.chat.provider_label(),
        };
        let provider_button = div()
            .id("chat-model-chip")
            .flex_none()
            .max_w(px(190.))
            .h(px(22.))
            .px(px(7.))
            .rounded(px(11.))
            .flex()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .bg(self.color("badge.background"))
            .text_color(self.color("badge.foreground"))
            .text_size(px(10.5))
            .hover(|style| style.opacity(0.85))
            .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_show_model_picker(window, cx)))
            .child(self.icon(if self.chat.config.provider == "acp" { "robot" } else { "sparkle" }, 14., 12., self.color("badge.foreground")))
            .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(provider))
            .child(self.icon("chevron-down", 14., 11., self.color("badge.foreground")));

        let send_button = if streaming {
            div()
                .id("chat-stop")
                .size(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|style| style.bg(self.color("toolbar.hoverBackground")))
                .on_click(cx.listener(|workbench, _: &ClickEvent, _window, cx| workbench.chat_stop(cx)))
                .child(self.icon("stop-circle", 22., 17., self.color("errorForeground")))
        } else {
            let color = if empty { muted } else { self.theme.color("button.foreground").unwrap_or(foreground) };
            div()
                .id("chat-send")
                .size(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .when(!empty, |button| button.cursor_pointer().bg(self.color("button.background")).hover(|style| style.bg(self.color("button.hoverBackground"))))
                .when(empty, |button| button.bg(self.color("button.secondaryBackground")))
                .on_click(cx.listener(|workbench, _: &ClickEvent, window, cx| workbench.chat_submit(window, cx)))
                .child(self.icon("send", 22., 16., color))
        };

        let input = div()
            .h(px(input_height))
            .w_full()
            .px(px(8.))
            .pt(px(5.))
            .child(self.input_text(
                InputId::Chat,
                InputLook { password: false, placeholder: Some("Ask RSCode… (Enter to send, Shift+Enter for a new line)".into()), focused },
                cx,
            ));

        div()
            .flex_none()
            .px(px(8.))
            .pb(px(8.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(context_row)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border)
                    .bg(self.color("input.background"))
                    .child(input)
                    .child(div().flex().items_center().justify_between().gap(px(6.)).px(px(6.)).pb(px(6.)).child(provider_button).child(send_button)),
            )
    }
}

fn tool_icon(name: &str) -> &'static str {
    match name {
        "read_file" => "file",
        "list_files" => "files",
        "search_files" => "search",
        "propose_file_edit" => "diff",
        _ if name.starts_with("mcp__") => "gear",
        _ => "tools",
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

fn run_openai_turn(config: AiConfig, root: Option<PathBuf>, context: String, history: Vec<Value>, prompt: String, mcp: Arc<McpManager>, cancel: CancelHandle, tx: UnboundedSender<ChatEvent>) {
    let model = if config.openai.model.trim().is_empty() { "gpt-4o-mini".to_string() } else { config.openai.model.clone() };
    let mut messages: Vec<Value> = Vec::new();
    messages.push(json!({ "role": "system", "content": system_prompt(root.as_deref()) }));
    for message in history {
        if message["role"] != "system" {
            messages.push(message);
        }
    }
    let user_content = if context.is_empty() { prompt } else { format!("{prompt}{context}") };
    messages.push(json!({ "role": "user", "content": user_content }));

    let mcp_tools: Vec<McpTool> = mcp.list_tools();
    let mut tools = crate::ai::tools::builtin_tools();
    for tool in &mcp_tools {
        let description = if tool.description.is_empty() { format!("MCP tool {} from server {}", tool.name, tool.server) } else { format!("[MCP: {}] {}", tool.server, tool.description) };
        tools.push(crate::ai::openai::tool_schema(&tool.exposed_name, &description, tool.input_schema.clone()));
    }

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