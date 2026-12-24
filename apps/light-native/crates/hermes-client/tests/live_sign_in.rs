//! Signing in to a gateway that enforces a login, and living with its short tokens.
mod live;

use hermes_client::api::{NewSession, Submit};
use hermes_client::model::{ApprovalChoice, Prompt, PromptKind};
use hermes_client::{Client, ClientEvent, ConnState, Credential, Endpoint, auth};
use live::{Backend, Events, Proxy, assert_continuous, backend, connect, is_end, pause, test};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::runtime::Handle;

const GATED: &str = "HLN_LIVE_GATED";

async fn sign_in(rt: &Handle, backend: &Backend, endpoint: &Endpoint) -> Credential {
    auth::sign_in_password(rt, endpoint, "basic", &backend.username, &backend.password).await.unwrap()
}

fn expires_at(credential: &Credential) -> i64 {
    match credential {
        Credential::Bearer { expires_at, .. } => *expires_at,
        other => panic!("{other:?}"),
    }
}

async fn wait_until(rt: &Handle, epoch: i64) {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    pause(rt, (epoch - now).max(0) as u64 * 1000).await;
}

/// A connected client, and its events after it came online.
async fn signed_in(rt: &Handle, backend: &Backend, endpoint: Endpoint) -> (Client, Events, Credential) {
    let credential = sign_in(rt, backend, &endpoint).await;
    let (client, mut events) = connect(rt, endpoint, credential.clone());
    events.online().await;
    (client, events, credential)
}

#[test]
fn password() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let endpoint = backend.endpoint();
        let probe = auth::probe(&rt, &endpoint).await.unwrap();
        assert!(probe.auth_required && probe.native_pkce && !probe.version.is_empty());
        assert_eq!((probe.providers[0].name.as_str(), probe.providers[0].supports_password), ("basic", true));

        let wrong = auth::sign_in_password(&rt, &endpoint, "basic", &backend.username, "wrong").await.unwrap_err();
        assert_eq!(wrong.reason(), "bad_credentials");
        let unknown = auth::sign_in_password(&rt, &endpoint, "nope", "a", "b").await.unwrap_err();
        assert_eq!(unknown.reason(), "http_404");

        let credential = sign_in(&rt, &backend, &endpoint).await;
        assert!(
            matches!(&credential, Credential::Bearer { user, provider, .. } if user == "tester" && provider == "basic")
        );
        let (version, _) = auth::test_connection(&rt, &endpoint, &credential).await.unwrap();
        assert_eq!(version, probe.version);
        let (client, mut events) = connect(&rt, endpoint.clone(), credential.clone());
        events.online().await;
        assert!(client.profiles().await.unwrap()[0].is_default);
        drop(client);

        auth::sign_out(&rt, &endpoint, &credential).await;
        let refused = auth::test_connection(&rt, &endpoint, &credential).await.unwrap_err();
        assert_eq!(refused.reason(), "sign_in_required", "signing out ends the login on the server");
    });
}

#[test]
fn tokens_are_renewed_before_and_after_they_expire() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let credential = sign_in(&rt, &backend, &proxy.endpoint()).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), credential.clone());
        let renewed = |event: ClientEvent| match event {
            ClientEvent::CredentialChanged(credential) => Some(credential),
            _ => None,
        };
        // Loaded from disk its lifetime is unknown, so a token this close to its end is renewed first.
        let first = events.until(20, renewed).await;
        assert_ne!(first, credential);
        events.online().await;
        client.profiles().await.unwrap();

        // Many requests at once after the end cause one renewal, and all succeed.
        wait_until(&rt, expires_at(&first) + 1).await;
        let all = futures::future::join_all((0..8).map(|_| client.get("/api/profiles"))).await;
        assert!(all.iter().all(Result::is_ok));
        let second = events.until(5, renewed).await;
        assert_ne!(second, first);

        // The next dial needs a ticket, which needs a renewed token.
        wait_until(&rt, expires_at(&second) + 1).await;
        proxy.cut();
        let (mut third, mut online) = (None, false);
        while third.is_none() || !online {
            match events.next(20).await {
                ClientEvent::CredentialChanged(credential) => {
                    assert!(third.replace(credential).is_none(), "renewed twice");
                }
                ClientEvent::State(state) => online = matches!(state, ConnState::Online { .. }),
                _ => {}
            }
        }
        client.call("gateway.ping", json!({})).await.unwrap();
    });
}

