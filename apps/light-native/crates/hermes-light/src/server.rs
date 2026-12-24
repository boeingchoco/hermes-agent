//! The connected gateway as the views see it: the client handle plus what is cached per profile.

use crate::i18n::t;
use gpui_kit::*;
use hermes_client::api::{Models, Profile, SlashCommand};
use hermes_client::client::{Client, ConnState};
use hermes_client::error::Error;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// What a new chat of a profile starts with.
#[derive(Clone, Default)]
pub struct Defaults {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
}

pub struct Server {
    pub client: Client,
    /// Id and label of the saved connection.
    pub id: String,
    pub label: String,
    pub state: ConnState,
    /// Set after a second without a connection. Short breaks heal unnoticed.
    pub unreachable: bool,
    pub profiles: Vec<Profile>,
    pub models: HashMap<String, Arc<Models>>,
    pub commands: HashMap<String, Arc<Vec<SlashCommand>>>,
    pub defaults: HashMap<String, Defaults>,
}

impl Server {
    pub fn new(client: Client, id: String, label: String) -> Self {
        let state = client.state();
        Self {
            client,
            id,
            label,
            state,
            unreachable: false,
            profiles: Vec::new(),
            models: HashMap::new(),
            commands: HashMap::new(),
            defaults: HashMap::new(),
        }
    }

    pub fn set_state(&mut self, state: ConnState, cx: &mut Context<Self>) {
        self.state = state;
        if self.online() {
            self.unreachable = false;
        } else if !self.unreachable {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(1200)).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.online() && !this.unreachable {
                        this.unreachable = true;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub fn online(&self) -> bool {
        matches!(self.state, ConnState::Online { .. })
    }

    /// The name the user knows this agent by.
    pub fn agent_name(&self, profile: &str) -> String {
        self.profiles
            .iter()
            .find(|p| p.name == profile)
            .map(|p| p.label.trim())
            .filter(|label| !label.is_empty() && *label != "default")
            .unwrap_or("Hermes")
            .to_owned()
    }

    pub fn load_profiles(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(profiles) = client.profiles().await {
                let _ = this.update(cx, |this, cx| {
                    this.profiles = profiles;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Models, commands and the defaults of a new chat. Everything keeps its old value on an error.
    pub fn load_profile(&mut self, profile: &str, refresh_models: bool, cx: &mut Context<Self>) {
        let (client, profile) = (self.client.clone(), profile.to_owned());
        cx.spawn(async move |this, cx| {
            let (models, commands, effort, fast) = futures::join!(
                client.models(&profile, refresh_models),
                client.slash_catalog(&profile),
                client.config(&profile, None, "reasoning"),
                client.config(&profile, None, "fast"),
            );
            let _ = this.update(cx, |this, cx| {
                let defaults = this.defaults.entry(profile.clone()).or_default();
                if let Ok(effort) = effort {
                    defaults.effort = text(&effort["value"]);
                }
                if let Ok(fast) = fast {
                    defaults.fast = is_fast(&fast["value"]);
                }
                if let Ok(models) = models {
                    defaults.model = Some(models.model.clone()).filter(|m| !m.is_empty());
                    defaults.provider = Some(models.provider.clone()).filter(|p| !p.is_empty());
                    this.models.insert(profile.clone(), Arc::new(models));
                }
                if let Ok(commands) = commands {
                    this.commands.insert(profile, Arc::new(commands));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub fn is_fast(value: &Value) -> bool {
    matches!(value.as_str(), Some("fast" | "ultrafast" | "priority"))
}

/// A failure in words the user can act on.
pub fn explain(error: &Error) -> String {
    match error.reason() {
        "offline" | "connection_lost" => t("conn.not_connected").into(),
        "timeout" => t("conn.no_reply").into(),
        "sign_in_required" => t("conn.signed_out").into(),
        "bad_credentials" => t("connect.bad_login").into(),
        "session_busy" => t("ctx.compact_busy").into(),
        "not_found" => t("fail.not_found").into(),
        "revision_conflict" => t("fail.revision_conflict").into(),
        "stale_generation" => t("fail.stale_generation").into(),
        "session_read_only" => t("fail.session_read_only").into(),
        "request_failed" => t("fail.request_failed").into(),
        "permission_denied" => t("fail.permission_denied").into(),
        "runtime_draining" => t("fail.runtime_draining").into(),
        "storage_unavailable" => t("fail.storage_unavailable").into(),
        "client_upgrade_required" => t("fail.client_upgrade_required").into(),
        "internal_error" => t("fail.internal_error").into(),
        "unreachable" => t("fail.unreachable").into(),
        "incompatible" => t("connect.too_old").into(),
        "starting" => t("fail.starting").into(),
        "tls" => t("fail.tls").into(),
        "proxy_sign_in" => t("fail.proxy_sign_in").into(),
        _ => error.to_string(),
    }
}
