//! The AI Settings editor page, laid out like OpenIDEA's Agents settings: a left navigation rail with
//! Coding Agents, Providers (Model Services) and Built-in Chat, and a master-detail page for each. The
//! Providers page lists providers on the left and edits the selected provider (name, URL, key, protocol,
//! advanced paths, models) on the right; the Coding Agents page lists built-in and custom agents and edits
//! the selected agent (CLI status, sign-in, model, launch command/executable/arguments/environment).

use std::collections::BTreeMap;

use gpui::{AnyElement, ClickEvent, Context, Div, FocusHandle, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, prelude::*, px};

use super::Workbench;
use super::dialog_view::ShownInput;
use super::input_box_view::{InputId, InputLook};
use super::keybindings_editor_view::ModalHeader;
use crate::ai::agents::{self, AgentSource};
use crate::ai::services::{self, AiModel, AiProtocol, AiService};
use crate::input_box::InputBox;

// Input slots backing the AI Settings page (InputId::AiSettings(index)).
const CHAT_BASE_URL: usize = 0;
const CHAT_API_KEY: usize = 1;
const CHAT_MODEL: usize = 2;
const PROV_NAME: usize = 3;
const PROV_URL: usize = 4;
const PROV_KEY: usize = 5;
const PROV_MODEL_INPUT: usize = 6;
const PROV_OPENAI_PATH: usize = 7;
const PROV_ANTHROPIC_PATH: usize = 8;
const PROV_GEMINI_PATH: usize = 9;
const PROV_TIMEOUT: usize = 10;
const ADD_NAME: usize = 11;
const ADD_JSON: usize = 12;
const AGENT_EXE: usize = 13;
const AGENT_ARGS: usize = 14;
const AGENT_ENV: usize = 15;
const CUSTOM_NAME: usize = 16;
const CUSTOM_ID: usize = 17;
const CUSTOM_COMMAND: usize = 18;
const CUSTOM_ARGS: usize = 19;
const CUSTOM_ENV: usize = 20;
const PROV_SEARCH: usize = 21;
const AGENT_SEARCH: usize = 22;
const MODEL_SEARCH: usize = 23;
const TOTAL_INPUTS: usize = 24;

const PROTOCOLS: [AiProtocol; 5] = [AiProtocol::Responses, AiProtocol::ChatCompletions, AiProtocol::Anthropic, AiProtocol::AnthropicBearer, AiProtocol::Gemini];

/// The settings pages in the left rail (OpenIDEA's Agents settings group renamed Providers / Coding Agents).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiPage {
    Agents,
    Providers,
    Builtin,
}

/// A destructive action waiting for the inline confirmation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingRemove {
    Provider(String),
    Agent(String),
}

pub struct AiSettingsState {
    pub open: bool,
    pub page: AiPage,
    /// Selected provider id in the Providers master-detail page.
    pub provider_id: Option<String>,
    /// Selected agent id in the Coding Agents master-detail page.
    pub agent_id: Option<String>,
    pub adding_provider: bool,
    pub adding_agent: bool,
    /// Index into `services::PRESETS` chosen in the Add Provider form.
    pub provider_preset: usize,
    pub provider_advanced: bool,
    pub pending_remove: Option<PendingRemove>,
    /// Inline banner: `(ok, message)`.
    pub status: Option<(bool, String)>,
    pub modal_focus: FocusHandle,
}

impl AiSettingsState {
    pub fn new(cx: &mut Context<Workbench>) -> Self {
        AiSettingsState {
            open: false,
            page: AiPage::Agents,
            provider_id: None,
            agent_id: None,
            adding_provider: false,
            adding_agent: false,
            provider_preset: 0,
            provider_advanced: false,
            pending_remove: None,
            status: None,
            modal_focus: cx.focus_handle(),
        }
    }
}

fn short_protocol(protocol: AiProtocol) -> &'static str {
    match protocol {
        AiProtocol::Responses => "Responses",
        AiProtocol::ChatCompletions => "Chat",
        AiProtocol::Anthropic => "Anthropic",
        AiProtocol::AnthropicBearer => "Anthropic Bearer",
        AiProtocol::Gemini => "Gemini",
    }
}

fn next_protocol(protocol: AiProtocol) -> AiProtocol {
    let index = PROTOCOLS.iter().position(|candidate| *candidate == protocol).unwrap_or(0);
    PROTOCOLS[(index + 1) % PROTOCOLS.len()]
}

/// Whether a URL is HTTPS, or local HTTP without credentials, query or fragment (OpenIDEA `validEndpoint`).
fn valid_endpoint(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.contains(['{', '}', '\\', ' ', '?', '#', '\t', '\n']) {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else { return false };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.scheme() == "https" || (url.scheme() == "http" && local)) && url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none()
}

/// Parses a New API channel connection JSON blob into `(base URL, API key)` (OpenIDEA `parseNewApi`).
fn parse_new_api(text: &str) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("_type")?.as_str()? != "newapi_channel_conn" {
        return None;
    }
    let url = value.get("url")?.as_str()?.trim().to_string();
    let key = value.get("key")?.as_str()?.trim().to_string();
    if key.is_empty() {
        return None;
    }
    let root = url.trim_end_matches('/').trim_end_matches("/v1").to_string();
    valid_endpoint(&root).then_some((root, key))
}

fn unique_service_name(services: &[AiService], base: &str, skip_id: Option<&str>) -> String {
    let taken: Vec<String> = services.iter().filter(|service| Some(service.id.as_str()) != skip_id).map(|service| service.name.to_lowercase()).collect();
    let mut unique = base.to_string();
    let mut suffix = 2;
    while taken.contains(&unique.to_lowercase()) {
        unique = format!("{base} {suffix}");
        suffix += 1;
    }
    unique
}

fn unique_agent_id(specs: &[agents::AgentSpec], base: &str) -> String {
    let base = base.trim_end_matches("-copy");
    let mut candidate = format!("{base}-copy");
    let mut suffix = 2;
    while specs.iter().any(|spec| spec.id == candidate) {
        candidate = format!("{base}-copy-{suffix}");
        suffix += 1;
    }
    candidate
}

