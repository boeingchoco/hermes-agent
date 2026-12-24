//! The signed-in window: sidebar, open chat, and the pump that feeds server events to both.

use crate::actions::*;
use crate::chat::{Chat, ChatEvent, Unsent};
use crate::i18n::{t, ta, tab};
use crate::prefs::Env;
use crate::server::Server;
use crate::settings::Settings;
use crate::sidebar::{Sidebar, SidebarEvent, key_of, label_of, one_line};
use crate::theme::Tokens;
use crate::ui::{self, icon_button, quiet_button};
use futures::StreamExt as _;
use futures::channel::mpsc::UnboundedReceiver;
use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Sizable as _, TitleBar, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::auth::Credential;
use hermes_client::client::{Client, ClientEvent, ConnState};
use hermes_client::model::*;
use hermes_client::store::{Connection, Store};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Chats kept in memory, beside those that run or hold something unsent.
const KEEP_CHATS: usize = 6;
/// Notes that Windows keeps in its notification centre for this app.
const KEEP_NOTES: usize = 40;
/// Old prompts are repeated right after the socket opens.
const QUIET: Duration = Duration::from_secs(4);

pub enum WorkspaceEvent {
    /// The server wants a new sign-in.
    SignIn,
    /// Go to another saved connection, or to the connect screen.
    Switch(Option<String>),
}

