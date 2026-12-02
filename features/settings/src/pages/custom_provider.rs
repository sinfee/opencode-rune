use std::{collections::HashSet, fmt, thread, time::Duration};

use opencode_i18n::t;
use opencode_kit::{client::Server, servers::ServerKey};
use opencode_ui::{palette::{Pal, kit}, popup::PopupHost, widgets};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{ButtonVariant, TextInput};
use serde_json::{Value, json};
use url::Url;

use crate::{host::SettingsHost, jobs::{SettingsJob, SettingsRequest}};

const ADAPTERS: &[(&str, &str)] = &[
    ("openai-compatible", "OpenAI-compatible (Chat Completions)"),
    ("openai/chat", "OpenAI Chat Completions"),
    ("openai/responses", "OpenAI Responses"),
    ("anthropic", "Anthropic Messages"),
    ("anthropic-compatible", "Anthropic-compatible Messages"),
    ("google", "Google Gemini"),
    ("azure/chat", "Azure OpenAI Chat Completions"),
    ("azure/responses", "Azure OpenAI Responses"),
    ("openrouter", "OpenRouter"),
    ("xai", "xAI"),
];

#[derive(Default)]
pub(crate) struct State {
    phase: Phase,
    scratch: TextEdit,
}

#[derive(Default)]
enum Phase {
    #[default]
    Closed,
    Editing(Box<Form>),
    Saving(Box<Form>),
    RetryKey(Box<Form>),
    SavingKey(Box<Form>),
}

struct Form {
    server: ServerKey,
    adapter: String,
    id: TextEdit,
    name: TextEdit,
    endpoint: TextEdit,
    models: TextEdit,
    key: TextEdit,
    error: Option<&'static str>,
}

impl Form {
    fn new(server: ServerKey) -> Self {
        Self {
            server,
            adapter: ADAPTERS[0].0.into(),
            id: TextEdit::new(""),
            name: TextEdit::new(""),
            endpoint: TextEdit::new(""),
            models: TextEdit::new(""),
            key: TextEdit::new(""),
            error: None,
        }
    }

    fn config(&self) -> Result<Value, &'static str> {
        let id = self.id.text.trim();
        if !id.as_bytes().first().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            || !id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        {
            return Err(t!("rune.customProvider.invalidId"));
        }
        let name = self.name.text.trim();
        if name.is_empty() {
            return Err(t!("rune.customProvider.invalidName"));
        }
        let endpoint = self.endpoint.text.trim();
        if !Url::parse(endpoint).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https") && url.has_host() && url.username().is_empty()
                && url.password().is_none() && url.query().is_none() && url.fragment().is_none()
        }) {
            return Err(t!("rune.customProvider.invalidEndpoint"));
        }
        let mut seen = HashSet::new();
        let mut models = serde_json::Map::new();
        for id in self.models.text.split([',', '，']).map(str::trim) {
            if id.is_empty() || id.chars().any(|ch| ch.is_whitespace() || ch.is_control() || ch == '#') || !seen.insert(id) {
                return Err(t!("rune.customProvider.invalidModels"));
            }
            models.insert(id.into(), json!({ "name": id }));
        }
        Ok(json!({
            "name": name,
            "package": format!("@opencode/ai/providers/{}", self.adapter),
            "settings": { "baseURL": endpoint.trim_end_matches('/') },
            "models": models,
        }))
    }
}

impl State {
    pub(crate) fn blur(&mut self) {
        if let Some(form) = match &mut self.phase {
            Phase::Closed => None,
            Phase::Editing(form) | Phase::Saving(form) | Phase::RetryKey(form) | Phase::SavingKey(form) => Some(form),
        } {
            for field in [&mut form.id, &mut form.name, &mut form.endpoint, &mut form.models, &mut form.key] {
                field.focused = false;
            }
        }
    }

    fn field(&mut self, field: fn(&mut Form) -> &mut TextEdit) -> &mut TextEdit {
        match &mut self.phase {
            Phase::Editing(form) | Phase::RetryKey(form) => field(form),
            _ => &mut self.scratch,
        }
    }
}

#[derive(Clone)]
pub struct SaveRequest {
    server: ServerKey,
    id: String,
    config: Option<Value>,
    key: String,
}

