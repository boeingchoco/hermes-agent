//! Hermes Light Native: a remote-only client for Hermes, drawn by the GPU without a browser engine.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod actions;
mod chat;
mod composer;
mod connect;
mod dialogs;
mod i18n;
mod log_file;
mod model_menu;
mod prefs;
mod prompts;
mod rows;
mod server;
mod settings;
mod sidebar;
#[cfg(windows)]
mod single;
mod theme;
mod time;
mod ui;
mod workspace;

use chat::Unsent;
use connect::{Connect, ConnectEvent};
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use hermes_client::store::{Connection, Store};
use prefs::Env;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use workspace::{Workspace, WorkspaceEvent};

enum Screen {
    Connect(Entity<Connect>),
    Workspace(Entity<Workspace>),
}

/// The window content: the connect screen or the signed-in workspace.
struct Root {
    store: Arc<Store>,
    screen: Screen,
    /// Unsent messages and files by connection, while its workspace is closed.
    unsent: HashMap<String, Vec<Unsent>>,
    _screen: Subscription,
    _subscriptions: Vec<Subscription>,
}

impl Root {
    fn new(store: Arc<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let last = store.last_used();
        let connection = store.list().into_iter().find(|c| Some(&c.id) == last.as_ref() && has_sign_in(c));
        let (screen, subscription) = match connection {
            Some(connection) => Self::workspace(connection, Vec::new(), &store, window, cx),
            None => Self::connect(None, &store, window, cx),
        };
        let subscriptions = vec![
            cx.observe_window_appearance(window, |_, _, cx| {
                let prefs = &Env::get(cx).prefs;
                theme::apply(prefs.appearance, prefs.text_size, cx);
                cx.refresh_windows();
            }),
            cx.observe_window_bounds(window, |_, window, cx| remember_bounds(window, cx)),
            cx.on_system_wake({
                let this = cx.entity().downgrade();
                move |cx| {
                    let _ = this.update(cx, |this, cx| {
                        if let Screen::Workspace(workspace) = &this.screen {
                            workspace.read(cx).wake(cx);
                        }
                    });
                }
            }),
        ];
        Self { store, screen, unsent: HashMap::new(), _screen: subscription, _subscriptions: subscriptions }
    }

    fn connect(
        again: Option<Connection>,
        store: &Arc<Store>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Screen, Subscription) {
        let view = cx.new(|cx| Connect::new(store.clone(), again, window, cx));
        let subscription = cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            ConnectEvent::Done(connection) => {
                let unsent = this.unsent.remove(&connection.id).unwrap_or_default();
                (this.screen, this._screen) = Self::workspace(connection.clone(), unsent, &this.store, window, cx);
                cx.notify();
            }
        });
        (Screen::Connect(view), subscription)
    }

    fn workspace(
        connection: Connection,
        unsent: Vec<Unsent>,
        store: &Arc<Store>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Screen, Subscription) {
        let id = connection.id.clone();
        let view = cx.new(|cx| Workspace::new(connection, unsent, store.clone(), window, cx));
        let subscription = cx.subscribe_in(&view, window, move |this, workspace, event, window, cx| {
            let left = workspace.update(cx, |workspace, cx| workspace.take_unsent(cx));
            if !left.is_empty() {
                this.unsent.insert(id.clone(), left);
            }
            let (target, again) = match event {
                WorkspaceEvent::SignIn => (Some(id.clone()), true),
                WorkspaceEvent::Switch(target) => (target.clone(), false),
            };
            let connection = this.store.list().into_iter().find(|c| Some(&c.id) == target.as_ref());
            window.close_all_dialogs_now(cx);
            (this.screen, this._screen) = match connection {
                Some(connection) if !again && has_sign_in(&connection) => {
                    if let Err(error) = this.store.set_last_used(&connection.id) {
                        log::warn!("{error}");
                    }
                    let unsent = this.unsent.remove(&connection.id).unwrap_or_default();
                    Self::workspace(connection, unsent, &this.store, window, cx)
                }
                connection => Self::connect(connection, &this.store, window, cx),
            };
            cx.notify();
        });
        (Screen::Workspace(view), subscription)
    }
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .font_family(theme::FONT)
            .bg(theme::Tokens::get(cx).canvas)
            .on_action(|_: &actions::Larger, _, cx| settings::step_text_size(true, cx))
            .on_action(|_: &actions::Smaller, _, cx| settings::step_text_size(false, cx))
            .on_action(|_: &actions::NormalSize, _, cx| settings::set_text_size(100, cx))
            .child(match &self.screen {
                Screen::Connect(view) => view.clone().into_any_element(),
                Screen::Workspace(view) => view.clone().into_any_element(),
            })
    }
}

