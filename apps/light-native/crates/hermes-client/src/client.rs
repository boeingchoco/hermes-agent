//! The connection to one gateway, as the UI sees it. Its futures can be awaited on any executor: the
//! work itself runs on the given tokio runtime (which needs its time and IO drivers enabled).

use crate::auth::{Credential, Keeper, on};
use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use crate::http::{self, Http};
use crate::model::SessionKey;
use crate::rpc::{Command, Driver, Reply};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use parking_lot::Mutex;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use reqwest::{Method, Response, StatusCode};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq)]
pub enum ConnState {
    /// `attempt` starts at 1 and grows until a connection lasted.
    Connecting {
        attempt: u32,
    },
    Online {
        version: String,
    },
    /// `reason` is a text to show; see [`Client::last_error`] for the typed one.
    Offline {
        reason: String,
        retry_at: Option<Instant>,
    },
    SignInRequired,
    Incompatible(String),
}

#[derive(Clone, Debug)]
pub enum ClientEvent {
    State(ConnState),
    /// Ordered, gap-free, duplicate-free events of an open chat (the `params` of the wire event).
    Session {
        key: SessionKey,
        event: Value,
    },
    /// The position was lost or the gateway restarted: rebuild from this snapshot, then continue with
    /// the events that follow.
    Resync {
        key: SessionKey,
        snapshot: Value,
        replay: Vec<Value>,
    },
    /// The payload of `sessions.changed`; see [`crate::api::ListWatch`].
    SessionsChanged(Value),
    /// `clarify`, `sudo` or `secret`: answer it with the `answer_*` calls.
    ServerRequest {
        id: String,
        method: String,
        params: Value,
    },
    /// Other events without a session.
    Global(Value),
    /// The tokens were renewed: save the connection again.
    CredentialChanged(Credential),
}

/// What the connection task shares with the handles.
pub(crate) struct Shared {
    state: Mutex<ConnState>,
    error: Mutex<Option<Error>>,
    events: UnboundedSender<ClientEvent>,
    /// The newest execution number per open chat: stopping and steering must name it.
    generations: Mutex<HashMap<String, i64>>,
}

impl Shared {
    pub fn emit(&self, event: ClientEvent) {
        let _ = self.events.unbounded_send(event);
    }

    pub fn set_state(&self, state: ConnState) {
        if matches!(state, ConnState::Online { .. }) {
            *self.error.lock() = None;
        }
        *self.state.lock() = state.clone();
        self.emit(ClientEvent::State(state));
    }

    pub fn set_error(&self, error: Error) {
        *self.error.lock() = Some(error);
    }

    pub fn error(&self) -> Option<Error> {
        self.error.lock().clone()
    }

    pub fn raise_generation(&self, id: &str, generation: Option<i64>) {
        if let Some(generation) = generation {
            let mut generations = self.generations.lock();
            match generations.get_mut(id) {
                Some(known) => *known = generation.max(*known),
                None => drop(generations.insert(id.to_owned(), generation)),
            }
        }
    }

    pub fn generation(&self, id: &str) -> i64 {
        self.generations.lock().get(id).copied().unwrap_or_default()
    }

    pub fn forget(&self, id: &str) {
        self.generations.lock().remove(id);
    }
}

