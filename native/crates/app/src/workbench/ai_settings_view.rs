//! The AI Settings editor page: a real editor-area page for the built-in chat endpoint, shared AI providers and
//! their models, model bindings and the coding-agent catalogue (instead of configuration QuickPicks).

use std::collections::BTreeMap;

use gpui::{AnyElement, ClickEvent, Context, Div, FocusHandle, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, prelude::*, px};

use super::Workbench;
use super::dialog_view::ShownInput;
use super::input_box_view::{InputId, InputLook};
use super::keybindings_editor_view::ModalHeader;
use crate::ai::agents;
use crate::ai::services::{self, AiModel, AiProtocol, AiSelection, AiService};
use crate::input_box::InputBox;

const CHAT_BASE_URL: usize = 0;
const CHAT_API_KEY: usize = 1;
const CHAT_MODEL: usize = 2;
const NEW_NAME: usize = 3;
const NEW_URL: usize = 4;
const NEW_KEY: usize = 5;
const SERVICE_BASE: usize = 6;

fn service_url_input(service: usize) -> usize {
    SERVICE_BASE + service * 3
}

fn service_key_input(service: usize) -> usize {
    SERVICE_BASE + service * 3 + 1
}

fn service_model_input(service: usize) -> usize {
    SERVICE_BASE + service * 3 + 2
}

pub struct AiSettingsState {
    pub open: bool,
    /// Index into `services::PRESETS` chosen in the Add Provider form.
    pub preset: usize,
    /// Inline banner: `(ok, message)`.
    pub status: Option<(bool, String)>,
    pub modal_focus: FocusHandle,
}

impl AiSettingsState {
    pub fn new(cx: &mut Context<Workbench>) -> Self {
        AiSettingsState { open: false, preset: 0, status: None, modal_focus: cx.focus_handle() }
    }
}

