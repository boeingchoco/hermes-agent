//! Shared by the live tests. They need running test backends and are skipped without them:
//! `HLN_LIVE` names the info.json of a token backend, `HLN_LIVE_GATED` that of one with an enforced
//! password login, manual approvals and short-lived tokens.
#![allow(dead_code)]

use futures::StreamExt as _;
use futures::channel::mpsc::UnboundedReceiver;
use hermes_client::api::{NewSession, Submit};
use hermes_client::model::SessionKey;
use hermes_client::{Client, ClientEvent, ConnState, Credential, Endpoint};
use parking_lot::Mutex;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Handle, Runtime};
use tokio::task::AbortHandle;

pub struct Backend {
    pub url: String,
    pub token: String,
    pub username: String,
    pub password: String,
}

/// The backend, or `None` with a note when the variable is not set.
pub fn backend(variable: &str) -> Option<Backend> {
    let Ok(path) = std::env::var(variable) else {
        eprintln!("skipped: {variable} is not set");
        return None;
    };
    let info: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let get = |name: &str| info[name].as_str().unwrap().to_owned();
    Some(Backend { url: get("url"), token: get("token"), username: get("username"), password: get("password") })
}

impl Backend {
    pub fn endpoint(&self) -> Endpoint {
        Endpoint::parse(&self.url).unwrap()
    }

    pub fn credential(&self) -> Credential {
        Credential::Token(self.token.clone())
    }

    pub fn address(&self) -> SocketAddr {
        self.url.strip_prefix("http://").unwrap().parse().unwrap()
    }
}

/// Like the app: tokio runs in the background, the caller is no tokio thread.
pub fn test<F: Future<Output = ()>>(body: impl FnOnce(Handle) -> F) {
    let rt = Runtime::new().unwrap();
    futures::executor::block_on(body(rt.handle().clone()));
}

pub async fn pause(rt: &Handle, millis: u64) {
    rt.spawn(async move { tokio::time::sleep(Duration::from_millis(millis)).await }).await.unwrap();
}

/// The event stream of a client.
pub struct Events {
    rt: Handle,
    stream: UnboundedReceiver<ClientEvent>,
}

pub fn connect(rt: &Handle, endpoint: Endpoint, credential: Credential) -> (Client, Events) {
    let (client, stream) = Client::connect(rt.clone(), endpoint, credential, |_| {});
    (client, Events { rt: rt.clone(), stream })
}

impl Events {
    pub async fn next(&mut self, seconds: u64) -> ClientEvent {
        let limit = self.rt.spawn(async move { tokio::time::sleep(Duration::from_secs(seconds)).await });
        match futures::future::select(self.stream.next(), limit).await {
            futures::future::Either::Left((event, limit)) => {
                limit.abort();
                event.expect("the client ended")
            }
            futures::future::Either::Right(_) => panic!("no event within {seconds} s"),
        }
    }

    pub async fn until<T>(&mut self, seconds: u64, mut pick: impl FnMut(ClientEvent) -> Option<T>) -> T {
        loop {
            if let Some(found) = pick(self.next(seconds).await) {
                return found;
            }
        }
    }

    /// Everything that has arrived but was not read yet.
    pub fn waiting(&mut self) -> Vec<ClientEvent> {
        std::iter::from_fn(|| self.stream.try_recv().ok()).collect()
    }

    pub async fn online(&mut self) -> String {
        self.until(20, |event| match event {
            ClientEvent::State(ConnState::Online { version }) => Some(version),
            _ => None,
        })
        .await
    }

    /// Collects the events of a chat up to the end of its turn.
    pub async fn turn(&mut self, key: &SessionKey) -> Vec<Value> {
        let mut events = Vec::new();
        self.until(60, |event| {
            if let ClientEvent::Session { key: from, event } = event
                && from == *key
            {
                let done = is_end(&event);
                events.push(event);
                return done.then_some(());
            }
            None
        })
        .await;
        events
    }
}

pub fn is_end(event: &Value) -> bool {
    event["type"] == "message.complete" && event["payload"]["status"].is_string()
}

pub fn deltas(events: &[Value]) -> String {
    events.iter().filter(|e| e["type"] == "message.delta").filter_map(|e| e["payload"]["text"].as_str()).collect()
}

/// Panics unless the numbers go up by exactly one, starting after `last`.
pub fn assert_continuous(events: &[Value], mut last: u64) {
    for event in events {
        if let Some(seq) = event["seq"].as_u64() {
            assert_eq!(seq, last + 1, "a gap or a repeat at {}", event["type"]);
            last = seq;
        }
    }
}

