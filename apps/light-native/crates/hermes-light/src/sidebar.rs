//! The list of chats, search, the agent switcher and the connection line.

use crate::{
    chat::toast,
    i18n::{age, t, ta},
    server::Server,
    theme::Tokens,
    ui::{self, dot, icon, icon_button, quiet_button},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::api::{ListWatch, SearchHit, SidebarQuery};
use hermes_client::client::{Client, ConnState};
use hermes_client::error::Error;
use hermes_client::model::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const PAGE: u32 = 50;
const ROW: f32 = 38.;
/// Search results have a second line.
const HIT: f32 = 48.;

pub enum SidebarEvent {
    Open(SessionSummary),
    /// This chat was deleted, here or elsewhere.
    Gone(SessionKey),
    Archived(SessionKey),
    New,
    Profile(String),
    Settings,
}

#[derive(Clone)]
enum Line {
    Heading { id: &'static str, label: &'static str, count: usize },
    Chat(Box<SessionSummary>),
    Hit(Box<SearchHit>),
    More,
    Note(SharedString),
}

pub struct Sidebar {
    server: Entity<Server>,
    pub profile: String,
    recents: Vec<SessionSummary>,
    messaging: Vec<SessionSummary>,
    cron: Vec<SessionSummary>,
    has_more: bool,
    limit: u32,
    loaded: bool,
    failed: bool,
    activity: HashMap<SessionKey, Activity>,
    watch: ListWatch,
    pub active: Option<SessionKey>,
    folded: HashSet<&'static str>,
    search: Entity<InputState>,
    query: String,
    hits: Option<Vec<SearchHit>>,
    search_failed: bool,
    /// Enter was pressed before the hits were there.
    open_first: bool,
    /// The open chat, which can be older than the loaded part of the lists.
    opened: Option<SessionSummary>,
    searching: Option<Task<()>>,
    refresh: Option<Task<()>>,
    lines: Vec<Line>,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(server: Entity<Server>, profile: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("list.search")));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event, _, cx| match event {
                InputEvent::Change => this.search_changed(cx),
                // The hits on the screen can still be those of the words before.
                InputEvent::PressEnter { .. } if this.searching.is_some() => this.open_first = true,
                InputEvent::PressEnter { .. } => this.open_first_hit(cx),
                _ => {}
            }),
            cx.observe(&server, |_, _, cx| cx.notify()),
        ];
        // Ages ("4m") move on.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            server,
            profile,
            recents: Vec::new(),
            messaging: Vec::new(),
            cron: Vec::new(),
            has_more: false,
            limit: PAGE,
            loaded: false,
            failed: false,
            activity: HashMap::new(),
            watch: ListWatch::default(),
            active: None,
            folded: HashSet::from(["messaging", "cron"]),
            search,
            query: String::new(),
            hits: None,
            search_failed: false,
            open_first: false,
            opened: None,
            searching: None,
            refresh: None,
            lines: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn client(&self, cx: &App) -> Client {
        self.server.read(cx).client.clone()
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    pub fn set_active(&mut self, key: Option<SessionKey>, cx: &mut Context<Self>) {
        if self.active != key {
            // Opening a finished chat reads it.
            if let Some(key) = &key {
                for row in self.all_mut().filter(|r| r.id == key.id && r.profile == key.profile) {
                    row.unread = false;
                }
            }
            self.opened = key.as_ref().and_then(|key| self.find(key)).cloned();
            self.active = key;
            self.rebuild(cx);
        }
    }

    pub fn set_profile(&mut self, profile: String, window: &mut Window, cx: &mut Context<Self>) {
        self.profile = profile;
        // Hits of the old profile must not open its chats under the new one.
        self.searching = None;
        self.hits = None;
        self.query.clear();
        self.opened = None;
        self.search.update(cx, |search, cx| search.set_value("", window, cx));
        self.recents.clear();
        self.messaging.clear();
        self.cron.clear();
        self.loaded = false;
        self.limit = PAGE;
        self.reload(true, Duration::ZERO, cx);
        self.rebuild(cx);
    }

    fn all_mut(&mut self) -> impl Iterator<Item = &mut SessionSummary> {
        let hits = self.hits.iter_mut().flatten().map(|hit| &mut hit.session);
        self.recents.iter_mut().chain(&mut self.messaging).chain(&mut self.cron).chain(hits).chain(&mut self.opened)
    }

    pub fn find(&self, key: &SessionKey) -> Option<&SessionSummary> {
        let hits = self.hits.iter().flatten().map(|hit| &hit.session);
        let mut all = self.recents.iter().chain(&self.messaging).chain(&self.cron).chain(hits).chain(&self.opened);
        all.find(|r| r.id == key.id && r.profile == key.profile)
    }

    /// The chat after or before the open one, as listed.
    pub fn neighbour(&self, step: isize) -> Option<SessionSummary> {
        let chats: Vec<&SessionSummary> = self
            .lines
            .iter()
            .filter_map(|l| match l {
                Line::Chat(row) => Some(&**row),
                Line::Hit(hit) => Some(&hit.session),
                _ => None,
            })
            .collect();
        if chats.is_empty() {
            return None;
        }
        let at = self.active.as_ref().and_then(|key| chats.iter().position(|r| r.id == key.id));
        let next = match at {
            Some(at) => (at as isize + step).rem_euclid(chats.len() as isize) as usize,
            None => 0,
        };
        Some(chats[next].clone())
    }

    // ---- loading ----

    /// `sessions.changed` from the server.
    pub fn on_changed(&mut self, payload: &Value, cx: &mut Context<Self>) {
        let change = self.watch.digest(payload);
        for key in change.deleted {
            self.remove(&key, cx);
            cx.emit(SidebarEvent::Gone(key));
        }
        if change.refresh_all || !change.changed.is_empty() {
            self.reload(false, Duration::from_millis(250), cx);
        }
    }

    /// Reads the lists again. Calls that come in quick succession become one.
    pub fn reload(&mut self, force: bool, wait: Duration, cx: &mut Context<Self>) {
        let client = self.client(cx);
        let mut query = SidebarQuery::new(self.profile.clone());
        query.recents_limit = self.limit;
        query.force = force || !self.loaded;
        let profile = self.profile.clone();
        self.refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let (lists, activity) = futures::join!(client.sidebar(query), client.active_list(&profile));
            let _ = this.update(cx, |this, cx| {
                match lists {
                    Ok(Some(lists)) => {
                        this.recents = lists.recents.unwrap_or(std::mem::take(&mut this.recents));
                        this.messaging = lists.messaging.unwrap_or(std::mem::take(&mut this.messaging));
                        this.cron = lists.cron.unwrap_or(std::mem::take(&mut this.cron));
                        this.has_more = lists.has_more;
                        this.loaded = true;
                        this.failed = false;
                    }
                    Ok(None) => this.failed = false,
                    Err(_) => this.failed = !this.loaded,
                }
                if let Ok(activity) = activity {
                    this.activity = activity;
                }
                this.rebuild(cx);
            });
        }));
    }

    /// Live state of an open chat, faster than the list knows it.
    pub fn set_activity(&mut self, key: &SessionKey, activity: Activity, cx: &mut Context<Self>) {
        let old = if activity == Activity::Idle {
            self.activity.remove(key).unwrap_or_default()
        } else {
            self.activity.insert(key.clone(), activity).unwrap_or_default()
        };
        if old != activity {
            cx.notify();
        }
    }

    fn remove(&mut self, key: &SessionKey, cx: &mut Context<Self>) {
        let keep = |r: &SessionSummary| r.id != key.id || r.profile != key.profile;
        self.recents.retain(keep);
        self.messaging.retain(keep);
        self.cron.retain(keep);
        if let Some(hits) = &mut self.hits {
            hits.retain(|hit| keep(&hit.session));
        }
        self.rebuild(cx);
    }

    fn open_first_hit(&mut self, cx: &mut Context<Self>) {
        self.open_first = false;
        if let Some(hit) = self.hits.as_ref().and_then(|hits| hits.first()) {
            cx.emit(SidebarEvent::Open(hit.session.clone()));
        }
    }

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        self.open_first = false;
        self.query = self.search.read(cx).value().trim().to_owned();
        if self.query.is_empty() {
            self.hits = None;
            self.searching = None;
            self.rebuild(cx);
            return;
        }
        let (client, profile, query) = (self.client(cx), self.profile.clone(), self.query.clone());
        self.searching = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let hits = client.search(&profile, &query).await;
            let _ = this.update(cx, |this, cx| {
                this.search_failed = hits.is_err();
                this.hits = Some(hits.unwrap_or_default());
                this.searching = None;
                this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                this.rebuild(cx);
                if this.open_first {
                    this.open_first_hit(cx);
                }
            });
        }));
        cx.notify();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let mut lines = Vec::new();
        if let Some(hits) = self.hits.as_ref().filter(|_| !self.query.is_empty()) {
            if self.search_failed {
                lines.push(Line::Note(t("list.search_failed").into()));
            } else if hits.is_empty() {
                lines.push(Line::Note(ta("list.no_match", &self.query).into()));
            } else {
                lines.push(Line::Heading { id: "results", label: t("list.results"), count: hits.len() });
                lines.extend(hits.iter().map(|hit| Line::Hit(Box::new(hit.clone()))));
            }
        } else {
            let all = self.recents.iter().chain(&self.messaging).chain(&self.cron);
            let mut pinned: Vec<_> = all.filter(|r| r.pinned).collect();
            pinned.sort_by(|a, b| b.last_active.total_cmp(&a.last_active));
            let rest = |rows: &[SessionSummary]| rows.iter().filter(|r| !r.pinned).cloned().collect::<Vec<_>>();
            let sections = [
                ("pinned", t("list.pinned"), pinned.into_iter().cloned().collect()),
                ("recent", t("list.recent"), rest(&self.recents)),
                ("messaging", t("list.messaging"), rest(&self.messaging)),
                ("cron", t("list.cron"), rest(&self.cron)),
            ];
            for (id, label, rows) in sections {
                if rows.is_empty() {
                    continue;
                }
                lines.push(Line::Heading { id, label, count: rows.len() });
                if !self.folded.contains(id) {
                    lines.extend(rows.into_iter().map(|row| Line::Chat(Box::new(row))));
                    if id == "recent" && self.has_more {
                        lines.push(Line::More);
                    }
                }
            }
            if lines.is_empty() {
                let text = match (self.loaded, self.failed) {
                    (true, _) => t("list.empty"),
                    (_, true) => t("conn.not_connected"),
                    _ => t("list.loading"),
                };
                lines.push(Line::Note(text.into()));
            }
        }
        self.lines = lines;
        cx.notify();
    }

    // ---- actions on a chat ----

    /// Shows the change at once and takes it back when the server refuses.
    fn change<F>(
        &mut self,
        row: &SessionSummary,
        edit: impl Fn(&mut SessionSummary),
        call: impl FnOnce(Client, SessionKey) -> F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        F: Future<Output = Result<(), Error>> + 'static,
    {
        let key = key_of(row);
        for row in self.all_mut().filter(|r| r.id == key.id && r.profile == key.profile) {
            edit(row);
        }
        self.rebuild(cx);
        let call = call(self.client(cx), key);
        cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(error) = result {
                    toast(&error, t("error.title"), window, cx);
                }
                this.reload(true, Duration::ZERO, cx);
            });
        })
        .detach();
    }

    pub fn rename(&mut self, row: SessionSummary, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let title = if row.has_title { row.label.clone() } else { String::new() };
        crate::dialogs::edit_text(
            t("row.rename_title"),
            t("row.rename_desc"),
            &title,
            false,
            window,
            cx,
            move |title, window, cx| {
                let title = title.trim().to_owned();
                let _ = this.update(cx, |this, cx| {
                    let label = title.clone();
                    this.change(
                        &row,
                        move |row| {
                            if !label.is_empty() {
                                row.label.clone_from(&label);
                                row.has_title = true;
                            }
                        },
                        |client, key| async move { client.rename(&key, &title).await.map(drop).map_err(taken) },
                        window,
                        cx,
                    );
                });
            },
        );
    }

    pub fn delete(&mut self, row: SessionSummary, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let text = ta("row.delete_desc", label_of(&row));
        crate::dialogs::confirm(
            t("row.delete_title"),
            text,
            t("common.delete"),
            true,
            window,
            cx,
            move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    let (client, key) = (this.client(cx), key_of(&row));
                    cx.spawn_in(window, async move |this, cx| {
                        let result = client.delete(&key).await;
                        let _ = this.update_in(cx, |this, window, cx| match result {
                            Ok(_) => {
                                this.remove(&key, cx);
                                cx.emit(SidebarEvent::Gone(key));
                            }
                            Err(error) => toast(&error, t("error.title"), window, cx),
                        });
                    })
                    .detach();
                });
            },
        );
    }

    pub fn archive(&mut self, row: SessionSummary, window: &mut Window, cx: &mut Context<Self>) {
        let (client, key) = (self.client(cx), key_of(&row));
        self.remove(&key, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.set_archived(&key, true).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => {
                        cx.emit(SidebarEvent::Archived(key));
                        let this = cx.entity().downgrade();
                        let undo = move |window: &mut Window, cx: &mut App| {
                            let _ = this.update(cx, |this, cx| {
                                this.change(
                                    &row,
                                    |_| {},
                                    |client, key| async move { client.set_archived(&key, false).await.map(drop) },
                                    window,
                                    cx,
                                );
                            });
                        };
                        let undo = std::rc::Rc::new(undo);
                        window.push_notification(
                            Notification::info(t("list.archived_toast")).action(move |_, _, cx| {
                                let undo = undo.clone();
                                quiet_button("undo", cx).label(t("common.undo")).on_click(cx.listener(
                                    move |note, _, window, cx| {
                                        undo(window, cx);
                                        note.dismiss(window, cx);
                                    },
                                ))
                            }),
                            cx,
                        );
                    }
                    Err(error) => toast(&error, t("error.title"), window, cx),
                }
                this.reload(true, Duration::ZERO, cx);
            });
        })
        .detach();
    }

    pub fn toggle_pin(&mut self, row: SessionSummary, window: &mut Window, cx: &mut Context<Self>) {
        let on = !row.pinned;
        let call = move |client: Client, key| async move { client.set_pinned(&key, on).await.map(drop) };
        self.change(&row, move |row| row.pinned = on, call, window, cx);
    }

    fn toggle_unread(&mut self, row: SessionSummary, window: &mut Window, cx: &mut Context<Self>) {
        let on = !row.unread;
        let call = move |client: Client, key| async move { client.set_unread(&key, on).await.map(drop) };
        self.change(&row, move |row| row.unread = on, call, window, cx);
    }

    /// The menu of one chat, on a right click and behind the header's "…" button.
    pub fn chat_menu(this: WeakEntity<Self>, row: SessionSummary, menu: PopupMenu) -> PopupMenu {
        type Act = fn(&mut Sidebar, SessionSummary, &mut Window, &mut Context<Sidebar>);
        let item = |label: &'static str, name: IconName, act: Act| {
            let (this, row) = (this.clone(), row.clone());
            PopupMenuItem::new(label).icon(icon(name, 15.)).on_click(move |_, window, cx| {
                let _ = this.update(cx, |this, cx| act(this, row.clone(), window, cx));
            })
        };
        let (pin, pin_icon) =
            if row.pinned { (t("row.unpin"), IconName::PinOff) } else { (t("row.pin"), IconName::Pin) };
        let read = if row.unread { t("row.mark_read") } else { t("row.mark_unread") };
        let id = row.id.clone();
        menu.item(item(t("row.rename"), IconName::Pencil, Self::rename))
            .item(item(pin, pin_icon, Self::toggle_pin))
            .item(item(read, IconName::Mail, Self::toggle_unread))
            .item(PopupMenuItem::new(t("row.copy_id")).icon(icon(IconName::Copy, 15.)).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
            }))
            .separator()
            .item(item(t("row.archive"), IconName::Archive, Self::archive))
            .item(item(t("common.delete"), IconName::Trash, Self::delete).danger())
    }

    // ---- drawing ----

    fn height(&self) -> f32 {
        if matches!(self.lines.get(1), Some(Line::Hit(_))) { HIT } else { ROW }
    }

    fn render_line(&self, ix: usize, tk: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        match &self.lines[ix] {
            Line::Heading { id, label, count } => {
                let (id, folded) = (*id, self.folded.contains(id));
                h_flex()
                    .id(("heading", ix))
                    .h(px(self.height()))
                    .px_3()
                    .pt_2()
                    .gap_1p5()
                    .text_size(rems(0.75))
                    .text_color(tk.text_faint)
                    .cursor_pointer()
                    .child(*label)
                    .when(folded, |d| d.child(count.to_string()))
                    .child(icon(if folded { IconName::ChevronRight } else { IconName::ChevronDown }, 12.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.folded.remove(id) {
                            this.folded.insert(id);
                        }
                        this.rebuild(cx);
                    }))
                    .into_any_element()
            }
            Line::Note(text) => div()
                .h(px(self.height()))
                .px_3()
                .pt_2()
                .text_size(rems(0.8125))
                .text_color(tk.text_soft2)
                .truncate()
                .child(text.clone())
                .into_any_element(),
            Line::More => div()
                .h(px(self.height()))
                .px_1()
                .child(quiet_button("more-chats", cx).label(t("list.more")).on_click(cx.listener(|this, _, _, cx| {
                    this.limit += PAGE;
                    this.reload(true, Duration::ZERO, cx);
                })))
                .into_any_element(),
            Line::Chat(row) => self.render_chat(ix, row, None, tk, cx),
            Line::Hit(hit) => self.render_chat(ix, &hit.session, Some(&hit.snippet), tk, cx),
        }
    }

    fn render_chat(
        &self,
        ix: usize,
        row: &SessionSummary,
        snippet: Option<&str>,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = key_of(row);
        let selected = self.active.as_ref() == Some(&key);
        let unread = row.unread && !selected;
        let activity = self.activity.get(&key).copied().unwrap_or_default();
        let label = label_of(row);
        let hint = |text: &'static str, color: Hsla| div().text_color(color).child(text);
        let state = match activity {
            Activity::Running => h_flex()
                .gap_1p5()
                .child(ui::Spinner::new(11.).color(tk.accent_text))
                .child(hint(t("row.working"), tk.text_faint)),
            Activity::Waiting => h_flex().gap_1p5().child(dot(tk.warn)).child(hint(t("row.needs_input"), tk.warn)),
            Activity::Idle => h_flex()
                .gap_1p5()
                .when(unread, |d| d.child(dot(tk.accent_text)))
                .child(div().text_color(tk.text_faint).child(age(ui::now() - row.last_active))),
        };
        let snippet = snippet.map(|s| one_line(&s.replace(">>>", "").replace("<<<", "")));
        let (this, menu_row, open_row) = (cx.entity().downgrade(), row.clone(), row.clone());
        div()
            .h(px(self.height()))
            .px_1()
            .child(
                h_flex()
                    .id(("chat", ix))
                    .h(px(self.height() - 2.))
                    .px_2()
                    .gap_2()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(rems(0.8438))
                    .when(selected, |d| d.bg(tk.row_selected))
                    .when(!selected, |d| d.hover(|d| d.bg(tk.hover)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .when(unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                                    .when(!row.has_title && row.label.is_empty(), |d| {
                                        d.text_color(tk.text_soft2).italic()
                                    })
                                    .child(label),
                            )
                            .when_some(snippet, |d, snippet| {
                                d.child(div().truncate().text_size(rems(0.7)).text_color(tk.text_faint).child(snippet))
                            }),
                    )
                    .child(div().flex_none().text_size(rems(0.7)).child(state))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(SidebarEvent::Open(open_row.clone()))))
                    .context_menu(move |menu, _, _| Self::chat_menu(this.clone(), menu_row.clone(), menu)),
            )
            .into_any_element()
    }

    fn render_agent(&self, tk: &Tokens, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let server = self.server.read(cx);
        if server.profiles.len() < 2 {
            return None;
        }
        let names: Vec<_> = server.profiles.iter().map(|p| (p.name.clone(), profile_label(p))).collect();
        let current = names.iter().find(|n| n.0 == self.profile).map_or(self.profile.clone(), |n| n.1.clone());
        let (this, active) = (cx.entity().downgrade(), self.profile.clone());
        Some(
            quiet_button("agent", cx)
                .icon(icon(IconName::Bot, 15.).text_color(tk.accent_text))
                .label(current)
                .dropdown_caret(true)
                .tooltip(t("profile.title"))
                .dropdown_menu(move |menu, _, _| {
                    names.iter().fold(menu, |menu, (name, label)| {
                        let (this, name) = (this.clone(), name.clone());
                        menu.item(PopupMenuItem::new(label.clone()).checked(name == active).on_click(
                            move |_, _, cx| {
                                let _ = this.update(cx, |_, cx| cx.emit(SidebarEvent::Profile(name.clone())));
                            },
                        ))
                    })
                }),
        )
    }

    fn render_connection(&self, tk: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let server = self.server.read(cx);
        let (color, text) = match &server.state {
            ConnState::Online { .. } => (tk.ok, t("conn.connected")),
            ConnState::Connecting { .. } => (tk.warn, t("conn.connecting")),
            _ => (tk.bad, t("conn.offline")),
        };
        h_flex()
            .flex_none()
            .h(px(44.))
            .px_3()
            .gap_2()
            .border_t_1()
            .border_color(tk.line)
            .text_size(rems(0.78))
            .child(dot(color))
            .child(div().flex_1().min_w_0().truncate().child(server.label.clone()))
            .child(div().text_color(tk.text_faint).child(text))
            .child(
                icon_button("settings", IconName::Settings2, t("set.title"), cx)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::Settings))),
            )
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        v_flex()
            .size_full()
            .text_color(tk.text)
            .child(
                v_flex()
                    .flex_none()
                    .px_2()
                    .pb_2()
                    .gap_1p5()
                    .children(self.render_agent(&tk, cx))
                    .child(
                        h_flex()
                            .id("new-chat")
                            .h(px(36.))
                            .px_2p5()
                            .gap_2()
                            .rounded(px(6.))
                            .bg(tk.fill)
                            .hover(|d| d.bg(tk.fill_strong))
                            .cursor_pointer()
                            .text_size(rems(0.8438))
                            .font_weight(FontWeight::MEDIUM)
                            .child(icon(IconName::SquarePen, 15.))
                            .child(div().flex_1().child(t("list.new")))
                            .child(ui::key_hint("Ctrl N", &tk))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::New))),
                    )
                    .child(
                        Input::new(&self.search)
                            .small()
                            .cleanable(true)
                            .prefix(icon(IconName::Search, 14.).text_color(tk.text_faint)),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .px_1()
                    .child(
                        uniform_list(
                            "chats",
                            self.lines.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                let tk = Tokens::get(cx);
                                range.map(|ix| this.render_line(ix, &tk, cx)).collect()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .size_full(),
                    )
                    .vertical_scrollbar(&self.scroll),
            )
            .child(self.render_connection(&tk, cx))
    }
}

pub fn key_of(row: &SessionSummary) -> SessionKey {
    SessionKey { profile: row.profile.clone(), id: row.id.clone() }
}

pub fn label_of(row: &SessionSummary) -> SharedString {
    let label = one_line(&row.label);
    if label.is_empty() { t("list.untitled").into() } else { label.into() }
}

/// A message as a one-line title, without the paths of its attachments.
pub fn one_line(text: &str) -> String {
    let words = text.split_whitespace().filter(|w| !w.starts_with("@image:") && !w.starts_with("@file:"));
    words.collect::<Vec<_>>().join(" ")
}

/// The one refusal of a new name that people meet.
fn taken(error: Error) -> Error {
    match error {
        Error::Http { reason, .. } if reason == "request_failed" => Error::Invalid(t("fail.title").into()),
        other => other,
    }
}

fn profile_label(profile: &hermes_client::api::Profile) -> String {
    if profile.label.trim().is_empty() { profile.name.clone() } else { profile.label.clone() }
}
