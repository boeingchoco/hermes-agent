//! Signing in, and keeping the credential of a connection fresh.
//!
//! Passwords go through the gateway's native-app flow (PKCE), so the client only ever keeps bearer
//! tokens: no web view, no cookies, no stored password.

use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use crate::http::{self, Http};
use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{COOKIE, LOCATION, SET_COOKIE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use ring::rand::SecureRandom as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use url::Url;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Credential {
    #[default]
    None,
    /// The gateway's static session token.
    Token(String),
    Bearer {
        access: String,
        refresh: String,
        provider: String,
        /// Epoch seconds, by the clock of the server.
        expires_at: i64,
        user: String,
        login_id: Option<String>,
    },
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Credential::None => f.write_str("None"),
            Credential::Token(_) => f.write_str("Token(***)"),
            Credential::Bearer { provider, user, expires_at, .. } => (f.debug_struct("Bearer"))
                .field("provider", provider)
                .field("user", user)
                .field("expires_at", expires_at)
                .finish_non_exhaustive(),
        }
    }
}

/// What a gateway says about itself before anyone signed in.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub version: String,
    pub auth_required: bool,
    /// Empty when only a session token opens this gateway.
    pub providers: Vec<Provider>,
    /// Providers without a password form can be used through the system browser.
    pub native_pkce: bool,
    pub install_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    pub name: String,
    pub display_name: String,
    pub supports_password: bool,
}

/// Runs `work` on the tokio runtime. Dropping the returned future stops the work.
pub(crate) async fn on<T, F>(rt: &Handle, work: F) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let mut task = Task(rt.spawn(work));
    (&mut task.0).await.map_err(|_| Error::Cancelled)?
}