impl Workbench {
    pub(super) fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_preferences_editor(super::modal_editor_group::AI_SETTINGS_EDITOR_PATH, window, cx);
        self.ai_settings.open = true;
        self.ai_settings.status = None;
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
        if let Some(input) = self.ai_inputs.first() {
            let focus = input.focus.clone();
            window.focus(&focus, cx);
            self.blink_caret(InputId::AiSettings(0), window, cx);
        } else {
            let focus = self.ai_settings.modal_focus.clone();
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn ai_status(&mut self, ok: bool, message: impl Into<String>, cx: &mut Context<Self>) {
        self.ai_settings.status = Some((ok, message.into()));
        cx.notify();
    }

    fn reload_ai_inputs(&mut self, cx: &mut Context<Self>) {
        let openai = self.chat.config.openai.clone();
        let preset = services::PRESETS.get(self.ai_settings.preset).copied().unwrap_or(services::PRESETS[0]);
        let mut values = vec![openai.base_url, openai.api_key, openai.model, String::new(), preset.url.to_string(), String::new()];
        for service in &self.chat.config.services {
            values.push(service.base_url.clone());
            values.push(service.api_key.clone().unwrap_or_default());
            values.push(String::new());
        }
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

    fn ai_card(&self) -> Div {
        let background = self.theme.color("editorWidget.background").unwrap_or_else(|| self.color("sideBar.background"));
        div().flex().flex_col().gap(px(10.)).p(px(16.)).rounded(px(8.)).border_1().border_color(self.ai_border()).bg(background)
    }

    fn ai_heading(&self, title: &str, description: &str) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(self.color("foreground")).child(title.to_string()))
            .child(div().text_size(px(12.)).line_height(px(18.)).text_color(self.ai_muted()).child(description.to_string()))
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
            self.theme.color("button.secondaryBackground").unwrap_or_else(|| self.color("editorWidget.background"))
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

    fn ai_form_row(&self, label: &str, input: Div) -> Div {
        div().flex().items_center().gap(px(12.)).child(div().w(px(130.)).flex_none().text_size(px(12.)).text_color(self.ai_muted()).child(label.to_string())).child(input)
    }

    fn ai_input_box(&self, index: usize, password: bool, placeholder: &str, window: &Window, cx: &mut Context<Self>) -> Div {
        let focused = self.input_focus(InputId::AiSettings(index)).is_focused(window);
        let border = if focused { self.color("focusBorder") } else { self.color("input.border") };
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
            .child(self.input_text(InputId::AiSettings(index), InputLook { password, placeholder: Some(placeholder.to_string()), focused }, cx))
    }

    pub(super) fn ai_settings_widget(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let header = ModalHeader { icon: "settings-gear", title: "AI Settings", json_title: "", json_command: "", json_args: Vec::new(), resource: None, args: Vec::new() };
        let focus = self.ai_settings.modal_focus.clone();
        self.modal_editor_part(header, &focus, window, cx, |workbench, width, height, window, cx| workbench.ai_settings_pane(width, height, window, cx))
    }

    fn ai_settings_pane(&mut self, width: f32, height: f32, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let foreground = self.color("foreground");
        let mut content = div().w_full().max_w(px(920.)).mx_auto().px(px(24.)).py(px(16.)).flex().flex_col().gap(px(16.));
        if let Some((ok, message)) = self.ai_settings.status.clone() {
            let (icon, color) = if ok { ("info", self.color("testing.iconPassed")) } else { ("error", self.color("errorForeground")) };
            content = content.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .p(px(10.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(self.ai_border())
                    .bg(self.theme.color("editorWidget.background").unwrap_or_else(|| self.color("sideBar.background")))
                    .child(div().flex_none().mt(px(1.)).child(self.icon(icon, 16., 14., color)))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(18.)).text_color(foreground).child(message)),
            );
        }
        let builtin = self.ai_builtin_chat_section(window, cx);
        content = content.child(builtin);
        let providers = self.ai_providers_section(window, cx);
        content = content.child(providers);
        let agents_section = self.ai_agents_section(cx);
        content = content.child(agents_section);
        div()
            .w(px(width))
            .h(px(height))
            .flex()
            .flex_col()
            .bg(self.color("editor.background"))
            .text_size(px(13.))
            .text_color(foreground)
            .child(div().id("ai-settings-scroll").flex_1().min_h_0().overflow_y_scroll().child(content))
            .into_any_element()
    }