/// A new chat with its first prompt on the way.
pub async fn ask(client: &Client, text: &str) -> SessionKey {
    let key = client.create(NewSession::new("default")).await.unwrap().key;
    client.submit(&key, Submit::new(text)).await.unwrap();
    key
}

/// A TCP proxy in front of a backend that can cut, freeze and refuse connections.
pub struct Proxy {
    pub address: SocketAddr,
    /// Request line and headers of every request, and whether it was the first on its connection.
    pub heads: Arc<Mutex<Vec<(String, bool)>>>,
    open: Arc<Mutex<Vec<AbortHandle>>>,
    refusing: Arc<AtomicBool>,
    frozen: Arc<AtomicBool>,
    deaf: Arc<AtomicBool>,
    /// Bytes a second towards the backend, 0 for no limit.
    speed: Arc<AtomicUsize>,
}

impl Proxy {
    pub async fn start(rt: &Handle, target: SocketAddr, tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>) -> Proxy {
        let listener = rt.spawn(TcpListener::bind("127.0.0.1:0")).await.unwrap().unwrap();
        let proxy = Proxy {
            address: listener.local_addr().unwrap(),
            heads: Arc::default(),
            open: Arc::default(),
            refusing: Arc::default(),
            frozen: Arc::default(),
            deaf: Arc::default(),
            speed: Arc::default(),
        };
        let (heads, open) = (proxy.heads.clone(), proxy.open.clone());
        let (refusing, frozen) = (proxy.refusing.clone(), proxy.frozen.clone());
        let (deaf, speed) = (proxy.deaf.clone(), proxy.speed.clone());
        rt.spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if refusing.load(Ordering::SeqCst) {
                    continue; // Dropping it closes it.
                }
                let (tls, heads, frozen) = (tls.clone(), heads.clone(), frozen.clone());
                let (deaf, speed) = (deaf.clone(), speed.clone());
                let task = tokio::spawn(async move {
                    match tls {
                        None => forward(client, target, heads, frozen, deaf, speed).await,
                        Some(config) => {
                            if let Ok(client) = tokio_rustls::TlsAcceptor::from(config).accept(client).await {
                                forward(client, target, heads, frozen, deaf, speed).await;
                            }
                        }
                    }
                });
                open.lock().push(task.abort_handle());
            }
        });
        proxy
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::parse(&self.address.to_string()).unwrap()
    }

    /// Ends all current connections without a goodbye.
    pub fn cut(&self) {
        self.open.lock().drain(..).for_each(|connection| connection.abort());
    }

    pub fn refuse(&self, on: bool) {
        self.refusing.store(on, Ordering::SeqCst);
    }

    /// The backend's answers are swallowed: the socket looks open and stays silent.
    pub fn freeze(&self, on: bool) {
        self.frozen.store(on, Ordering::SeqCst);
    }

    /// What the app sends is swallowed too.
    pub fn lose(&self, on: bool) {
        self.freeze(on);
        self.deaf.store(on, Ordering::SeqCst);
    }

    pub fn throttle(&self, bytes_a_second: usize) {
        self.speed.store(bytes_a_second, Ordering::SeqCst);
    }
}

async fn forward(
    client: impl AsyncRead + AsyncWrite + Unpin,
    target: SocketAddr,
    heads: Arc<Mutex<Vec<(String, bool)>>>,
    frozen: Arc<AtomicBool>,
    deaf: Arc<AtomicBool>,
    speed: Arc<AtomicUsize>,
) {
    let Ok(server) = TcpStream::connect(target).await else {
        return;
    };
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_server, mut to_server) = server.into_split();
    let to_backend = async {
        let (mut buffer, mut first) = (vec![0; 65536], true);
        while let Ok(length @ 1..) = from_client.read(&mut buffer).await {
            let text = String::from_utf8_lossy(&buffer[..length]);
            if text.starts_with("GET /") || text.starts_with("POST /") {
                heads.lock().push((text.into_owned(), std::mem::take(&mut first)));
            }
            if deaf.load(Ordering::SeqCst) {
                continue;
            }
            if to_server.write_all(&buffer[..length]).await.is_err() {
                break;
            }
            if let speed @ 1.. = speed.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs_f64(length as f64 / speed as f64)).await;
            }
        }
    };
    let to_app = async {
        let mut buffer = vec![0; 65536];
        while let Ok(length @ 1..) = from_server.read(&mut buffer).await {
            if frozen.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if to_client.write_all(&buffer[..length]).await.is_err() || to_client.flush().await.is_err() {
                break;
            }
        }
    };
    tokio::select! { () = to_backend => {}, () = to_app => {} }
}