impl Workbench {
    pub(super) fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_preferences_editor(super::modal_editor_group::AI_SETTINGS_EDITOR_PATH, window, cx);
        self.ai_settings.open = true;
        self.ai_settings.page = AiPage::Agents;
        self.ai_settings.status = None;
        self.ai_settings.adding_provider = false;
        self.ai_settings.adding_agent = false;
        self.ai_settings.pending_remove = None;
        let current = self.chat.config.acp.agent.clone();
        let specs = agents::load();
        self.ai_settings.agent_id = if !current.is_empty() && specs.iter().any(|spec| spec.id == current) {
            Some(current)
        } else {
            specs.first().map(|spec| spec.id.clone())
        };
        self.reload_ai_inputs(cx);
        self.focus_ai_settings(window, cx);
    }

    pub(super) fn dispose_ai_settings(&mut self, cx: &mut Context<Self>) {
        self.ai_settings.open = false;
        self.ai_settings.status = None;
        self.ai_inputs.clear();
        cx.notify();
    }

    pub(super) fn ai_settings_editor_focused(&self, window: &Window) -> bool {
        self.ai_settings.modal_focus.is_focused(window) || self.ai_inputs.iter().any(|input| input.focus.is_focused(window))
    }

    pub(super) fn focus_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.ai_settings.modal_focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    fn ai_status(&mut self, ok: bool, message: impl Into<String>, cx: &mut Context<Self>) {
        self.ai_settings.status = Some((ok, message.into()));
        cx.notify();
    }

    fn selected_service_index(&self) -> Option<usize> {
        let services = &self.chat.config.services;
        self.ai_settings.provider_id.as_deref().and_then(|id| services.iter().position(|service| service.id == id)).or_else(|| (!services.is_empty()).then_some(0))
    }

    fn selected_agent(&self) -> Option<agents::AgentSpec> {
        let specs = agents::load();
        self.ai_settings.agent_id.as_deref().and_then(|id| specs.iter().find(|spec| spec.id == id).cloned()).or_else(|| specs.first().cloned())
    }

    /// Rebuilds every input slot from the configuration and the current page selection, keeping search text.
    fn reload_ai_inputs(&mut self, cx: &mut Context<Self>) {
        let searches = [self.ai_input_value(PROV_SEARCH), self.ai_input_value(AGENT_SEARCH), self.ai_input_value(MODEL_SEARCH)];
        let config = self.chat.config.clone();
        let mut values = vec![String::new(); TOTAL_INPUTS];
        values[CHAT_BASE_URL] = config.openai.base_url.clone();
        values[CHAT_API_KEY] = config.openai.api_key.clone();
        values[CHAT_MODEL] = config.openai.model.clone();

        // Provider selection falls back to the first provider.
        let provider_index = self.ai_settings.provider_id.as_deref().and_then(|id| config.services.iter().position(|service| service.id == id));
        let provider_index = match provider_index {
            Some(index) => Some(index),
            None => {
                let first = (!config.services.is_empty()).then_some(0);
                self.ai_settings.provider_id = first.map(|index| config.services[index].id.clone());
                first
            }
        };
        if let Some(service) = provider_index.and_then(|index| config.services.get(index)) {
            values[PROV_NAME] = service.name.clone();
            values[PROV_URL] = service.base_url.clone();
            values[PROV_OPENAI_PATH] = service.openai_path.clone();
            values[PROV_ANTHROPIC_PATH] = service.anthropic_path.clone();
            values[PROV_GEMINI_PATH] = service.gemini_path.clone();
            values[PROV_TIMEOUT] = service.timeout_seconds.to_string();
        }
        let preset = services::PRESETS.get(self.ai_settings.provider_preset).copied().unwrap_or(services::PRESETS[0]);
        values[ADD_NAME] = unique_service_name(&config.services, preset.brand, None);

        // Agent selection falls back to the active agent or the first agent.
        let specs = agents::load();
        if self.ai_settings.agent_id.as_deref().is_none_or(|id| !specs.iter().any(|spec| spec.id == id)) {
            let active = config.acp.agent.clone();
            self.ai_settings.agent_id = if specs.iter().any(|spec| spec.id == active) {
                Some(active)
            } else {
                specs.first().map(|spec| spec.id.clone())
            };
        }
        if let Some(spec) = self.selected_agent() {
            if let Some(overrides) = config.agents.get(&spec.id) {
                values[AGENT_EXE] = overrides.command.clone().unwrap_or_default();
                values[AGENT_ARGS] = agents::format_args(&overrides.additional_args);
                values[AGENT_ENV] = agents::format_env(&overrides.env);
            }
        }

        values[PROV_SEARCH] = searches[0].clone();
        values[AGENT_SEARCH] = searches[1].clone();
        values[MODEL_SEARCH] = searches[2].clone();
        self.ai_inputs = values.into_iter().map(|value| ShownInput { input: InputBox::new(value), view: Default::default(), focus: cx.focus_handle() }).collect();
    }

    fn ai_input_value(&self, index: usize) -> String {
        self.ai_inputs.get(index).map(|input| input.input.value.clone()).unwrap_or_default()
    }

    fn ai_set_input(&mut self, index: usize, value: impl Into<String>) {
        if let Some(input) = self.ai_inputs.get_mut(index) {
            input.input.set_value(value.into());
        }
    }

    fn ai_service_mut(&mut self, id: &str) -> Option<&mut AiService> {
        self.chat.config.services.iter_mut().find(|service| service.id == id)
    }

    fn ai_muted(&self) -> gpui::Rgba {
        self.theme.color("descriptionForeground").unwrap_or_else(|| self.color("foreground").opacity(0.7))
    }

    fn ai_border(&self) -> gpui::Rgba {
        self.theme.color("panel.border").or_else(|| self.theme.color("chat.requestBorder")).unwrap_or_else(|| self.color("foreground").opacity(0.12))
    }

    fn ai_hover(&self) -> gpui::Rgba {
        self.theme.color("toolbar.hoverBackground").unwrap_or_else(|| self.color("foreground").opacity(0.08))
    }

    fn ai_selected_bg(&self) -> gpui::Rgba {
        self.theme.color("list.activeSelectionBackground").or_else(|| self.theme.color("badge.background")).unwrap_or_else(|| self.color("foreground").opacity(0.12))
    }

    fn ai_card(&self) -> Div {
        let background = self.theme.color("editorWidget.background").unwrap_or_else(|| self.color("sideBar.background"));
        div().flex().flex_col().gap(px(10.)).p(px(14.)).rounded(px(6.)).border_1().border_color(self.ai_border()).bg(background)
    }

    fn ai_badge(&self, label: &str) -> Div {
        let background = self.theme.color("badge.background").unwrap_or_else(|| self.color("foreground").opacity(0.1));
        let foreground = self.theme.color("badge.foreground").unwrap_or_else(|| self.color("foreground"));
        div().flex_none().h(px(18.)).px(px(6.)).rounded(px(9.)).flex().items_center().bg(background).text_size(px(11.)).text_color(foreground).child(label.to_string())
    }

    fn ai_button(&self, id: String, label: &str, primary: bool, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let foreground = if primary {
            self.theme.color("button.foreground").unwrap_or_else(|| self.color("foreground"))
        } else {
            self.foreground_or("foreground")
        };
        let background = if primary {
            self.theme.color("button.background").unwrap_or_else(|| self.color("focusBorder"))
        } else {
            self.theme.color("button.secondaryBackground").or_else(|| self.theme.color("editorWidget.background")).unwrap_or_else(|| self.color("sideBar.background"))
        };
        let hover = if primary {
            self.theme.color("button.hoverBackground").unwrap_or(background)
        } else {
            self.theme.color("button.secondaryHoverBackground").or_else(|| self.theme.color("toolbar.hoverBackground")).unwrap_or(background)
        };
        let border = if primary { None } else { Some(self.theme.color("button.border").unwrap_or_else(|| self.color("foreground").opacity(0.18))) };
        div()
            .id(SharedString::from(id))
            .flex_none()
            .h(px(24.))
            .px(px(10.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .cursor_pointer()
            .bg(background)
            .when_some(border, |button, border| button.border_1().border_color(border))
            .hover(move |style| style.bg(hover))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(foreground)
            .child(label.to_string())
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn ai_icon_button(&self, id: String, icon: &'static str, _title: &'static str, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let color = self.foreground_or("icon.foreground");
        let hover = self.ai_hover();
        div()
            .id(SharedString::from(id))
            .flex_none()
            .size(px(24.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(self.icon(icon, 16., 14., color))
            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| on_click(workbench, window, cx)))
    }

    fn ai_hint(&self, text: impl Into<String>, alert: bool) -> Div {
        let color = if alert { self.color("errorForeground") } else { self.ai_muted() };
        div().text_size(px(11.)).line_height(px(16.)).text_color(color).child(text.into())
    }

    fn ai_section_title(&self, title: &str) -> Div {
        div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(self.color("foreground")).child(title.to_string())
    }

    fn ai_field(&self, label: &str, control: Div) -> Div {
        div().w_full().flex().flex_col().gap(px(4.)).child(div().text_size(px(12.)).text_color(self.ai_muted()).child(label.to_string())).child(control)
    }

    fn ai_input(&self, index: usize, password: bool, placeholder: &str, window: &Window, cx: &mut Context<Self>) -> Div {
        let focused = self.input_focus(InputId::AiSettings(index)).is_focused(window);
        let border = if focused { self.color("focusBorder") } else { self.color("input.border") };
        div()
            .w_full()
            .h(px(26.))
            .rounded(px(3.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .px(px(6.))
            .flex()
            .items_center()
            .child(self.input_text(InputId::AiSettings(index), InputLook { password, placeholder: Some(placeholder.to_string()), focused }, cx))
    }

    fn ai_search_box(&self, index: usize, placeholder: &str, window: &Window, cx: &mut Context<Self>) -> Div {
        let focused = self.input_focus(InputId::AiSettings(index)).is_focused(window);
        let border = if focused { self.color("focusBorder") } else { self.ai_border() };
        let muted = self.ai_muted();
        div()
            .flex_1()
            .min_w_0()
            .h(px(26.))
            .rounded(px(3.))
            .border_1()
            .border_color(border)
            .bg(self.color("input.background"))
            .px(px(6.))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(self.icon("search", 14., 12., muted))
            .child(self.input_text(InputId::AiSettings(index), InputLook { password: false, placeholder: Some(placeholder.to_string()), focused }, cx))
    }

    fn ai_status_banner(&self, ok: bool, message: &str) -> Div {
        let (icon, color) = if ok { ("info", self.color("testing.iconPassed")) } else { ("error", self.color("errorForeground")) };
        div()
            .flex_none()
            .flex()
            .items_start()
            .gap(px(8.))
            .px(px(20.))
            .py(px(8.))
            .border_b_1()
            .border_color(self.ai_border())
            .bg(self.theme.color("editorWidget.background").unwrap_or_else(|| self.color("sideBar.background")))
            .child(div().flex_none().mt(px(1.)).child(self.icon(icon, 16., 14., color)))
            .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(18.)).text_color(self.color("foreground")).child(message.to_string()))
    }

    fn ai_footer_note(&self) -> Div {
        div()
            .flex_none()
            .px(px(20.))
            .py(px(6.))
            .border_t_1()
            .border_color(self.ai_border())
            .text_size(px(11.))
            .text_color(self.ai_muted())
            .child("Choose a provider and model in Coding Agents > Launch. Changes apply to new sessions.")
    }

    fn ai_list_row(&self, id: String, selected: bool, title: String, subtitle: Option<String>, badge: Option<String>, cx: &mut Context<Self>, on_click: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static) -> Stateful<Div> {
        let hover = self.ai_hover();
        let active = self.ai_selected_bg();
        let foreground = self.color("foreground");
        let muted = self.ai_muted();
        div()
            .id(SharedString::from(id))
            .flex()
            .flex_col()
            .gap(px(1.))
            .px(px(10.))
            .py(px(6.))
            .cursor_pointer()
            .when(selected, |row| row.bg(active))
            .hover(move |style| style.bg(hover))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.))
                            .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(foreground)
                            .child(title),
                    )
                    .when_some(badge, |row, badge| row.child(self.ai_badge(&badge))),
            )
            .when_some(subtitle, |row, subtitle| row.child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.)).text_color(muted).child(subtitle)))
            .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| on_click(workbench, cx)))
    }

    fn ai_confirm_card(&self, title: &str, message: String, cx: &mut Context<Self>, confirm: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static) -> Div {
        let foreground = self.color("foreground");
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(self.color("errorForeground").opacity(0.6))
            .bg(self.theme.color("editorWidget.background").unwrap_or_else(|| self.color("sideBar.background")))
            .child(self.icon("warning", 18., 15., self.color("errorForeground")))
            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(1.)).child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(title.to_string())).child(div().text_size(px(11.)).text_color(self.ai_muted()).child(message)))
            .child(self.ai_button("ai-confirm-cancel".into(), "Cancel", false, cx, |workbench, _window, cx| workbench.ai_cancel_remove(cx)))
            .child(self.ai_button("ai-confirm-remove".into(), "Remove", true, cx, move |workbench, _window, cx| confirm(workbench, cx)))
    }

    pub(super) fn ai_settings_widget(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let header = ModalHeader { icon: "settings-gear", title: "AI Settings", json_title: "", json_command: "", json_args: Vec::new(), resource: None, args: Vec::new() };
        let focus = self.ai_settings.modal_focus.clone();
        self.modal_editor_part(header, &focus, window, cx, |workbench, width, height, window, cx| workbench.ai_settings_pane(width, height, window, cx))
    }

    fn ai_settings_pane(&mut self, width: f32, height: f32, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let foreground = self.color("foreground");
        let mut right = div().flex_1().min_w_0().h_full().flex().flex_col();
        if let Some((ok, message)) = self.ai_settings.status.clone() {
            right = right.child(self.ai_status_banner(ok, &message));
        }
        let page: AnyElement = match self.ai_settings.page {
            AiPage::Providers => self.ai_providers_page(window, cx).into_any_element(),
            AiPage::Agents => self.ai_agents_page(window, cx).into_any_element(),
            AiPage::Builtin => self.ai_builtin_page(window, cx),
        };
        right = right.child(page).child(self.ai_footer_note());
        div()
            .w(px(width))
            .h(px(height))
            .flex()
            .bg(self.color("editor.background"))
            .text_size(px(13.))
            .text_color(foreground)
            .child(self.ai_rail(cx))
            .child(div().w(px(1.)).h_full().flex_none().bg(self.ai_border()))
            .child(right)
            .into_any_element()
    }

    fn ai_rail(&self, cx: &mut Context<Self>) -> Div {
        let muted = self.ai_muted();
        let foreground = self.color("foreground");
        let hover = self.ai_hover();
        let active = self.ai_selected_bg();
        let mut rail = div().w(px(168.)).h_full().flex_none().flex().flex_col().py(px(12.)).px(px(8.)).gap(px(2.)).bg(self.color("sideBar.background"));
        rail = rail.child(div().px(px(8.)).pb(px(4.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(muted).child("AGENTS"));
        let agent_count = agents::load().len();
        let entries: [(AiPage, &'static str, &'static str, usize); 2] = [
            (AiPage::Agents, "robot", "Coding Agents", agent_count),
            (AiPage::Providers, "plug", "Providers", self.chat.config.services.len()),
        ];
        for (page, icon, label, count) in entries {
            let selected = self.ai_settings.page == page;
            rail = rail.child(
                div()
                    .id(SharedString::from(format!("ai-nav-{label}")))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(active))
                    .hover(move |style| style.bg(hover))
                    .child(self.icon(icon, 16., 14., if selected { foreground } else { muted }))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(foreground).child(label))
                    .child(div().text_size(px(11.)).text_color(muted).child(count.to_string()))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| workbench.ai_open_page(page, cx))),
            );
        }
        rail = rail.child(div().px(px(8.)).pt(px(14.)).pb(px(4.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(muted).child("CHAT"));
        let selected = self.ai_settings.page == AiPage::Builtin;
        rail.child(
            div()
                .id("ai-nav-builtin-chat")
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(selected, |row| row.bg(active))
                .hover(move |style| style.bg(hover))
                .child(self.icon("comment-discussion", 16., 14., if selected { foreground } else { muted }))
                .child(div().flex_1().min_w_0().text_size(px(12.)).font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(foreground).child("Built-in Chat"))
                .on_click(cx.listener(|workbench, _: &ClickEvent, _window, cx| workbench.ai_open_page(AiPage::Builtin, cx))),
        )
    }

    fn ai_open_page(&mut self, page: AiPage, cx: &mut Context<Self>) {
        self.ai_settings.page = page;
        self.ai_settings.adding_provider = false;
        self.ai_settings.adding_agent = false;
        self.ai_settings.pending_remove = None;
        self.ai_settings.status = None;
        self.reload_ai_inputs(cx);
        cx.notify();
    }

    // ------------------------------------------------------------------ Built-in Chat page

    fn ai_builtin_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("ai-builtin-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(24.))
            .child(div().w_full().max_w(px(720.)).child(self.ai_builtin_chat_section(window, cx)))
            .into_any_element()
    }

    fn ai_builtin_chat_section(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let muted = self.ai_muted();
        let bound = services::resolve_binding(&self.chat.config, "chat");
        let mut card = self.ai_card().child(div().flex().flex_col().gap(px(3.)).child(self.ai_section_title("Built-in Chat")).child(self.ai_hint("OpenAI-compatible Chat Completions endpoint for the built-in Agent and Ask modes. A provider model bound to Chat under Providers takes precedence over these fields.", false)));
        if let Some((service, resolved)) = bound {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).text_color(muted).child(format!("Chat currently uses {} / {} from Providers.", service.name, resolved.model)))
                    .child(self.ai_button("ai-chat-unbind".into(), "Unbind", false, cx, |workbench, _window, cx| {
                        workbench.chat.config.bindings.remove("chat");
                        workbench.save_chat_config(cx);
                        workbench.reload_ai_inputs(cx);
                        workbench.ai_status(true, "Chat now uses the built-in endpoint below.", cx);
                    })),
            );
        }
        card.child(self.ai_field("Base URL", self.ai_input(CHAT_BASE_URL, false, "https://api.openai.com/v1", window, cx)))
            .child(self.ai_field("API key", self.ai_input(CHAT_API_KEY, true, "API key (empty for local endpoints)", window, cx)))
            .child(self.ai_field("Model", self.ai_input(CHAT_MODEL, false, "gpt-4o-mini", window, cx)))
            .child(div().flex().justify_end().child(self.ai_button("ai-chat-save".into(), "Save", true, cx, |workbench, _window, cx| {
                let base_url = workbench.ai_input_value(CHAT_BASE_URL).trim().trim_end_matches('/').to_string();
                let api_key = workbench.ai_input_value(CHAT_API_KEY).trim().to_string();
                let model = workbench.ai_input_value(CHAT_MODEL).trim().to_string();
                if base_url.is_empty() || model.is_empty() {
                    workbench.ai_status(false, "Base URL and Model are required.", cx);
                    return;
                }
                workbench.chat.config.openai.base_url = base_url;
                workbench.chat.config.openai.api_key = api_key;
                workbench.chat.config.openai.model = model.clone();
                if !workbench.chat.config.openai.models.iter().any(|known| known == &model) {
                    workbench.chat.config.openai.models.push(model);
                }
                workbench.save_chat_config(cx);
                workbench.ai_status(true, "Built-in chat settings saved.", cx);
            })))
    }

    // ------------------------------------------------------------------ Providers (Model Services) page

    fn ai_providers_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let config = self.chat.config.clone();
        let muted = self.ai_muted();
        let query = self.ai_input_value(PROV_SEARCH).to_lowercase();
        let mut list = div()
            .w(px(224.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(self.ai_border())
            .bg(self.color("sideBar.background"));
        list = list.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .p(px(8.))
                .child(self.ai_search_box(PROV_SEARCH, "Search providers", window, cx))
                .child(self.ai_icon_button("ai-provider-add-open".into(), "add", "Add Provider", cx, |workbench, _window, cx| workbench.ai_open_add_provider(cx))),
        );
        let mut rows = div().id("ai-provider-rows").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().py(px(2.));
        let visible: Vec<&AiService> = config.services.iter().filter(|service| query.is_empty() || service.name.to_lowercase().contains(&query)).collect();
        if visible.is_empty() {
            rows = rows.child(div().px(px(12.)).py(px(10.)).text_size(px(12.)).text_color(muted).child(if config.services.is_empty() { "No providers" } else { "No results" }));
        }
        for service in visible {
            let selected = !self.ai_settings.adding_provider && self.ai_settings.provider_id.as_deref() == Some(service.id.as_str());
            let enabled = service.models.iter().filter(|model| model.enabled).count();
            let id = service.id.clone();
            rows = rows.child(self.ai_list_row(
                format!("ai-provider-row-{id}"),
                selected,
                service.name.clone(),
                Some(format!("Enabled models: {enabled}")),
                None,
                cx,
                move |workbench, cx| workbench.ai_select_provider(id.clone(), cx),
            ));
        }
        let detail = self.ai_provider_detail(window, cx);
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(
                list.child(rows)
                    .child(div().px(px(10.)).py(px(8.)).border_t_1().border_color(self.ai_border()).text_size(px(11.)).line_height(px(15.)).text_color(muted).child("Providers are shared by every chat and coding agent.")),
            )
            .child(detail)
    }

    fn ai_open_add_provider(&mut self, cx: &mut Context<Self>) {
        self.ai_settings.adding_provider = true;
        self.ai_settings.pending_remove = None;
        self.reload_ai_inputs(cx);
        self.ai_settings.status = None;
        cx.notify();
    }

    fn ai_cancel_add_provider(&mut self, cx: &mut Context<Self>) {
        self.ai_settings.adding_provider = false;
        self.reload_ai_inputs(cx);
        cx.notify();
    }

    fn ai_select_provider(&mut self, id: String, cx: &mut Context<Self>) {
        self.ai_settings.provider_id = Some(id);
        self.ai_settings.adding_provider = false;
        self.ai_settings.pending_remove = None;
        self.ai_settings.provider_advanced = false;
        self.reload_ai_inputs(cx);
        cx.notify();
    }

    fn ai_add_provider(&mut self, cx: &mut Context<Self>) {
        let preset = services::PRESETS.get(self.ai_settings.provider_preset).copied().unwrap_or(services::PRESETS[0]);
        let name = self.ai_input_value(ADD_NAME).trim().to_string();
        if name.is_empty() {
            self.ai_status(false, "Enter a provider name.", cx);
            return;
        }
        if self.chat.config.services.iter().any(|service| service.name.to_lowercase() == name.to_lowercase()) {
            self.ai_status(false, "A provider with this name already exists.", cx);
            return;
        }
        let json = self.ai_input_value(ADD_JSON).trim().to_string();
        let imported = if json.is_empty() {
            None
        } else {
            match parse_new_api(&json) {
                Some(parsed) => Some(parsed),
                None => {
                    self.ai_status(false, "Expected a New API channel connection with a URL and key.", cx);
                    return;
                }
            }
        };
        let mut service = services::new_service(preset.key, &name);
        if let Some((base_url, api_key)) = imported {
            service.base_url = base_url;
            service.api_key = Some(api_key);
            service.has_key = true;
        }
        let added = service.name.clone();
        let id = service.id.clone();
        self.chat.config.services.push(service);
        self.ai_settings.adding_provider = false;
        self.ai_settings.provider_id = Some(id);
        self.ai_settings.provider_advanced = false;
        self.reload_ai_inputs(cx);
        self.save_chat_config(cx);
        self.ai_status(true, format!("Added {added}. Set its base URL and API key, then test the connection."), cx);
    }

    fn ai_confirm_remove(&mut self, target: PendingRemove, cx: &mut Context<Self>) {
        self.ai_settings.pending_remove = Some(target);
        cx.notify();
    }

    fn ai_cancel_remove(&mut self, cx: &mut Context<Self>) {
        self.ai_settings.pending_remove = None;
        cx.notify();
    }

    fn ai_do_remove_provider(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(service) = self.chat.config.services.iter().find(|service| service.id == id).cloned() else { return };
        self.chat.config.services.retain(|candidate| candidate.id != id);
        self.chat.config.bindings.retain(|_, selection| selection.service_id != id);
        if self.ai_settings.provider_id.as_deref() == Some(id.as_str()) {
            self.ai_settings.provider_id = None;
        }
        self.ai_settings.pending_remove = None;
        self.chat.reset_acp_client();
        self.reload_ai_inputs(cx);
        self.save_chat_config(cx);
        self.ai_status(true, format!("Removed {}.", service.name), cx);
    }

    fn ai_duplicate_provider(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(source) = self.chat.config.services.get(index).cloned() else { return };
        let name = unique_service_name(&self.chat.config.services, &source.name, None);
        let mut copy = services::new_service(&source.preset, &name);
        copy.base_url = source.base_url;
        copy.protocol = source.protocol;
        copy.models = source.models;
        copy.openai_path = source.openai_path;
        copy.anthropic_path = source.anthropic_path;
        copy.gemini_path = source.gemini_path;
        copy.timeout_seconds = source.timeout_seconds;
        copy.api_key = None;
        copy.has_key = false;
        let id = copy.id.clone();
        let added = copy.name.clone();
        self.chat.config.services.push(copy);
        self.ai_settings.provider_id = Some(id);
        self.ai_settings.pending_remove = None;
        self.ai_settings.provider_advanced = false;
        self.reload_ai_inputs(cx);
        self.save_chat_config(cx);
        self.ai_status(true, format!("Duplicated the provider as {added} without its API key."), cx);
    }

    fn ai_save_provider(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(existing) = self.chat.config.services.get(index).cloned() else { return };
        let name = self.ai_input_value(PROV_NAME).trim().to_string();
        if name.is_empty() {
            self.ai_status(false, "Enter a provider name.", cx);
            return;
        }
        if self.chat.config.services.iter().enumerate().any(|(other, service)| other != index && service.name.to_lowercase() == name.to_lowercase()) {
            self.ai_status(false, "A provider with this name already exists.", cx);
            return;
        }
        let timeout: u32 = self.ai_input_value(PROV_TIMEOUT).trim().parse().unwrap_or(0);
        if !(1..=120).contains(&timeout) {
            self.ai_status(false, "Test timeout must be between 1 and 120 seconds.", cx);
            return;
        }
        let mut updated = existing.clone();
        updated.name = name.clone();
        updated.base_url = self.ai_input_value(PROV_URL).trim().trim_end_matches('/').to_string();
        updated.openai_path = self.ai_input_value(PROV_OPENAI_PATH).trim().to_string();
        updated.anthropic_path = self.ai_input_value(PROV_ANTHROPIC_PATH).trim().to_string();
        updated.gemini_path = self.ai_input_value(PROV_GEMINI_PATH).trim().to_string();
        updated.timeout_seconds = timeout;
        let key = self.ai_input_value(PROV_KEY).trim().to_string();
        if !key.is_empty() {
            updated.api_key = Some(key);
            updated.has_key = true;
        }
        if let Err(error) = updated.validate() {
            self.ai_status(false, error, cx);
            return;
        }
        if let Some(service) = self.chat.config.services.get_mut(index) {
            *service = updated;
        }
        self.ai_set_input(PROV_KEY, "");
        self.save_chat_config(cx);
        self.ai_status(true, format!("{name} saved."), cx);
    }

    fn ai_clear_provider_key(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(name) = self.chat.config.services.get(index).map(|service| service.name.clone()) else { return };
        if let Some(service) = self.chat.config.services.get_mut(index) {
            service.api_key = None;
            service.has_key = false;
        }
        self.ai_set_input(PROV_KEY, "");
        self.save_chat_config(cx);
        self.ai_status(true, format!("Cleared the saved API key of {name}."), cx);
    }

    fn ai_set_provider_protocol(&mut self, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(name) = self.chat.config.services.get(index).map(|service| service.name.clone()) else { return };
        if let Some(service) = self.chat.config.services.get_mut(index) {
            service.protocol = protocol;
        }
        self.save_chat_config(cx);
        self.ai_status(true, format!("{name} lists and adds models as {} now.", protocol.label()), cx);
    }

    fn ai_model_used(&self, service_id: &str, model_id: &str, protocol: AiProtocol) -> bool {
        self.chat.config.bindings.values().any(|selection| selection.service_id == service_id && selection.protocol == protocol && (selection.model == model_id || selection.overrides.values().any(|over| over == model_id)))
    }

    fn ai_cycle_model_protocol(&mut self, model_id: &str, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(service_id) = self.chat.config.services.get(index).map(|service| service.id.clone()) else { return };
        if self.ai_model_used(&service_id, model_id, protocol) {
            self.ai_status(false, "This model is in use by a coding agent or chat. Unbind it before changing its protocol.", cx);
            return;
        }
        let next = next_protocol(protocol);
        if let Some(service) = self.chat.config.services.get_mut(index) {
            if service.models.iter().any(|other| other.id == model_id && other.protocol == next) {
                self.ai_status(false, format!("{model_id} already has a {next:?} entry on this provider."), cx);
                return;
            }
            if let Some(model) = service.models.iter_mut().find(|model| model.id == model_id && model.protocol == protocol) {
                model.protocol = next;
            }
        }
        self.save_chat_config(cx);
        self.ai_status(true, format!("{model_id} now uses {}.", next.label()), cx);
    }

    fn ai_toggle_model_enabled(&mut self, model_id: &str, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(service_id) = self.chat.config.services.get(index).map(|service| service.id.clone()) else { return };
        if self.ai_model_used(&service_id, model_id, protocol) {
            self.ai_status(false, "This model is in use by a coding agent or chat. Unbind it before disabling it.", cx);
            return;
        }
        if let Some(service) = self.chat.config.services.get_mut(index)
            && let Some(model) = service.models.iter_mut().find(|model| model.id == model_id && model.protocol == protocol)
        {
            model.enabled = !model.enabled;
        }
        self.save_chat_config(cx);
        cx.notify();
    }

    fn ai_remove_model(&mut self, model_id: &str, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(service_id) = self.chat.config.services.get(index).map(|service| service.id.clone()) else { return };
        if self.ai_model_used(&service_id, model_id, protocol) {
            self.ai_status(false, "This model is in use by a coding agent or chat. Unbind it before removing it.", cx);
            return;
        }
        if let Some(service) = self.chat.config.services.get_mut(index) {
            service.models.retain(|model| !(model.id == model_id && model.protocol == protocol));
        }
        self.save_chat_config(cx);
        self.ai_status(true, format!("Removed {model_id}."), cx);
    }

    fn ai_add_model(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let model_id = self.ai_input_value(PROV_MODEL_INPUT).trim().to_string();
        if model_id.is_empty() {
            self.ai_status(false, "Enter a model ID or select a listed model.", cx);
            return;
        }
        let Some(service) = self.chat.config.services.get_mut(index) else { return };
        let protocol = service.protocol;
        let name = service.name.clone();
        if service.models.iter().any(|known| known.id == model_id && known.protocol == protocol) {
            self.ai_status(false, format!("{name} already lists {model_id}."), cx);
            return;
        }
        service.models.push(AiModel { id: model_id.clone(), protocol, enabled: true });
        self.ai_set_input(PROV_MODEL_INPUT, "");
        self.save_chat_config(cx);
        self.ai_status(true, format!("Added {model_id} to {name}."), cx);
    }

    fn ai_test_connection(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(service) = self.chat.config.services.get(index).cloned() else { return };
        let id = service.id.clone();
        let name = service.name.clone();
        self.ai_status(true, format!("Testing {name}..."), cx);
        cx.spawn(async move |workbench, cx| {
            let result = cx.background_executor().spawn(async move { services::list_models(&service) }).await;
            let _ = workbench.update(cx, |workbench, cx| {
                if !workbench.chat.config.services.iter().any(|service| service.id == id) {
                    return;
                }
                match result {
                    Ok(ids) => {
                        let mut added = 0;
                        if let Some(service) = workbench.ai_service_mut(&id) {
                            let protocol = service.protocol;
                            for model in &ids {
                                if !service.models.iter().any(|known| known.id == *model) {
                                    service.models.push(AiModel { id: model.clone(), protocol, enabled: true });
                                    added += 1;
                                }
                            }
                        }
                        workbench.save_chat_config(cx);
                        workbench.ai_status(true, format!("{name}: found {} model(s), added {added} new.", ids.len()), cx);
                    }
                    Err(error) => workbench.ai_status(false, format!("Could not list models. Check the URL and key, or enter the model ID manually. ({error})"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ai_test_model(&mut self, model_id: &str, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(index) = self.selected_service_index() else { return };
        let Some(service) = self.chat.config.services.get(index).cloned() else { return };
        let Some(model) = service.models.iter().find(|model| model.id == model_id && model.protocol == protocol).cloned() else { return };
        let label = format!("{} / {}", service.name, model.id);
        self.ai_status(true, format!("Testing {label}..."), cx);
        cx.spawn(async move |workbench, cx| {
            let target_service = service.clone();
            let target_model = model.clone();
            let result = cx.background_executor().spawn(async move { services::test_model(&target_service, &target_model) }).await;
            let _ = workbench.update(cx, |workbench, cx| match result {
                Ok(()) => workbench.ai_status(true, format!("{label} answered OK."), cx),
                Err(error) => workbench.ai_status(false, format!("Model test failed. Check the protocol and model ID. ({error})"), cx),
            });
        })
        .detach();
    }

    fn ai_provider_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = self.ai_muted();
        if self.ai_settings.adding_provider {
            return self.ai_provider_add_form(window, cx);
        }
        let config = self.chat.config.clone();
        let Some(index) = self.selected_service_index() else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .px(px(24.))
                .child(div().text_size(px(12.)).text_color(muted).child("Connect a provider once, then choose a model for each coding agent."))
                .child(self.ai_button("ai-empty-add-provider".into(), "Add Provider", true, cx, |workbench, _window, cx| workbench.ai_open_add_provider(cx)))
                .into_any_element();
        };
        let service = config.services[index].clone();
        let foreground = self.color("foreground");
        let agent_names: BTreeMap<String, String> = agents::load().into_iter().map(|spec| (spec.id.clone(), spec.name)).collect();
        let mut uses: Vec<String> = config
            .bindings
            .iter()
            .filter(|(_, selection)| selection.service_id == service.id)
            .map(|(key, _)| {
                if key == "chat" {
                    "Built-in Chat".to_string()
                } else {
                    let id = key.trim_start_matches("agent/");
                    agent_names.get(id).cloned().unwrap_or_else(|| id.to_string())
                }
            })
            .collect();
        uses.sort();

        let name_value = self.ai_input_value(PROV_NAME);
        let url_value = self.ai_input_value(PROV_URL);
        let key_value = self.ai_input_value(PROV_KEY);
        let duplicate_name = {
            let lower = name_value.trim().to_lowercase();
            !lower.is_empty() && config.services.iter().enumerate().any(|(other, candidate)| other != index && candidate.name.to_lowercase() == lower)
        };
        let url_invalid = !url_value.trim().is_empty() && !valid_endpoint(&url_value);

        let mut scroll = div().id("ai-provider-detail").flex_1().min_w_0().h_full().overflow_y_scroll().px(px(20.)).py(px(14.)).flex().flex_col().gap(px(12.)).text_color(foreground);

        if self.ai_settings.pending_remove == Some(PendingRemove::Provider(service.id.clone())) {
            let rid = service.id.clone();
            let message = format!("Remove {}? Its models and model bindings will be removed.", service.name);
            scroll = scroll.child(self.ai_confirm_card("Remove Provider", message, cx, move |workbench, cx| workbench.ai_do_remove_provider(rid.clone(), cx)));
        }

        let title = if name_value.trim().is_empty() { "Provider".to_string() } else { name_value.trim().to_string() };
        let remove_id = service.id.clone();
        scroll = scroll.child(
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(title))
                        .when(!uses.is_empty(), |head| head.child(div().text_size(px(11.)).text_color(muted).child(format!("Used by: {}", uses.join(", "))))),
                )
                .child(self.ai_icon_button("ai-provider-duplicate".into(), "copy", "Duplicate without API key", cx, |workbench, _window, cx| workbench.ai_duplicate_provider(cx)))
                .child(self.ai_icon_button("ai-provider-remove".into(), "trash", "Remove Provider", cx, move |workbench, _window, cx| workbench.ai_confirm_remove(PendingRemove::Provider(remove_id.clone()), cx))),
        );

        // Name, base URL, API key.
        scroll = scroll.child(self.ai_field("Name", self.ai_input(PROV_NAME, false, "Provider name", window, cx)));
        if duplicate_name {
            scroll = scroll.child(self.ai_hint("A provider with this name already exists.", true));
        }
        scroll = scroll.child(self.ai_field("Base URL", self.ai_input(PROV_URL, false, "https://api.example.com/v1", window, cx)));
        if url_invalid {
            scroll = scroll.child(self.ai_hint("Use HTTPS or local HTTP. Omit credentials, query and fragment.", true));
        }
        let key_placeholder = if service.has_key && key_value.is_empty() { "Saved key - enter to replace" } else { "Optional for local providers" };
        let mut key_row = div().flex().items_center().gap(px(6.)).child(div().flex_1().min_w_0().child(self.ai_input(PROV_KEY, true, key_placeholder, window, cx)));
        if service.has_key && key_value.is_empty() {
            key_row = key_row
                .child(self.ai_badge("Saved key"))
                .child(self.ai_icon_button("ai-provider-clear-key".into(), "trash", "Clear saved key", cx, |workbench, _window, cx| workbench.ai_clear_provider_key(cx)));
        }
        scroll = scroll.child(self.ai_field("API key", key_row));

        // Protocol segmented control.
        let current_protocol = service.protocol;
        let mut protocols = div().flex().flex_wrap().items_center().gap(px(4.));
        for protocol in PROTOCOLS {
            let selected = protocol == current_protocol;
            protocols = protocols.child(self.ai_button(format!("ai-provider-protocol-{}", short_protocol(protocol).replace(' ', "-")), short_protocol(protocol), selected, cx, move |workbench, _window, cx| workbench.ai_set_provider_protocol(protocol, cx)));
        }
        scroll = scroll.child(self.ai_field("Protocol", protocols));
        scroll = scroll.child(self.ai_hint("Used for listing and adding models. You can change each model's protocol below.", false));

        // Advanced paths.
        let advanced = self.ai_settings.provider_advanced;
        scroll = scroll.child(
            div()
                .id("ai-provider-advanced-toggle")
                .flex()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(muted)
                .hover(move |style| style.opacity(0.8))
                .child(self.icon(if advanced { "chevron-down" } else { "chevron-right" }, 14., 12., muted))
                .child("Advanced")
                .on_click(cx.listener(|workbench, _: &ClickEvent, _window, cx| {
                    workbench.ai_settings.provider_advanced = !workbench.ai_settings.provider_advanced;
                    cx.notify();
                })),
        );
        if advanced {
            scroll = scroll
                .child(self.ai_field("OpenAI path", self.ai_input(PROV_OPENAI_PATH, false, "/v1", window, cx)))
                .child(self.ai_field("Anthropic path", self.ai_input(PROV_ANTHROPIC_PATH, false, "", window, cx)))
                .child(self.ai_field("Gemini path", self.ai_input(PROV_GEMINI_PATH, false, "", window, cx)))
                .child(self.ai_field("Test timeout (s)", self.ai_input(PROV_TIMEOUT, false, "12", window, cx)))
                .child(self.ai_hint("Paths are appended to the base URL before the protocol routes.", false));
        }

        scroll = scroll.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(self.ai_button("ai-provider-save".into(), "Save Changes", true, cx, |workbench, _window, cx| workbench.ai_save_provider(cx)))
                .child(div().flex_1())
                .child(self.ai_button("ai-provider-test-connection".into(), "Test Connection", false, cx, |workbench, _window, cx| workbench.ai_test_connection(cx))),
        );

        // Models section.
        let mut models_section = div().flex().flex_col().gap(px(8.)).pt(px(6.)).border_t_1().border_color(self.ai_border());
        models_section = models_section.child(div().flex().items_center().gap(px(8.)).child(self.ai_section_title("Models")).child(div().flex_1()).child(self.ai_badge(&format!("{}", service.models.iter().filter(|model| model.enabled).count()))));
        models_section = models_section.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(self.ai_input(PROV_MODEL_INPUT, false, "Enter a model ID or select a listed model", window, cx)))
                .child(self.ai_button("ai-model-add".into(), "Add model", false, cx, |workbench, _window, cx| workbench.ai_add_model(cx))),
        );
        models_section = models_section.child(self.ai_hint("Test Connection lists models without sending a prompt.", false));
        let model_query = self.ai_input_value(MODEL_SEARCH).to_lowercase();
        if service.models.len() > 3 {
            models_section = models_section.child(self.ai_search_box(MODEL_SEARCH, "Search models", window, cx));
        }
        if service.models.is_empty() {
            models_section = models_section.child(self.ai_hint("No models yet. Click Test Connection to list them, or add a model ID above.", false));
        }
        for (model_index, model) in service.models.iter().enumerate() {
            if service.models.len() > 3 && !model_query.is_empty() && !model.id.to_lowercase().contains(&model_query) {
                continue;
            }
            let used = self.ai_model_used(&service.id, &model.id, model.protocol);
            let enabled = model.enabled;
            let mproto = model.protocol;
            let active_bg = self.color("button.background");
            let check_fg = self.theme.color("button.foreground").unwrap_or(foreground);
            let border = self.ai_border();
            let box_id = format!("ai-model-enabled-{model_index}-{}", model.id);
            let mut checkbox = div()
                .id(SharedString::from(box_id))
                .flex_none()
                .size(px(16.))
                .rounded(px(3.))
                .border_1()
                .border_color(if enabled { active_bg } else { border })
                .flex()
                .items_center()
                .justify_center()
                .when(enabled, |checkbox| checkbox.bg(active_bg).child(self.icon("check", 14., 11., check_fg)));
            if !used {
                let toggle_id = model.id.clone();
                checkbox = checkbox.cursor_pointer().on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| workbench.ai_toggle_model_enabled(&toggle_id, mproto, cx)));
            }
            let mut row = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(32.))
                .px(px(8.))
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .bg(self.color("input.background"))
                .child(checkbox)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.))
                        .text_color(if enabled { foreground } else { muted })
                        .child(model.id.clone()),
                );
            if used {
                row = row.child(self.ai_badge("In use"));
            }
            let cycle_label = format!("{} >", short_protocol(model.protocol));
            let cycle_id = model.id.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("ai-model-protocol-{model_index}")))
                    .flex_none()
                    .h(px(20.))
                    .px(px(6.))
                    .rounded(px(3.))
                    .border_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .text_color(if used { muted } else { foreground })
                    .when(!used, |button| {
                        let hover = self.ai_hover();
                        button.cursor_pointer().hover(move |style| style.bg(hover)).on_click(cx.listener(move |workbench, _: &ClickEvent, _window, cx| workbench.ai_cycle_model_protocol(&cycle_id, mproto, cx)))
                    })
                    .child(cycle_label),
            );
            let test_id = model.id.clone();
            row = row.child(self.ai_icon_button(format!("ai-model-test-{model_index}"), "play", "Test model", cx, move |workbench, _window, cx| workbench.ai_test_model(&test_id, mproto, cx)));
            if !used {
                let remove_id = model.id.clone();
                row = row.child(self.ai_icon_button(format!("ai-model-remove-{model_index}"), "close", "Remove model", cx, move |workbench, _window, cx| workbench.ai_remove_model(&remove_id, mproto, cx)));
            }
            models_section = models_section.child(row);
        }
        scroll = scroll.child(models_section);
        scroll.into_any_element()
    }

    fn ai_provider_add_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = self.ai_muted();
        let foreground = self.color("foreground");
        let preset = services::PRESETS.get(self.ai_settings.provider_preset).copied().unwrap_or(services::PRESETS[0]);
        let mut scroll = div().id("ai-provider-add").flex_1().min_w_0().h_full().overflow_y_scroll().px(px(20.)).py(px(14.)).flex().flex_col().gap(px(12.)).text_color(foreground);
        scroll = scroll.child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child("Add Provider"));
        scroll = scroll.child(self.ai_field("Preset", {
            let mut presets = div().flex().flex_wrap().items_center().gap(px(4.));
            for (index, candidate) in services::PRESETS.iter().enumerate() {
                let selected = index == self.ai_settings.provider_preset;
                presets = presets.child(self.ai_button(format!("ai-preset-{index}"), candidate.brand, selected, cx, move |workbench, _window, cx| {
                    workbench.ai_settings.provider_preset = index;
                    let preset = services::PRESETS[index];
                    let name = unique_service_name(&workbench.chat.config.services, preset.brand, None);
                    workbench.ai_set_input(ADD_NAME, name);
                    workbench.ai_set_input(ADD_JSON, "");
                    cx.notify();
                }));
            }
            presets
        }));
        let name_value = self.ai_input_value(ADD_NAME);
        let name_duplicate = !name_value.trim().is_empty() && self.chat.config.services.iter().any(|service| service.name.to_lowercase() == name_value.trim().to_lowercase());
        scroll = scroll.child(self.ai_field("Name", self.ai_input(ADD_NAME, false, preset.brand, window, cx)));
        if name_duplicate {
            scroll = scroll.child(self.ai_hint("A provider with this name already exists.", true));
        }
        if preset.key == "newApi" {
            let json_value = self.ai_input_value(ADD_JSON);
            let imported = (!json_value.trim().is_empty()).then(|| parse_new_api(&json_value)).flatten();
            scroll = scroll.child(self.ai_field("New API connection JSON (optional)", self.ai_input(ADD_JSON, true, "Paste connection JSON or configure manually", window, cx)));
            if !json_value.trim().is_empty() && imported.is_none() {
                scroll = scroll.child(self.ai_hint("Expected a New API channel connection with a URL and key.", true));
            }
            if let Some((base_url, _)) = imported {
                scroll = scroll.child(self.ai_hint(base_url, false));
            }
        }
        scroll = scroll.child(self.ai_hint(format!("Protocol: {}. You can change the protocol and every model on the provider's page after adding it.", preset.protocol.label()), false));
        scroll.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .pt(px(4.))
                .child(self.ai_button("ai-provider-add".into(), "Add", true, cx, |workbench, _window, cx| workbench.ai_add_provider(cx)))
                .child(self.ai_button("ai-provider-add-cancel".into(), "Cancel", false, cx, |workbench, _window, cx| workbench.ai_cancel_add_provider(cx)))
                .child(div().flex_1().text_size(px(11.)).text_color(muted)),
        )
        .into_any_element()
    }

    // ------------------------------------------------------------------ Coding Agents page

    fn ai_agents_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let config = self.chat.config.clone();
        let muted = self.ai_muted();
        let query = self.ai_input_value(AGENT_SEARCH).to_lowercase();
        let specs = agents::load();
        let mut list = div().w(px(224.)).h_full().flex_none().flex().flex_col().border_r_1().border_color(self.ai_border()).bg(self.color("sideBar.background"));
        list = list.child(div().p(px(8.)).child(self.ai_search_box(AGENT_SEARCH, "Search agents", window, cx)));
        let mut rows = div().id("ai-agent-rows").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().py(px(2.));
        let visible: Vec<&agents::AgentSpec> = specs.iter().filter(|spec| query.is_empty() || spec.name.to_lowercase().contains(&query) || spec.id.to_lowercase().contains(&query)).collect();
        if visible.is_empty() {
            rows = rows.child(div().px(px(12.)).py(px(10.)).text_size(px(12.)).text_color(muted).child("No agents match"));
        }
        for (section, custom) in [("Built-in", false), ("Custom", true)] {
            let group: Vec<&agents::AgentSpec> = visible.iter().copied().filter(|spec| (spec.source == AgentSource::Custom) == custom).collect();
            if group.is_empty() {
                continue;
            }
            rows = rows.child(div().px(px(10.)).pt(px(8.)).pb(px(2.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(muted).child(section));
            for spec in group {
                let selected = !self.ai_settings.adding_agent && self.ai_settings.agent_id.as_deref() == Some(spec.id.as_str());
                let active = config.provider == "acp" && config.acp.agent == spec.id;
                let badge = if active {
                    Some("Active".to_string())
                } else if spec.source == AgentSource::Custom {
                    Some("Custom".to_string())
                } else {
                    None
                };
                let id = spec.id.clone();
                rows = rows.child(self.ai_list_row(format!("ai-agent-row-{}", spec.id), selected, spec.name.clone(), Some(spec.command_line()), badge, cx, move |workbench, cx| workbench.ai_select_agent(id.clone(), cx)));
            }
        }
        let detail = self.ai_agent_detail(window, cx);
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(
                list.child(rows).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .p(px(8.))
                        .border_t_1()
                        .border_color(self.ai_border())
                        .child(self.ai_button("ai-agent-add-open".into(), "Add Custom Agent...", false, cx, |workbench, _window, cx| workbench.ai_open_add_agent(None, cx)))
                        .child(div().text_size(px(11.)).line_height(px(15.)).text_color(muted).child("Agent files: ~/.rscode/agents/<id>.toml")),
                ),
            )
            .child(detail)
    }

    fn ai_select_agent(&mut self, id: String, cx: &mut Context<Self>) {
        self.ai_settings.agent_id = Some(id);
        self.ai_settings.adding_agent = false;
        self.ai_settings.pending_remove = None;
        self.reload_ai_inputs(cx);
        cx.notify();
    }

    fn ai_open_add_agent(&mut self, prefill: Option<(String, String, String, String, String)>, cx: &mut Context<Self>) {
        self.ai_settings.adding_agent = true;
        self.ai_settings.pending_remove = None;
        self.reload_ai_inputs(cx);
        self.ai_set_input(CUSTOM_NAME, "");
        self.ai_set_input(CUSTOM_ID, "");
        self.ai_set_input(CUSTOM_COMMAND, "");
        self.ai_set_input(CUSTOM_ARGS, "");
        self.ai_set_input(CUSTOM_ENV, "");
        if let Some((name, id, command, args, env)) = prefill {
            self.ai_set_input(CUSTOM_NAME, name);
            self.ai_set_input(CUSTOM_ID, id);
            self.ai_set_input(CUSTOM_COMMAND, command);
            self.ai_set_input(CUSTOM_ARGS, args);
            self.ai_set_input(CUSTOM_ENV, env);
        }
        cx.notify();
    }

    fn ai_cancel_add_agent(&mut self, cx: &mut Context<Self>) {
        self.ai_settings.adding_agent = false;
        self.reload_ai_inputs(cx);
        cx.notify();
    }

    fn ai_add_agent(&mut self, cx: &mut Context<Self>) {
        let name = self.ai_input_value(CUSTOM_NAME).trim().to_string();
        let id = self.ai_input_value(CUSTOM_ID).trim().to_string();
        let command = self.ai_input_value(CUSTOM_COMMAND).trim().to_string();
        let args = match agents::split_args(&self.ai_input_value(CUSTOM_ARGS)) {
            Ok(args) => args,
            Err(error) => {
                self.ai_status(false, error, cx);
                return;
            }
        };
        let env = match agents::parse_env(&self.ai_input_value(CUSTOM_ENV)) {
            Ok(env) => env,
            Err(error) => {
                self.ai_status(false, error, cx);
                return;
            }
        };
        let input = agents::CustomAgentInput { id: id.clone(), name: name.clone(), base: String::new(), command, args, env };
        match agents::save_custom_agent(&input) {
            Ok(saved) => {
                self.ai_settings.adding_agent = false;
                self.ai_settings.agent_id = Some(saved.clone());
                self.reload_ai_inputs(cx);
                let label = if name.is_empty() { saved.clone() } else { name };
                self.save_chat_config(cx);
                self.ai_status(true, format!("Added custom agent {label}. Its agent file is ready in {}.", agents::agents_dir().display()), cx);
            }
            Err(error) => self.ai_status(false, error, cx),
        }
    }

    fn ai_duplicate_agent(&mut self, cx: &mut Context<Self>) {
        let Some(spec) = self.selected_agent() else { return };
        let specs = agents::load();
        let id = unique_agent_id(&specs, &spec.id);
        let name = format!("Copy of {}", spec.name);
        let (command, args, env) = if spec.source == AgentSource::Custom && spec.base.is_none() {
            (spec.command.clone(), agents::format_args(&spec.args), agents::format_env(&spec.env))
        } else {
            (String::new(), String::new(), String::new())
        };
        self.ai_open_add_agent(Some((name, id, command, args, env)), cx);
    }

    fn ai_remove_agent(&mut self, id: String, cx: &mut Context<Self>) {
        match agents::remove_custom_agent(&id) {
            Ok(()) => {
                if self.ai_settings.agent_id.as_deref() == Some(id.as_str()) {
                    self.ai_settings.agent_id = None;
                }
                self.ai_settings.pending_remove = None;
                self.chat.reset_acp_client();
                self.reload_ai_inputs(cx);
                self.ai_status(true, "Removed the custom agent file.", cx);
            }
            Err(error) => self.ai_status(false, error, cx),
        }
    }

    fn ai_use_agent(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(spec) = agents::find(&id) else { return };
        agents::select_agent(&mut self.chat.config, &id);
        self.chat.reset_acp_client();
        self.save_chat_config(cx);
        self.ai_status(true, format!("{} is now the active coding agent.", spec.name), cx);
    }

    fn ai_save_launch(&mut self, cx: &mut Context<Self>) {
        let Some(spec) = self.selected_agent() else { return };
        let command = self.ai_input_value(AGENT_EXE).trim().to_string();
        let args = match agents::split_args(&self.ai_input_value(AGENT_ARGS)) {
            Ok(args) => args,
            Err(error) => {
                self.ai_status(false, error, cx);
                return;
            }
        };
        let env = match agents::parse_env(&self.ai_input_value(AGENT_ENV)) {
            Ok(env) => env,
            Err(error) => {
                self.ai_status(false, error, cx);
                return;
            }
        };
        let override_value = crate::ai::config::AgentOverride { command: (!command.is_empty()).then_some(command), additional_args: args, env };
        if override_value.command.is_none() && override_value.additional_args.is_empty() && override_value.env.is_empty() {
            self.chat.config.agents.remove(&spec.id);
        } else {
            self.chat.config.agents.insert(spec.id.clone(), override_value);
        }
        self.chat.reset_acp_client();
        self.save_chat_config(cx);
        self.ai_status(true, format!("Launch settings saved for {}.", spec.name), cx);
    }

    fn ai_toggle_agent_binding(&mut self, key: String, service_id: String, model_id: String, protocol: AiProtocol, cx: &mut Context<Self>) {
        let Some(service) = self.chat.config.services.iter().find(|service| service.id == service_id).cloned() else { return };
        let Some(model) = service.models.iter().find(|model| model.id == model_id && model.protocol == protocol).cloned() else { return };
        let agent_name = agents::find(key.trim_start_matches("agent/")).map(|spec| spec.name).unwrap_or_else(|| key.trim_start_matches("agent/").to_string());
        let already = self.chat.config.bindings.get(&key).is_some_and(|selection| selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol);
        let message = if already {
            self.chat.config.bindings.remove(&key);
            format!("{agent_name} uses its own sign-in again.")
        } else {
            self.chat.config.bindings.insert(key.clone(), services::AiSelection { service_id: service.id.clone(), model: model.id.clone(), protocol: model.protocol, overrides: BTreeMap::new() });
            format!("{agent_name} now uses {} / {}.", service.name, model.id)
        };
        self.chat.reset_acp_client();
        self.save_chat_config(cx);
        self.ai_status(true, message, cx);
    }

    fn ai_agent_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = self.ai_muted();
        if self.ai_settings.adding_agent {
            return self.ai_custom_agent_form(window, cx);
        }
        let Some(spec) = self.selected_agent() else {
            return div().flex_1().min_w_0().h_full().flex().items_center().justify_center().text_size(px(12.)).text_color(muted).child("Select a coding agent").into_any_element();
        };
        let config = self.chat.config.clone();
        let foreground = self.color("foreground");
        let active = config.provider == "acp" && config.acp.agent == spec.id;
        let installed = agents::is_installed(&spec);
        let launch = agents::launch_settings(&config, &spec);
        let command_line = std::iter::once(launch.command.as_str()).chain(launch.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
        let key = format!("agent/{}", spec.id);

        let mut scroll = div().id("ai-agent-detail").flex_1().min_w_0().h_full().overflow_y_scroll().px(px(20.)).py(px(14.)).flex().flex_col().gap(px(12.)).text_color(foreground);

        if self.ai_settings.pending_remove == Some(PendingRemove::Agent(spec.id.clone())) {
            let rid = spec.id.clone();
            let message = format!("Remove {} from this computer? Its tasks stay, but cannot continue until it is installed again.", spec.name);
            scroll = scroll.child(self.ai_confirm_card("Remove Agent", message, cx, move |workbench, cx| workbench.ai_remove_agent(rid.clone(), cx)));
        }

        // Header: identity, badges and actions.
        let use_id = spec.id.clone();
        let dup = self.ai_button("ai-agent-duplicate".into(), "Duplicate", false, cx, |workbench, _window, cx| workbench.ai_duplicate_agent(cx));
        let remove_id = spec.id.clone();
        let mut header = div()
            .flex()
            .items_start()
            .gap(px(10.))
            .child(div().flex_none().mt(px(2.)).child(self.icon("robot", 24., 20., self.foreground_or("icon.foreground"))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child(spec.name.clone()))
                            .child(self.ai_badge(if spec.source == AgentSource::Custom { "Custom" } else { "Built-in" }))
                            .child(self.ai_badge(if installed { "Installed" } else { "Not found on PATH" }))
                            .when(active, |row| row.child(self.ai_badge("Active"))),
                    )
                    .child(div().text_size(px(11.)).text_color(muted).child(format!("id: {}", spec.id))),
            )
            .child(div().flex_none().when(!active, |slot| slot.child(self.ai_button(format!("ai-agent-use-{}", spec.id), "Use", true, cx, move |workbench, _window, cx| workbench.ai_use_agent(use_id.clone(), cx)))))
            .child(dup);
        if spec.source == AgentSource::Custom {
            header = header.child(self.ai_icon_button("ai-agent-remove".into(), "trash", "Remove Agent", cx, move |workbench, _window, cx| workbench.ai_confirm_remove(PendingRemove::Agent(remove_id.clone()), cx)));
        }
        scroll = scroll.child(header);

        // CLI version / status.
        let mut version = div().flex().flex_col().gap(px(5.)).child(self.ai_section_title("CLI Version"));
        version = version.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().size(px(8.)).rounded(px(4.)).bg(if installed { self.color("testing.iconPassed") } else { self.color("errorForeground") }))
                .child(div().text_size(px(12.)).text_color(foreground).child(if installed { format!("{} is available on this computer.", spec.name) } else { format!("{} was not found on PATH.", spec.name) })),
        );
        version = version.child(self.ai_hint(if installed { "Install or update the CLI with its own package manager; the launch command is shown under Launch." } else { "Install it, or set an Executable under Launch to point at an existing install." }, false));
        if spec.source == AgentSource::Custom {
            version = version.child(self.ai_hint(format!("Agent file: {}", agents::agents_dir().join(format!("{}.toml", spec.id)).display()), false));
        }
        if config.acp.agent.is_empty() && !config.acp.command.trim().is_empty() {
            version = version.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().text_size(px(11.)).text_color(muted).child(format!("Manual ACP command: {}", config.acp.command)))
                    .child(self.ai_button("ai-acp-clear".into(), "Clear", false, cx, |workbench, _window, cx| {
                        workbench.chat.config.acp.command.clear();
                        workbench.chat.config.acp.args.clear();
                        workbench.chat.config.acp.env.clear();
                        workbench.chat.config.acp_preset = None;
                        workbench.chat.reset_acp_client();
                        workbench.save_chat_config(cx);
                        workbench.ai_status(true, "Cleared the manual ACP command.", cx);
                    })),
            );
        }
        scroll = scroll.child(version);

        // Sign-in hint.
        scroll = scroll.child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(self.ai_section_title("Sign In"))
                .child(div().text_size(px(12.)).text_color(foreground).child(spec.login_hint.clone()))
                .child(self.ai_hint("When no provider model is bound, the agent signs in with its own account. Bind a compatible model below to run it against a provider instead.", false)),
        );

        // Model binding (OpenIDEA's Model under Coding Agents).
        let mut model_section = div().flex().flex_col().gap(px(6.)).child(self.ai_section_title("Model"));
        if let Some((service, resolved)) = services::resolve_binding(&config, &key) {
            let unbind_key = key.clone();
            let unbind_name = spec.name.clone();
            model_section = model_section.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).text_color(foreground).child(format!("Using {} / {} ({})", service.name, resolved.model, resolved.protocol.label())))
                    .child(self.ai_button(format!("ai-agent-unbind-{}", spec.id), "Unbind", false, cx, move |workbench, _window, cx| {
                        workbench.chat.config.bindings.remove(&unbind_key);
                        workbench.chat.reset_acp_client();
                        workbench.save_chat_config(cx);
                        workbench.ai_status(true, format!("{} uses its own sign-in again.", unbind_name), cx);
                    })),
            );
        } else {
            model_section = model_section.child(self.ai_hint("The agent's own sign-in. Choose a compatible provider model to override it.", false));
        }
        let mut chips = div().flex().flex_wrap().items_center().gap(px(4.));
        let mut compatible = 0usize;
        for service in &config.services {
            for model in &service.models {
                if !model.enabled || !services::agent_accepts_protocol(spec.base_id(), model.protocol) {
                    continue;
                }
                compatible += 1;
                let bound = config.bindings.get(&key).is_some_and(|selection| selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol);
                let label = format!("{} / {}", service.name, model.id);
                let key_click = key.clone();
                let service_id = service.id.clone();
                let model_id = model.id.clone();
                let protocol = model.protocol;
                chips = chips.child(self.ai_button(format!("ai-agent-model-{}-{}-{}", service.id, model.id, short_protocol(protocol).replace(' ', "-")), &label, bound, cx, move |workbench, _window, cx| {
                    workbench.ai_toggle_agent_binding(key_click.clone(), service_id.clone(), model_id.clone(), protocol, cx)
                }));
            }
        }
        if compatible > 0 {
            model_section = model_section.child(chips);
        } else {
            model_section = model_section.child(self.ai_hint(format!("Requires a compatible model in Providers. Choose a provider and model in Providers, then bind it here or from the model picker."), false));
            model_section = model_section.child(self.ai_button("ai-agent-open-providers".into(), "Open Providers", false, cx, |workbench, _window, cx| workbench.ai_open_page(AiPage::Providers, cx)));
        }
        scroll = scroll.child(model_section);

        // Launch: command, executable, additional arguments, environment variables.
        let exe_value = self.ai_input_value(AGENT_EXE);
        let args_value = self.ai_input_value(AGENT_ARGS);
        let mut launch_section = div().flex().flex_col().gap(px(8.)).pt(px(6.)).border_t_1().border_color(self.ai_border()).child(self.ai_section_title("Launch"));
        launch_section = launch_section.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(12.)).text_color(muted).child("Command"))
                .child(div().px(px(8.)).py(px(5.)).rounded(px(4.)).border_1().border_color(self.ai_border()).bg(self.color("input.background")).text_size(px(11.)).line_height(px(16.)).text_color(foreground).child(command_line)),
        );
        let mut exe_row = div().flex().items_center().gap(px(6.)).child(div().flex_1().min_w_0().child(self.ai_input(AGENT_EXE, false, &format!("Auto-detect ({})", spec.command), window, cx)));
        if !exe_value.trim().is_empty() {
            exe_row = exe_row.child(self.ai_button("ai-agent-exe-reset".into(), "Reset", false, cx, |workbench, _window, cx| {
                workbench.ai_set_input(AGENT_EXE, "");
                cx.notify();
            }));
        }
        launch_section = launch_section.child(self.ai_field("Executable", exe_row));
        launch_section = launch_section.child(self.ai_hint(if spec.command.trim().is_empty() { "Empty: found on PATH. Applies to new sessions." } else { "Empty: uses the agent's command. Applies to new sessions." }, false));
        let mut args_row = div().flex().items_center().gap(px(6.)).child(div().flex_1().min_w_0().child(self.ai_input(AGENT_ARGS, false, "Additional arguments", window, cx)));
        if !args_value.trim().is_empty() {
            args_row = args_row.child(self.ai_button("ai-agent-args-reset".into(), "Reset", false, cx, |workbench, _window, cx| {
                workbench.ai_set_input(AGENT_ARGS, "");
                cx.notify();
            }));
        }
        launch_section = launch_section.child(self.ai_field("Additional arguments", args_row));
        launch_section = launch_section.child(self.ai_hint("Appended to the launch command. Quote values containing spaces.", false));
        launch_section = launch_section.child(self.ai_field("Environment variables", self.ai_input(AGENT_ENV, false, "NAME=value; OTHER=value", window, cx)));
        launch_section = launch_section.child(self.ai_hint("Override the agent process environment. Applies to new sessions.", false));
        launch_section = launch_section.child(div().flex().items_center().gap(px(8.)).child(self.ai_button("ai-agent-launch-save".into(), "Save Launch", true, cx, |workbench, _window, cx| workbench.ai_save_launch(cx))).child(self.ai_hint("A bound provider's base URL, key and model are injected at launch on top of these values.", false)));
        scroll = scroll.child(launch_section);
        scroll.into_any_element()
    }

    fn ai_custom_agent_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = self.ai_muted();
        let foreground = self.color("foreground");
        let mut scroll = div().id("ai-agent-add").flex_1().min_w_0().h_full().overflow_y_scroll().px(px(20.)).py(px(14.)).flex().flex_col().gap(px(10.)).text_color(foreground);
        scroll = scroll.child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(foreground).child("Add Custom Agent"));
        scroll = scroll.child(self.ai_hint("A custom agent is saved as an agent file in the agents folder and launches over the Agent Client Protocol (ACP).", false));
        scroll = scroll.child(self.ai_field("Name", self.ai_input(CUSTOM_NAME, false, "My agent", window, cx)));
        let id_value = self.ai_input_value(CUSTOM_ID).trim().to_string();
        let specs = agents::load();
        let id_invalid = !id_value.is_empty() && (id_value.chars().any(|ch| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')) || specs.iter().any(|spec| spec.id == id_value));
        scroll = scroll.child(self.ai_field("Agent ID", self.ai_input(CUSTOM_ID, false, "my-agent", window, cx)));
        if id_invalid {
            scroll = scroll.child(self.ai_hint("Use letters, digits, '-' and '_' and pick an id that is not taken yet.", true));
        }
        scroll = scroll.child(self.ai_field("Executable", self.ai_input(CUSTOM_COMMAND, false, "/path/to/agent-acp", window, cx)));
        scroll = scroll.child(self.ai_hint("Leave the executable and arguments empty and set a base agent below to copy a built-in agent's launch.", false));
        scroll = scroll.child(self.ai_field("Arguments", self.ai_input(CUSTOM_ARGS, false, "--acp", window, cx)));
        scroll = scroll.child(self.ai_field("Environment variables", self.ai_input(CUSTOM_ENV, false, "NAME=value; OTHER=value", window, cx)));
        scroll = scroll.child(self.ai_hint("Arguments are split on spaces with single or double quotes; environment variables are NAME=value pairs separated by ';'.", false));
        scroll = scroll.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .pt(px(4.))
                .child(self.ai_button("ai-custom-agent-save".into(), "Add Agent", true, cx, |workbench, _window, cx| workbench.ai_add_agent(cx)))
                .child(self.ai_button("ai-custom-agent-cancel".into(), "Cancel", false, cx, |workbench, _window, cx| workbench.ai_cancel_add_agent(cx))),
        );
        scroll.child(div().text_size(px(11.)).text_color(muted).child(format!("Saved to {} as <agent id>.toml", agents::agents_dir().display()))).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(id: &str, name: &str) -> AiService {
        AiService { id: id.into(), name: name.into(), ..AiService::default() }
    }

    #[test]
    fn endpoint_validation_accepts_https_and_local_http_only() {
        assert!(valid_endpoint("https://api.example.com/v1"));
        assert!(valid_endpoint("http://localhost:11434/v1"));
        assert!(valid_endpoint("http://127.0.0.1:1234/v1"));
        assert!(!valid_endpoint("http://api.example.com/v1"));
        assert!(!valid_endpoint("https://user:secret@api.example.com/v1"));
        assert!(!valid_endpoint("https://api.example.com/v1?x=1"));
        assert!(!valid_endpoint("ftp://api.example.com"));
        assert!(!valid_endpoint(""));
    }

    #[test]
    fn new_api_connection_json_imports_url_and_key() {
        let json = r#"{"_type":"newapi_channel_conn","url":"https://gateway.example.com/v1/","key":"test-key"}"#;
        let (url, key) = parse_new_api(json).unwrap();
        assert_eq!(url, "https://gateway.example.com");
        assert_eq!(key, "test-key");
        assert!(parse_new_api(r#"{"_type":"other","url":"https://x.example.com","key":"k"}"#).is_none());
        assert!(parse_new_api(r#"{"_type":"newapi_channel_conn","url":"http://insecure.example.com","key":"k"}"#).is_none());
        assert!(parse_new_api(r#"{"_type":"newapi_channel_conn","url":"https://x.example.com","key":"  "}"#).is_none());
        assert!(parse_new_api("not json").is_none());
    }

    #[test]
    fn provider_names_and_agent_ids_stay_unique() {
        let services = vec![service("a", "OpenAI"), service("b", "OpenAI 2")];
        assert_eq!(unique_service_name(&services, "OpenAI", None), "OpenAI 3");
        assert_eq!(unique_service_name(&services, "OpenAI", Some("a")), "OpenAI");
        assert_eq!(unique_service_name(&services, "OpenAI", Some("b")), "OpenAI 2");
        let agents = vec![agents::AgentSpec { id: "claude-copy".into(), name: "Copy".into(), command: "claude".into(), args: Vec::new(), env: BTreeMap::new(), login_hint: String::new(), base: None, source: AgentSource::Custom }];
        assert_eq!(unique_agent_id(&agents, "claude"), "claude-copy-2");
    }

    #[test]
    fn protocol_cycle_walks_every_protocol() {
        let mut protocol = AiProtocol::Responses;
        for _ in 0..PROTOCOLS.len() {
            protocol = next_protocol(protocol);
        }
        assert_eq!(protocol, AiProtocol::Responses);
        assert_eq!(short_protocol(AiProtocol::AnthropicBearer), "Anthropic Bearer");
    }
}