/// A spawned task that ends with its owner.
pub(crate) struct Task<T>(pub tokio::task::JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn probe(rt: &Handle, ep: &Endpoint) -> Result<Probe> {
    let ep = ep.clone();
    on(rt, async move {
        let http = Http::new(&ep)?;
        let (status, body) = http.exchange(Method::GET, "/api/status", None).await?;
        let Some(auth_required) = body["auth_required"].as_bool() else {
            return Err(if status.is_success() || status == StatusCode::NOT_FOUND {
                Error::Address("There is no Hermes gateway at this address.".into())
            } else {
                Error::http(status.as_u16(), &body)
            });
        };
        let mut probe = Probe {
            version: text(&body["version"]),
            auth_required,
            native_pkce: list(&body["auth_flows"]).iter().any(|flow| flow == "native_pkce"),
            install_id: body["install_id"].as_str().map(str::to_owned),
            providers: Vec::new(),
        };
        // An ungated gateway may list providers in its status although none of them opens it.
        if auth_required {
            let (status, body) = http.exchange(Method::GET, "/api/auth/providers", None).await?;
            if !status.is_success() {
                return Err(Error::http(status.as_u16(), &body));
            }
            probe.providers = (list(&body["providers"]).iter())
                .map(|p| Provider {
                    name: text(&p["name"]),
                    display_name: text(&p["display_name"]),
                    supports_password: p["supports_password"] == true,
                })
                .collect();
        }
        Ok(probe)
    })
    .await
}

pub async fn sign_in_token(rt: &Handle, ep: &Endpoint, token: &str) -> Result<Credential> {
    let (ep, credential) = (ep.clone(), Credential::Token(token.trim().to_owned()));
    on(rt, async move { verified(&Http::new(&ep)?, credential).await }).await
}

pub async fn sign_in_password(
    rt: &Handle,
    ep: &Endpoint,
    provider: &str,
    user: &str,
    password: &str,
) -> Result<Credential> {
    let (ep, provider) = (ep.clone(), provider.to_owned());
    let (user, password) = (user.to_owned(), password.to_owned());
    on(rt, async move {
        let http = Http::new(&ep)?;
        // Nothing listens there: the code is read from the answer, not from a redirect.
        let flow = Flow::new("http://127.0.0.1:5555/callback")?;
        // `public_host_hop` keeps the sign-in on the typed address. Without it the gateway may send
        // it to its public name, and the password would go to another host.
        let start = http.request(Method::GET, &format!("{}&public_host_hop=1", flow.path(&provider)));
        let response = http::send_unchecked(start).await?;
        if !response.status().is_redirection() {
            return Err(http::refused(response).await);
        }
        let from_gateway = response.headers().get(LOCATION).is_some_and(|to| to.as_bytes().ends_with(b"/login"));
        let cookie = (response.headers().get_all(SET_COOKIE).iter())
            .filter_map(|cookie| cookie.to_str().ok()?.split(';').next())
            .find(|pair| pair.split('=').next().is_some_and(|name| name.contains("hermes_session_pkce")))
            .map(str::to_owned);
        let Some(cookie) = cookie else {
            return Err(if from_gateway {
                Error::Protocol("the sign-in gave no cookie".into())
            } else {
                Error::ProxySignIn
            });
        };

        let body = json!({"provider": provider, "username": user, "password": password});
        let login = http.request(Method::POST, "/auth/password-login").header(COOKIE, cookie);
        let (status, body) = http::read(http::send(http::json_body(login, &body)).await?).await?;
        match status {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Err(Error::BadCredentials),
            _ => return Err(Error::http(status.as_u16(), &body)),
        }
        let next = body["next"].as_str().and_then(|next| Url::parse(next).ok());
        let code = next.as_ref().and_then(|next| flow.code(next));
        let code = code.ok_or_else(|| Error::Protocol("the sign-in gave no code".into()))?;
        verified(&http, flow.redeem(&http, &code).await?).await
    })
    .await
}

/// Opens the provider's page in the system browser and waits for the redirect to this PC.
pub async fn sign_in_browser(
    rt: &Handle,
    ep: &Endpoint,
    provider: &str,
    open: impl FnOnce(&str) + Send + 'static,
) -> Result<Credential> {
    let (ep, provider) = (ep.clone(), provider.to_owned());
    on(rt, async move {
        let http = Http::new(&ep)?;
        let failed = |e: std::io::Error| Error::Network(e.to_string());
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(failed)?;
        let port = listener.local_addr().map_err(failed)?.port();
        let flow = Flow::new(&format!("http://127.0.0.1:{port}/callback"))?;
        open(&ep.url(&flow.path(&provider)));
        let code = tokio::time::timeout(Duration::from_secs(300), flow.wait(&listener));
        let code = code.await.map_err(|_| Error::Timeout)??;
        verified(&http, flow.redeem(&http, &code).await?).await
    })
    .await
}

/// Checks the credential and opens the live socket once: a proxy that blocks it passes every plain
/// HTTP check. Returns the server version and the credential, which may have been renewed.
pub async fn test_connection(rt: &Handle, ep: &Endpoint, cred: &Credential) -> Result<(String, Credential)> {
    let (ep, cred) = (ep.clone(), cred.clone());
    on(rt, async move {
        let keeper = Keeper::new(Http::new(&ep)?, cred, |_| {});
        keeper.check().await?;
        let version = crate::rpc::dial(&keeper).await?.into_version();
        Ok((version, keeper.current(None).await?))
    })
    .await
}

/// Ends the login on the server as far as it allows. The caller forgets the credential in any case.
pub async fn sign_out(rt: &Handle, ep: &Endpoint, cred: &Credential) {
    let Credential::Bearer { access, refresh, provider, login_id, .. } = cred.clone() else {
        return;
    };
    let ep = ep.clone();
    let done = on(rt, async move {
        let http = Http::new(&ep)?;
        let body = json!({"login_id": login_id, "token": refresh, "access_token": access});
        let _ = http.exchange(Method::POST, "/auth/native/logout", Some(&body)).await;
        // `hermes serve` revokes only a login it finds in its cookies, whose names depend on the address.
        let prefix = match (ep.base.starts_with("https://"), ep.host().contains('/')) {
            (false, _) => "",
            (true, false) => "__Host-",
            (true, true) => "__Secure-",
        };
        let cookies = format!("{prefix}hermes_session_rt={refresh}; {prefix}hermes_session_provider={provider}");
        http::send_unchecked(http.request(Method::POST, "/auth/logout").header(COOKIE, cookies)).await
    });
    if let Err(error) = done.await {
        log::info!("sign-out on the server failed: {}", error.reason());
    }
}

/// One run of the native-app sign-in.
struct Flow {
    verifier: String,
    state: String,
    redirect: String,
}

impl Flow {
    fn new(redirect: &str) -> Result<Flow> {
        Ok(Flow { verifier: random_text(32)?, state: random_text(24)?, redirect: redirect.to_owned() })
    }

    fn path(&self, provider: &str) -> String {
        let challenge = ring::digest::digest(&ring::digest::SHA256, self.verifier.as_bytes());
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("code_challenge", &BASE64_URL_SAFE_NO_PAD.encode(challenge))
            .append_pair("code_challenge_method", "S256")
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("state", &self.state)
            .append_pair("provider", provider)
            .finish();
        format!("/auth/native/authorize?{query}")
    }

    /// The one-time code, if `url` is the answer to this very sign-in.
    fn code(&self, url: &Url) -> Option<String> {
        let get = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
        (url.as_str().starts_with(&self.redirect) && get("state").as_deref() == Some(&self.state))
            .then(|| get("code"))?
    }

    async fn redeem(&self, http: &Http, code: &str) -> Result<Credential> {
        let body = json!({"code": code, "code_verifier": self.verifier});
        let (status, body) = http.exchange(Method::POST, "/auth/native/token", Some(&body)).await?;
        if !status.is_success() {
            return Err(Error::http(status.as_u16(), &body));
        }
        bearer(&body, None)
    }

    /// Serves the loopback address until the browser comes back with a code.
    async fn wait(&self, listener: &TcpListener) -> Result<String> {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            // A browser may open spare connections that never send a request.
            let answer = tokio::time::timeout(Duration::from_secs(5), self.serve(stream)).await;
            if let Ok(Ok(Some(result))) = answer {
                return result;
            }
        }
    }

    async fn serve(&self, stream: TcpStream) -> std::io::Result<Option<Result<String>>> {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        tokio::io::AsyncReadExt::take(&mut stream, 8192).read_line(&mut line).await?;
        let target = line.strip_prefix("GET ").and_then(|rest| rest.split(' ').next()).unwrap_or_default();
        let url = Url::parse(&format!("http://127.0.0.1{target}")).ok().filter(|url| url.path() == "/callback");
        let get = |name: &str| url.as_ref()?.query_pairs().find(|(key, _)| key == name).map(|(_, v)| v.into_owned());
        let (status, page, result) = match (&url, get("state").as_deref() == Some(&self.state)) {
            (None, _) => ("404 Not Found", "Not found.", None),
            (_, false) => ("400 Bad Request", "This is not the sign-in that was started here.", None),
            _ => match (get("code"), get("error").as_deref()) {
                (Some(code), None) => ("200 OK", "You are signed in. You can close this tab.", Some(Ok(code))),
                (_, Some("access_denied")) => {
                    ("200 OK", "Cancelled. You can close this tab.", Some(Err(Error::Cancelled)))
                }
                _ => ("200 OK", "The sign-in failed. You can close this tab.", Some(Err(Error::BadCredentials))),
            },
        };
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        stream.write_all(answer.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(result)
    }
}

fn random_text(bytes: usize) -> Result<String> {
    let mut buffer = vec![0; bytes];
    ring::rand::SystemRandom::new().fill(&mut buffer).map_err(|_| Error::Protocol("no random numbers".into()))?;
    Ok(BASE64_URL_SAFE_NO_PAD.encode(buffer))
}

/// A successful sign-in is no proof: a gateway may hand out tokens that open nothing.
async fn verified(http: &Http, credential: Credential) -> Result<Credential> {
    let response = http::send(authorize(http.request(Method::GET, "/api/auth/me"), &credential)).await?;
    match response.status() {
        StatusCode::OK => Ok(credential),
        StatusCode::UNAUTHORIZED => Err(Error::BadCredentials),
        _ => Err(http::refused(response).await),
    }
}

pub(crate) fn authorize(request: RequestBuilder, credential: &Credential) -> RequestBuilder {
    match credential {
        Credential::None => request,
        // Its own header leaves `Authorization` to a proxy that wants basic auth.
        Credential::Token(token) => match reqwest::header::HeaderValue::from_str(token) {
            Ok(mut value) => {
                value.set_sensitive(true);
                request.header("X-Hermes-Session-Token", value)
            }
            Err(_) => request,
        },
        Credential::Bearer { access, .. } => request.bearer_auth(access),
    }
}

/// Reads a token answer. `old` fills what a refresh leaves out.
fn bearer(body: &Value, old: Option<&Credential>) -> Result<Credential> {
    let field = |name: &str| body[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let (Some(access), Some(refresh)) = (field("access_token"), field("refresh_token")) else {
        return Err(Error::Protocol("the sign-in gave no tokens".into()));
    };
    let (old_provider, old_user, old_login) = match old {
        Some(Credential::Bearer { provider, user, login_id, .. }) => (provider.clone(), user.clone(), login_id.clone()),
        _ => Default::default(),
    };
    Ok(Credential::Bearer {
        access,
        refresh,
        provider: field("provider").unwrap_or(old_provider),
        expires_at: body["expires_at"].as_i64().unwrap_or_default(),
        user: field("user_id").unwrap_or(old_user),
        login_id: field("login_id").or(old_login),
    })
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// When to renew a token that was just received. A PC clock that is wrong by more than the lifetime
/// must not cause a renewal per request: then only a 401 renews.
fn refresh_time(expires_at: i64, now: i64) -> i64 {
    match expires_at - now {
        lifetime if lifetime <= 0 => i64::MAX,
        lifetime => expires_at - (lifetime / 4).min(60),
    }
}

/// The credential of one connection. Every authorised request goes through it.
pub(crate) struct Keeper {
    pub http: Http,
    state: Mutex<(Credential, i64)>,
    /// Two renewals with the same token look like theft to some providers.
    renewing: tokio::sync::Mutex<()>,
    /// The last renewal that got no answer. Those who waited for it do not all try again in a row.
    failed: Mutex<Option<(Instant, Error)>>,
    changed: Box<dyn Fn(Credential) + Send + Sync>,
}

impl Keeper {
    pub fn new(
        http: Http,
        credential: Credential,
        changed: impl Fn(Credential) + Send + Sync + 'static,
    ) -> Arc<Keeper> {
        let refresh_at = match &credential {
            Credential::Bearer { expires_at, .. } if *expires_at > 0 => expires_at - 60,
            _ => i64::MAX,
        };
        Arc::new(Keeper {
            http,
            state: Mutex::new((credential, refresh_at)),
            renewing: tokio::sync::Mutex::new(()),
            failed: Mutex::new(None),
            changed: Box::new(changed),
        })
    }

    /// The credential to use now. `refused` is an access token the server just answered with 401.
    pub async fn current(self: &Arc<Self>, refused: Option<&str>) -> Result<Credential> {
        if let Some(credential) = self.usable(refused) {
            return Ok(credential);
        }
        let (keeper, refused) = (self.clone(), refused.map(str::to_owned));
        // On its own task: a caller that gives up must not lose the new refresh token.
        let renewal = tokio::spawn(async move { keeper.renew(refused.as_deref()).await });
        renewal.await.map_err(|_| Error::Cancelled)?
    }

    fn usable(&self, refused: Option<&str>) -> Option<Credential> {
        let (credential, refresh_at) = &*self.state.lock();
        let stale = match (credential, refused) {
            (Credential::Bearer { access, .. }, Some(refused)) => access == refused,
            (Credential::Bearer { .. }, None) => now() >= *refresh_at,
            (_, refused) => refused.is_some(),
        };
        (!stale).then(|| credential.clone())
    }

    async fn renew(&self, refused: Option<&str>) -> Result<Credential> {
        let _only_one = self.renewing.lock().await;
        if let Some(credential) = self.usable(refused) {
            return Ok(credential); // Another caller renewed it meanwhile.
        }
        let old = self.state.lock().0.clone();
        let Credential::Bearer { refresh, provider, expires_at, .. } = &old else {
            return Err(Error::SignInRequired);
        };
        let failed = self.failed.lock().clone().filter(|(at, _)| at.elapsed() < Duration::from_secs(5));
        if let Some((_, error)) = failed {
            return if refused.is_none() && now() < *expires_at { Ok(old) } else { Err(error) };
        }
        let body = json!({"refresh_token": refresh, "provider": provider});
        let answer = self.http.exchange(Method::POST, "/auth/native/refresh", Some(&body)).await;
        let error = match answer {
            Ok((status, body)) if status.is_success() => {
                let fresh = bearer(&body, Some(&old))?;
                if let Credential::Bearer { expires_at, .. } = &fresh {
                    *self.state.lock() = (fresh.clone(), refresh_time(*expires_at, now()));
                }
                (self.changed)(fresh.clone());
                return Ok(fresh);
            }
            Ok((StatusCode::UNAUTHORIZED, _)) => Error::SignInRequired,
            Ok((status, body)) => Error::http(status.as_u16(), &body),
            Err(error) => error,
        };
        if error.is_transient() {
            *self.failed.lock() = Some((Instant::now(), error.clone()));
        }
        // The old token may still work for a minute.
        if refused.is_none() && error.is_transient() && now() < *expires_at { Ok(old) } else { Err(error) }
    }

    /// Sends an authorised request, once more with a renewed token after a 401.
    pub async fn send(self: &Arc<Self>, build: impl Fn(&Http) -> RequestBuilder) -> Result<Response> {
        let mut refused = None;
        loop {
            let credential = self.current(refused.as_deref()).await?;
            let response = http::send(authorize(build(&self.http), &credential)).await?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
            match credential {
                Credential::Bearer { access, .. } if refused.is_none() => refused = Some(access),
                _ => return Err(Error::SignInRequired),
            }
        }
    }

    /// The path of the live socket. A bearer login needs a fresh single-use ticket for every dial.
    pub async fn socket_path(self: &Arc<Self>) -> Result<String> {
        let encode = |secret: &str| utf8_percent_encode(secret, NON_ALPHANUMERIC).to_string();
        match self.current(None).await? {
            Credential::None => Ok("/api/ws".into()),
            Credential::Token(token) => Ok(format!("/api/ws?token={}", encode(&token))),
            Credential::Bearer { .. } => Ok(format!("/api/ws?ticket={}", encode(&self.ticket().await?))),
        }
    }

    async fn ticket(self: &Arc<Self>) -> Result<String> {
        let mut pauses = [250, 750].into_iter();
        loop {
            let error = match self.mint().await {
                Ok(ticket) => return Ok(ticket),
                Err(error) => error,
            };
            match pauses.next() {
                Some(pause) if error.is_transient() => tokio::time::sleep(Duration::from_millis(pause)).await,
                _ => return Err(error),
            }
        }
    }

    async fn mint(self: &Arc<Self>) -> Result<String> {
        let response = self.send(|http| http.request(Method::POST, "/api/auth/ws-ticket").body("")).await?;
        let (status, body) = http::read(response).await?;
        match body["ticket"].as_str() {
            Some(ticket) if status.is_success() => Ok(ticket.to_owned()),
            _ => Err(Error::http(status.as_u16(), &body)),
        }
    }

    /// Whether the credential still opens the REST side.
    pub async fn check(self: &Arc<Self>) -> Result<()> {
        let response = self.send(|http| http.request(Method::GET, "/api/auth/me")).await?;
        if response.status().is_success() { Ok(()) } else { Err(http::refused(response).await) }
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(expires_at: i64) -> Credential {
        bearer(&json!({"access_token":"AT-secret","refresh_token":"RT-secret","expires_at":expires_at,"provider":"basic","user_id":"me"}), None)
            .unwrap()
    }

    #[test]
    fn debug_output_has_no_secrets() {
        let shown = format!("{:?} {:?}", Credential::Token("T-secret".into()), login(5));
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("basic"));
    }

    #[test]
    fn a_refresh_keeps_what_the_answer_leaves_out() {
        let Credential::Bearer { access, refresh, provider, expires_at, .. } = login(5) else { panic!() };
        let old = Credential::Bearer {
            access,
            refresh,
            provider,
            expires_at,
            user: "me".into(),
            login_id: Some("L1".into()),
        };
        let fresh = bearer(&json!({"access_token":"A2","refresh_token":"R2","expires_at":9}), Some(&old)).unwrap();
        let expected = Credential::Bearer {
            access: "A2".into(),
            refresh: "R2".into(),
            provider: "basic".into(),
            expires_at: 9,
            user: "me".into(),
            login_id: Some("L1".into()),
        };
        assert_eq!(fresh, expected);
        assert!(bearer(&json!({"access_token":"A2","refresh_token":""}), Some(&old)).is_err());
    }

    #[test]
    fn renewal_time_depends_on_the_lifetime() {
        assert_eq!(refresh_time(1_000 + 43_200, 1_000), 1_000 + 43_140); // 12 h: a minute before the end
        assert_eq!(refresh_time(1_060, 1_000), 1_045); // 60 s: not at once
        assert_eq!(refresh_time(500, 1_000), i64::MAX); // wrong clock: wait for a 401
    }

    #[test]
    fn stale_credentials_are_noticed() {
        let http = || Http::new(&Endpoint::parse("127.0.0.1:1").unwrap()).unwrap();
        let expired = Keeper::new(http(), login(now() - 5), |_| {});
        assert!(expired.usable(None).is_none());
        let valid = Keeper::new(http(), login(now() + 3600), |_| {});
        assert!(valid.usable(None).is_some());
        assert!(valid.usable(Some("AT-secret")).is_none());
        assert!(valid.usable(Some("an older token")).is_some());
        let token = Keeper::new(http(), Credential::Token("T".into()), |_| {});
        assert!(token.usable(None).is_some() && token.usable(Some("T")).is_none());
    }

    #[test]
    fn only_the_own_redirect_gives_a_code() {
        let flow = Flow::new("http://127.0.0.1:5555/callback").unwrap();
        let url = |text: String| Url::parse(&text).unwrap();
        assert_eq!(
            flow.code(&url(format!("http://127.0.0.1:5555/callback?code=C&state={}", flow.state))),
            Some("C".into())
        );
        assert_eq!(flow.code(&url("http://127.0.0.1:5555/callback?code=C&state=other".into())), None);
        assert_eq!(flow.code(&url(format!("http://evil/callback?code=C&state={}", flow.state))), None);
        let path = flow.path("a b");
        assert!(
            path.contains("provider=a+b") && path.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A5555%2Fcallback")
        );
    }
}
