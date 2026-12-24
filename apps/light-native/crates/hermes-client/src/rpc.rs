//! The live socket. One task owns it together with the position in every open chat, so ordering,
//! replay and reconnecting are plain sequential code.
//!
//! An open chat is in one of two states. Normally its events pass straight through its [`Cursor`].
//! While `sync` is set the stream is not continuous (just opened, reconnected, or a gap was seen):
//! the task subscribes again, reads the missing part of the log, and holds live events until then.

use crate::api::Opened;
use crate::auth::{Keeper, Task};
use crate::client::{ClientEvent, ConnState, Shared};
use crate::cursor::{Beat, Cursor, Heartbeat, STABLE, Verdict, retry_wait, running_turn};
use crate::error::{Error, Result};
use crate::http::Socket;
use crate::model::SessionKey;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::{self, Message};

/// Server requests the UI can show. The agent waits for an answer, so all others are declined at once.
const SHOWN: [&str; 3] = ["clarify", "sudo", "secret"];
/// The server keeps 512 events per chat and refuses to answer when more were missed.
const LOG_REACH: u64 = 500;
const MAX_WATERMARKS: usize = 256;

pub(crate) type Reply<T> = oneshot::Sender<Result<T>>;

pub(crate) enum Command {
    Call {
        method: String,
        params: Value,
        reply: Reply<Value>,
    },
    /// `session.create`; the new chat is subscribed.
    Create {
        profile: String,
        params: Value,
        reply: Reply<Opened>,
    },
    Open {
        key: SessionKey,
        reply: Reply<Opened>,
    },
    Close {
        id: String,
    },
    /// Reads the chat's log again without a new snapshot. Calls for it wait until that is done.
    Resubscribe {
        id: String,
    },
    /// The answer to a server request.
    Answer {
        id: String,
        result: Value,
        reply: Reply<()>,
    },
    /// Profiles whose list changes the server only reports after being asked about them once.
    Watch {
        profiles: Vec<String>,
    },
    Reconnect,
    /// The REST side found out that the login is over.
    SignedOut,
}

/// What an answer from the server is for.
enum Waiter {
    Caller(Reply<Value>),
    Create {
        profile: String,
        reply: Reply<Opened>,
    },
    Hello,
    Resume {
        id: String,
        round: u64,
    },
    /// `reach` is how far back a rebuild asked; `None` continues from the cursor.
    Log {
        id: String,
        round: u64,
        reach: Option<u64>,
    },
    /// Not a request: a failed sync that starts again when its time is up.
    Retry {
        id: String,
        round: u64,
    },
    Nobody,
}

struct Pending {
    waiter: Waiter,
    until: Option<Instant>,
}

struct Session {
    key: SessionKey,
    subscription: String,
    cursor: Cursor,
    sync: Option<Sync>,
}

#[derive(Default)]
struct Sync {
    /// Answers to earlier rounds are ignored.
    round: u64,
    /// The cursor is useless: the UI gets a snapshot instead of the missing events.
    rebuild: bool,
    snapshot: Value,
    /// The id the UI knows, when the server answered with another one.
    old_id: Option<String>,
    openers: Vec<Reply<Opened>>,
    /// Live events and server requests in the order they came.
    held: Vec<Value>,
    /// Requests that need the subscription.
    waiting: Vec<Command>,
}

enum Link {
    /// `None` waits for the user.
    Down {
        retry_at: Option<Instant>,
    },
    Dialing(Task<Result<Dialed>>),
    Up(Box<Up>),
}

struct Up {
    reader: SplitStream<Socket>,
    writer: mpsc::UnboundedSender<Message>,
    writing: Task<()>,
    since: Instant,
    version: String,
    /// The handshake is done.
    ready: bool,
    heartbeat: Heartbeat,
    /// Since when the message is on its way that goes out now. A large file takes minutes.
    sending: Sending,
    pending: HashMap<u64, Pending>,
}

type Sending = Arc<Mutex<Option<Instant>>>;

enum Step {
    Dialed(Box<Result<Dialed>>),
    Frame(Option<Result<Message, tungstenite::Error>>),
}

impl Link {
    async fn next(&mut self) -> Step {
        match self {
            Link::Down { .. } => std::future::pending().await,
            Link::Dialing(task) => Step::Dialed(Box::new((&mut task.0).await.unwrap_or(Err(Error::Cancelled)))),
            Link::Up(up) => Step::Frame(up.reader.next().await),
        }
    }
}

pub(crate) struct Dialed {
    socket: Socket,
    version: String,
    heartbeat: bool,
}

impl Dialed {
    pub fn into_version(self) -> String {
        self.version
    }
}

/// 25 MB at 100 KB a second.
const LONGEST_SEND: Duration = Duration::from_secs(300);

