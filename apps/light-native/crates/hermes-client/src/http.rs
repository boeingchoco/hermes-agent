//! The HTTP side of one gateway. The live socket is opened with the same library and settings, so both
//! share the certificate store, the system proxy and the extra headers.

use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use reqwest::header::{CONNECTION, HeaderMap, HeaderName, HeaderValue, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY};
use reqwest::header::{SEC_WEBSOCKET_VERSION, UPGRADE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::time::Duration;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

pub(crate) type Socket = WebSocketStream<reqwest::Upgraded>;

/// The gateway sends up to 384 MiB in one frame.
const MAX_FRAME: usize = 384 << 20;

pub(crate) struct Http {
    client: reqwest::Client,
    /// Only for upgrades, and without a pool. The web server closes a connection 5 s after an answer
    /// when nothing follows, and may arm that timer after the upgrade already came: a socket on the
    /// connection of an earlier request would die with it.
    dialer: reqwest::Client,
    endpoint: Endpoint,
}

impl Http {
    pub fn new(endpoint: &Endpoint) -> Result<Http> {
        let client = builder(endpoint)?.build().map_err(transport)?;
        let dialer = builder(endpoint)?.pool_max_idle_per_host(0).build().map_err(transport)?;
        Ok(Http { client, dialer, endpoint: endpoint.clone() })
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, self.endpoint.url(path)).timeout(Duration::from_secs(30))
    }

    /// Sends without a credential and reads the JSON answer, whatever its status.
    pub async fn exchange(&self, method: Method, path: &str, body: Option<&Value>) -> Result<(StatusCode, Value)> {
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = json_body(request, body);
        }
        read(send(request).await?).await
    }

    /// Dials the live socket. `path` holds the credential: it must never reach a log.
    pub async fn open_socket(&self, path: &str) -> Result<Socket> {
        let key = generate_key();
        let request = (self.dialer.get(self.endpoint.url(path)))
            .timeout(Duration::from_secs(20))
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_KEY, &key);
        let response = send(request).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            let status = response.status().as_u16();
            return Err(Error::Http {
                status,
                reason: "socket_refused".into(),
                message: format!(
                    "The live connection was refused (HTTP {status}). Check the address and the proxy in front of the gateway."
                ),
            });
        }
        let accepted = response.headers().get(SEC_WEBSOCKET_ACCEPT).map(HeaderValue::as_bytes);
        if accepted != Some(derive_accept_key(key.as_bytes()).as_bytes()) {
            return Err(Error::Protocol("this address does not speak WebSocket".into()));
        }
        let stream = response.upgrade().await.map_err(transport)?;
        let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME)).max_frame_size(Some(MAX_FRAME));
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await)
    }
}

/// Everything that REST requests and the live socket have in common.
fn builder(endpoint: &Endpoint) -> Result<reqwest::ClientBuilder> {
    let mut headers = HeaderMap::new();
    for (name, value) in &endpoint.headers {
        let bad = || Error::Address(format!("The header \"{name}\" cannot be used."));
        let mut value = HeaderValue::from_str(value).map_err(|_| bad())?;
        value.set_sensitive(true);
        headers.insert(HeaderName::from_bytes(name.as_bytes()).map_err(|_| bad())?, value);
    }
    let mut client = reqwest::Client::builder()
        .user_agent(concat!("HermesLightNative/", env!("CARGO_PKG_VERSION")))
        .default_headers(headers)
        // A redirect would carry the credential and the headers to another host.
        .redirect(reqwest::redirect::Policy::none())
        // The upgrade to a WebSocket does not exist in HTTP/2.
        .http1_only()
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30));
    client = if endpoint.accept_invalid_certs {
        client.use_rustls_tls().danger_accept_invalid_certs(true)
    } else {
        client.use_preconfigured_tls(system_tls()?)
    };
    Ok(if endpoint.is_loopback() { client.no_proxy() } else { client })
}

/// Certificates are checked by the operating system, so company and self-made roots work.
#[expect(
    deprecated,
    reason = "the successor of ring needs a C toolchain and would be a second crypto library in the app"
)]
fn system_tls() -> Result<rustls::ClientConfig> {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let failed = |e: rustls::Error| Error::Tls(e.to_string());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(failed)?;
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(failed)?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
        .with_no_client_auth())
}

pub(crate) fn json_body(request: RequestBuilder, body: &Value) -> RequestBuilder {
    request.header(reqwest::header::CONTENT_TYPE, "application/json").body(body.to_string())
}

pub(crate) async fn send_unchecked(request: RequestBuilder) -> Result<Response> {
    request.send().await.map_err(transport)
}

/// Sends a request. A redirect can only come from a proxy that wants its own sign-in.
pub(crate) async fn send(request: RequestBuilder) -> Result<Response> {
    let response = send_unchecked(request).await?;
    let status = response.status();
    if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
        return Err(Error::ProxySignIn);
    }
    Ok(response)
}

/// The status and the JSON body; `null` when the body is not JSON.
pub(crate) async fn read(response: Response) -> Result<(StatusCode, Value)> {
    let status = response.status();
    let bytes = response.bytes().await.map_err(transport)?;
    match serde_json::from_slice(&bytes) {
        Ok(body) => Ok((status, body)),
        Err(_) if status.is_success() && !bytes.is_empty() => Err(Error::Protocol("the answer is not JSON".into())),
        Err(_) => Ok((status, Value::Null)),
    }
}

/// The JSON body of a successful answer.
pub(crate) async fn json(response: Response) -> Result<Value> {
    let (status, body) = read(response).await?;
    if status.is_success() { Ok(body) } else { Err(Error::http(status.as_u16(), &body)) }
}

/// What a refusal says.
pub(crate) async fn refused(response: Response) -> Error {
    match read(response).await {
        Ok((status, body)) => Error::http(status.as_u16(), &body),
        Err(error) => error,
    }
}

/// Keeps the cause and drops the URL, which may hold a ticket or a token.
pub(crate) fn transport(error: reqwest::Error) -> Error {
    let error = error.without_url();
    if error.is_timeout() {
        return Error::Timeout;
    }
    let mut cause = error.to_string();
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(error) = next {
        if let Some(tls) = tls_error(error) {
            return Error::Tls(match tls {
                rustls::Error::InvalidCertificate(why) => {
                    format!("this PC does not trust the certificate ({why:?})")
                }
                other => other.to_string(),
            });
        }
        cause = error.to_string();
        next = error.source();
    }
    Error::Network(cause)
}

/// The TLS library reports through `io::Error`, possibly nested, whose `source` skips what it wraps.
fn tls_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    match error.downcast_ref::<std::io::Error>() {
        Some(io) => tls_error(io.get_ref()?),
        None => error.downcast_ref(),
    }
}