impl fmt::Debug for SaveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaveCustomProvider").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct SaveReply {
    server: ServerKey,
    outcome: Outcome,
}

#[derive(Clone, Debug)]
enum Outcome {
    Saved,
    Duplicate,
    ConfigFailed,
    KeyFailed,
}

pub(crate) fn save(server: &Server, request: SaveRequest) -> SaveReply {
    let SaveRequest { server: target, id, config, key } = request;
    let outcome = (|| {
        if let Some(config) = config {
            let Ok(entries) = server.get("/api/config") else { return Outcome::ConfigFailed };
            let Some(entries) = entries.as_array() else { return Outcome::ConfigFailed };
            let Ok(integrations) = server.integrations(None) else { return Outcome::ConfigFailed };
            if entries.iter().any(|entry| entry["info"]["providers"].get(&id).is_some())
                || integrations.iter().any(|integration| integration.id == id)
            {
                return Outcome::Duplicate;
            }
            if server.write("PATCH", "/api/experimental/config", Some(json!({ "providers": { (&id): config } }))).is_err() {
                return Outcome::ConfigFailed;
            }
        }

        // 配置重载完成后，才能为新供应商写入凭据。
        if !key.is_empty() {
            for attempt in 0..20 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(200));
                }
                if server.integration(&id, None).is_ok() {
                    return if server.connect_key(&id, None, &key, None).is_ok() { Outcome::Saved } else { Outcome::KeyFailed };
                }
            }
            return Outcome::KeyFailed;
        }
        Outcome::Saved
    })();
    SaveReply { server: target, outcome }
}

pub(crate) fn apply_reply(host: &mut dyn SettingsHost, reply: SaveReply, tx: &mut Tx) {
    let state = &mut host.settings_pages_mut().custom_provider;
    let state_server = match &state.phase {
        Phase::Saving(form) | Phase::SavingKey(form) => &form.server,
        _ => return,
    };
    if *state_server != reply.server {
        return;
    }
    let (Phase::Saving(mut form) | Phase::SavingKey(mut form)) = std::mem::take(&mut state.phase) else { return };
    tx.instant();
    state.phase = match reply.outcome {
        Outcome::Saved => Phase::Closed,
        Outcome::KeyFailed => Phase::RetryKey(form),
        Outcome::ConfigFailed | Outcome::Duplicate => {
            form.error = Some(match reply.outcome {
                Outcome::Duplicate => t!("rune.customProvider.duplicate"),
                _ => t!("rune.customProvider.configFailed"),
            });
            Phase::Editing(form)
        }
    };
    if matches!(reply.outcome, Outcome::Saved | Outcome::KeyFailed) {
        host.sync_catalogs(None);
    }
    if matches!(reply.outcome, Outcome::Saved) {
        host.toast_succeed(t!("rune.customProvider.saved").into(), String::new());
    }
}

fn pick_adapter(host: &mut dyn SettingsHost, adapter: &str, _: &mut Tx) {
    if let Phase::Editing(form) = &mut host.settings_pages_mut().custom_provider.phase {
        form.adapter = adapter.into();
    }
}

fn submit(host: &mut dyn SettingsHost, tx: &mut Tx) {
    let target = super::servers::inventory::selected(host).key;
    let state = &mut host.settings_pages_mut().custom_provider;
    let (form, config) = match &mut state.phase {
        Phase::Editing(form) if form.server == target => match form.config() {
            Ok(config) => (form, Some(config)),
            Err(error) => {
                form.error = Some(error);
                tx.instant();
                return;
            }
        },
        Phase::RetryKey(form) if form.server == target && !form.key.text.trim().is_empty() => (form, None),
        _ => return,
    };
    tx.instant();
    let saving_config = config.is_some();
    let request = SaveRequest { server: target.clone(), id: form.id.text.trim().into(), config, key: form.key.text.trim().into() };
    form.error = None;
    let (Phase::Editing(form) | Phase::RetryKey(form)) = std::mem::take(&mut state.phase) else { return };
    state.phase = if saving_config { Phase::Saving(form) } else { Phase::SavingKey(form) };
    host.spawn_job(SettingsJob::ForServer { server: target, request: SettingsRequest::SaveCustomProvider(request) });
}