/// Opens the socket and waits for the gateway behind it. A 101 alone proves nothing: the web server
/// answers it before it reached the gateway process.
pub(crate) async fn dial(keeper: &Arc<Keeper>) -> Result<Dialed> {
    let connect = async {
        let path = keeper.socket_path().await?;
        match keeper.http.open_socket(&path).await {
            // Every refusal looks the same. The REST side knows whether it is the login.
            Err(refusal @ Error::Http { status: 401 | 403, .. }) => {
                keeper.check().await?;
                Err(refusal)
            }
            other => other,
        }
    };
    let version = async {
        // Only for display, so the connection does not wait long for it.
        let answer = timeout(Duration::from_secs(3), keeper.http.exchange(Method::GET, "/api/health", None)).await;
        answer
            .ok()
            .and_then(Result::ok)
            .and_then(|(_, body)| body["version"].as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    let (socket, version) = tokio::join!(connect, version);
    let mut socket = socket?;
    let ready = timeout(Duration::from_secs(15), wait_ready(&mut socket)).await.map_err(|_| Error::Timeout)??;
    if ready["session_authority"] != true || ready["resumed_handshake"] != true {
        return Err(Error::Incompatible(
            "This gateway is too old for this app. Update Hermes there to 1.1 or newer.".into(),
        ));
    }
    Ok(Dialed { socket, version, heartbeat: ready["heartbeat"] == true })
}

async fn wait_ready(socket: &mut Socket) -> Result<Value> {
    while let Some(message) = socket.next().await {
        match message {
            Ok(Message::Text(text)) => {
                for mut frame in frames(&text) {
                    if frame["params"]["type"] == "gateway.ready" {
                        return Ok(frame["params"]["payload"].take());
                    }
                }
            }
            Ok(Message::Close(frame)) => return Err(closed(frame)),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Err(Error::ConnectionLost)
}

/// One message can hold several objects, one per line.
fn frames(text: &str) -> impl Iterator<Item = Value> {
    text.split('\n').filter(|line| !line.trim().is_empty()).filter_map(|line| {
        let frame = serde_json::from_str(line);
        if frame.is_err() {
            log::warn!("skipped an unreadable frame of {} bytes", line.len());
        }
        frame.ok()
    })
}

fn closed(frame: Option<tungstenite::protocol::CloseFrame>) -> Error {
    frame.map_or(Error::ConnectionLost, |frame| Error::closed(frame.code.into(), &frame.reason))
}

async fn write(mut sink: SplitSink<Socket, Message>, mut queue: mpsc::UnboundedReceiver<Message>, sending: Sending) {
    while let Some(message) = queue.recv().await {
        *sending.lock() = Some(Instant::now());
        // The reading side notices a broken socket and reports it.
        if sink.send(message).await.is_err() {
            return;
        }
        *sending.lock() = None;
    }
}

pub(crate) struct Driver {
    keeper: Arc<Keeper>,
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    link: Link,
    /// Failed or short connections in a row.
    attempt: u32,
    /// Commands that wait for the socket.
    queue: Vec<Command>,
    sessions: HashMap<String, Session>,
    /// Server requests the UI knows about, with the chat they belong to.
    shown: HashMap<String, String>,
    /// Answers to server requests that the server has not confirmed yet, with their chats.
    answers: HashMap<String, (String, Reply<()>)>,
    watched: BTreeSet<String>,
    /// Counts syncs and request ids; one counter is enough to keep both unique.
    counter: u64,
}

impl Driver {
    pub fn new(keeper: Arc<Keeper>, shared: Arc<Shared>, commands: mpsc::UnboundedReceiver<Command>) -> Driver {
        Driver {
            keeper,
            shared,
            commands,
            link: Link::Down { retry_at: None },
            attempt: 0,
            queue: Vec::new(),
            sessions: HashMap::new(),
            shown: HashMap::new(),
            answers: HashMap::new(),
            watched: BTreeSet::new(),
            counter: 0,
        }
    }

    /// Runs until the last `Client` is gone.
    pub async fn run(mut self) {
        self.dial();
        loop {
            let wake = self.wake_at();
            let alarm = async {
                match wake {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(command) => self.command(command),
                    None => return self.goodbye().await,
                },
                step = self.link.next() => match step {
                    Step::Dialed(result) => self.dialed(*result),
                    Step::Frame(frame) => self.frame(frame),
                },
                () = alarm => self.alarm(),
            }
        }
    }

    async fn goodbye(self) {
        if let Link::Up(up) = self.link {
            let Up { writer, mut writing, .. } = *up;
            let _ = writer.send(Message::Close(None));
            drop(writer);
            let _ = timeout(Duration::from_secs(1), &mut writing.0).await;
        }
    }

    // ---- connection ----

    fn dial(&mut self) {
        self.shared.set_state(ConnState::Connecting { attempt: self.attempt + 1 });
        let keeper = self.keeper.clone();
        self.link = Link::Dialing(Task(tokio::spawn(async move { dial(&keeper).await })));
    }

    fn dialed(&mut self, result: Result<Dialed>) {
        let dialed = match result {
            Ok(dialed) => dialed,
            Err(error) => return self.down(error),
        };
        let now = Instant::now();
        let (sink, reader) = dialed.socket.split();
        let (writer, queue) = mpsc::unbounded_channel();
        let sending = Sending::default();
        self.link = Link::Up(Box::new(Up {
            reader,
            writer,
            writing: Task(tokio::spawn(write(sink, queue, sending.clone()))),
            since: now,
            version: dialed.version,
            ready: false,
            heartbeat: Heartbeat::new(dialed.heartbeat, now),
            sending,
            pending: HashMap::new(),
        }));
        self.hello();
    }

    /// Ends the current link and decides what comes next.
    fn down(&mut self, error: Error) {
        let old = std::mem::replace(&mut self.link, Link::Down { retry_at: None });
        if let Link::Up(up) = old {
            if up.ready && up.since.elapsed() >= STABLE {
                self.attempt = 0;
            }
            for pending in up.pending.into_values() {
                match pending.waiter {
                    Waiter::Caller(reply) => drop(reply.send(Err(Error::ConnectionLost))),
                    Waiter::Create { reply, .. } => drop(reply.send(Err(Error::ConnectionLost))),
                    _ => {}
                }
            }
        }
        for session in self.sessions.values_mut() {
            let sync = session.sync.get_or_insert_default();
            sync.held.clear();
            sync.round = 0;
        }
        // Nobody knows whether they arrived. If not, the server asks again after the reconnect.
        self.shown.retain(|request, _| !self.answers.contains_key(request));
        log::info!("disconnected: {}", error.reason());
        self.shared.set_error(error.clone());
        if error.is_final() {
            self.refuse_all(&error);
            return self.shared.set_state(match error {
                Error::Incompatible(why) => ConnState::Incompatible(why),
                _ => ConnState::SignInRequired,
            });
        }
        let (shortest, longest) = retry_wait(self.attempt, &error);
        let spread = (longest - shortest).as_millis() as u64;
        let jitter = uuid::Uuid::new_v4().as_u64_pair().0 % spread;
        let wait = shortest + Duration::from_millis(jitter);
        self.attempt = self.attempt.saturating_add(1);
        let retry_at = Instant::now() + wait;
        self.link = Link::Down { retry_at: Some(retry_at) };
        self.shared.set_state(ConnState::Offline { reason: error.to_string(), retry_at: Some(retry_at.into_std()) });
    }

    /// Nothing will be sent until the user acts, so nobody has to wait for the timeout.
    fn refuse_all(&mut self, error: &Error) {
        for (_, (_, reply)) in self.answers.drain() {
            let _ = reply.send(Err(error.clone()));
        }
        let mut commands = std::mem::take(&mut self.queue);
        for session in self.sessions.values_mut() {
            if let Some(sync) = &mut session.sync {
                commands.append(&mut sync.waiting);
                sync.openers.drain(..).for_each(|opener| drop(opener.send(Err(error.clone()))));
            }
        }
        commands.into_iter().for_each(|command| refuse(command, error));
    }

    fn wake_at(&self) -> Option<Instant> {
        match &self.link {
            Link::Down { retry_at } => *retry_at,
            Link::Dialing(_) => None,
            Link::Up(up) => up.pending.values().filter_map(|p| p.until).chain(up.heartbeat.wake_at()).min(),
        }
    }

    fn alarm(&mut self) {
        let now = Instant::now();
        let up = match &mut self.link {
            Link::Down { retry_at: Some(at) } if now >= *at => return self.dial(),
            Link::Up(up) => up,
            _ => return,
        };
        if up.sending.lock().is_some_and(|since| now - since < LONGEST_SEND) {
            up.heartbeat.hold(now);
        }
        let beat = up.heartbeat.tick(now);
        let late: Vec<u64> =
            up.pending.iter().filter(|(_, p)| p.until.is_some_and(|until| now >= until)).map(|(id, _)| *id).collect();
        let late: Vec<Pending> = late.iter().filter_map(|id| up.pending.remove(id)).collect();
        for pending in late {
            self.answered(pending.waiter, Err(Error::Timeout));
        }
        self.beat(beat);
    }

    fn beat(&mut self, beat: Beat) {
        match beat {
            Beat::Wait => {}
            Beat::Ping => self.request("gateway.ping", json!({}), Waiter::Nobody, None),
            // The handshake may have timed out in the same moment.
            Beat::Dead if matches!(self.link, Link::Up(_)) => self.down(Error::Timeout),
            Beat::Dead => {}
        }
    }

    fn hello(&mut self) {
        let (mut watermarks, mut epochs, mut profiles) = (Map::new(), Map::new(), Map::new());
        let usable = |s: &&Session| !s.cursor.epoch.is_empty() && !s.sync.as_ref().is_some_and(|sync| sync.rebuild);
        for session in self.sessions.values().filter(usable).take(MAX_WATERMARKS) {
            let id = &session.key.id;
            watermarks.insert(id.clone(), session.cursor.seq.into());
            epochs.insert(id.clone(), session.cursor.epoch.clone().into());
            if !session.key.profile.is_empty() {
                profiles.insert(id.clone(), session.key.profile.clone().into());
            }
        }
        let params = json!({
            "capabilities": {
                "server_requests": true,
                "client": {"name": "hermes-light-native", "version": env!("CARGO_PKG_VERSION"), "kind": "desktop"},
            },
            "watermarks": watermarks, "session_epochs": epochs, "session_profiles": profiles,
        });
        self.request("client.hello", params, Waiter::Hello, Some(Duration::from_secs(10)));
    }

    fn greeted(&mut self, result: Result<Value>) {
        let mut result = match result {
            Ok(result) => result,
            Err(error) => {
                // On a slow line everything that was missed can be too much for the time limit. Snapshots
                // are small.
                if matches!(error, Error::Timeout) {
                    self.sessions.values_mut().for_each(|s| s.sync.get_or_insert_default().rebuild = true);
                }
                return self.down(error);
            }
        };
        let Link::Up(up) = &mut self.link else { return };
        up.ready = true;
        self.shared.set_state(ConnState::Online { version: up.version.clone() });

        for entry in result["per_session_replay"].as_array_mut().into_iter().flatten() {
            let id = entry["session_id"].as_str().unwrap_or_default().to_owned();
            if !entry["error"].is_null() {
                continue; // The resume below gives the reason.
            }
            self.caught_up(&id, entry);
        }
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            self.sync(&id, false);
        }
        for profile in self.watched.clone() {
            self.watch(&profile);
        }
        for command in std::mem::take(&mut self.queue) {
            self.command(command);
        }
    }

    fn watch(&mut self, profile: &str) {
        self.request("projects.tree", json!({"profile": profile}), Waiter::Nobody, None);
    }

    // ---- commands ----

    fn command(&mut self, command: Command) {
        match command {
            Command::Close { id } => return self.close(&id),
            Command::Reconnect => return self.reconnect(),
            Command::SignedOut => return self.down(Error::SignInRequired),
            Command::Open { key, reply } => return self.open(key, reply),
            Command::Watch { profiles } => {
                for profile in profiles {
                    if self.watched.insert(profile.clone()) && self.is_ready() {
                        self.watch(&profile);
                    }
                }
                return;
            }
            Command::Resubscribe { id } => {
                if self.sessions.get(&id).is_some_and(|session| session.sync.is_none()) {
                    self.sync(&id, false);
                }
                return;
            }
            _ => {}
        }
        if !self.is_ready() {
            return match self.stopped() {
                Some(error) => refuse(command, &error),
                None => {
                    self.queue.retain(|command| !is_abandoned(command));
                    self.queue.push(command);
                }
            };
        }
        let session = match &command {
            Command::Call { params, .. } => params["session_id"].as_str(),
            Command::Answer { id, .. } => self.shown.get(id).map(String::as_str),
            _ => None,
        };
        if let Some(sync) = session.and_then(|id| self.sessions.get_mut(id)).and_then(|s| s.sync.as_mut()) {
            return sync.waiting.push(command);
        }
        match command {
            // The caller may have given up while the command waited.
            command if is_abandoned(&command) => {}
            Command::Call { method, params, reply } => self.request(&method, params, Waiter::Caller(reply), None),
            Command::Create { profile, params, reply } => {
                self.request("session.create", params, Waiter::Create { profile, reply }, None);
            }
            Command::Answer { id, result, reply } => {
                self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                let chat = self.shown.get(&id).cloned().unwrap_or_default();
                self.answers.insert(id, (chat, reply));
            }
            _ => {}
        }
    }

    fn is_ready(&self) -> bool {
        matches!(&self.link, Link::Up(up) if up.ready)
    }

    /// Why no connection is being made.
    fn stopped(&self) -> Option<Error> {
        matches!(self.link, Link::Down { retry_at: None }).then(|| self.shared.error().unwrap_or(Error::Offline))
    }

    fn reconnect(&mut self) {
        match &mut self.link {
            Link::Up(up) if up.ready => {
                let beat = up.heartbeat.probe(Instant::now());
                self.beat(beat);
            }
            Link::Down { .. } => {
                self.attempt = 0;
                self.dial();
            }
            _ => {}
        }
    }

    fn request(&mut self, method: &str, params: Value, waiter: Waiter, limit: Option<Duration>) {
        self.counter += 1;
        let id = self.counter;
        let Link::Up(up) = &mut self.link else { return };
        up.pending.insert(id, Pending { waiter, until: limit.map(|limit| Instant::now() + limit) });
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    fn send(&mut self, frame: Value) {
        if let Link::Up(up) = &self.link {
            let _ = up.writer.send(Message::text(frame.to_string()));
        }
    }

    // ---- frames ----

    fn frame(&mut self, frame: Option<Result<Message, tungstenite::Error>>) {
        let message = match frame {
            Some(Ok(message)) => message,
            Some(Err(error)) => {
                log::info!("socket error: {error}");
                return self.down(Error::ConnectionLost);
            }
            None => return self.down(Error::ConnectionLost),
        };
        if let Link::Up(up) = &mut self.link {
            up.heartbeat.heard(Instant::now());
        }
        match message {
            Message::Text(text) => frames(&text).for_each(|frame| self.object(frame)),
            Message::Close(frame) => self.down(closed(frame)),
            _ => {}
        }
    }

    fn object(&mut self, mut frame: Value) {
        match frame["method"].as_str() {
            Some("event") => self.event(frame["params"].take()),
            Some(_) => self.server_request(frame),
            None => {
                let Link::Up(up) = &mut self.link else { return };
                let Some(pending) = frame["id"].as_u64().and_then(|id| up.pending.remove(&id)) else {
                    return;
                };
                let error = &frame["error"];
                let result = if error.is_null() { Ok(frame["result"].take()) } else { Err(Error::rpc(error)) };
                self.answered(pending.waiter, result);
            }
        }
    }

    fn answered(&mut self, waiter: Waiter, result: Result<Value>) {
        match waiter {
            Waiter::Caller(reply) => drop(reply.send(result)),
            Waiter::Create { profile, reply } => {
                drop(reply.send(result.map(|snapshot| self.created(profile, snapshot))))
            }
            Waiter::Hello => self.greeted(result),
            Waiter::Resume { id, round } => self.resumed(&id, round, result),
            Waiter::Log { id, round, reach } => self.log_read(&id, round, reach, result),
            Waiter::Retry { id, round } if self.is_current(&id, round) => self.sync(&id, false),
            Waiter::Retry { .. } | Waiter::Nobody => {}
        }
    }

    fn event(&mut self, mut event: Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        let id = event["session_id"].as_str().unwrap_or_default().to_owned();
        if id.is_empty() {
            return match kind {
                "gateway.ready" => {}
                "sessions.changed" => self.shared.emit(ClientEvent::SessionsChanged(event["payload"].take())),
                _ => self.shared.emit(ClientEvent::Global(event)),
            };
        }
        let lost_subscription = kind == "session.replay_gap";
        if lost_subscription {
            return self.sync(&id, false);
        }
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if let Some(sync) = &mut session.sync {
            return sync.held.push(event);
        }
        match session.cursor.take(&event) {
            Verdict::Deliver => self.deliver(&id, event),
            Verdict::Repeat => {}
            verdict @ (Verdict::Gap | Verdict::NewEpoch) => {
                self.sync(&id, verdict == Verdict::NewEpoch);
                if let Some(sync) = self.sessions.get_mut(&id).and_then(|session| session.sync.as_mut()) {
                    sync.held.push(event);
                }
            }
        }
    }

    fn deliver(&mut self, id: &str, event: Value) {
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        let generation = event["execution_generation"].as_i64();
        self.shared.raise_generation(id, generation.or_else(|| event["payload"]["execution_generation"].as_i64()));
        if event["type"] == "request.cancel"
            && let Some(request) = event["payload"]["id"].as_str()
        {
            self.shown.remove(request);
            if let Some((_, reply)) = self.answers.remove(request) {
                let _ = reply.send(Ok(()));
            }
        }
        self.shared.emit(ClientEvent::Session { key: session.key.clone(), event });
    }

    /// `sudo`, `secret`, `clarify` and the many this client has no window for.
    fn server_request(&mut self, frame: Value) {
        let method = frame["method"].as_str().unwrap_or_default();
        let id = frame["params"]["session_id"].as_str().unwrap_or_default();
        if !SHOWN.contains(&method) {
            return self.decline(&frame["id"], -32601, "method not found");
        }
        let Some(session) = self.sessions.get_mut(id) else {
            return self.decline(&frame["id"], 4404, "this chat is not open here");
        };
        match &mut session.sync {
            Some(sync) => sync.held.push(frame),
            None => self.show(frame),
        }
    }

    fn decline(&mut self, id: &Value, code: i64, message: &str) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }

    fn show(&mut self, mut request: Value) {
        let (Some(id), Some(method)) = (request["id"].as_str(), request["method"].as_str()) else {
            return;
        };
        let (id, method) = (id.to_owned(), method.to_owned());
        let session = request["params"]["session_id"].as_str().unwrap_or_default().to_owned();
        if self.shown.insert(id.clone(), session).is_none() {
            if let Some((_, reply)) = self.answers.remove(&id) {
                let _ = reply.send(Err(Error::ConnectionLost));
            }
            self.shared.emit(ClientEvent::ServerRequest { id, method, params: request["params"].take() });
        }
    }

    // ---- open chats ----

    fn created(&mut self, profile: String, snapshot: Value) -> Opened {
        let id = snapshot["session_id"].as_str().unwrap_or_default().to_owned();
        let key = SessionKey { profile, id: id.clone() };
        let cursor = position(&snapshot);
        let opened = Opened { key: key.clone(), replay: Vec::new(), last_seq: cursor.seq, snapshot };
        let subscription = subscription(&opened.snapshot);
        self.shared.raise_generation(&id, opened.snapshot["execution_generation"].as_i64());
        self.sessions.insert(id, Session { key, subscription, cursor, sync: None });
        opened
    }

    fn open(&mut self, key: SessionKey, reply: Reply<Opened>) {
        if let Some(error) = self.stopped() {
            return drop(reply.send(Err(error)));
        }
        let id = key.id.clone();
        let session = self.sessions.entry(id.clone()).or_insert_with(|| Session {
            key: key.clone(),
            subscription: String::new(),
            cursor: Cursor::default(),
            sync: None,
        });
        session.key = key;
        let sync = session.sync.get_or_insert_default();
        sync.openers.push(reply);
        sync.rebuild = true;
        self.sync(&id, true);
    }

    fn close(&mut self, id: &str) {
        let Some(session) = self.sessions.remove(id) else {
            return;
        };
        self.shared.forget(id);
        self.shown.retain(|_, session| session != id);
        self.answers.retain(|_, (chat, _)| chat != id);
        if let Some(sync) = session.sync {
            sync.waiting.into_iter().for_each(|command| refuse(command, &Error::Cancelled));
        }
        if self.is_ready() && !session.subscription.is_empty() {
            let params = with_profile(json!({"session_id": id, "subscription_id": session.subscription}), &session.key);
            self.request("session.detach", params, Waiter::Nobody, None);
        }
    }

    /// Starts (or restarts) making the stream of a chat continuous. Offline it only marks the chat:
    /// the handshake does the rest.
    fn sync(&mut self, id: &str, rebuild: bool) {
        self.counter += 1;
        let round = self.counter;
        let ready = self.is_ready();
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let sync = session.sync.get_or_insert_default();
        sync.round = round;
        sync.rebuild |= rebuild || session.cursor.epoch.is_empty();
        if ready {
            let params = json!({"session_id": id, "omit_messages": true, "defer_history": true});
            let params = with_profile(params, &session.key);
            let waiter = Waiter::Resume { id: id.to_owned(), round };
            self.request("session.resume", params, waiter, Some(Duration::from_secs(30)));
        }
    }

    fn is_current(&self, id: &str, round: u64) -> bool {
        let sync = self.sessions.get(id).and_then(|session| session.sync.as_ref());
        sync.is_some_and(|sync| sync.round == round)
    }

    fn resumed(&mut self, id: &str, round: u64, result: Result<Value>) {
        if !self.is_current(id, round) {
            // Closed before the server answered: only now there is a subscription to end.
            if let Ok(snapshot) = result
                && !self.sessions.contains_key(id)
            {
                let params = json!({"session_id": id, "subscription_id": subscription(&snapshot)});
                self.request("session.detach", params, Waiter::Nobody, None);
            }
            return;
        }
        let mut snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => return self.sync_failed(id, round, error),
        };
        self.decline_unknown(&mut snapshot);
        // The id of an old part of a compressed chat is answered with the id of its newest part.
        let tip = snapshot["session_id"].as_str().unwrap_or(id).to_owned();
        if tip != id {
            self.rename(id, &tip);
        }
        self.shared.raise_generation(&tip, snapshot["execution_generation"].as_i64());
        let Some(Session { cursor, subscription: held_by, sync: Some(sync), .. }) = self.sessions.get_mut(&tip) else {
            return;
        };
        *held_by = subscription(&snapshot);
        let server = position(&snapshot);
        let running = snapshot["running"] == true;
        sync.snapshot = snapshot;
        if sync.rebuild || cursor.epoch != server.epoch {
            sync.rebuild = true;
            *cursor = server;
            // The snapshot has no text of the running turn; only the log does.
            if running && cursor.seq > 0 {
                self.read_log(&tip, round, Some(LOG_REACH));
            } else {
                self.settle(&tip, Vec::new());
            }
        } else if server.seq > cursor.seq {
            self.read_log(&tip, round, None);
        } else {
            self.settle(&tip, Vec::new());
        }
    }

    fn read_log(&mut self, id: &str, round: u64, reach: Option<u64>) {
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        let last_seen = session.cursor.seq.saturating_sub(reach.unwrap_or(0));
        let params = json!({"session_id": id, "last_seen": last_seen, "replay_epoch": session.cursor.epoch});
        let params = with_profile(params, &session.key);
        let waiter = Waiter::Log { id: id.to_owned(), round, reach };
        self.request("session.events.since", params, waiter, Some(Duration::from_secs(30)));
    }

    fn log_read(&mut self, id: &str, round: u64, reach: Option<u64>, result: Result<Value>) {
        if !self.is_current(id, round) {
            return;
        }
        let mut log = match result {
            Ok(log) => log,
            // Too much for this line: ask for less.
            Err(Error::Timeout) if reach.is_none() => return self.sync(id, true),
            Err(Error::Timeout) if reach.is_some_and(|reach| reach > 30) => {
                return self.read_log(id, round, reach.map(|reach| reach / 4));
            }
            Err(error) => return self.sync_failed(id, round, error),
        };
        let lost = log["snapshot_required"] == true;
        let replay = match reach {
            None if lost => return self.sync(id, true),
            None => {
                self.caught_up(id, &mut log);
                Vec::new()
            }
            // The server keeps less than asked for: take what there is.
            Some(reach) if lost && reach > 30 => return self.read_log(id, round, Some(reach / 4)),
            Some(_) => {
                let Some(Session { cursor, sync: Some(sync), .. }) = self.sessions.get_mut(id) else {
                    return;
                };
                let (mut all, snapshot_seq) = (Cursor::default(), cursor.seq);
                let events = all.catch_up(events(&mut log), latest(&log));
                cursor.seq = cursor.seq.max(all.seq);
                running_turn(events, sync.snapshot["execution_generation"].as_i64(), snapshot_seq)
            }
        };
        self.settle(id, replay);
    }

    /// Delivers the events of a log answer that continue the cursor.
    fn caught_up(&mut self, id: &str, log: &mut Value) {
        let Some(Session { cursor, sync: Some(sync), .. }) = self.sessions.get_mut(id) else {
            return;
        };
        sync.rebuild |= log["snapshot_required"] == true;
        if !sync.rebuild {
            for event in cursor.catch_up(events(log), latest(log)) {
                self.deliver(id, event);
            }
        }
    }

    /// The stream is continuous again: report it, then let go of everything that waited.
    fn settle(&mut self, id: &str, replay: Vec<Value>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let Some(mut sync) = session.sync.take() else {
            return;
        };
        let mut requests = Vec::new();
        if let Some(open) = sync.snapshot["open_requests"].as_array() {
            requests.clone_from(open);
        }
        if sync.rebuild {
            // The UI finds these in the snapshot. A request that is not among them was answered.
            let is_open = |id: &String| requests.iter().any(|request| request["id"] == id.as_str());
            for (request, (_, reply)) in self.answers.extract_if(|_, (chat, _)| chat == id) {
                let _ = reply.send(if is_open(&request) { Err(Error::ConnectionLost) } else { Ok(()) });
            }
            self.shown.retain(|_, chat| chat != id);
            let ids = requests.iter().filter_map(|request| request["id"].as_str());
            self.shown.extend(ids.map(|request| (request.to_owned(), id.to_owned())));
            let (key, last_seq) = (session.key.clone(), session.cursor.seq);
            let opened = Opened { key, snapshot: sync.snapshot, replay, last_seq };
            sync.openers.retain(|opener| !opener.is_closed());
            if sync.openers.is_empty() {
                let Opened { mut key, snapshot, replay, .. } = opened;
                key.id = sync.old_id.unwrap_or(key.id);
                self.shared.emit(ClientEvent::Resync { key, snapshot, replay });
            } else {
                sync.openers.into_iter().for_each(|opener| drop(opener.send(Ok(opened.clone()))));
            }
        } else {
            requests.into_iter().for_each(|request| self.show(request));
        }
        let cancels = sync.held.iter().filter(|item| item["type"] == "request.cancel");
        let cancelled: Vec<Value> = cancels.map(|event| event["payload"]["id"].clone()).collect();
        for item in sync.held {
            if item["method"].is_string() {
                if !cancelled.contains(&item["id"]) {
                    self.server_request(item);
                }
                continue;
            }
            // The server had its chance to fill a gap before this event. Asking again would not end.
            if let (Some(session), Some(seq)) = (self.sessions.get_mut(id), item["seq"].as_u64())
                && session.sync.is_none()
                && item["replay_epoch"] == session.cursor.epoch.as_str()
            {
                session.cursor.seq = session.cursor.seq.max(seq - 1);
            }
            self.event(item);
        }
        sync.waiting.into_iter().for_each(|command| self.command(command));
    }

    fn sync_failed(&mut self, id: &str, round: u64, error: Error) {
        let Some(Session { key, subscription, sync: Some(sync), .. }) = self.sessions.get_mut(id) else {
            return;
        };
        sync.openers.drain(..).for_each(|opener| drop(opener.send(Err(error.clone()))));
        let was_open = !subscription.is_empty();
        if was_open && !matches!(error.reason(), "not_found" | "profile_mismatch" | "permission_denied") {
            self.counter += 1;
            let retry = Pending {
                waiter: Waiter::Retry { id: id.to_owned(), round },
                until: Some(Instant::now() + Duration::from_secs(2)),
            };
            if let Link::Up(up) = &mut self.link {
                up.pending.insert(self.counter, retry);
            }
            return;
        }
        let (key, waiting) = (key.clone(), std::mem::take(&mut sync.waiting));
        self.sessions.remove(id);
        self.shared.forget(id);
        if was_open {
            let event = json!({"type": "session.gone", "session_id": id, "payload": {"reason": error.reason()}});
            self.shared.emit(ClientEvent::Session { key, event });
        }
        // The server gives each of them the reason.
        waiting.into_iter().for_each(|command| self.command(command));
    }

    fn rename(&mut self, id: &str, tip: &str) {
        let Some(mut session) = self.sessions.remove(id) else {
            return;
        };
        let sync = session.sync.get_or_insert_default();
        sync.rebuild = true;
        sync.old_id = Some(id.to_owned());
        if let Some(Session { sync: Some(other), .. }) = self.sessions.remove(tip) {
            sync.openers.extend(other.openers);
            sync.held.extend(other.held);
            sync.waiting.extend(other.waiting);
        }
        self.shared.forget(id);
        session.key.id = tip.to_owned();
        self.sessions.insert(tip.to_owned(), session);
    }

    fn decline_unknown(&mut self, snapshot: &mut Value) {
        let Some(open) = snapshot["open_requests"].as_array_mut() else {
            return;
        };
        let is_unknown =
            |request: &mut Value| !request["method"].as_str().is_some_and(|method| SHOWN.contains(&method));
        let unknown: Vec<Value> = open.extract_if(.., is_unknown).collect();
        for request in unknown {
            self.decline(&request["id"], -32601, "method not found");
        }
    }
}

fn refuse(command: Command, error: &Error) {
    let error = error.clone();
    match command {
        Command::Call { reply, .. } => drop(reply.send(Err(error))),
        Command::Create { reply, .. } | Command::Open { reply, .. } => drop(reply.send(Err(error))),
        Command::Answer { reply, .. } => drop(reply.send(Err(error))),
        _ => {}
    }
}

fn is_abandoned(command: &Command) -> bool {
    match command {
        Command::Call { reply, .. } => reply.is_closed(),
        Command::Create { reply, .. } | Command::Open { reply, .. } => reply.is_closed(),
        Command::Answer { reply, .. } => reply.is_closed(),
        _ => false,
    }
}

fn position(snapshot: &Value) -> Cursor {
    Cursor {
        epoch: snapshot["replay_epoch"].as_str().unwrap_or_default().to_owned(),
        seq: snapshot["last_sequence"].as_u64().unwrap_or_default(),
    }
}

fn subscription(snapshot: &Value) -> String {
    snapshot["subscription_id"].as_str().unwrap_or_default().to_owned()
}

fn events(log: &mut Value) -> Vec<Value> {
    match log["events"].take() {
        Value::Array(events) => events,
        _ => Vec::new(),
    }
}

fn latest(log: &Value) -> u64 {
    log["latest_seq"].as_u64().unwrap_or_default()
}

/// Without its profile a chat of another profile is "not found".
pub(crate) fn with_profile(mut params: Value, key: &SessionKey) -> Value {
    if !key.profile.is_empty() {
        params["profile"] = key.profile.clone().into();
    }
    params
}