/// The web server arms a 5 s keep-alive timer after every answer. A socket opened on the connection of
/// the ticket request could inherit it and die, so an upgrade needs a connection of its own.
#[test]
fn a_new_socket_outlives_the_http_keep_alive() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        // The timer is a race, so several clients try their luck at once.
        let credential = sign_in(&rt, &backend, &proxy.endpoint()).await;
        let mut clients: Vec<_> = (0..12).map(|_| connect(&rt, proxy.endpoint(), credential.clone())).collect();
        for (_, events) in &mut clients {
            events.online().await;
        }
        pause(&rt, 7000).await;
        for (client, events) in &mut clients {
            assert!(matches!(client.state(), ConnState::Online { .. }));
            for event in events.waiting() {
                assert!(!matches!(event, ClientEvent::State(_)), "the connection did not last: {event:?}");
            }
        }
        let heads = proxy.heads.lock();
        let upgrades: Vec<_> = heads.iter().filter(|(head, _)| head.starts_with("GET /api/ws?")).collect();
        assert_eq!(upgrades.len(), 12);
        assert!(upgrades.iter().all(|(_, first)| *first), "an upgrade shared a connection");
    });
}

#[test]
fn a_dead_login_asks_for_a_new_one() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let dead = Credential::Bearer {
            access: "nonsense".into(),
            refresh: "nonsense".into(),
            provider: "basic".into(),
            expires_at: i64::MAX,
            user: "tester".into(),
            login_id: None,
        };
        let (client, mut events) = connect(&rt, backend.endpoint(), dead);
        events.until(20, |e| matches!(e, ClientEvent::State(ConnState::SignInRequired)).then_some(())).await;
        assert_eq!(client.last_error().unwrap().reason(), "sign_in_required");
        assert_eq!(client.call("gateway.ping", json!({})).await.unwrap_err().reason(), "sign_in_required");
    });
}

/// Plays the browser: the login page's form, then the redirect to the loopback address.
async fn browse(url: String, user: String, password: String) {
    let browser = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
    let base = url.split("/auth/native").next().unwrap().to_owned();
    // The test gateway's public name does not exist, so stay on this host.
    let page = browser.get(format!("{url}&public_host_hop=1")).send().await.unwrap();
    let cookie = page.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let form = json!({"provider": "basic", "username": user, "password": password}).to_string();
    let login = browser.post(format!("{base}/auth/password-login")).header("Cookie", cookie);
    let login = login.header("Content-Type", "application/json").body(form).send().await.unwrap();
    let next: Value = serde_json::from_slice(&login.bytes().await.unwrap()).unwrap();
    let next = next["next"].as_str().unwrap();
    let foreign = next.replace("state=", "state=x");
    assert_eq!(browser.get(foreign).send().await.unwrap().status(), 400);
    assert_eq!(browser.get(next.replace("/callback", "/favicon.ico")).send().await.unwrap().status(), 404);
    let done = browser.get(next).send().await.unwrap();
    assert!(String::from_utf8_lossy(&done.bytes().await.unwrap()).contains("You are signed in"));
}