pub struct Workspace {
    server: Entity<Server>,
    sidebar: Entity<Sidebar>,
    chats: Vec<Entity<Chat>>,
    active: Entity<Chat>,
    connection: Connection,
    store: Arc<Store>,
    quiet_until: Instant,
    /// Kind and chat of recent notifications, against doubles.
    notified: HashMap<(Kind, SessionKey), Instant>,
    notes: VecDeque<SharedString>,
    ready: bool,
    focus: FocusHandle,
    _pump: Task<()>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Approval,
    Input,
    Done,
    Error,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

impl Workspace {
    pub fn new(
        connection: Connection,
        unsent: Vec<Unsent>,
        store: Arc<Store>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let env = Env::get(cx);
        let rt = env.rt.clone();
        let profile = env.prefs.last_profile.get(&connection.id).cloned().unwrap_or_else(|| "default".into());
        let last_chat = env.prefs.last_chat.get(&chat_slot(&connection.id, &profile)).cloned();
        let renewed = {
            let (store, connection) = (store.clone(), connection.clone());
            move |credential: &Credential| {
                if let Err(error) = store.renew(&Connection { credential: credential.clone(), ..connection.clone() }) {
                    log::warn!("could not save the refreshed sign-in: {error}");
                }
            }
        };
        let (client, events) = Client::connect(rt, connection.endpoint.clone(), connection.credential.clone(), renewed);
        let server = cx.new(|_| Server::new(client, connection.id.clone(), connection.label.clone()));
        let sidebar = cx.new(|cx| Sidebar::new(server.clone(), profile.clone(), window, cx));
        let key = last_chat.map(|id| SessionKey { profile: profile.clone(), id });
        let active = cx.new(|cx| Chat::new(server.clone(), profile, key.clone(), false, window, cx));
        sidebar.update(cx, |sidebar, cx| sidebar.set_active(key, cx));
        let subscriptions = vec![
            cx.subscribe_in(&sidebar, window, Self::on_sidebar),
            cx.subscribe_in(&active, window, Self::on_chat),
            cx.observe(&server, |_, _, cx| cx.notify()),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.server.read(cx).client.reconnect_now();
                }
            }),
        ];
        active.update(cx, |chat, cx| {
            chat.set_visible(true, window, cx);
            chat.focus(window, cx);
        });
        let mut this = Self {
            server,
            sidebar,
            chats: vec![active.clone()],
            active,
            connection,
            store,
            quiet_until: Instant::now() + QUIET,
            notified: HashMap::new(),
            notes: VecDeque::new(),
            ready: false,
            focus: cx.focus_handle(),
            _pump: Self::pump(events, window, cx),
            _subscriptions: subscriptions,
        };
        for unsent in unsent {
            this.give_unsent(unsent, window, cx);
        }
        this
    }

    pub fn take_unsent(&mut self, cx: &mut Context<Self>) -> Vec<Unsent> {
        self.chats.iter().filter_map(|chat| chat.update(cx, |chat, cx| chat.take_unsent(cx))).collect()
    }

    fn give_unsent(&mut self, unsent: Unsent, window: &mut Window, cx: &mut Context<Self>) {
        let same = |chat: &&Entity<Chat>| {
            let chat = chat.read(cx);
            chat.key == unsent.key && chat.profile == unsent.profile && !chat.is_stranded()
        };
        let chat = self.chats.iter().find(same).cloned().unwrap_or_else(|| {
            let chat = self.make_chat(unsent.profile.clone(), unsent.key.clone(), false, window, cx);
            self.chats.insert(0, chat.clone());
            chat
        });
        chat.update(cx, |chat, cx| chat.give_unsent(unsent, cx));
    }

    fn make_chat(
        &mut self,
        profile: String,
        key: Option<SessionKey>,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Chat> {
        let server = self.server.clone();
        let chat = cx.new(|cx| Chat::new(server, profile, key, read_only, window, cx));
        self._subscriptions.push(cx.subscribe_in(&chat, window, Self::on_chat));
        chat
    }

    pub fn wake(&self, cx: &App) {
        self.server.read(cx).client.reconnect_now();
    }

    // ---- events ----

    /// Hands over everything that arrived since the last frame at once.
    fn pump(events: UnboundedReceiver<ClientEvent>, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        let mut batches = events.ready_chunks(1024);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(batch) = batches.next().await {
                let Ok(active) = this.update_in(cx, |this, window, cx| {
                    this.on_batch(batch, window, cx);
                    window.is_window_active()
                }) else {
                    break;
                };
                let pause = if active { 12 } else { 40 };
                cx.background_executor().timer(Duration::from_millis(pause)).await;
            }
        })
    }

    fn on_batch(&mut self, batch: Vec<ClientEvent>, window: &mut Window, cx: &mut Context<Self>) {
        let mut pending: Vec<(SessionKey, Vec<Value>)> = Vec::new();
        for event in batch {
            match event {
                ClientEvent::Session { key, event } => match pending.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, events)) => events.push(event),
                    None => pending.push((key, vec![event])),
                },
                ClientEvent::ServerRequest { id, method, params } => {
                    let session = params["session_id"].as_str().unwrap_or_default().to_owned();
                    let chat = self.chats.iter().find(|c| c.read(cx).key.as_ref().is_some_and(|k| k.id == session));
                    if let Some(key) = chat.and_then(|c| c.read(cx).key.clone()) {
                        let event = json!({ "id": id, "method": method, "params": params });
                        match pending.iter_mut().find(|(k, _)| *k == key) {
                            Some((_, events)) => events.push(event),
                            None => pending.push((key, vec![event])),
                        }
                    }
                }
                other => {
                    // Keep the order between a session's events and what resets it.
                    self.deliver(&mut pending, window, cx);
                    self.on_event(other, window, cx);
                }
            }
        }
        self.deliver(&mut pending, window, cx);
    }

    fn deliver(&mut self, pending: &mut Vec<(SessionKey, Vec<Value>)>, window: &mut Window, cx: &mut Context<Self>) {
        for (key, events) in pending.drain(..) {
            let Some(chat) = self.chat(&key, cx) else { continue };
            for event in &events {
                self.notify_for(&key, &chat, event, window, cx);
            }
            // The server marks a chat unread after each turn, also one that was watched to its end.
            let ended = events.iter().any(|e| e["type"] == "message.complete" && !e["payload"]["status"].is_null());
            if ended && chat == self.active && window.is_window_active() {
                self.mark_read(key, cx);
            }
            chat.update(cx, |chat, cx| chat.on_events(events, window, cx));
            self.sync_activity(&chat, cx);
        }
    }

    fn on_event(&mut self, event: ClientEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ClientEvent::State(state) => self.on_state(state, window, cx),
            ClientEvent::SessionsChanged(payload) => {
                self.sidebar.update(cx, |sidebar, cx| sidebar.on_changed(&payload, cx));
            }
            ClientEvent::Resync { key, snapshot, .. } => {
                if let Some(chat) = self.chat(&key, cx) {
                    chat.update(cx, |chat, cx| chat.resync(snapshot["session_id"].as_str(), window, cx));
                }
            }
            ClientEvent::CredentialChanged(credential) => self.connection.credential = credential,
            ClientEvent::Global(params)
                if matches!(params["type"].as_str(), Some("skills.changed" | "commands.changed")) =>
            {
                let profile = self.sidebar.read(cx).profile.clone();
                self.server.update(cx, |server, cx| server.load_profile(&profile, false, cx));
            }
            _ => {}
        }
    }

    fn on_state(&mut self, state: ConnState, window: &mut Window, cx: &mut Context<Self>) {
        let online = matches!(state, ConnState::Online { .. });
        let sign_in = matches!(state, ConnState::SignInRequired);
        self.server.update(cx, |server, cx| server.set_state(state, cx));
        if online {
            for chat in self.chats.clone() {
                chat.update(cx, |chat, cx| chat.online(window, cx));
            }
            self.quiet_until = Instant::now() + QUIET;
            let profile = self.sidebar.read(cx).profile.clone();
            self.sidebar.update(cx, |sidebar, cx| sidebar.reload(true, Duration::ZERO, cx));
            if !std::mem::replace(&mut self.ready, true) {
                self.server.update(cx, |server, cx| {
                    server.load_profiles(cx);
                    server.load_profile(&profile, false, cx);
                });
            }
        }
        if sign_in {
            cx.emit(WorkspaceEvent::SignIn);
        }
        cx.notify();
    }

    // ---- chats ----

    fn chat(&self, key: &SessionKey, cx: &App) -> Option<Entity<Chat>> {
        self.chats.iter().find(|c| c.read(cx).key.as_ref() == Some(key)).cloned()
    }

    fn sync_activity(&self, chat: &Entity<Chat>, cx: &mut Context<Self>) {
        let chat = chat.read(cx);
        let Some(key) = chat.key.clone() else { return };
        let activity = match (chat.transcript.prompts().is_empty(), chat.running()) {
            (false, _) => Activity::Waiting,
            (_, true) => Activity::Running,
            _ => Activity::Idle,
        };
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_activity(&key, activity, cx));
    }

    fn show(&mut self, chat: Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        self.chats.retain(|c| *c != chat);
        self.chats.push(chat.clone());
        let before = std::mem::replace(&mut self.active, chat.clone());
        if before != chat {
            before.update(cx, |before, cx| before.set_visible(false, window, cx));
        }
        chat.update(cx, |chat, cx| chat.set_visible(true, window, cx));
        self.forget_old(window, cx);
        let key = chat.read(cx).key.clone();
        self.remember(key.clone(), cx);
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_active(key.clone(), cx));
        if let Some(key) = key {
            self.mark_read(key, cx);
        }
        chat.update(cx, |chat, cx| chat.focus(window, cx));
        cx.notify();
    }

    /// Reading a chat clears its mark for every device.
    fn mark_read(&self, key: SessionKey, cx: &mut Context<Self>) {
        let client = self.server.read(cx).client.clone();
        cx.background_spawn(async move {
            let _ = client.set_unread(&key, false).await;
        })
        .detach();
    }

    fn forget_old(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while self.chats.len() > KEEP_CHATS {
            let idle = |c: &&Entity<Chat>| **c != self.active && !c.read(cx).must_stay(cx);
            let Some(old) = self.chats.iter().find(idle).cloned() else { return };
            self.drop_chat(&old, window, cx);
        }
    }

    fn drop_chat(&mut self, chat: &Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        self.chats.retain(|c| c != chat);
        if let Some(key) = chat.read(cx).key.clone() {
            self.server.read(cx).client.close(&key);
        }
        chat.update(cx, |chat, cx| chat.release(window, cx));
    }

    fn remember(&self, key: Option<SessionKey>, cx: &mut Context<Self>) {
        let profile = key.as_ref().map_or(&self.sidebar.read(cx).profile, |key| &key.profile);
        let slot = chat_slot(&self.connection.id, profile);
        if Env::get(cx).prefs.last_chat.get(&slot) != key.as_ref().map(|k| &k.id) {
            Env::edit(cx, |prefs| {
                match key {
                    Some(key) => prefs.last_chat.insert(slot, key.id),
                    None => prefs.last_chat.remove(&slot),
                };
            });
        }
    }

    pub fn open(&mut self, key: SessionKey, read_only: bool, window: &mut Window, cx: &mut Context<Self>) {
        let chat = match self.chat(&key, cx) {
            Some(chat) => chat,
            None => self.make_chat(key.profile.clone(), Some(key), read_only, window, cx),
        };
        self.show(chat, window, cx);
    }

    pub fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profile = self.sidebar.read(cx).profile.clone();
        let mine = |c: &&Entity<Chat>| c.read(cx).profile == profile;
        let blank = self.chats.iter().filter(mine).find(|c| c.read(cx).is_blank());
        // A new chat that failed is in no list. This is the way back to it.
        let stranded = || self.chats.iter().filter(mine).find(|c| c.read(cx).is_stranded() && **c != self.active);
        let chat = stranded().or(blank).cloned();
        let chat = chat.unwrap_or_else(|| self.make_chat(profile, None, false, window, cx));
        self.show(chat, window, cx);
    }

    fn on_chat(&mut self, chat: &Entity<Chat>, event: &ChatEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ChatEvent::Adopted(key) => {
                if *chat == self.active {
                    self.remember(Some(key.clone()), cx);
                    self.sidebar.update(cx, |sidebar, cx| sidebar.set_active(Some(key.clone()), cx));
                }
                self.sidebar.update(cx, |sidebar, cx| sidebar.reload(true, Duration::from_millis(400), cx));
            }
            ChatEvent::Open(key) => {
                self.sidebar.update(cx, |sidebar, cx| sidebar.reload(true, Duration::ZERO, cx));
                // The user may have gone to another chat while the server worked.
                if *chat == self.active {
                    self.open(key.clone(), false, window, cx);
                }
            }
            ChatEvent::New => self.new_chat(window, cx),
            ChatEvent::Header => {
                self.sync_activity(chat, cx);
                cx.notify();
            }
        }
    }

    fn on_sidebar(&mut self, _: &Entity<Sidebar>, event: &SidebarEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            SidebarEvent::Open(row) => self.open(key_of(row), row.slice != Slice::Recent, window, cx),
            SidebarEvent::New => self.new_chat(window, cx),
            SidebarEvent::Gone(key) => {
                if let Some(chat) = self.chat(key, cx) {
                    if chat == self.active {
                        self.new_chat(window, cx);
                    }
                    self.drop_chat(&chat, window, cx);
                }
            }
            // Its unsent words stay until the chat has to make room, in case it comes back.
            SidebarEvent::Archived(key) => {
                if self.chat(key, cx).is_some_and(|chat| chat == self.active) {
                    self.new_chat(window, cx);
                }
            }
            SidebarEvent::Profile(profile) => self.switch_profile(profile.clone(), window, cx),
            SidebarEvent::Settings => self.open_settings(window, cx),
        }
    }

    fn switch_profile(&mut self, profile: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.use_profile(profile, window, cx) {
            self.new_chat(window, cx);
        }
    }

    /// `false` when it is in use already.
    fn use_profile(&mut self, profile: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.sidebar.read(cx).profile == profile {
            return false;
        }
        let id = self.connection.id.clone();
        let picked = profile.clone();
        Env::edit(cx, |prefs| {
            prefs.last_profile.insert(id, picked);
        });
        self.server.update(cx, |server, cx| server.load_profile(&profile, false, cx));
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_profile(profile, window, cx));
        true
    }

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let (store, current, server) = (self.store.clone(), self.connection.id.clone(), self.server.clone());
        let switch = move |id: Option<String>, window: &mut Window, cx: &mut App| {
            window.close_all_dialogs(cx);
            let _ = this.update(cx, |_, cx| cx.emit(WorkspaceEvent::Switch(id)));
        };
        let settings = cx.new(|_| Settings::new(store, current, server, switch));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title(ui::heading(t("set.title"))).w(px(600.)).child(settings.clone())
        });
    }

    // ---- notifications ----

    fn notify_for(
        &mut self,
        key: &SessionKey,
        chat: &Entity<Chat>,
        event: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = &event["payload"];
        let kind = match (event["type"].as_str(), event["method"].as_str()) {
            (Some("approval.request"), _) => Kind::Approval,
            (Some("clarify.request"), _) | (_, Some("clarify" | "sudo" | "secret")) => Kind::Input,
            (Some("message.complete"), _) if payload["outcome"] == "completed" => Kind::Done,
            (Some("message.complete"), _) if payload["outcome"] == "failed" => Kind::Error,
            _ => return,
        };
        let prefs = &Env::get(cx).prefs.notify;
        let wanted = prefs.enabled
            && match kind {
                Kind::Approval => prefs.approval,
                Kind::Input => prefs.input,
                Kind::Done => prefs.done,
                Kind::Error => prefs.error,
            };
        let focused = window.is_window_active();
        let elsewhere = *chat != self.active && matches!(kind, Kind::Approval | Kind::Input);
        if !wanted || (focused && !elsewhere) || Instant::now() < self.quiet_until {
            return;
        }
        let now = Instant::now();
        self.notified.retain(|_, at| now.duration_since(*at) < Duration::from_secs(1));
        if self.notified.insert((kind, key.clone()), now).is_some() {
            return;
        }
        let name: String = self.title(chat, cx).chars().take(80).collect();
        let text = |value: &Value| value.as_str().unwrap_or_default().trim().chars().take(200).collect::<String>();
        let (title, body) = match kind {
            Kind::Approval => {
                let command = text(&payload["command"]);
                (ta("os.approval", name), if command.is_empty() { text(&payload["description"]) } else { command })
            }
            Kind::Input => (ta("os.input", name), t("os.input_body").to_owned()),
            Kind::Done => {
                let answer = text(&payload["text"]);
                (name, if answer.is_empty() { t("os.done_body").to_owned() } else { answer })
            }
            Kind::Error => (format!("{}: {name}", t("os.error")), text(&payload["text"])),
        };
        let (this, key) = (cx.entity().downgrade(), key.clone());
        struct ChatNote;
        // One note per chat and kind: a new one takes the place of the old one in the notification centre.
        let id = SharedString::from(format!("{}/{}/{}", kind as u8, key.profile, key.id));
        self.notes.retain(|note| *note != id);
        self.notes.push_back(id.clone());
        if self.notes.len() > KEEP_NOTES
            && let Some(old) = self.notes.pop_front()
        {
            window.remove_notification1::<ChatNote>(old, cx);
        }
        let note = Notification::new().id1::<ChatNote>(id).title(title).message(body).system().on_click(
            move |_, window, cx| {
                window.activate_window();
                let _ = this.update(cx, |this, cx| {
                    this.use_profile(key.profile.clone(), window, cx);
                    this.open(key.clone(), false, window, cx);
                });
            },
        );
        window.push_notification(note, cx);
    }

    // ---- header ----

    fn title(&self, chat: &Entity<Chat>, cx: &App) -> SharedString {
        let chat = chat.read(cx);
        let Some(key) = &chat.key else { return t("list.new").into() };
        if let Some(row) = self.sidebar.read(cx).find(key).filter(|r| !r.label.is_empty()) {
            return label_of(row);
        }
        let first = chat.transcript.rows().iter().find_map(|r| match &r.kind {
            RowKind::User(user) => Some(user.text.clone()),
            _ => None,
        });
        let title = chat.transcript.info().title.clone().or(first);
        let title = title.map(|t| one_line(&t)).filter(|t| !t.is_empty());
        title.map_or(t("list.untitled").into(), Into::into)
    }

    fn render_context(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let tk = Tokens::get(cx);
        let usage = self.active.read(cx).transcript.usage().clone();
        if usage.context_max == 0 || usage.context_used == 0 {
            return None;
        }
        let percent = (usage.context_used * 100 / usage.context_max).min(100);
        let line = tab("ctx.tokens", ui::tokens(usage.context_used), ui::tokens(usage.context_max));
        let chat = self.active.downgrade();
        Some(
            quiet_button("context", cx)
                .xsmall()
                .tooltip(t("ctx.title"))
                .child(
                    div()
                        .text_size(rems(0.72))
                        .text_color(if percent >= 80 { tk.warn } else { tk.text_faint })
                        .child(ta("ctx.full", percent)),
                )
                .dropdown_menu(move |menu, _, _| {
                    let chat = chat.clone();
                    menu.label(line.clone()).separator().item(
                        PopupMenuItem::new(t("ctx.compact")).icon(ui::icon(IconName::Minimize2, 15.)).on_click(
                            move |_, window, cx| {
                                let _ = chat.update(cx, |chat, cx| chat.ask_compress(window, cx));
                            },
                        ),
                    )
                }),
        )
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tk = Tokens::get(cx);
        let title = self.title(&self.active, cx);
        window.set_window_title(&format!("{title} · Hermes Light"));
        let open = Env::get(cx).prefs.sidebar_open;
        let row = self.active.read(cx).key.as_ref().map(|key| {
            self.sidebar.read(cx).find(key).cloned().unwrap_or_else(|| SessionSummary {
                id: key.id.clone(),
                profile: key.profile.clone(),
                label: title.to_string(),
                has_title: self.active.read(cx).transcript.info().title.is_some(),
                ..Default::default()
            })
        });
        let sidebar = self.sidebar.downgrade();
        let left = if open { Env::get(cx).prefs.sidebar_width - 12. } else { 0. };
        TitleBar::new().h(px(44.)).bg(tk.canvas).border_b_0().child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(
                    h_flex()
                        .flex_none()
                        .when(open, |d| d.w(px(left)))
                        .gap_2()
                        .child(
                            icon_button("toggle-sidebar", IconName::PanelLeft, t("list.title"), cx)
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx))),
                        )
                        .when(open, |d| {
                            d.child(
                                div().text_size(rems(0.8438)).font_weight(FontWeight::SEMIBOLD).child("Hermes Light"),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .px_3()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(rems(0.8438))
                                .font_weight(FontWeight::MEDIUM)
                                .child(title),
                        )
                        .when_some(row, |d, row| {
                            d.child(
                                icon_button("chat-menu", IconName::Ellipsis, t("row.more"), cx).xsmall().dropdown_menu(
                                    move |menu, _, _| Sidebar::chat_menu(sidebar.clone(), row.clone(), menu),
                                ),
                            )
                        })
                        .child(div().flex_1())
                        .children(self.render_context(cx)),
                ),
        )
    }

    // ---- shortcuts ----

    fn toggle_sidebar(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        Env::edit(cx, |prefs| prefs.sidebar_open = !prefs.sidebar_open);
        cx.notify();
    }

    fn step_chat(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.sidebar.read(cx).neighbour(step) {
            self.open(key_of(&row), row.slice != Slice::Recent, window, cx);
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        let prefs = &Env::get(cx).prefs;
        let (open, width) = (prefs.sidebar_open, prefs.sidebar_width);
        // Shortcuts need a focused element. A closed menu or dialog can leave none.
        if !self.focus.contains_focused(window, cx) && !window.has_active_dialog(cx) {
            let active = self.active.downgrade();
            window.defer(cx, move |window, cx| {
                let _ = active.update(cx, |chat, cx| chat.focus(window, cx));
            });
        }
        v_flex()
            .size_full()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .bg(tk.canvas)
            .text_color(tk.text)
            .on_action(cx.listener(|this, _: &NewChat, window, cx| this.new_chat(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .on_action(cx.listener(|this, _: &NextChat, window, cx| this.step_chat(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousChat, window, cx| this.step_chat(-1, window, cx)))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| {
                this.active.update(cx, |chat, cx| chat.focus(window, cx));
            }))
            .on_action(cx.listener(|this, _: &PickModel, window, cx| {
                this.active.update(cx, |chat, cx| chat.toggle_model_menu(window, cx));
            }))
            .on_action(cx.listener(|this, _: &SearchChats, window, cx| {
                if !Env::get(cx).prefs.sidebar_open {
                    this.toggle_sidebar(window, cx);
                }
                this.sidebar.update(cx, |sidebar, cx| sidebar.focus_search(window, cx));
            }))
            .child(self.render_header(window, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .when(open, |d| d.child(div().flex_none().w(px(width)).h_full().child(self.sidebar.clone())))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .when(open, |d| d.rounded_tl(px(12.)).border_l_1())
                            .border_t_1()
                            .border_color(tk.line)
                            .bg(tk.chat)
                            .child(self.active.clone()),
                    ),
            )
    }
}

fn chat_slot(connection: &str, profile: &str) -> String {
    format!("{connection}/{profile}")
}
