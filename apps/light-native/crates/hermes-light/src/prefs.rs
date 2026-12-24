//! Settings of this app and small bits of state that survive a restart. Nothing here is secret.

use crate::{i18n::Language, theme::Appearance};
use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub appearance: Appearance,
    pub language: Language,
    /// Percent of the normal text size.
    pub text_size: u32,
    pub technical_tools: bool,
    pub sidebar_width: f32,
    pub sidebar_open: bool,
    pub notify: Notify,
    /// x, y, width, height, maximised.
    pub window: Option<(f32, f32, f32, f32, bool)>,
    pub last_profile: HashMap<String, String>,
    pub last_chat: HashMap<String, String>,
    /// Unsent text by `connection/profile/chat`.
    pub drafts: HashMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Notify {
    pub enabled: bool,
    pub approval: bool,
    pub input: bool,
    pub done: bool,
    pub error: bool,
}

impl Default for Notify {
    fn default() -> Self {
        Self { enabled: true, approval: true, input: true, done: true, error: true }
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            language: Language::System,
            text_size: 100,
            technical_tools: false,
            sidebar_width: 300.,
            sidebar_open: true,
            notify: Notify::default(),
            window: None,
            last_profile: HashMap::new(),
            last_chat: HashMap::new(),
            drafts: HashMap::new(),
        }
    }
}

/// Numbers the writes. Only the newest one may reach the file.
static NEWEST: AtomicU64 = AtomicU64::new(0);
static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Global handles every view needs.
pub struct Env {
    pub rt: tokio::runtime::Handle,
    pub dir: PathBuf,
    pub prefs: Prefs,
}

impl Global for Env {}

impl Env {
    pub fn get(cx: &App) -> &Env {
        cx.global::<Env>()
    }

    /// Edits the settings and writes them in the background.
    pub fn edit(cx: &mut App, f: impl FnOnce(&mut Prefs)) {
        let env = cx.global_mut::<Env>();
        f(&mut env.prefs);
        let (path, json) = (env.dir.join("settings.json"), serde_json::to_vec_pretty(&env.prefs));
        if let Ok(json) = json {
            let version = NEWEST.fetch_add(1, Ordering::Relaxed) + 1;
            env.rt.spawn(async move {
                let _guard = WRITING.lock().await;
                if version != NEWEST.load(Ordering::Relaxed) {
                    return; // A later edit writes everything.
                }
                let temp = path.with_extension("tmp");
                if tokio::fs::write(&temp, json).await.is_ok() {
                    let _ = tokio::fs::rename(&temp, &path).await;
                }
            });
        }
    }
}

/// Writes the settings at once: background work ends with the app.
pub fn save_now(cx: &App) {
    let env = Env::get(cx);
    if let Ok(json) = serde_json::to_vec_pretty(&env.prefs) {
        // An older write must not come after this one.
        NEWEST.fetch_add(1, Ordering::Relaxed);
        let _guard = WRITING.blocking_lock();
        let path = env.dir.join("settings.json");
        let temp = path.with_extension("quit.tmp");
        if let Err(error) = std::fs::write(&temp, json).and_then(|()| std::fs::rename(&temp, &path)) {
            log::warn!("cannot save the settings: {error}");
        }
    }
}

/// Damaged or missing settings fall back to the defaults.
pub fn load(dir: &Path) -> Prefs {
    std::fs::read(dir.join("settings.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// `%APPDATA%\HermesLightNative`, or `$HERMES_LIGHT_DATA` when set.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("HERMES_LIGHT_DATA") {
        return dir.into();
    }
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("HermesLightNative")
}