#[test]
fn system_browser() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let (user, password, spawner) = (backend.username.clone(), backend.password.clone(), rt.clone());
        let open = move |url: &str| drop(spawner.spawn(browse(url.to_owned(), user, password)));
        let credential = auth::sign_in_browser(&rt, &backend.endpoint(), "basic", open).await.unwrap();
        assert!(matches!(credential, Credential::Bearer { .. }));

        // Dropping the future frees the port at once.
        let (tell, told) = std::sync::mpsc::channel();
        let endpoint = backend.endpoint();
        let waiting = auth::sign_in_browser(&rt, &endpoint, "basic", move |url| drop(tell.send(url.to_owned())));
        futures::future::select(Box::pin(waiting), Box::pin(pause(&rt, 500))).await;
        let url = url::Url::parse(&told.recv().unwrap()).unwrap();
        let redirect = url.query_pairs().find(|(name, _)| name == "redirect_uri").unwrap().1.into_owned();
        pause(&rt, 100).await;
        let port = url::Url::parse(&redirect).unwrap().port().unwrap();
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    });
}

#[test]
#[expect(deprecated, reason = "as in the client: ring is the crypto library of the app")]
fn own_certificates_and_proxy_headers() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let own = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(own.signing_key.serialize_der()).unwrap();
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let tls = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![own.cert.der().clone()], key)
            .unwrap();
        let proxy = Proxy::start(&rt, backend.address(), Some(Arc::new(tls))).await;
        let headers = vec![("CF-Access-Client-Id".to_owned(), "id.access".to_owned())];
        let mut endpoint =
            Endpoint::parse(&format!("https://{}", proxy.address)).unwrap().with_headers(headers).unwrap();

        let refused = auth::probe(&rt, &endpoint).await.unwrap_err();
        assert_eq!(refused.reason(), "tls", "{refused}");
        endpoint.accept_invalid_certs = true;
        let (client, ..) = signed_in(&rt, &backend, endpoint).await;
        client.profiles().await.unwrap();

        let heads = proxy.heads.lock();
        assert!(heads.iter().any(|(head, _)| head.starts_with("GET /api/ws?ticket=")));
        assert!(heads.iter().all(|(head, _)| { head.to_lowercase().contains("cf-access-client-id: id.access") }));
        let socket = heads.iter().find(|(head, _)| head.starts_with("GET /api/ws")).unwrap().0.to_lowercase();
        assert!(!socket.contains("authorization") && !socket.contains("origin") && !socket.contains("cookie"));
    });
}

#[test]
fn approvals_survive_a_reconnect() {
    let Some(backend) = backend(GATED) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events, _) = signed_in(&rt, &backend, proxy.endpoint()).await;
        let opened = client.create(NewSession::new("default")).await.unwrap();
        let key = opened.key;
        let call = json!({"command": "rm -rf /tmp/hln-net-nothing-here"});
        client.submit(&key, Submit::new(format!("CALL(terminal)[{call}]"))).await.unwrap();
        let mut turn = Vec::new();
        let mut collect = |event: ClientEvent| {
            let ClientEvent::Session { event, .. } = event else {
                return None;
            };
            turn.push(event.clone());
            (event["type"] == "approval.request" || is_end(&event)).then_some(event)
        };
        let request = events.until(20, &mut collect).await["payload"].take();
        let prompt = Prompt {
            id: request["prompt_id"].as_str().unwrap().to_owned(),
            kind: PromptKind::Approval { command: String::new(), description: String::new(), choices: vec![] },
            raw: request,
        };
        let waiting = client.active_list("default").await.unwrap();
        assert_eq!(waiting.get(&key), Some(&hermes_client::model::Activity::Waiting));

        // Answering while the connection is down works too.
        proxy.cut();
        client.answer_approval(&key, &prompt, ApprovalChoice::Deny).await.unwrap();
        client.answer_approval(&key, &prompt, ApprovalChoice::Deny).await.unwrap();
        assert!(is_end(&events.until(20, &mut collect).await));
        assert_continuous(&turn, opened.last_seq);
        assert!(turn.iter().any(|e| e["type"] == "approval.settled"));
        client.delete(&key).await.unwrap();
    });
}