/// A handle to the connection. Dropping the last one closes the socket and ends its tasks.
#[derive(Clone)]
pub struct Client(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    rt: Handle,
    commands: mpsc::UnboundedSender<Command>,
    keeper: Result<Arc<Keeper>>,
    pub shared: Arc<Shared>,
    /// The last sidebar query and the `ETag` of its answer.
    pub sidebar: Mutex<Option<(String, String)>>,
    /// One edit at a time per chat: each has to quote the revision the previous one made.
    pub edits: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

pub(crate) const USUAL: Duration = Duration::from_secs(30);

impl Client {
    /// `renewed` gets each new sign-in before it is used. Save it there: the server may not take the old
    /// one again.
    pub fn connect(
        rt: Handle,
        ep: Endpoint,
        cred: Credential,
        renewed: impl Fn(&Credential) + Send + Sync + 'static,
    ) -> (Client, UnboundedReceiver<ClientEvent>) {
        let (events, stream) = unbounded();
        let changes = events.clone();
        let changed = move |cred: Credential| {
            renewed(&cred);
            let _ = changes.unbounded_send(ClientEvent::CredentialChanged(cred));
        };
        let keeper = Http::new(&ep).map(|http| Keeper::new(http, cred, changed));
        let shared = Arc::new(Shared {
            state: Mutex::new(ConnState::Connecting { attempt: 1 }),
            error: Mutex::new(None),
            events,
            generations: Mutex::default(),
        });
        let (commands, inbox) = mpsc::unbounded_channel();
        match &keeper {
            Ok(keeper) => drop(rt.spawn(Driver::new(keeper.clone(), shared.clone(), inbox).run())),
            Err(error) => {
                shared.set_error(error.clone());
                shared.set_state(ConnState::Offline { reason: error.to_string(), retry_at: None });
            }
        }
        let inner = Inner { rt, commands, keeper, shared, sidebar: Mutex::default(), edits: Mutex::default() };
        (Client(Arc::new(inner)), stream)
    }

    pub fn state(&self) -> ConnState {
        self.0.shared.state.lock().clone()
    }

    /// Why the connection is down, until it is up again.
    pub fn last_error(&self) -> Option<Error> {
        self.0.shared.error()
    }

    /// Dials at once when offline. On a live socket it asks for a sign of life within seconds, so call
    /// it on window focus, after sleep and on network changes too.
    pub fn reconnect_now(&self) {
        self.tell(Command::Reconnect);
    }

    /// Raw JSON-RPC. Waits for the connection up to 30 s in all, then fails with [`Error::Offline`].
    ///
    /// Not for `session.create`, `session.resume`, `session.detach` and `prompt.submit`: their typed
    /// calls also keep the subscription and the position in the event stream.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_within(method, params, USUAL).await
    }

    pub async fn call_within(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        self.ask(limit, |reply| Command::Call { method: method.to_owned(), params, reply }).await
    }

    pub async fn get(&self, path_and_query: &str) -> Result<Value> {
        self.rest(Method::GET, path_and_query, None, USUAL).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.rest(Method::POST, path, Some(body), USUAL).await
    }

    pub async fn patch(&self, path: &str, body: Value) -> Result<Value> {
        self.rest(Method::PATCH, path, Some(body), USUAL).await
    }

    pub async fn delete_path(&self, path_and_query: &str) -> Result<Value> {
        self.rest(Method::DELETE, path_and_query, None, USUAL).await
    }

    pub async fn get_bytes(&self, path_and_query: &str) -> Result<Vec<u8>> {
        let request = Request { limit: Duration::from_secs(120), ..Request::new(Method::GET, path_and_query) };
        self.fetch(request, |response| async {
            if !response.status().is_success() {
                return Err(http::refused(response).await);
            }
            Ok(response.bytes().await.map_err(http::transport)?.to_vec())
        })
        .await
    }

    // ---- for api.rs ----

    pub(crate) fn tell(&self, command: Command) {
        let _ = self.0.commands.send(command);
    }

    pub(crate) async fn ask<T: Send + 'static>(
        &self,
        limit: Duration,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        if self.0.commands.send(command(reply)).is_err() {
            return Err(self.last_error().unwrap_or(Error::Offline));
        }
        let shared = self.0.shared.clone();
        on(&self.0.rt, async move {
            match tokio::time::timeout(limit, answer).await {
                Ok(answer) => answer.unwrap_or(Err(Error::ConnectionLost)),
                Err(_) if matches!(*shared.state.lock(), ConnState::Online { .. }) => Err(Error::Timeout),
                Err(_) => Err(Error::Offline),
            }
        })
        .await
    }

    pub(crate) async fn pause(&self, time: Duration) {
        let sleep = async move {
            tokio::time::sleep(time).await;
            Ok(())
        };
        let _ = on(&self.0.rt, sleep).await;
    }

    pub(crate) async fn rest(&self, method: Method, path: &str, body: Option<Value>, limit: Duration) -> Result<Value> {
        self.fetch(Request { body, limit, ..Request::new(method, path) }, http::json).await
    }

    /// A GET with an `If-None-Match`; `None` when the server says that nothing changed.
    pub(crate) async fn get_changed(
        &self,
        path: &str,
        etag: Option<String>,
    ) -> Result<Option<(Value, Option<String>)>> {
        let request = Request { etag, limit: Duration::from_secs(60), ..Request::new(Method::GET, path) };
        self.fetch(request, |response| async {
            if response.status() == StatusCode::NOT_MODIFIED {
                return Ok(None);
            }
            let etag = response.headers().get(ETAG).and_then(|etag| etag.to_str().ok()).map(str::to_owned);
            Ok(Some((http::json(response).await?, etag)))
        })
        .await
    }

    async fn fetch<T, F>(&self, request: Request, finish: impl FnOnce(Response) -> F + Send + 'static) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send,
    {
        let keeper = self.0.keeper.clone()?;
        let commands = self.0.commands.downgrade();
        on(&self.0.rt, async move {
            let send = || keeper.send(|http| request.build(http));
            let mut response = send().await;
            // A kept-alive connection may have died unnoticed. Only reading is safe to repeat blindly.
            if request.method == Method::GET && matches!(response, Err(Error::Network(_))) {
                response = send().await;
            }
            if matches!(response, Err(Error::SignInRequired))
                && let Some(commands) = commands.upgrade()
            {
                let _ = commands.send(Command::SignedOut);
            }
            finish(response?).await
        })
        .await
    }
}

struct Request {
    method: Method,
    path: String,
    body: Option<Value>,
    etag: Option<String>,
    limit: Duration,
}

impl Request {
    fn new(method: Method, path: &str) -> Request {
        Request { method, path: path.to_owned(), body: None, etag: None, limit: USUAL }
    }

    fn build(&self, http: &Http) -> reqwest::RequestBuilder {
        let mut request = http.request(self.method.clone(), &self.path).timeout(self.limit);
        if let Some(etag) = &self.etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        match &self.body {
            Some(body) => http::json_body(request, body),
            None => request,
        }
    }
}
