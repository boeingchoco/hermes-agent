//! One open chat: its transcript, the message box and everything that happens between them.

use crate::composer::{Command, Composer, ComposerEvent, LocalFile, Status};
use crate::i18n::{t, ta};
use crate::model_menu::{ModelMenu, ModelMenuEvent, Pick};
use crate::prefs::Env;
use crate::prompts::PromptUi;
use crate::rows::Group;
use crate::server::{Server, explain, is_fast, text as text_of};
use crate::theme::Tokens;
use crate::ui::{self, icon, icon_button, quiet_button};
use base64::Engine as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::api::{
    Applied, Attachment, NewSession, Opened, Page, SlashCommand, SlashResult, Submit, SubmitMode,
};
use hermes_client::client::{Client, ConnState};
use hermes_client::error::Error;
use hermes_client::model::*;
use hermes_client::transcript::Transcript;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Parsed answers kept for scrolling back without a new parse.
const KEEP_PARSED: usize = 80;
/// Rows before the first one on screen that start loading older messages.
const LOAD_AHEAD: usize = 10;
/// Pictures are decoded to at most this many pixels a side.
const PICTURE: u32 = 1400;

pub enum ChatEvent {
    /// The first message created the session, or the server continues this chat under another id.
    Adopted(SessionKey),
    /// Show this chat, for example a fresh branch.
    Open(SessionKey),
    /// `/new`
    New,
    /// Title, model or usage changed: the header repaints.
    Header,
}

#[derive(PartialEq)]
enum Phase {
    /// No session yet. The first message creates it.
    New,
    Loading,
    Ready,
    Failed(String),
}

struct Parsed {
    state: Entity<TextViewState>,
    len: usize,
    used: u64,
}

enum Picture {
    Loading,
    /// The number is the last draw that used it.
    Ready(Arc<RenderImage>, u64),
    Failed,
}

/// Decoded pictures kept per chat, up to 8 MB each. Older ones load again when they come into view.
const KEEP_PICTURES: usize = 24;

/// A message this window sent and may have to send again.
#[derive(Clone)]
struct Outgoing {
    text: String,
    files: Vec<LocalFile>,
    /// Attachments of an earlier message that are on the server already.
    stored: Vec<AttachmentChip>,
    mode: Mode,
    /// The turn that `Mode::Interrupt` meant when the message was sent. A later one is not its business.
    interrupts: Option<String>,
    /// Belongs to a continued goal. The server drops the message when that goal is gone by then.
    goal: Option<Value>,
    /// Files that are on the server, by their place in `files`. Another upload would get another name,
    /// and the server takes a second try only with the same content.
    uploaded: Arc<Mutex<HashMap<usize, Attachment>>>,
    failed: Option<String>,
    at: Instant,
}

impl Outgoing {
    fn text(text: String, mode: Mode) -> Self {
        Self {
            text,
            files: Vec::new(),
            stored: Vec::new(),
            mode,
            interrupts: None,
            goal: None,
            uploaded: Arc::default(),
            failed: None,
            at: Instant::now(),
        }
    }

    async fn upload(&self, client: &Client, key: &SessionKey) -> Result<Vec<Attachment>, Error> {
        let mut attachments = Vec::new();
        for chip in &self.stored {
            attachments.push(again(client, key, chip).await?);
        }
        for (n, file) in self.files.iter().enumerate() {
            let done = self.uploaded.lock().unwrap().get(&n).cloned();
            let attachment = match done {
                Some(attachment) => attachment,
                None => client.upload(key, &file.name, file.mime, file.bytes.to_vec()).await?,
            };
            // The server moves a picture away when it takes the message, so that one is sent each time.
            if !attachment.image {
                self.uploaded.lock().unwrap().insert(n, attachment.clone());
            }
            attachments.push(attachment);
        }
        Ok(attachments)
    }
}

/// What a chat holds that is nowhere else. Survives a new sign-in and a visit to another server.
pub struct Unsent {
    pub key: Option<SessionKey>,
    pub profile: String,
    creating: Option<NewSession>,
    files: Vec<LocalFile>,
    outbox: HashMap<String, Outgoing>,
}

async fn bytes_of(client: &Client, profile: &str, reference: &str) -> Result<Vec<u8>, Error> {
    match reference.strip_prefix("data:").and_then(|data| data.split_once(";base64,")) {
        Some((_, body)) => {
            base64::prelude::BASE64_STANDARD.decode(body.trim()).map_err(|error| Error::Invalid(error.to_string()))
        }
        None => client.file(profile, reference).await,
    }
}

/// The attachment behind a drawn chip, to send it once more.
async fn again(client: &Client, key: &SessionKey, chip: &AttachmentChip) -> Result<Attachment, Error> {
    let path = &chip.reference;
    if !chip.image {
        let mime = "application/octet-stream".into();
        return Ok(Attachment { name: chip.name.clone(), mime, image: false, reference: format!("@file:{path}") });
    }
    // The server moves a picture out of its upload folder and takes it from nowhere else.
    let bytes = bytes_of(client, &key.profile, path).await?;
    let mime = image::guess_format(&bytes).map_or("image/png", |kind| kind.to_mime_type());
    client.upload(key, &chip.name, mime, bytes).await
}

/// Attachments of a sent message as the message box takes them: pictures as files, the rest as lines.
async fn as_typed(client: &Client, profile: &str, chips: &[AttachmentChip]) -> Result<(Vec<LocalFile>, String), Error> {
    let (mut files, mut lines) = (Vec::new(), String::new());
    for chip in chips {
        if !chip.image {
            lines.push_str(&format!("@file:{}\n", chip.reference));
            continue;
        }
        let bytes = bytes_of(client, profile, &chip.reference).await?;
        let mime = image::guess_format(&bytes).map_or("image/png", |kind| kind.to_mime_type());
        files.push(LocalFile { name: chip.name.clone(), mime, bytes: Arc::new(bytes) });
    }
    Ok((files, lines))
}

/// What came in during a load and is not part of its snapshot yet. The first `before` events arrived
/// before the snapshot did.
fn still_news(held: Vec<Value>, opened: &Opened, before: usize) -> Vec<Value> {
    let cancelled = |id: &str| held.iter().any(|e| e["type"] == "request.cancel" && e["payload"]["id"] == id);
    let open = opened.snapshot["open_requests"].as_array();
    let is_open = |id: &str| open.is_none_or(|open| open.iter().any(|request| request["id"] == id));
    let epoch = &opened.snapshot["replay_epoch"];
    let keep: Vec<bool> = held
        .iter()
        .enumerate()
        .map(|(n, event)| match event["id"].as_str().filter(|_| event["method"].is_string()) {
            // Requests have no number.
            Some(id) => !cancelled(id) && (n >= before || is_open(id)),
            None => {
                let ours = event["replay_epoch"].is_null() || event["replay_epoch"] == *epoch;
                ours && event["seq"].as_u64().is_none_or(|seq| seq > opened.last_seq)
            }
        })
        .collect();
    held.into_iter().zip(keep).filter_map(|(event, keep)| keep.then_some(event)).collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Now,
    Queue,
    /// Stop the running answer first.
    Interrupt,
}

/// Choices made before the server confirmed them, or before there is a session.
#[derive(Clone, Default)]
struct Picks {
    model: Option<(String, String)>,
    effort: Option<String>,
    fast: Option<bool>,
}

#[derive(Clone, Copy, PartialEq)]
struct Span {
    start: usize,
    len: usize,
    key: RowId,
}

pub struct Chat {
    pub key: Option<SessionKey>,
    pub profile: String,
    pub(crate) read_only: bool,
    pub(crate) server: Entity<Server>,
    pub(crate) transcript: Transcript,
    pub(crate) composer: Entity<Composer>,
    pub(crate) open_rows: HashSet<RowId>,
    pub(crate) full_rows: HashSet<RowId>,
    pub(crate) tool_started: HashMap<RowId, Instant>,
    pub(crate) prompt_ui: HashMap<String, PromptUi>,
    scroller: Entity<MessageScrollerState>,
    phase: Phase,
    load_id: u64,
    /// Names the newest read of the stored rows. An older answer must not replace what came after it.
    read_id: u64,
    loading: bool,
    /// The last load failed: try again when the server is back.
    stale: bool,
    /// Events that arrived while the chat was loading.
    held: Vec<Value>,
    older: Option<String>,
    loading_older: bool,
    /// After a failure older messages wait until then.
    older_after: Option<Instant>,
    creating: NewSession,
    /// The server may have seen `creating`, so it stays as it is until there is an answer.
    asked_to_create: bool,
    /// Edits that took something away and have not put its replacement in place yet.
    rewinding: usize,
    /// On the screen, as opposed to kept in memory.
    visible: bool,
    /// Model, provider, token and text of a question that waits for this chat to be on the screen.
    asking: Option<(String, String, String, String)>,
    focus: FocusHandle,
    picks: Picks,
    parsed: HashMap<RowId, Parsed>,
    dirty: HashSet<RowId>,
    tick: u64,
    open_groups: HashSet<RowId>,
    groups: Vec<Span>,
    pictures: HashMap<String, Picture>,
    picture_tick: u64,
    outbox: HashMap<String, Outgoing>,
    stopping: bool,
    /// What Enter does while an answer runs: `interrupt`, `steer` or `queue`.
    busy_mode: String,
    fast: bool,
    note: Option<Entity<TextViewState>>,
    menu: Option<(Entity<ModelMenu>, Subscription)>,
    turn_started: Option<Instant>,
    ticker: Option<Task<()>>,
    draft_task: Option<Task<()>>,
    commands_shown: Arc<Vec<SlashCommand>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChatEvent> for Chat {}

impl Chat {
    pub fn new(
        server: Entity<Server>,
        profile: String,
        key: Option<SessionKey>,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft_key = draft_key(&server.read(cx).id, &profile, key.as_ref());
        let draft = Env::get(cx).prefs.drafts.get(&draft_key).cloned().unwrap_or_default();
        let agent = server.read(cx).agent_name(&profile);
        let composer = cx.new(|cx| Composer::new(ta("composer.ask", agent), draft, window, cx));
        let scroller = cx.new(|cx| MessageScrollerState::new(1, cx));
        let subscriptions = vec![
            cx.subscribe_in(&composer, window, Self::on_composer),
            cx.observe(&server, |this, _, cx| this.sync_composer(cx)),
            cx.on_release(|this, cx| this.flush_draft(cx)),
        ];
        let mut this = Self {
            phase: if key.is_some() { Phase::Loading } else { Phase::New },
            key,
            creating: NewSession::new(profile.clone()),
            profile,
            read_only,
            server,
            transcript: Transcript::new(),
            composer,
            open_rows: HashSet::new(),
            full_rows: HashSet::new(),
            tool_started: HashMap::new(),
            prompt_ui: HashMap::new(),
            scroller,
            load_id: 0,
            read_id: 0,
            loading: false,
            stale: false,
            held: Vec::new(),
            older: None,
            loading_older: false,
            older_after: None,
            asked_to_create: false,
            rewinding: 0,
            visible: false,
            asking: None,
            focus: cx.focus_handle(),
            picks: Picks::default(),
            parsed: HashMap::new(),
            dirty: HashSet::new(),
            tick: 0,
            open_groups: HashSet::new(),
            groups: Vec::new(),
            pictures: HashMap::new(),
            picture_tick: 0,
            outbox: HashMap::new(),
            stopping: false,
            busy_mode: "interrupt".into(),
            fast: false,
            note: None,
            menu: None,
            turn_started: None,
            ticker: None,
            draft_task: None,
            commands_shown: Arc::default(),
            _subscriptions: subscriptions,
        };
        this.sync_composer(cx);
        if this.key.is_some() {
            this.load(window, cx);
        }
        this
    }