pub(super) fn view<H: SettingsHost + PopupHost + 'static>(s: &H, p: &Pal) -> El {
    let target = super::servers::inventory::selected(s).key;
    let phase = &s.settings_pages().custom_provider.phase;
    let (form, busy, retry) = match phase {
        Phase::Editing(form) if form.server == target => (form, false, false),
        Phase::Saving(form) if form.server == target => (form, true, false),
        Phase::RetryKey(form) if form.server == target => (form, false, true),
        Phase::SavingKey(form) if form.server == target => (form, true, true),
        _ => return row().child(
            widgets::button(t!("rune.customProvider.add"), ButtonVariant::Outline)
                .disabled(matches!(phase, Phase::Saving(_) | Phase::SavingKey(_) | Phase::RetryKey(_)))
                .on_press_tx(move |s: &mut H, tx: &mut Tx| {
                    tx.instant();
                    s.settings_pages_mut().custom_provider.phase = Phase::Editing(Box::new(Form::new(target.clone())));
                    tx.focus("settings-custom-provider-id", true);
                })
                .build(kit(p))
                .key("settings-custom-provider-add"),
        ),
    };
    let field = |key, label, value, access: fn(&mut Form) -> &mut TextEdit, secure| {
        let input = TextInput::new(value).width(None).label(label).spellcheck(false).disabled(busy)
            .on_edit(move |s: &mut H| s.settings_pages_mut().custom_provider.field(access));
        let input = if secure { input.secure() } else { input };
        col().gap(6.0)
            .child(text(label).font(super::NAME).color(p.text))
            .child(input.build(kit(p)).key(key))
    };
    let adapter_label = t!("rune.customProvider.adapter");
    let mut body = col().w_full().gap(12.0);
    if retry {
        body = body.child(text(t!("rune.customProvider.keyFailed")).font(super::BODY).color(p.text));
    } else {
        let adapter = if busy {
            text(ADAPTERS.iter().find(|(id, _)| *id == form.adapter).map_or("", |(_, name)| *name)).font(super::BODY).color(p.text)
        } else {
            super::select(s, p, "settings-custom-provider-adapter", adapter_label,
                ADAPTERS.iter().map(|(id, name)| ((*id).into(), (*name).into())).collect(),
                &form.adapter, pick_adapter)
        };
        body = body
            .child(field("settings-custom-provider-id", t!("rune.customProvider.id"), &form.id, |f| &mut f.id, false))
            .child(field("settings-custom-provider-name", t!("rune.customProvider.name"), &form.name, |f| &mut f.name, false))
            .child(row().gap(12.0).center_y().child(text(adapter_label).font(super::NAME).color(p.text)).child(adapter))
            .child(field("settings-custom-provider-endpoint", t!("rune.customProvider.endpoint"), &form.endpoint, |f| &mut f.endpoint, false))
            .child(field("settings-custom-provider-models", t!("rune.customProvider.models"), &form.models, |f| &mut f.models, false));
    }
    body = body.child(field("settings-custom-provider-key", t!("rune.customProvider.key"), &form.key, |f| &mut f.key, true));
    if let Some(error) = form.error {
        body = body.child(text(error).font(super::BODY).color(p.text));
    }
    let save_label = if retry { t!("common.retry") } else { t!("rune.customProvider.save") };
    body.child(row().gap(8.0)
        .child(widgets::button(save_label, ButtonVariant::Submit)
            .disabled(busy || (retry && form.key.text.trim().is_empty()))
            .on_press_tx(|s: &mut H, tx: &mut Tx| submit(s, tx))
            .build(kit(p)).key("settings-custom-provider-save").busy(busy))
        .child(widgets::button(t!("common.cancel"), ButtonVariant::Ghost).disabled(busy)
            .on_press_tx(|s: &mut H, tx: &mut Tx| {
                tx.instant();
                s.settings_pages_mut().custom_provider.phase = Phase::Closed;
                tx.focus("settings-custom-provider-add", true);
            })
            .build(kit(p)).key("settings-custom-provider-cancel")))
}