trait CloseDialogs {
    fn close_all_dialogs_now(&mut self, cx: &mut App);
}

impl CloseDialogs for Window {
    fn close_all_dialogs_now(&mut self, cx: &mut App) {
        gpui_kit::component::WindowExt::close_all_dialogs(self, cx);
    }
}

fn has_sign_in(connection: &Connection) -> bool {
    connection.credential != hermes_client::auth::Credential::None
}

fn remember_bounds(window: &mut Window, cx: &mut App) {
    let (bounds, maximised) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) => (bounds, false),
        WindowBounds::Maximized(bounds) => (bounds, true),
        WindowBounds::Fullscreen(_) => return,
    };
    let saved = (
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
        maximised,
    );
    if Env::get(cx).prefs.window != Some(saved) {
        Env::edit(cx, |prefs| prefs.window = Some(saved));
    }
}

/// The window where it was, if that place still is on a screen.
fn window_options(prefs: &prefs::Prefs, cx: &App) -> WindowOptions {
    let saved = prefs.window.and_then(|(x, y, width, height, maximised)| {
        let bounds = Bounds::new(point(px(x), px(y)), size(px(width.max(480.)), px(height.max(360.))));
        // Windows takes a place on a second screen only together with that screen.
        let display = cx.displays().into_iter().find(|display| display.bounds().contains(&bounds.center()))?;
        let bounds = if maximised { WindowBounds::Maximized(bounds) } else { WindowBounds::Windowed(bounds) };
        Some((bounds, Some(display.id())))
    });
    let (bounds, display_id) =
        saved.unwrap_or_else(|| (WindowBounds::centered(None, size(px(1180.), px(800.)), cx), None));
    WindowOptions {
        window_bounds: Some(bounds),
        display_id,
        window_min_size: Some(size(px(480.), px(360.))),
        app_id: Some("HermesLightNative".into()),
        ..TitleBar::window_options()
    }
}

fn load_fonts(cx: &App) -> Result<()> {
    macro_rules! font {
        ($name:literal) => {
            Cow::Borrowed(include_bytes!(concat!("../../../assets/fonts/", $name)).as_slice())
        };
    }
    cx.text_system().add_fonts(vec![
        font!("Pretendard-Regular.otf"),
        font!("Pretendard-Medium.otf"),
        font!("Pretendard-SemiBold.otf"),
        font!("Pretendard-Bold.otf"),
        font!("Oswald.ttf"),
        font!("JetBrainsMono-Regular.ttf"),
        font!("JetBrainsMono-Bold.ttf"),
    ])
}

fn main() {
    let dir = prefs::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    log_file::start(&dir);
    #[cfg(windows)]
    let Some(mut show) = single::claim() else { return };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("net")
        .enable_all()
        .build()
        .expect("the network runtime starts");
    let store = match Store::open(&dir) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            log::error!("cannot open the saved connections: {error}");
            return;
        }
    };
    let handle = rt.handle().clone();
    gpui_kit::application().with_assets(ui::AppAssets).run(move |cx| {
        cx.set_app_identity("HermesLightNative", "Hermes Light Native");
        if let Err(error) = load_fonts(cx) {
            log::error!("cannot load the fonts: {error}");
        }
        gpui_kit::init(cx);
        actions::bind(cx);
        let prefs = prefs::load(&dir);
        i18n::set_language(prefs.language);
        theme::apply(prefs.appearance, prefs.text_size, cx);
        let options = window_options(&prefs, cx);
        cx.set_global(Env { rt: handle, dir, prefs });
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Root::new(store, window, cx)))
            .detach_and_log_err(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                // Later: the closed chats still hand over their drafts.
                cx.defer(|cx| {
                    prefs::save_now(cx);
                    cx.quit();
                });
            }
        })
        .detach();
        #[cfg(windows)]
        cx.spawn(async move |cx| {
            while show.recv().await.is_some() {
                cx.update(|cx| {
                    for window in cx.windows() {
                        let _ = window.update(cx, |_, window, _| window.activate_window());
                    }
                });
            }
        })
        .detach();
        cx.activate(true);
    });
}