    fn client(&self, cx: &App) -> Client {
        self.server.read(cx).client.clone()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.menu {
            Some((menu, _)) => menu.update(cx, |menu, cx| menu.focus(window, cx)),
            // Without a message box the shortcuts still need something that has the focus.
            None if self.read_only => self.focus.focus(window, cx),
            None => self.composer.update(cx, |composer, cx| composer.focus(window, cx)),
        }
    }

    /// The chat came on the screen or left it.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible && let Some((model, provider, token, message)) = self.asking.take() {
            self.confirm_model(model, provider, token, message, window, cx);
        }
    }

    /// Nothing was sent and nothing is on its way.
    pub fn is_blank(&self) -> bool {
        self.key.is_none() && self.transcript.rows().is_empty()
    }

    /// A new chat the server never made. No list shows it.
    pub fn is_stranded(&self) -> bool {
        self.key.is_none() && self.outbox.values().any(|message| message.failed.is_some())
    }

    pub fn running(&self) -> bool {
        self.transcript.running()
    }

    // ---- loading ----

    pub fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.read_all(false, window, cx);
    }

    fn read_all(&mut self, again: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        self.load_id += 1;
        self.read_id += 1;
        // `held` stays: what an unfinished load kept back is still news.
        self.loading = true;
        if self.transcript.rows().is_empty() {
            self.phase = Phase::Loading;
        }
        let (load_id, client, profile) = (self.load_id, self.client(cx), self.profile.clone());
        cx.spawn_in(window, async move |this, cx| {
            // One after the other: a page read before the snapshot can miss the end of a turn that the
            // snapshot no longer mentions.
            let opened = client.open(&key).await;
            let before = this.update(cx, |this, _| this.held.len()).unwrap_or_default();
            let page = client.messages(&key, None).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.load_id == load_id {
                    this.loaded(page, opened, before, again, window, cx);
                }
            });
            let busy = client.config(&profile, Some(&key), "busy").await;
            let fast = client.config(&profile, Some(&key), "fast").await;
            let _ = this.update(cx, |this, cx| {
                if let Some(mode) = busy.ok().and_then(|v| text_of(&v["value"])) {
                    this.busy_mode = mode;
                }
                if let Ok(value) = fast {
                    this.fast = is_fast(&value["value"]);
                }
                this.sync_composer(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn loaded(
        &mut self,
        page: Result<Page, Error>,
        opened: Result<Opened, Error>,
        before: usize,
        again: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        self.stale = false;
        let mut held = std::mem::take(&mut self.held);
        if let Ok(opened) = &opened {
            held = still_news(held, opened, before);
        }
        match (page, opened) {
            (Err(error), opened) => {
                self.stale = true;
                // The turn, its questions and the queue are known even without the old messages.
                if let Ok(opened) = &opened {
                    if self.key.as_ref() != Some(&opened.key) {
                        self.adopt(opened.key.clone(), cx);
                    }
                    let changes = self.transcript.refresh(&opened.snapshot);
                    self.apply_changes(changes, cx);
                }
                if self.transcript.rows().is_empty() {
                    self.phase = Phase::Failed(explain(opened.as_ref().err().unwrap_or(&error)));
                } else {
                    self.phase = Phase::Ready;
                }
                if error.is_transient() {
                    self.try_again_later(window, cx);
                }
            }
            (Ok(page), Ok(mut opened)) => {
                let ended = |e: &Value| e["type"] == "message.complete" && !e["payload"]["status"].is_null();
                if !again && opened.snapshot["running"] == true && held.iter().any(ended) {
                    // The page may already hold the answer that the snapshot still calls running, and the
                    // answer would be drawn twice.
                    self.held = held;
                    return self.read_all(true, window, cx);
                }
                self.older = page.next;
                // The page is newer than the snapshot. Together with the log these events are not drawn a
                // second time when their rows are stored already.
                opened.replay.extend(held.iter().filter(|event| event["seq"].is_u64()).cloned());
                self.show(page.rows, opened, cx);
                self.redraw_unsent(cx);
            }
            (Ok(page), Err(error)) => {
                self.older = page.next;
                // Chats of other apps can be read even when they cannot be opened for writing.
                if error.is_transient() {
                    self.stale = true;
                } else {
                    self.read_only = true;
                }
                let changes = self.transcript.load(page.rows, &Value::Null, &[]);
                self.phase = Phase::Ready;
                self.apply_changes(changes, cx);
                self.redraw_unsent(cx);
            }
        }
        self.on_events(held, window, cx);
    }

    fn show(&mut self, rows: Vec<Value>, opened: Opened, cx: &mut Context<Self>) {
        if self.key.as_ref() != Some(&opened.key) {
            self.adopt(opened.key.clone(), cx);
        }
        let changes = self.transcript.load(rows, &opened.snapshot, &opened.replay);
        self.phase = Phase::Ready;
        self.apply_changes(changes, cx);
    }

    fn try_again_later(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(10)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Without a connection `online` does it.
                if this.server.read(cx).online() {
                    this.online(window, cx);
                }
            });
        })
        .detach();
    }

    /// A load only knows what the server has. Messages that did not get there are drawn again. Call it
    /// right after a load: before it, their own rows look like rows of the server.
    fn redraw_unsent(&mut self, cx: &mut Context<Self>) {
        self.settle_outbox();
        let drawn = |id: &String| {
            let user = |r: &Row| matches!(&r.kind, RowKind::User(u) if u.submission_id.as_ref() == Some(id));
            self.transcript.rows().iter().any(user)
        };
        let mut missing: Vec<_> = self.outbox.keys().filter(|id| !drawn(id)).cloned().collect();
        missing.sort_by_key(|id| self.outbox[id].at);
        for id in missing {
            let message = self.outbox[&id].clone();
            self.draw_sending(&id, &message, cx);
            if let Some(reason) = message.failed {
                let changes = self.transcript.local_failed(&id, reason);
                self.apply_changes(changes, cx);
            }
        }
    }

    /// Sometimes the answer of the server gets lost and not the message. Then there is nothing to send again.
    fn settle_outbox(&mut self) {
        let transcript = &self.transcript;
        self.outbox.retain(|id, message| message.failed.is_none() || !transcript.delivered(id));
    }

    /// The connection is back.
    pub fn online(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stale && !self.loading {
            self.load(window, cx);
        }
    }

    /// Closing this chat now would lose something that exists nowhere else.
    pub fn must_stay(&self, cx: &App) -> bool {
        self.running() || self.rewinding > 0 || !self.outbox.is_empty() || self.composer.read(cx).has_files()
    }

    /// Hands over what would be lost with this view.
    pub fn take_unsent(&mut self, cx: &mut Context<Self>) -> Option<Unsent> {
        self.flush_draft(cx);
        let files = self.composer.update(cx, |composer, _| composer.take_files());
        let mut outbox = std::mem::take(&mut self.outbox);
        if files.is_empty() && outbox.is_empty() {
            return None;
        }
        for message in outbox.values_mut() {
            // It may have arrived. Sending it again under its id is safe in any case.
            message.failed.get_or_insert_with(|| t("conn.not_connected").to_owned());
        }
        let creating = (self.key.is_none() && self.asked_to_create).then(|| self.creating.clone());
        Some(Unsent { key: self.key.clone(), profile: self.profile.clone(), creating, files, outbox })
    }

    pub fn give_unsent(&mut self, unsent: Unsent, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| composer.put_files(unsent.files, cx));
        self.outbox.extend(unsent.outbox);
        if let Some(creating) = unsent.creating {
            self.creating = creating;
            self.asked_to_create = true;
        }
        // An existing chat draws them after its load.
        if self.key.is_none() {
            self.redraw_unsent(cx);
        }
    }

    fn adopt(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        self.move_draft(&key, cx);
        self.key = Some(key.clone());
        cx.emit(ChatEvent::Adopted(key));
    }

    /// The cursor was lost: read everything again. `id` differs from ours after a compression.
    pub fn resync(&mut self, id: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(key), Some(id)) = (&self.key, id.filter(|id| !id.is_empty()))
            && key.id != id
        {
            self.adopt(SessionKey { id: id.to_owned(), ..key.clone() }, cx);
        }
        self.load(window, cx);
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        let (Some(key), Some(before), false) = (self.key.clone(), self.older.clone(), self.loading_older) else {
            return;
        };
        if self.older_after.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.loading_older = true;
        let (client, load_id) = (self.client(cx), self.load_id);
        cx.spawn(async move |this, cx| {
            let page = client.messages(&key, Some(&before)).await;
            let _ = this.update(cx, |this, cx| {
                this.loading_older = false;
                if this.load_id != load_id {
                    return;
                }
                match page {
                    Ok(page) => {
                        this.older = page.next;
                        let changes = this.transcript.prepend(page.rows);
                        this.apply_changes(changes, cx);
                    }
                    // The rows that ask for more are drawn again at once.
                    Err(_) => this.older_after = Some(Instant::now() + Duration::from_secs(10)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Stored rows replace the streamed ones after a turn ended.
    fn reconcile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        self.read_id += 1;
        let (client, read_id) = (self.client(cx), self.read_id);
        cx.spawn_in(window, async move |this, cx| {
            let mut page = client.messages(&key, None).await;
            // A turn of many steps is longer than a page. Read back until the known rows.
            for _ in 0..20 {
                let Ok(Page { rows, next: Some(before), .. }) = &page else { break };
                let known = this.update(cx, |this, _| this.read_id != read_id || this.transcript.overlaps(rows));
                if known.unwrap_or(true) {
                    break;
                }
                let older = client.messages(&key, Some(before)).await;
                page = page.and_then(|page| {
                    let mut all = older?;
                    all.rows.extend(page.rows);
                    Ok(all)
                });
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if this.read_id != read_id || this.transcript.running() {
                    return;
                }
                match page {
                    Ok(page) => {
                        if this.transcript.is_fresh() {
                            this.older = page.next;
                        } else if !this.transcript.overlaps(&page.rows) {
                            return this.load(window, cx);
                        }
                        let changes = this.transcript.reconcile(page.rows);
                        this.apply_changes(changes, cx);
                        this.settle_outbox();
                    }
                    Err(error) => {
                        this.stale = true;
                        if error.is_transient() {
                            this.try_again_later(window, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    // ---- events ----

    pub fn on_events(&mut self, events: Vec<Value>, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            self.held.extend(events);
            return;
        }
        let mut ended = false;
        for event in &events {
            let changes = self.transcript.apply(event);
            self.apply_changes(changes, cx);
            let payload = &event["payload"];
            match event["type"].as_str().unwrap_or_default() {
                "message.start" => {
                    self.turn_started = Some(Instant::now());
                    self.stopping = false;
                    // What is on its way is older than this turn.
                    self.read_id += 1;
                }
                "message.complete" if !payload["status"].is_null() => ended = true,
                "session.info" if payload["model"].is_string() => {
                    self.picks.model = None;
                    self.picks.effort = None;
                    self.picks.fast = None;
                    if let Some(fast) = payload["fast"].as_bool() {
                        self.fast = fast;
                    }
                }
                // Deleted, or no longer ours: what is on the screen can still be read.
                "session.gone" => {
                    self.read_only = true;
                    window.push_notification(Notification::warning(t("fail.not_found")), cx);
                }
                "session.updated" if payload["status"] == "confirmation_required" => {
                    self.confirm_from_event(payload, window, cx);
                }
                _ => {}
            }
        }
        self.after_events(ended, window, cx);
    }

    fn after_events(&mut self, ended: bool, window: &mut Window, cx: &mut Context<Self>) {
        if ended {
            self.stopping = false;
            self.turn_started = None;
            self.reconcile(window, cx);
        }
        self.settle_outbox();
        if self.running() {
            self.turn_started.get_or_insert_with(Instant::now);
            self.start_ticker(cx);
        } else {
            self.ticker = None;
        }
        self.sync_prompts(window, cx);
        self.sync_composer(cx);
        cx.emit(ChatEvent::Header);
        cx.notify();
    }

    /// Repaints once a second while something runs, for the elapsed time.
    fn start_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_none() {
            self.ticker = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn apply_changes(&mut self, changes: Vec<Change>, cx: &mut Context<Self>) {
        if changes.is_empty() {
            return;
        }
        let mut moved = false;
        self.scroller.update(cx, |list, cx| {
            for change in &changes {
                match change {
                    Change::Reset => {
                        moved = true;
                        list.reset(self.transcript.rows().len() + 1, cx);
                    }
                    Change::Insert { index, count } => {
                        moved = true;
                        list.splice(*index..*index, *count, cx);
                    }
                    Change::Remove { index, count } => {
                        moved = true;
                        list.splice(*index..index + count, 0, cx);
                    }
                    Change::Update { index } | Change::Append { index, .. } => {
                        list.remeasure_items(*index..index + 1, cx);
                    }
                }
            }
        });
        let rows = self.transcript.rows();
        for change in &changes {
            match change {
                Change::Reset => self.dirty.extend(self.parsed.keys().copied()),
                Change::Update { index } => self.dirty.extend(rows.get(*index).map(|r| r.id)),
                Change::Insert { index, count } => {
                    for row in rows.iter().skip(*index).take(*count) {
                        if matches!(&row.kind, RowKind::Tool(tool) if tool.status == ToolStatus::Running) {
                            self.tool_started.entry(row.id).or_insert_with(Instant::now);
                        }
                    }
                }
                _ => {}
            }
        }
        if moved || changes.iter().any(|c| matches!(c, Change::Update { .. })) {
            self.regroup(cx);
        }
        cx.notify();
    }

    // ---- folded steps ----

    /// Finds runs of tool and reasoning rows. A run that is still growing stays open.
    pub(crate) fn regroup(&mut self, cx: &mut Context<Self>) {
        let rows = self.transcript.rows();
        let step = |row: &Row| matches!(row.kind, RowKind::Tool(_) | RowKind::Reasoning { .. });
        let mut groups = Vec::new();
        let mut at = 0;
        while at < rows.len() {
            let start = at;
            while at < rows.len() && step(&rows[at]) {
                at += 1;
            }
            let live = self.transcript.running() && at == rows.len();
            if at - start >= 2 && !live {
                groups.push(Span { start, len: at - start, key: rows[start].id });
            }
            at = at.max(start + 1);
        }
        if groups == self.groups {
            return;
        }
        let known: HashMap<RowId, usize> = self.groups.iter().map(|g| (g.key, g.len)).collect();
        let changed: Vec<_> =
            groups.iter().filter(|g| known.get(&g.key) != Some(&g.len)).map(|g| g.start..g.start + g.len).collect();
        let gone = self.groups.iter().any(|old| !groups.iter().any(|g| g.key == old.key));
        self.groups = groups;
        self.scroller.update(cx, |list, cx| {
            if gone {
                list.remeasure(cx);
            }
            for range in changed {
                list.remeasure_items(range, cx);
            }
        });
    }

    pub(crate) fn group_at(&self, ix: usize) -> Option<Group> {
        let at = self.groups.partition_point(|g| g.start + g.len <= ix);
        let span = self.groups.get(at).filter(|g| g.start <= ix)?;
        let mut group = Group {
            start: span.start,
            len: span.len,
            key: span.key,
            open: self.open_groups.contains(&span.key),
            tools: 0,
            failed: 0,
            seconds: 0.,
        };
        if span.start == ix {
            for row in &self.transcript.rows()[span.start..span.start + span.len] {
                if let RowKind::Tool(tool) = &row.kind {
                    group.tools += 1;
                    group.failed += (tool.status == ToolStatus::Error) as usize;
                    group.seconds += tool.duration_s.unwrap_or_default();
                }
            }
        }
        Some(group)
    }

    pub(crate) fn toggle_group(&mut self, key: RowId, cx: &mut Context<Self>) {
        flip(&mut self.open_groups, key);
        if let Some(span) = self.groups.iter().find(|g| g.key == key).copied() {
            self.scroller.update(cx, |list, cx| list.remeasure_items(span.start..span.start + span.len, cx));
        }
        cx.notify();
    }

    pub(crate) fn toggle(&mut self, id: RowId, cx: &mut Context<Self>) {
        flip(&mut self.open_rows, id);
        self.remeasure(id, cx);
    }

    fn remeasure(&mut self, id: RowId, cx: &mut Context<Self>) {
        if let Some(ix) = self.transcript.rows().iter().position(|r| r.id == id) {
            self.scroller.update(cx, |list, cx| list.remeasure_items(ix..ix + 1, cx));
        }
        cx.notify();
    }

    /// The whole output of a tool. The server sends long ones cut.
    pub(crate) fn show_all(&mut self, id: RowId, window: &mut Window, cx: &mut Context<Self>) {
        self.full_rows.insert(id);
        self.remeasure(id, cx);
        let cut = self.transcript.rows().iter().find(|r| r.id == id).and_then(|r| match &r.kind {
            RowKind::Tool(tool) => tool.truncated_row,
            _ => None,
        });
        let (Some(row), Some(key)) = (cut, self.key.clone()) else { return };
        let client = self.client(cx);
        cx.spawn_in(window, async move |this, cx| {
            let full = client.message(&key, row).await;
            let _ = this.update_in(cx, |this, window, cx| match full {
                Ok(full) => {
                    let changes = this.transcript.fill_row(&full);
                    this.apply_changes(changes, cx);
                    this.remeasure(id, cx);
                }
                Err(error) => toast(&error, t("err.load_chat"), window, cx),
            });
        })
        .detach();
    }

    // ---- what rows need while they are drawn ----

    pub(crate) fn on_row_visible(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Self>) {
        if ix < LOAD_AHEAD && self.older.is_some() && !self.loading_older {
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.load_older(cx)));
        }
    }

    pub(crate) fn markdown_state(&mut self, id: RowId, text: &str, cx: &mut Context<Self>) -> Entity<TextViewState> {
        self.tick += 1;
        let tick = self.tick;
        if let Some(parsed) = self.parsed.get_mut(&id) {
            parsed.used = tick;
            if parsed.len != text.len() || self.dirty.remove(&id) {
                parsed.len = text.len();
                parsed.state.update(cx, |state, cx| state.set_text(text, cx));
            }
            return parsed.state.clone();
        }
        if self.parsed.len() >= KEEP_PARSED * 2 {
            let mut used: Vec<_> = self.parsed.values().map(|p| p.used).collect();
            used.sort_unstable();
            let oldest = used[used.len() - KEEP_PARSED];
            self.parsed.retain(|_, p| p.used >= oldest);
        }
        self.dirty.remove(&id);
        let state = cx.new(|cx| TextViewState::markdown(text, cx));
        self.parsed.insert(id, Parsed { state: state.clone(), len: text.len(), used: tick });
        state
    }

    /// The user's own words, shown exactly as typed.
    pub(crate) fn plain_text(&mut self, id: RowId, text: &str, cx: &mut Context<Self>) -> Entity<TextViewState> {
        if let Some(parsed) = self.parsed.get_mut(&id)
            && !self.dirty.contains(&id)
        {
            self.tick += 1;
            parsed.used = self.tick;
            return parsed.state.clone();
        }
        self.markdown_state(id, &escape_markdown(text), cx)
    }

    pub(crate) fn is_last_of_turn(&self, ix: usize) -> bool {
        let rest = &self.transcript.rows()[ix + 1..];
        match rest.iter().find(|r| !matches!(r.kind, RowKind::Notice { .. } | RowKind::Error(_) | RowKind::Stopped)) {
            Some(next) => matches!(&next.kind, RowKind::User(user) if !user.steer),
            None => !self.transcript.running(),
        }
    }

    /// Everything the agent said in the turn that ends at `ix`.
    pub(crate) fn answer_text(&self, ix: usize) -> String {
        let rows = &self.transcript.rows()[..=ix];
        let start = rows.iter().rposition(|r| matches!(r.kind, RowKind::User(_))).map_or(0, |at| at + 1);
        let parts: Vec<_> = rows[start..]
            .iter()
            .filter_map(|r| match &r.kind {
                RowKind::Text { markdown, .. } => Some(markdown.trim()),
                _ => None,
            })
            .collect();
        parts.join("\n\n")
    }

    /// A decoded picture, or `None` while it loads.
    pub(crate) fn image(
        &mut self,
        reference: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        self.picture_tick += 1;
        match self.pictures.get_mut(reference) {
            Some(Picture::Ready(image, used)) => {
                *used = self.picture_tick;
                return Some(image.clone());
            }
            Some(_) => return None,
            None => {}
        }
        self.drop_old_pictures(window, cx);
        self.pictures.insert(reference.to_owned(), Picture::Loading);
        let (client, profile, reference) = (self.client(cx), self.profile.clone(), reference.to_owned());
        cx.spawn(async move |this, cx| {
            let source = reference.clone();
            let read = async move { decode(&bytes_of(&client, &profile, &source).await.ok()?) };
            let picture = cx.background_spawn(read).await;
            let _ = this.update(cx, |this, cx| {
                this.keep_picture(reference, picture);
                // The row grew, wherever it is.
                this.scroller.update(cx, |list, cx| list.remeasure(cx));
                cx.notify();
            });
        })
        .detach();
        None
    }

    fn keep_picture(&mut self, reference: String, image: Option<Arc<RenderImage>>) {
        let picture = image.map_or(Picture::Failed, |image| Picture::Ready(image, self.picture_tick));
        self.pictures.insert(reference, picture);
    }

    fn drop_old_pictures(&mut self, window: &mut Window, cx: &mut App) {
        // Pictures sent from here are drawn from the server once the message is stored there.
        let chips = self.transcript.rows().iter().filter_map(|row| match &row.kind {
            RowKind::User(user) => Some(&user.attachments),
            _ => None,
        });
        let drawn: HashSet<&String> = chips.flatten().map(|chip| &chip.reference).collect();
        let done = |name: &&String| name.starts_with("local:") && !drawn.contains(name);
        let done: Vec<String> = self.pictures.keys().filter(done).cloned().collect();
        for name in done {
            if let Some(Picture::Ready(image, _)) = self.pictures.remove(&name) {
                cx.drop_image(image, Some(window));
            }
        }
        loop {
            let ready = self.pictures.iter().filter_map(|(name, picture)| match picture {
                // The only copy of a picture that is not on the server yet.
                Picture::Ready(_, used) if !name.starts_with("local:") => Some((*used, name)),
                _ => None,
            });
            let (count, oldest) = ready.fold((0, None), |(count, oldest): (usize, Option<(u64, &String)>), next| {
                (count + 1, Some(oldest.map_or(next, |old| old.min(next))))
            });
            let Some((_, name)) = oldest.filter(|_| count >= KEEP_PICTURES) else { return };
            let name = name.clone();
            if let Some(Picture::Ready(image, _)) = self.pictures.remove(&name) {
                cx.drop_image(image, Some(window));
            }
        }
    }

    /// Frees picture memory of a chat that leaves the screen for good.
    pub fn release(&mut self, window: &mut Window, cx: &mut App) {
        for (_, picture) in self.pictures.drain() {
            if let Picture::Ready(image, _) = picture {
                cx.drop_image(image, Some(window));
            }
        }
    }

    // ---- sending ----

    fn on_composer(
        &mut self,
        _: &Entity<Composer>,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::Submit { text, files, queue } => {
                self.submit(text.clone(), files.clone(), *queue, window, cx);
            }
            ComposerEvent::Stop => self.stop(window, cx),
            ComposerEvent::PickModel => self.toggle_model_menu(window, cx),
            ComposerEvent::Changed => self.save_draft(cx),
            ComposerEvent::Recall => self.recall(window, cx),
        }
    }

    fn submit(
        &mut self,
        text: String,
        files: Vec<LocalFile>,
        queue: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.note = None;
        if files.is_empty() && self.slash(&text, window, cx) {
            return;
        }
        let waiting = !self.transcript.prompts().is_empty();
        // During a load the server may be a turn ahead of the screen, so nothing is aimed at "the" turn.
        let aim = self.running() && !queue && !waiting && !self.loading;
        if aim && files.is_empty() && self.busy_mode != "queue" {
            self.correct(text, window, cx);
            return;
        }
        let mode = match self.running() {
            false => Mode::Now,
            true if queue || waiting || self.busy_mode != "interrupt" => Mode::Queue,
            true => Mode::Interrupt,
        };
        self.send(Outgoing { files, ..Outgoing::text(text, mode) }, window, cx);
    }

    fn send(&mut self, mut message: Outgoing, window: &mut Window, cx: &mut Context<Self>) {
        let pictures = message.files.iter().any(LocalFile::is_image) || message.stored.iter().any(|chip| chip.image);
        if message.text.trim().is_empty() && pictures {
            // Kept in the message: sending it again must send the same words.
            message.text = t("composer.image_only").to_owned();
        }
        if message.mode == Mode::Interrupt {
            message.interrupts = self.running_admission();
        }
        let submit = Submit::new(message.text.clone());
        self.outbox.insert(submit.submission_id.clone(), message);
        self.deliver(submit, window, cx);
        self.focus(window, cx);
    }

    /// Sends again under the same id, so the server cannot take it twice.
    pub(crate) fn resend(&mut self, submission: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self.outbox.get_mut(submission) else { return };
        message.failed = None;
        let mut submit = Submit::new(message.text.clone());
        submit.submission_id = submission.to_owned();
        self.deliver(submit, window, cx);
    }

    /// Gives a message that could not be sent back to the message box.
    pub(crate) fn take_back(&mut self, submission: &str, window: &mut Window, cx: &mut Context<Self>) {
        let failed = |this: &Self, id: &str| this.outbox.get(id).filter(|message| message.failed.is_some()).cloned();
        let Some(message) = failed(self, submission) else { return };
        let (client, profile, id) = (self.client(cx), self.profile.clone(), submission.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let stored = message.stored.clone();
            let typed = cx.background_spawn(async move { as_typed(&client, &profile, &stored).await }).await;
            let _ = this.update_in(cx, |this, window, cx| match typed {
                Ok((mut files, lines)) if failed(this, &id).is_some() => {
                    this.outbox.remove(&id);
                    let changes = this.transcript.local_remove(&id);
                    this.apply_changes(changes, cx);
                    files.extend(message.files);
                    let text = lines + &message.text;
                    this.composer.update(cx, |c, cx| c.restore(&text, files, window, cx));
                    this.focus(window, cx);
                }
                Ok(_) => {}
                Err(error) => toast(&error, t("error.title"), window, cx),
            });
        })
        .detach();
    }

    fn deliver(&mut self, mut submit: Submit, window: &mut Window, cx: &mut Context<Self>) {
        let id = submit.submission_id.clone();
        let Some(message) = self.outbox.get(&id).cloned() else { return };
        self.draw_sending(&id, &message, cx);
        self.scroller.update(cx, |list, cx| list.scroll_to_end(cx));
        self.save_draft(cx);
        submit.goal_resume = message.goal.clone();
        let client = self.client(cx);
        let ensure = self.ensure_session(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let sent = async {
                let key = ensure.await?;
                submit.mode = match (message.mode, message.interrupts.clone()) {
                    (Mode::Interrupt, Some(admission_id)) => SubmitMode::Interrupt { admission_id },
                    (Mode::Queue | Mode::Interrupt, _) => SubmitMode::Queue,
                    (Mode::Now, _) => SubmitMode::Now,
                };
                // Encoding a large file takes long enough to stop the window.
                let (uploader, to) = (client.clone(), key.clone());
                let upload = cx.background_spawn(async move { message.upload(&uploader, &to).await });
                submit.attachments = upload.await?;
                client.submit(&key, submit).await
            };
            let result: Result<_, Error> = sent.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(_) => {
                    this.outbox.remove(&id);
                }
                // Only the answer was lost.
                Err(_) if this.transcript.delivered(&id) => {
                    this.outbox.remove(&id);
                }
                Err(error) => {
                    let reason = explain(&error);
                    if let Some(message) = this.outbox.get_mut(&id) {
                        message.failed = Some(reason.clone());
                        if error.reason() == "session_busy" {
                            // Refused for good under this kind. Next time it waits for its turn.
                            message.mode = Mode::Queue;
                        }
                    }
                    let changes = this.transcript.local_failed(&id, reason);
                    this.apply_changes(changes, cx);
                    // On the screen the message itself says it, and a note would cover its buttons.
                    if !this.visible {
                        toast(&error, t("thread.send_failed"), window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn draw_sending(&mut self, submission: &str, message: &Outgoing, cx: &mut Context<Self>) {
        let chips = message.files.iter().enumerate().map(|(n, file)| AttachmentChip {
            name: file.name.clone(),
            image: file.is_image(),
            // Two pasted pictures have the same name.
            reference: format!("local:{submission}:{n}"),
        });
        let chips = message.stored.iter().cloned().chain(chips).collect::<Vec<_>>();
        for (chip, file) in chips[message.stored.len()..].iter().zip(&message.files) {
            if chip.image && !self.pictures.contains_key(&chip.reference) {
                self.pictures.insert(chip.reference.clone(), Picture::Loading);
                let (reference, bytes) = (chip.reference.clone(), file.bytes.clone());
                cx.spawn(async move |this, cx| {
                    let picture = cx.background_spawn(async move { decode(&bytes) }).await;
                    let _ = this.update(cx, |this, cx| {
                        this.keep_picture(reference, picture);
                        this.scroller.update(cx, |list, cx| list.remeasure(cx));
                        cx.notify();
                    });
                })
                .detach();
            }
        }
        let changes = self.transcript.local_send(submission, &message.text, chips);
        self.apply_changes(changes, cx);
        cx.notify();
    }

    /// The session of this chat, created on first use.
    fn ensure_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<Result<SessionKey, Error>> {
        if let Some(key) = self.key.clone() {
            return Task::ready(Ok(key));
        }
        if !std::mem::replace(&mut self.asked_to_create, true) {
            (self.creating.model, self.creating.provider) = self.picks.model.clone().unzip();
            self.creating.reasoning = self.picks.effort.clone();
            self.creating.service_tier = self.picks.fast.map(tier);
        }
        let (client, new) = (self.client(cx), self.creating.clone());
        cx.spawn_in(window, async move |this, cx| {
            let opened = match client.create(new.clone()).await {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = this.update(cx, |this, _| {
                        // A clear no: the next try is a new request.
                        if !error.is_transient() && this.creating == new {
                            this.creating = NewSession::new(this.profile.clone());
                            this.asked_to_create = false;
                        }
                    });
                    return Err(error);
                }
            };
            let key = opened.key.clone();
            let _ = this.update_in(cx, |this, window, cx| {
                if this.key.is_some() {
                    return;
                }
                this.transcript.load(Vec::new(), &opened.snapshot, &opened.replay);
                this.phase = Phase::Ready;
                this.adopt(key, cx);
                this.apply_changes(vec![Change::Reset], cx);
                // Loading cleared the bubbles of the messages that wait for this session.
                this.redraw_unsent(cx);
                this.late_picks(&new, window, cx);
                this.sync_composer(cx);
            });
            Ok(opened.key)
        })
    }

    /// Choices made after the first try to create the session, which had to go on unchanged.
    fn late_picks(&mut self, made: &NewSession, window: &mut Window, cx: &mut Context<Self>) {
        let picks = self.picks.clone();
        if let Some((model, provider)) = picks.model
            && (Some(&model), Some(&provider)) != (made.model.as_ref(), made.provider.as_ref())
        {
            self.set_model(model, provider, None, window, cx);
        }
        if let Some(effort) = picks.effort.filter(|effort| Some(effort) != made.reasoning.as_ref()) {
            self.set_effort(effort, window, cx);
        }
        if let Some(fast) = picks.fast.filter(|fast| Some(tier(*fast)) != made.service_tier) {
            self.set_fast(fast, window, cx);
        }
    }

    /// Text typed while an answer runs changes that answer.
    fn correct(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        let (client, steer) = (self.client(cx), self.busy_mode == "steer");
        cx.spawn_in(window, async move |this, cx| {
            let result = if steer { client.steer(&key, &text).await } else { client.redirect(&key, &text).await };
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(_) => {
                    let changes = this.transcript.local_steer(&text);
                    this.apply_changes(changes, cx);
                    this.scroller.update(cx, |list, cx| list.scroll_to_end(cx));
                }
                // The answer ended a moment ago: an ordinary message then.
                Err(error) if error.is_transient() => {
                    this.composer.update(cx, |c, cx| c.restore(&text, Vec::new(), window, cx));
                    toast(&error, t("thread.send_failed"), window, cx);
                }
                Err(_) => {
                    let mode = if this.running() { Mode::Queue } else { Mode::Now };
                    this.send(Outgoing::text(text, mode), window, cx);
                }
            });
        })
        .detach();
    }

    pub fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone().filter(|_| self.running() && !self.stopping) else { return };
        self.stopping = true;
        self.transcript.set_stopping(true);
        self.sync_composer(cx);
        let client = self.client(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.interrupt(&key, true).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(error) = result {
                    this.stopping = false;
                    this.transcript.set_stopping(false);
                    this.sync_composer(cx);
                    if this.running() {
                        toast(&error, t("err.stop_failed"), window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn running_admission(&self) -> Option<String> {
        let started = |row: &&Value| row["status"] == "started" && row["steering"] != true;
        self.transcript.info().pending.iter().find(started).and_then(|row| text_of(&row["admission_id"]))
    }

    fn recall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.transcript.rows().iter().rev().find_map(|r| match &r.kind {
            RowKind::User(user) if !user.steer => Some(user.text.clone()),
            _ => None,
        });
        if let Some(text) = last {
            self.composer.update(cx, |composer, cx| composer.set_text(&text, window, cx));
        }
    }

    // ---- slash commands ----

    /// `true` when the text was a command and is dealt with.
    fn slash(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let trimmed = text.trim();
        let (name, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
        let rest = rest.trim().to_owned();
        if !name.starts_with('/') || name.len() < 2 || name[1..].contains('/') {
            return false;
        }
        let catalog = self.server.read(cx).commands.get(&self.profile).cloned().unwrap_or_default();
        let name = name.to_lowercase();
        let known = catalog.iter().find(|c| c.name == name || c.aliases.contains(&name));
        let name = known.map_or(name, |c| c.name.clone());
        match name.as_str() {
            "/new" | "/clear" => cx.emit(ChatEvent::New),
            "/model" => self.toggle_model_menu(window, cx),
            "/undo" => self.undo(window, cx),
            "/retry" => self.regenerate(window, cx),
            "/compress" | "/compact" => self.ask_compress(window, cx),
            "/branch" => self.branch(None, window, cx),
            "/stop" => self.stop(window, cx),
            "/queue" if !rest.is_empty() => {
                let mode = if self.running() { Mode::Queue } else { Mode::Now };
                self.send(Outgoing::text(rest, mode), window, cx);
            }
            "/steer" if !rest.is_empty() && self.running() => self.correct(rest, window, cx),
            _ => self.run_slash(trimmed.to_owned(), 0, window, cx),
        }
        self.save_draft(cx);
        true
    }

    fn run_slash(&mut self, command: String, depth: u8, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client(cx);
        let ensure = self.ensure_session(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = async { client.slash_exec(&ensure.await?, &command).await }.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(SlashResult::Output(output)) => this.show_note(&output, cx),
                Ok(SlashResult::Submit { text, notice, goal_resume, .. }) => {
                    if let Some(notice) = notice {
                        window.push_notification(Notification::info(notice), cx);
                    }
                    let mode = if this.running() { Mode::Queue } else { Mode::Now };
                    this.send(Outgoing { goal: goal_resume, ..Outgoing::text(text, mode) }, window, cx);
                }
                Ok(SlashResult::Prefill(text)) => {
                    this.composer.update(cx, |c, cx| c.restore(&text, Vec::new(), window, cx));
                }
                Ok(SlashResult::Alias(target)) if depth < 3 => {
                    if !this.slash(&target, window, cx) {
                        this.run_slash(target, depth + 1, window, cx);
                    }
                }
                Ok(SlashResult::Alias(_)) => {}
                Err(error) => {
                    this.composer.update(cx, |c, cx| c.restore(&command, Vec::new(), window, cx));
                    if error.reason() == "unsupported_command" {
                        window.push_notification(Notification::warning(t("slash.none")), cx);
                    } else {
                        toast(&error, t("error.title"), window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn show_note(&mut self, output: &str, cx: &mut Context<Self>) {
        let output = strip_ansi(output);
        self.note = Some(cx.new(|cx| TextViewState::markdown(&keep_lines(output.trim()), cx)));
        cx.notify();
    }

    // ---- edits ----

    fn last_user(&self) -> Option<(i64, UserRow)> {
        let (id, user) = self.transcript.rows().iter().rev().find_map(|r| match &r.kind {
            RowKind::User(user) if !user.steer => Some((r.id, user)),
            _ => None,
        })?;
        Some((self.transcript.stored_id(id)?, user.clone()))
    }

    /// Takes back everything from the user message `row` on. `known` are the user rows that were there
    /// when the user decided it: the server refuses if it has a newer one.
    fn rewind(
        &mut self,
        row: i64,
        known: HashSet<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(key) = self.key.clone().filter(|_| self.rewinding == 0) else { return };
        self.read_id += 1;
        self.rewinding += 1;
        let (client, read_id) = (self.client(cx), self.read_id);
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = client.rewind(&key, row, &known).await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.rewinding -= 1;
                    toast(&error, t("error.title"), window, cx);
                    if error.reason() == "revision_conflict" {
                        this.load(window, cx);
                    }
                });
                return;
            }
            let page = client.messages(&key, None).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match page {
                    Ok(page) if this.read_id == read_id => {
                        this.older = page.next;
                        let snapshot = this.snapshot();
                        let changes = this.transcript.load(page.rows, &snapshot, &[]);
                        this.apply_changes(changes, cx);
                        this.redraw_unsent(cx);
                        then(this, window, cx);
                    }
                    // The rows are gone on the server, so what replaces them must go on in any case.
                    _ => {
                        then(this, window, cx);
                        this.load(window, cx);
                    }
                }
                this.rewinding -= 1;
            });
        })
        .detach();
    }

    /// What `Transcript::load` needs to keep the header of an idle chat.
    fn snapshot(&self) -> Value {
        let info = self.transcript.info();
        json!({ "running": false, "execution_generation": info.execution_generation, "info": {
            "model": info.model, "provider": info.provider, "reasoning_effort": info.reasoning_effort,
            "title": info.title, "cwd": info.cwd,
        }})
    }

    /// Takes the last message back into the message box, with its attachments.
    fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, user)) = self.last_user() else { return };
        let (client, profile, known) = (self.client(cx), self.profile.clone(), self.transcript.user_rows());
        cx.spawn_in(window, async move |this, cx| {
            let chips = user.attachments;
            let typed = cx.background_spawn(async move { as_typed(&client, &profile, &chips).await }).await;
            let _ = this.update_in(cx, |this, window, cx| match typed {
                Ok((files, lines)) => {
                    let text = lines + &user.text;
                    this.rewind(row, known, window, cx, move |this, window, cx| {
                        this.composer.update(cx, |c, cx| c.restore(&text, files, window, cx));
                    });
                }
                // Nothing is taken back yet.
                Err(error) => toast(&error, t("error.title"), window, cx),
            });
        })
        .detach();
    }

    pub(crate) fn regenerate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        if let Some((row, UserRow { text, attachments: stored, .. })) = self.last_user() {
            let known = self.transcript.user_rows();
            self.rewind(row, known, window, cx, move |this, window, cx| {
                this.send(Outgoing { stored, ..Outgoing::text(text, Mode::Now) }, window, cx);
            });
        } else {
            // The server did not store the failed turn, so there is nothing to take back.
            let last = self.transcript.rows().iter().rev().find_map(|row| match &row.kind {
                RowKind::User(user) if !user.steer => Some((row.id, user.clone())),
                _ => None,
            });
            if let Some((id, user)) = last
                && self.transcript.is_unsaved(id)
                && user.attachments.is_empty()
            {
                self.send(Outgoing::text(user.text, Mode::Now), window, cx);
            }
        }
    }

    pub(crate) fn edit_message(&mut self, row: i64, user: UserRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() {
            window.push_notification(Notification::warning(t("ctx.compact_busy")), cx);
            return;
        }
        let (this, known) = (cx.entity().downgrade(), self.transcript.user_rows());
        crate::dialogs::edit_text(
            t("edit.title"),
            t("edit.desc"),
            &user.text,
            true,
            window,
            cx,
            move |text, window, cx| {
                let (stored, known) = (user.attachments.clone(), known.clone());
                let _ = this.update(cx, |this, cx| {
                    this.rewind(row, known, window, cx, move |this, window, cx| {
                        this.send(Outgoing { stored, ..Outgoing::text(text, Mode::Now) }, window, cx);
                    });
                });
            },
        );
    }

    pub fn branch(&mut self, through: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        let client = self.client(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.branch(&key, through).await;
            let _ = this.update_in(cx, |_, window, cx| match result {
                Ok(key) => cx.emit(ChatEvent::Open(key)),
                Err(error) => toast(&error, t("error.title"), window, cx),
            });
        })
        .detach();
    }

    pub fn ask_compress(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() || self.key.is_none() {
            window.push_notification(Notification::warning(t("ctx.compact_busy")), cx);
            return;
        }
        let this = cx.entity().downgrade();
        crate::dialogs::confirm(
            t("ctx.compact"),
            t("ctx.compact_ask"),
            t("ctx.compact"),
            false,
            window,
            cx,
            move |window, cx| {
                let _ = this.update(cx, |this, cx| this.compress(window, cx));
            },
        );
    }

    fn compress(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        let client = self.client(cx);
        window.push_notification(Notification::info(t("ctx.compacting")), cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.compress(&key).await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(summary) => {
                    let line = text_of(&summary["token_line"]).or_else(|| text_of(&summary["headline"]));
                    let note = Notification::success(line.unwrap_or_else(|| t("thread.compact_done").into()));
                    window.push_notification(note, cx);
                    this.load(window, cx);
                }
                Err(error) => toast(&error, t("error.title"), window, cx),
            });
        })
        .detach();
    }

    // ---- model, effort, fast ----

    /// Model, provider, effort and fast mode as shown in the message box.
    fn model(&self, cx: &App) -> (Option<String>, Option<String>, Option<String>, bool) {
        let info = self.transcript.info();
        let defaults = self.server.read(cx).defaults.get(&self.profile).cloned().unwrap_or_default();
        let fresh = self.key.is_none();
        let (model, provider) = match &self.picks.model {
            Some((model, provider)) => (Some(model.clone()), Some(provider.clone())),
            None if fresh => (defaults.model, defaults.provider),
            None => (info.model.clone().or(defaults.model), info.provider.clone().or(defaults.provider)),
        };
        let effort = self.picks.effort.clone().or_else(|| info.reasoning_effort.clone()).or(defaults.effort);
        let fast = self.picks.fast.unwrap_or(if fresh { defaults.fast } else { self.fast });
        (model, provider, effort, fast)
    }

    pub fn toggle_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() || self.read_only {
            cx.notify();
            return;
        }
        let (model, provider, effort, fast) = self.model(cx);
        let pick = Pick { model, provider, effort, fast };
        let (server, profile) = (self.server.clone(), self.profile.clone());
        let menu = cx.new(|cx| ModelMenu::new(server, profile, pick, window, cx));
        let subscription = cx.subscribe_in(&menu, window, |this, _, event, window, cx| match event {
            ModelMenuEvent::Model { model, provider } => {
                this.set_model(model.clone(), provider.clone(), None, window, cx);
            }
            ModelMenuEvent::Effort(effort) => this.set_effort(effort.clone(), window, cx),
            ModelMenuEvent::Fast(fast) => this.set_fast(*fast, window, cx),
            ModelMenuEvent::Dismiss => {
                this.menu = None;
                this.focus(window, cx);
                cx.notify();
            }
        });
        self.menu = Some((menu, subscription));
        cx.notify();
    }

    fn set_model(
        &mut self,
        model: String,
        provider: String,
        confirm: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.picks.model.replace((model.clone(), provider.clone()));
        self.sync_composer(cx);
        let Some(key) = self.key.clone() else { return };
        let client = self.client(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.set_model(&key, &model, &provider, confirm.as_deref()).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Applied::Now) => {}
                    Ok(Applied::NextTurn) => {
                        let text = ta("model.deferred", ui::model_name(&model));
                        window.push_notification(Notification::info(text), cx);
                    }
                    Ok(Applied::Confirm { token, message }) => {
                        this.picks.model = before;
                        this.confirm_model(model, provider, token, message, window, cx);
                    }
                    Err(error) => {
                        this.picks.model = before;
                        toast(&error, t("model.failed"), window, cx);
                    }
                }
                this.sync_composer(cx);
            });
        })
        .detach();
    }

    fn confirm_model(
        &mut self,
        model: String,
        provider: String,
        token: String,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.visible {
            self.asking = Some((model, provider, token, message));
            return;
        }
        let this = cx.entity().downgrade();
        let title = ta("model.confirm", ui::model_name(&model));
        crate::dialogs::confirm(title, message, t("model.confirm_yes"), false, window, cx, move |window, cx| {
            let _ = this.update(cx, |this, cx| {
                this.set_model(model.clone(), provider.clone(), Some(token.clone()), window, cx);
            });
        });
    }

    /// A pick made during a turn asks for its confirmation when the turn ends.
    fn confirm_from_event(&mut self, payload: &Value, window: &mut Window, cx: &mut Context<Self>) {
        self.picks.model = None;
        let model = text_of(&payload["target_model"]).or_else(|| text_of(&payload["payload"]["model"]));
        let provider = text_of(&payload["target_provider"]).or_else(|| text_of(&payload["payload"]["provider"]));
        if let (Some(model), Some(provider), Some(token)) = (model, provider, text_of(&payload["confirm"])) {
            let message = text_of(&payload["confirm_message"]).unwrap_or_default();
            self.confirm_model(model, provider, token, message, window, cx);
        }
    }

    fn set_effort(&mut self, effort: String, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.picks.effort.replace(effort.clone());
        self.sync_composer(cx);
        let Some(key) = self.key.clone() else { return };
        let client = self.client(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = client.set_reasoning(&key, &effort).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Applied::NextTurn) => {
                        let text = ta("model.deferred", ui::effort_name(&effort));
                        window.push_notification(Notification::info(text), cx);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        this.picks.effort = before;
                        toast(&error, t("effort.failed"), window, cx);
                    }
                }
                this.sync_composer(cx);
            });
        })
        .detach();
    }

    fn set_fast(&mut self, fast: bool, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.picks.fast.replace(fast);
        self.sync_composer(cx);
        let Some(key) = self.key.clone() else { return };
        let (client, profile) = (self.client(cx), self.profile.clone());
        cx.spawn_in(window, async move |this, cx| {
            let value = json!(if fast { "fast" } else { "normal" });
            let result = client.set_config(&profile, Some(&key), "fast", value).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => this.fast = fast,
                    Err(error) => {
                        this.picks.fast = before;
                        toast(&error, t("speed.failed"), window, cx);
                    }
                }
                this.sync_composer(cx);
            });
        })
        .detach();
    }

    // ---- queue ----

    fn queued(&self) -> Vec<&Value> {
        let pending = self.transcript.info().pending.iter();
        pending
            .filter(|row| row["automation"] != true && row["steering"] != true && row["display_kind"] != "hidden")
            .filter(|row| matches!(row["status"].as_str(), Some("queued" | "unknown")))
            .collect()
    }

    fn queue_call<F, T>(&mut self, call: F, window: &mut Window, cx: &mut Context<Self>)
    where
        F: Future<Output = Result<T, Error>> + 'static,
        T: 'static,
    {
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = call.await {
                let _ = this.update_in(cx, |_, window, cx| toast(&error, t("error.title"), window, cx));
            }
        })
        .detach();
    }

    /// The waiting message stays as it is until the new text is sent.
    fn edit_queued(&mut self, admission: String, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        let this = cx.entity().downgrade();
        crate::dialogs::edit_text(t("composer.queue_edit"), "", text, true, window, cx, move |text, window, cx| {
            let (key, admission) = (key.clone(), admission.clone());
            let _ = this.update(cx, |this, cx| {
                let client = this.client(cx);
                cx.spawn_in(window, async move |this, cx| {
                    let submission = uuid::Uuid::new_v4().to_string();
                    if let Err(error) = client.replace_queued(&key, &admission, &submission, &text).await {
                        let _ = this.update_in(cx, |this, window, cx| {
                            // It started in the meantime. The new words are kept in the message box.
                            this.composer.update(cx, |c, cx| c.restore(&text, Vec::new(), window, cx));
                            toast(&error, t("error.title"), window, cx);
                        });
                    }
                })
                .detach();
            });
        });
    }

    fn cancel_queued(&mut self, admission: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else { return };
        let client = self.client(cx);
        self.queue_call(async move { client.cancel_queued(&key, &admission).await }, window, cx);
    }

    // ---- composer state, drafts ----

    pub fn sync_composer(&mut self, cx: &mut Context<Self>) {
        let (model, _, effort, fast) = self.model(cx);
        let server = self.server.read(cx);
        let status = Status {
            running: self.running(),
            stopping: self.stopping,
            waiting: !self.transcript.prompts().is_empty(),
            offline: !server.online(),
            read_only: self.read_only,
        };
        let commands = server.commands.get(&self.profile).cloned().unwrap_or_default();
        self.composer.update(cx, |composer, cx| {
            composer.set_status(status, cx);
            composer.set_model(model.as_deref().unwrap_or_default(), effort.as_deref(), fast, cx);
            if !Arc::ptr_eq(&commands, &self.commands_shown) {
                self.commands_shown = commands.clone();
                let commands = commands.iter().filter(|c| c.on_server || LOCAL_COMMANDS.contains(&c.name.as_str()));
                let commands = commands.map(|c| Command { name: c.name.clone(), description: c.description.clone() });
                composer.set_commands(Arc::new(commands.collect()), cx);
            }
        });
    }

    fn save_draft(&mut self, cx: &mut Context<Self>) {
        self.draft_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(600)).await;
            let _ = this.update(cx, |this, cx| this.flush_draft(cx));
        }));
    }

    /// Writes a draft that still waits for its pause in typing.
    fn flush_draft(&mut self, cx: &mut App) {
        if self.draft_task.take().is_none() {
            return;
        }
        let text = self.composer.read(cx).text(cx);
        let key = draft_key(&self.server.read(cx).id, &self.profile, self.key.as_ref());
        if Env::get(cx).prefs.drafts.get(&key).map(String::as_str).unwrap_or_default() == text {
            return;
        }
        Env::edit(cx, |prefs| {
            if text.trim().is_empty() {
                prefs.drafts.remove(&key);
            } else {
                prefs.drafts.insert(key, text);
            }
        });
    }

    fn move_draft(&mut self, to: &SessionKey, cx: &mut Context<Self>) {
        let server = self.server.read(cx).id.clone();
        let from = draft_key(&server, &self.profile, self.key.as_ref());
        let to = draft_key(&server, &to.profile, Some(to));
        if from != to && Env::get(cx).prefs.drafts.contains_key(&from) {
            Env::edit(cx, |prefs| {
                if let Some(text) = prefs.drafts.remove(&from) {
                    prefs.drafts.insert(to, text);
                }
            });
        }
    }

    // ---- drawing ----

    fn render_transcript(&mut self, tk: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let ink = tk.text;
        MessageScroller::new("transcript", self.scroller.clone(), move |ix, window, cx| {
            this.update(cx, |this, cx| {
                if ix < this.transcript.rows().len() { this.render_row(ix, window, cx) } else { this.render_tail(cx) }
            })
            .unwrap_or_else(|_| Empty.into_any_element())
        })
        .with_row_style(StyleRefinement::default().p_0())
        .with_list_style(StyleRefinement::default().p_0())
        .with_jump_button_label(t("thread.jump"))
        .with_bottom_fade(tk.chat)
        .text_color(ink)
    }

    /// The line under the last row while the agent works.
    fn render_tail(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if !self.running() {
            return div().h(px(12.)).into_any_element();
        }
        let tk = Tokens::get(cx);
        let (model, ..) = self.model(cx);
        let idle = !self.transcript.rows().iter().rev().take(8).any(|r| match &r.kind {
            RowKind::Text { streaming, .. } | RowKind::Reasoning { streaming, .. } => *streaming,
            RowKind::Tool(tool) => tool.status == ToolStatus::Running,
            _ => false,
        });
        let elapsed = self.turn_started.map(|at| at.elapsed().as_secs_f64()).unwrap_or_default();
        let waiting = !self.transcript.prompts().is_empty();
        let label = if self.stopping {
            t("composer.stop").to_owned()
        } else if waiting {
            t("row.needs_input").to_owned()
        } else if idle && elapsed > 20. {
            t("thread.waiting_slow").to_owned()
        } else if idle {
            ta("thread.waiting_model", ui::model_name(model.as_deref().unwrap_or("Hermes")))
        } else {
            t("row.working").to_owned()
        };
        h_flex()
            .w_full()
            .justify_center()
            .child(
                h_flex()
                    .w_full()
                    .max_w(rems(58.))
                    .px_4()
                    .h(px(44.))
                    .gap_2()
                    .text_size(rems(0.8))
                    .text_color(tk.text_soft2)
                    .child(if waiting {
                        ui::dot(tk.warn).into_any_element()
                    } else {
                        ui::Spinner::new(14.).color(tk.accent_text).into_any_element()
                    })
                    .child(label)
                    .when(elapsed >= 1., |d| d.child(div().text_color(tk.text_faint).child(ui::duration(elapsed)))),
            )
            .into_any_element()
    }

    fn render_landing(&self, tk: &Tokens) -> impl IntoElement + use<> {
        v_flex()
            .items_center()
            .gap_2()
            .pb_8()
            .child(ui::title(t("composer.landing_title"), 40.))
            .child(div().text_size(rems(0.875)).text_color(tk.text_soft2).child(t("composer.landing_sub")))
    }

    fn render_note(
        &self,
        state: Entity<TextViewState>,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .relative()
            .rounded(px(8.))
            .border_1()
            .border_color(tk.line)
            .bg(tk.card)
            .child(
                div()
                    .id("note")
                    .max_h(rems(20.))
                    .overflow_y_scroll()
                    .p_3()
                    .pr_8()
                    .text_size(rems(0.8125))
                    .line_height(relative(1.6))
                    .child(TextView::new(&state).selectable(true).style(crate::rows::text_style(tk))),
            )
            .child(div().absolute().top_1().right_1().child(
                icon_button("close-note", IconName::X, t("common.close"), cx).xsmall().on_click(cx.listener(
                    |this, _, _, cx| {
                        this.note = None;
                        cx.notify();
                    },
                )),
            ))
    }

    fn render_queue(&self, tk: &Tokens, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let held = self.transcript.info().queue_held;
        let rows: Vec<_> = self.queued().into_iter().cloned().collect();
        if rows.is_empty() {
            return None;
        }
        let head = ta(if held { "composer.queued_paused" } else { "composer.queued" }, rows.len());
        let key = self.key.clone()?;
        let client = self.client(cx);
        Some(
            v_flex()
                .rounded(px(8.))
                .border_1()
                .border_color(tk.line)
                .bg(tk.card)
                .p_1()
                .text_size(rems(0.8))
                .child(h_flex().px_2().h(px(26.)).justify_between().text_color(tk.text_soft2).child(head).when(
                    held,
                    |d| {
                        let (client, key) = (client.clone(), key.clone());
                        d.child(quiet_button("resume-queue", cx).xsmall().label(t("composer.queue_resume")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                let (client, key) = (client.clone(), key.clone());
                                this.queue_call(async move { client.resume_queue(&key).await }, window, cx);
                            }),
                        ))
                    },
                ))
                .children(rows.into_iter().enumerate().map(|(ix, row)| {
                    let text = text_of(&row["text"]).unwrap_or_default();
                    let admission = text_of(&row["admission_id"]).unwrap_or_default();
                    let lost = row["status"] == "unknown";
                    let generation = row["execution_generation"].as_i64().unwrap_or_default();
                    let can = |what: &str| row["controls"].as_array().is_some_and(|c| c.iter().any(|c| c == what));
                    let (steerable, editable) = (can("steer"), can("replace"));
                    let line = if lost { t("queue.lost").to_owned() } else { text.replace('\n', " ") };
                    h_flex()
                        .px_2()
                        .h(px(30.))
                        .gap_2()
                        .rounded(px(4.))
                        .hover(|d| d.bg(tk.hover))
                        .child(div().flex_1().min_w_0().truncate().when(lost, |d| d.text_color(tk.warn)).child(line))
                        .when(steerable && self.running(), |d| {
                            let (client, key, admission) = (client.clone(), key.clone(), admission.clone());
                            d.child(quiet_button(("queue-now", ix), cx).xsmall().label(t("queue.now")).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    let (client, key, admission) = (client.clone(), key.clone(), admission.clone());
                                    this.queue_call(
                                        async move { client.steer_queued(&key, &admission).await },
                                        window,
                                        cx,
                                    );
                                }),
                            ))
                        })
                        .when(!lost && editable, |d| {
                            let (edited, text) = (admission.clone(), text.clone());
                            d.child(
                                icon_button(("queue-edit", ix), IconName::Pencil, t("composer.queue_edit"), cx)
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.edit_queued(edited.clone(), &text, window, cx);
                                    })),
                            )
                        })
                        .child({
                            let (client, key) = (client.clone(), key.clone());
                            let tip = if lost { t("queue.discard") } else { t("queue.cancel") };
                            icon_button(("queue-remove", ix), IconName::X, tip, cx).xsmall().on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if lost {
                                        let (client, key, admission) = (client.clone(), key.clone(), admission.clone());
                                        this.queue_call(
                                            async move { client.discard_lost(&key, &admission, generation).await },
                                            window,
                                            cx,
                                        );
                                    } else {
                                        this.cancel_queued(admission.clone(), window, cx);
                                    }
                                },
                            ))
                        })
                })),
        )
    }

    /// Shown while the server is away. Reading and typing go on.
    fn render_offline(&self, tk: &Tokens, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let server = self.server.read(cx);
        if !server.unreachable {
            return None;
        }
        let connecting = matches!(server.state, ConnState::Connecting { .. });
        let detail = match server.client.last_error() {
            Some(error) if matches!(error.reason(), "starting" | "tls" | "incompatible" | "proxy_sign_in") => {
                explain(&error)
            }
            _ => t("conn.paused").to_owned(),
        };
        let text = if connecting { t("conn.connecting").to_owned() } else { ta("conn.unreachable", &server.label) };
        Some(
            h_flex()
                .px_3()
                .h(px(32.))
                .gap_2()
                .rounded(px(8.))
                .bg(tk.fill)
                .text_size(rems(0.78))
                .text_color(if connecting { tk.text_soft2 } else { tk.bad })
                .child(icon(IconName::WifiOff, 14.))
                .child(div().flex_none().child(text))
                .child(div().flex_1().min_w_0().truncate().text_color(tk.text_faint).child(detail))
                .child(quiet_button("reconnect", cx).xsmall().label(t("common.retry")).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.server.read(cx).client.reconnect_now();
                    },
                ))),
        )
    }

    /// The older messages of this chat could not be read, but there is something to show.
    fn render_stale(&self, tk: &Tokens, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if !self.stale || self.loading || self.phase != Phase::Ready || !self.server.read(cx).online() {
            return None;
        }
        Some(
            h_flex()
                .px_3()
                .h(px(32.))
                .gap_2()
                .rounded(px(8.))
                .bg(tk.fill)
                .text_size(rems(0.78))
                .text_color(tk.text_soft2)
                .child(icon(IconName::CircleAlert, 14.))
                .child(div().flex_1().min_w_0().truncate().child(t("err.load_chat")))
                .child(
                    quiet_button("reload", cx)
                        .xsmall()
                        .label(t("common.retry"))
                        .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                ),
        )
    }

    /// The task the agent is on, from its own list.
    fn render_todo(&self, tk: &Tokens) -> Option<impl IntoElement + use<>> {
        let todos = self.transcript.todos();
        if !self.running() || todos.is_empty() {
            return None;
        }
        let done = todos.iter().filter(|t| t.status == "completed").count();
        let now = todos.iter().find(|t| t.status == "in_progress").map(|t| t.content.clone()).unwrap_or_default();
        Some(
            h_flex()
                .px_3()
                .gap_2()
                .text_size(rems(0.75))
                .text_color(tk.text_soft2)
                .child(icon(IconName::ListTodo, 14.))
                .child(div().flex_none().child(format!("{done}/{}", todos.len())))
                .child(div().min_w_0().truncate().child(now)),
        )
    }
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        let landing = self.phase == Phase::New && self.transcript.rows().is_empty();
        let body = match &self.phase {
            Phase::Loading => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(ui::Spinner::new(20.).color(tk.text_faint))
                .into_any_element(),
            Phase::Failed(reason) => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_3()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(t("err.load_chat")))
                .child(
                    div()
                        .max_w(rems(30.))
                        .text_center()
                        .text_size(rems(0.8125))
                        .text_color(tk.text_soft2)
                        .child(reason.clone()),
                )
                .child(
                    quiet_button("reload", cx)
                        .outline()
                        .label(t("common.retry"))
                        .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                )
                .into_any_element(),
            _ if landing => div().into_any_element(),
            _ => div().flex_1().min_h_0().child(self.render_transcript(&tk, cx)).into_any_element(),
        };
        let prompts = self.render_prompts(&tk, cx);
        let note = self.note.clone().map(|state| self.render_note(state, &tk, cx));
        let queue = self.render_queue(&tk, cx);
        let todo = self.render_todo(&tk);
        let offline = self.render_offline(&tk, cx).map(IntoElement::into_any_element);
        let offline = offline.or_else(|| self.render_stale(&tk, cx).map(IntoElement::into_any_element));
        v_flex()
            .id("chat")
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .bg(tk.chat)
            .when(landing, |d| d.justify_center())
            .when(landing, |d| d.child(self.render_landing(&tk)))
            .child(body)
            .child(
                h_flex().flex_none().w_full().justify_center().child(
                    v_flex()
                        .relative()
                        .w_full()
                        .max_w(rems(if landing { 44. } else { 58. }))
                        .px_4()
                        .pb(px(14.))
                        .when(landing, |d| d.pb(px(120.)))
                        .gap_2()
                        .children(prompts)
                        .children(note)
                        .children(queue)
                        .children(todo)
                        .children(offline)
                        .when(self.read_only, |d| {
                            d.child(
                                h_flex()
                                    .justify_center()
                                    .py_2()
                                    .text_size(rems(0.8))
                                    .text_color(tk.text_soft2)
                                    .child(t("thread.read_only")),
                            )
                        })
                        .when(!self.read_only, |d| d.child(self.composer.clone()))
                        .when_some(self.menu.as_ref().map(|m| m.0.clone()), |d, menu| {
                            d.child(
                                deferred(div().absolute().right_4().bottom(px(76.)).occlude().child(menu))
                                    .with_priority(1),
                            )
                        }),
                ),
            )
    }
}