    fn ai_builtin_chat_section(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let muted = self.ai_muted();
        let bound = services::resolve_binding(&self.chat.config, "chat");
        let mut card = self.ai_card().child(self.ai_heading(
            "Built-in Chat",
            "OpenAI-compatible Chat Completions endpoint for the built-in Agent and Ask modes. A provider model bound to Chat under Providers takes precedence over these fields.",
        ));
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
        let base = self.ai_input_box(CHAT_BASE_URL, false, "https://api.openai.com/v1", window, cx);
        let key = self.ai_input_box(CHAT_API_KEY, true, "API key (empty for local endpoints)", window, cx);
        let model = self.ai_input_box(CHAT_MODEL, false, "gpt-4o-mini", window, cx);
        card.child(self.ai_form_row("Base URL", base))
            .child(self.ai_form_row("API key", key))
            .child(self.ai_form_row("Model", model))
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

    fn ai_providers_section(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let config = self.chat.config.clone();
        let muted = self.ai_muted();
        let agents_list = agents::load();
        let mut card = self.ai_card().child(self.ai_heading(
            "Providers",
            "Shared AI endpoints (OpenAI, Anthropic, Gemini and compatible services). Add a provider, fetch or add its models, then bind a model to Built-in Chat or to a coding agent. A bound model's endpoint, key and model name are injected into the agent process when it starts.",
        ));
        if config.services.is_empty() {
            card = card.child(div().text_size(px(12.)).text_color(muted).child("No providers yet. Add one with the form below."));
        }
        for (service_index, service) in config.services.iter().enumerate() {
            let url_input = self.ai_input_box(service_url_input(service_index), false, "https://api.example.com/v1", window, cx);
            let key_input = self.ai_input_box(service_key_input(service_index), true, "API key (empty if not needed)", window, cx);
            let add_model_input = self.ai_input_box(service_model_input(service_index), false, "model id", window, cx);
            let service_id = service.id.clone();
            let service_name = service.name.clone();
            let mut provider = self
                .ai_card()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(self.color("foreground")).child(service.name.clone()))
                        .child(self.ai_badge(service.protocol.label()))
                        .when(service.api_key.as_deref().is_some_and(|key| !key.is_empty()), |row| row.child(self.ai_badge("API key set")))
                        .child(div().flex_1())
                        .child({
                            let id = service_id.clone();
                            let save_name = service_name.clone();
                            self.ai_button(format!("ai-svc-save-{service_index}"), "Save", false, cx, move |workbench, _window, cx| {
                                let base_url = workbench.ai_input_value(service_url_input(service_index)).trim().trim_end_matches('/').to_string();
                                let api_key = workbench.ai_input_value(service_key_input(service_index)).trim().to_string();
                                let Some(existing) = workbench.ai_service_mut(&id) else { return };
                                let mut updated = existing.clone();
                                updated.base_url = base_url;
                                updated.api_key = (!api_key.is_empty()).then_some(api_key);
                                updated.has_key = updated.api_key.is_some();
                                if let Err(error) = updated.validate() {
                                    workbench.ai_status(false, error, cx);
                                    return;
                                }
                                *existing = updated;
                                workbench.save_chat_config(cx);
                                workbench.reload_ai_inputs(cx);
                                workbench.ai_status(true, format!("{} saved.", save_name), cx);
                            })
                        })
                        .child({
                            let id = service_id.clone();
                            let name = service_name.clone();
                            self.ai_button(format!("ai-svc-discover-{service_index}"), "Discover Models", false, cx, move |workbench, _window, cx| {
                                let Some(service) = workbench.chat.config.services.iter().find(|service| service.id == id).cloned() else { return };
                                let id = service.id.clone();
                                let name = name.clone();
                                workbench.ai_status(true, format!("Listing models from {name}…"), cx);
                                cx.spawn(async move |workbench, cx| {
                                    let fetch = cx.background_executor().spawn(async move { services::list_models(&service) });
                                    let result = fetch.await;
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
                                                workbench.reload_ai_inputs(cx);
                                                workbench.ai_status(true, format!("{name}: found {} model(s), added {added} new.", ids.len()), cx);
                                            }
                                            Err(error) => workbench.ai_status(false, format!("Could not list models from {name}: {error}"), cx),
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })
                        })
                        .child({
                            let remove_id = service_id.clone();
                            self.ai_button(format!("ai-svc-remove-{service_index}"), "Remove", false, cx, move |workbench, _window, cx| {
                            let some_service = workbench.chat.config.services.iter().find(|service| service.id == remove_id).cloned();
                            let Some(service) = some_service else { return };
                            workbench.chat.config.services.retain(|candidate| candidate.id != service.id);
                            workbench.chat.config.bindings.retain(|_, selection| selection.service_id != service.id);
                            workbench.chat.reset_acp_client();
                            workbench.save_chat_config(cx);
                            workbench.reload_ai_inputs(cx);
                            workbench.ai_status(true, format!("Removed {}.", service.name), cx);
                        })}),
                )
                .child(self.ai_form_row("Base URL", url_input))
                .child(self.ai_form_row("API key", key_input));
            if service.models.is_empty() {
                provider = provider.child(div().text_size(px(12.)).text_color(muted).child("No models yet. Click Discover Models or type a model id below."));
            }
            for (model_index, model) in service.models.iter().enumerate() {
                let test_id = service_id.clone();
                let test_name = service_name.clone();
                let test_model_id = model.id.clone();
                let mut row = div().flex().flex_col().gap(px(6.)).p(px(10.)).rounded(px(6.)).border_1().border_color(self.ai_border()).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(self.icon("sparkle", 14., 12., self.foreground_or("icon.foreground")))
                        .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(self.color("foreground")).child(model.id.clone()))
                        .child(self.ai_badge(model.protocol.label()))
                        .when(!model.enabled, |head| head.child(self.ai_badge("disabled")))
                        .child(div().flex_1())
                        .child(self.ai_button(format!("ai-model-test-{service_index}-{model_index}"), "Test", false, cx, move |workbench, _window, cx| {
                            let Some(service) = workbench.chat.config.services.iter().find(|service| service.id == test_id).cloned() else { return };
                            let Some(selected) = service.models.iter().find(|candidate| candidate.id == test_model_id).cloned() else { return };
                            let label = format!("{} / {}", test_name, selected.id);
                            workbench.ai_status(true, format!("Testing {label}…"), cx);
                            cx.spawn(async move |workbench, cx| {
                                let target_service = service.clone();
                                let target_model = selected.clone();
                                let result = cx.background_executor().spawn(async move { services::test_model(&target_service, &target_model) }).await;
                                let _ = workbench.update(cx, |workbench, cx| match result {
                                    Ok(()) => workbench.ai_status(true, format!("{label} answered OK."), cx),
                                    Err(error) => workbench.ai_status(false, format!("{label} did not answer: {error}"), cx),
                                });
                            })
                            .detach();
                        })),
                );
                let mut bindings = div().flex().flex_wrap().items_center().gap(px(6.)).child(div().text_size(px(11.)).text_color(muted).child("Use with"));
                if model.protocol == AiProtocol::ChatCompletions {
                    let bound = config.bindings.get("chat").is_some_and(|selection| selection.service_id == service.id && selection.model == model.id);
                    bindings = bindings.child(self.ai_button(
                        format!("ai-bind-chat-{service_index}-{model_index}"),
                        if bound { "✓ Built-in Chat" } else { "Built-in Chat" },
                        bound,
                        cx,
                        move |workbench, _window, cx| workbench.ai_toggle_binding("chat", service_index, model_index, true, cx),
                    ));
                }
                for spec in &agents_list {
                    if !services::agent_accepts_protocol(spec.base_id(), model.protocol) {
                        continue;
                    }
                    let key = format!("agent/{}", spec.id);
                    let bound = config.bindings.get(&key).is_some_and(|selection| selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol);
                    let label = if bound { format!("✓ {}", spec.name) } else { spec.name.clone() };
                    let key_for_click = key.clone();
                    bindings = bindings.child(self.ai_button(
                        format!("ai-bind-{service_index}-{model_index}-{}", spec.id),
                        &label,
                        bound,
                        cx,
                        move |workbench, _window, cx| {
                            let key = key_for_click.clone();
                            workbench.ai_toggle_binding(&key, service_index, model_index, false, cx);
                        },
                    ));
                }
                row = row.child(bindings);
                provider = provider.child(row);
            }
            provider = provider.child(self.ai_form_row(
                "Add model",
                div().flex().items_center().gap(px(8.)).child(add_model_input).child(self.ai_button(format!("ai-model-add-{service_index}"), "Add Model", false, cx, move |workbench, _window, cx| {
                    let model_id = workbench.ai_input_value(service_model_input(service_index)).trim().to_string();
                    if model_id.is_empty() {
                        workbench.ai_status(false, "Enter a model id first.", cx);
                        return;
                    }
                    let Some(service) = workbench.chat.config.services.get(service_index) else { return };
                    let protocol = service.protocol;
                    let name = service.name.clone();
                    if service.models.iter().any(|known| known.id == model_id) {
                        workbench.ai_status(false, format!("{name} already lists {model_id}."), cx);
                        return;
                    }
                    if let Some(service) = workbench.chat.config.services.get_mut(service_index) {
                        service.models.push(AiModel { id: model_id.clone(), protocol, enabled: true });
                    }
                    workbench.save_chat_config(cx);
                    workbench.reload_ai_inputs(cx);
                    workbench.ai_status(true, format!("Added {model_id} to {name}."), cx);
                }))),
            );
            card = card.child(provider);
        }

        // Add Provider form.
        let mut presets = div().flex().flex_wrap().items_center().gap(px(6.));
        for (index, preset) in services::PRESETS.iter().enumerate() {
            let selected = index == self.ai_settings.preset;
            presets = presets.child(self.ai_button(format!("ai-preset-{index}"), preset.brand, selected, cx, move |workbench, _window, cx| {
                let preset = services::PRESETS[index];
                workbench.ai_settings.preset = index;
                if !preset.url.is_empty() {
                    workbench.ai_set_input(NEW_URL, preset.url);
                }
                let current_name = workbench.ai_input_value(NEW_NAME);
                if current_name.trim().is_empty() || services::PRESETS.iter().any(|candidate| candidate.brand == current_name.trim()) {
                    workbench.ai_set_input(NEW_NAME, preset.brand);
                }
                workbench.ai_status(true, format!("{} preset selected ({}).", preset.brand, preset.protocol.label()), cx);
            }));
        }
        let name_input = self.ai_input_box(NEW_NAME, false, "Provider name", window, cx);
        let url_input = self.ai_input_box(NEW_URL, false, "https://api.example.com/v1", window, cx);
        let key_input = self.ai_input_box(NEW_KEY, true, "API key (optional for local endpoints)", window, cx);
        let mut add = self.ai_card().child(self.ai_heading("Add Provider", "Pick a preset, adjust the base URL and key, then add the provider. Models can be discovered or added on its card.")).child(presets);
        add = add
            .child(self.ai_form_row("Name", name_input))
            .child(self.ai_form_row("Base URL", url_input))
            .child(self.ai_form_row("API key", key_input))
            .child(div().flex().justify_end().child(self.ai_button("ai-provider-add".into(), "Add Provider", true, cx, |workbench, _window, cx| {
                let preset = services::PRESETS.get(workbench.ai_settings.preset).copied().unwrap_or(services::PRESETS[0]);
                let mut name = workbench.ai_input_value(NEW_NAME).trim().to_string();
                if name.is_empty() {
                    name = preset.brand.to_string();
                }
                let existing: Vec<String> = workbench.chat.config.services.iter().map(|service| service.name.to_lowercase()).collect();
                let mut unique = name.clone();
                let mut suffix = 2;
                while existing.contains(&unique.to_lowercase()) {
                    unique = format!("{name} {suffix}");
                    suffix += 1;
                }
                let base_url = workbench.ai_input_value(NEW_URL).trim().trim_end_matches('/').to_string();
                let api_key = workbench.ai_input_value(NEW_KEY).trim().to_string();
                let mut service = services::new_service(preset.key, &unique);
                service.base_url = if base_url.is_empty() { preset.url.to_string() } else { base_url };
                if !api_key.is_empty() {
                    service.api_key = Some(api_key);
                    service.has_key = true;
                }
                if let Err(error) = service.validate() {
                    workbench.ai_status(false, error, cx);
                    return;
                }
                let added = service.name.clone();
                workbench.chat.config.services.push(service);
                workbench.save_chat_config(cx);
                workbench.reload_ai_inputs(cx);
                workbench.ai_status(true, format!("Added {added}. Use Discover Models on its card to fetch the available models."), cx);
            })));
        card.child(add)
    }

    /// Binds (or unbinds) the provider model at `(service_index, model_index)` to `key` (`chat` or `agent/<id>`).
    fn ai_toggle_binding(&mut self, key: &str, service_index: usize, model_index: usize, chat: bool, cx: &mut Context<Self>) {
        let Some(service) = self.chat.config.services.get(service_index).cloned() else { return };
        let Some(model) = service.models.get(model_index).cloned() else { return };
        let already = self.chat.config.bindings.get(key).is_some_and(|selection| selection.service_id == service.id && selection.model == model.id && selection.protocol == model.protocol);
        let label = if already {
            self.chat.config.bindings.remove(key);
            format!("Unbound {} from {}.", key.trim_start_matches("agent/"), model.id)
        } else {
            self.chat.config.bindings.insert(
                key.to_string(),
                AiSelection { service_id: service.id.clone(), model: model.id.clone(), protocol: model.protocol, overrides: BTreeMap::new() },
            );
            if chat {
                self.chat.config.provider = "openai".into();
            }
            if key == "chat" {
                format!("Chat now uses {} / {}.", service.name, model.id)
            } else {
                format!("{} now uses {} / {}.", key.trim_start_matches("agent/"), service.name, model.id)
            }
        };
        self.chat.reset_acp_client();
        self.save_chat_config(cx);
        self.ai_status(true, label, cx);
    }

    fn ai_agents_section(&self, cx: &mut Context<Self>) -> Div {
        let config = self.chat.config.clone();
        let muted = self.ai_muted();
        let specs = agents::load();
        let mut card = self
            .ai_card()
            .child(self.ai_heading("Coding Agents", "CLI coding agents driven over the Agent Client Protocol (ACP). The active agent runs when you send a chat message; a provider model bound to an agent is injected into its process at launch."));
        for spec in specs {
            let key = format!("agent/{}", spec.id);
            let current = config.provider == "acp" && config.acp.agent == spec.id;
            let installed = agents::is_installed(&spec);
            let mut info = div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(self.color("foreground")).child(spec.name.clone()))
                        .child(self.ai_badge(if spec.source == agents::AgentSource::Custom { "Custom" } else { "Built-in" }))
                        .child(self.ai_badge(if installed { "Installed" } else { "Not found on PATH" }))
                        .when(current, |row| row.child(self.ai_badge("Current"))),
                )
                .child(div().text_size(px(11.)).text_color(muted).child(spec.command_line()))
                .child(div().text_size(px(11.)).text_color(muted).child(if installed { spec.login_hint.clone() } else { format!("{} — install it or override the command in {}", spec.login_hint, agents::agents_dir().display()) }));
            if let Some((service, resolved)) = services::resolve_binding(&config, &key) {
                let key_for_click = key.clone();
                let agent_name = spec.name.clone();
                info = info.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .mt(px(2.))
                        .child(div().text_size(px(11.)).text_color(self.foreground_or("icon.foreground")).child(format!("Model: {} / {}", service.name, resolved.model)))
                        .child(self.ai_button(format!("ai-agent-unbind-{}", spec.id), "Unbind", false, cx, move |workbench, _window, cx| {
                            workbench.chat.config.bindings.remove(&key_for_click);
                            workbench.chat.reset_acp_client();
                            workbench.save_chat_config(cx);
                            workbench.ai_status(true, format!("{agent_name} uses its own sign-in again."), cx);
                        })),
                );
            } else {
                info = info.child(div().text_size(px(11.)).text_color(muted).child("Model: the agent's own sign-in. Bind a provider model to it under Providers to override."));
            }
            let mut row = div().flex().items_center().gap(px(10.)).p(px(10.)).rounded(px(6.)).border_1().border_color(self.ai_border()).child(self.icon("robot", 20., 16., self.foreground_or("icon.foreground"))).child(info);
            if !current {
                let agent_id = spec.id.clone();
                let agent_name = spec.name.clone();
                row = row.child(self.ai_button(format!("ai-agent-use-{}", spec.id), "Use", true, cx, move |workbench, _window, cx| {
                    agents::select_agent(&mut workbench.chat.config, &agent_id);
                    workbench.chat.reset_acp_client();
                    workbench.save_chat_config(cx);
                    workbench.ai_status(true, format!("{agent_name} is now the active coding agent."), cx);
                }));
            }
            card = card.child(row);
        }
        if config.acp.agent.is_empty() && !config.acp.command.trim().is_empty() {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().text_size(px(12.)).text_color(muted).child(format!("Manual ACP command: {}", config.acp.command)))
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
        } else {
            card = card.child(div().text_size(px(11.)).text_color(muted).child(format!(
                "Custom agents are read from {} — one <id>.toml per agent with name, command, args and [env]; set base = \"<built-in id>\" to copy a built-in agent.",
                agents::agents_dir().display()
            )));
        }
        card
    }
}