/// Fast mode as the server calls it for a new chat.
fn tier(fast: bool) -> String {
    if fast { "priority" } else { "normal" }.to_owned()
}

/// Commands this app carries out itself.
const LOCAL_COMMANDS: [&str; 11] =
    ["/new", "/clear", "/model", "/undo", "/retry", "/compress", "/compact", "/branch", "/steer", "/queue", "/stop"];

pub fn toast(error: &Error, title: &'static str, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::error(explain(error)).title(title), cx);
}

fn flip<T: std::hash::Hash + Eq + Copy>(set: &mut HashSet<T>, item: T) {
    if !set.remove(&item) {
        set.insert(item);
    }
}

fn draft_key(server: &str, profile: &str, key: Option<&SessionKey>) -> String {
    format!("{server}/{profile}/{}", key.map_or("new", |k| k.id.as_str()))
}

fn decode(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut picture = reader.decode().ok()?;
    if picture.width().max(picture.height()) > PICTURE {
        picture = picture.thumbnail(PICTURE, PICTURE);
    }
    let mut pixels = picture.into_rgba8();
    // GPUI wants BGRA.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)])))
}

/// Markdown that shows `text` letter by letter. Links stay links.
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for (n, line) in text.lines().enumerate() {
        if n > 0 {
            out.push_str("\\\n");
        }
        let body = line.trim_start_matches([' ', '\t']);
        for c in line[..line.len() - body.len()].chars() {
            out.push_str(if c == '\t' { "\u{a0}\u{a0}\u{a0}\u{a0}" } else { "\u{a0}" });
        }
        if body.is_empty() {
            out.push('\u{a0}');
        }
        for (n, word) in body.split(' ').enumerate() {
            if n > 0 {
                out.push(' ');
            }
            let link = word.starts_with("http://") || word.starts_with("https://");
            if link && !word.contains(['<', '>', '*', '\\', '`']) {
                out.push_str(&format!("<{word}>"));
                continue;
            }
            for c in word.chars() {
                if c.is_ascii_punctuation() {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    out
}

/// Commands print one fact per line. Markdown would join those lines into a paragraph.
fn keep_lines(text: &str) -> String {
    let mut code = false;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        code ^= line.trim_start().starts_with("```");
        out.push_str(line);
        out.push_str(if code || line.trim().is_empty() || line.starts_with('|') { "\n" } else { "  \n" });
    }
    out
}

/// Drops terminal colour codes.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    // GPUI has a `test` of its own.
    use std::prelude::v1::test;

    #[test]
    fn typed_text_stays_literal() {
        assert_eq!(escape_markdown("a*b*"), "a\\*b\\*");
        assert_eq!(escape_markdown("한 줄\n둘째"), "한 줄\\\n둘째");
        assert_eq!(escape_markdown("see https://a.b/c_d_e"), "see <https://a.b/c_d_e>");
        assert_eq!(escape_markdown("  x"), "\u{a0}\u{a0}x");
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
    }
}
