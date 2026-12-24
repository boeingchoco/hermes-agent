//! Losing the connection in every way a PC loses one, with a turn running.
mod live;

use hermes_client::api::{NewSession, Submit};
use hermes_client::{ClientEvent, ConnState, Credential};
use live::{Proxy, ask, assert_continuous, backend, connect, deltas, is_end, pause, test};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;

const TOKEN: &str = "HLN_LIVE";

fn chat_event(event: ClientEvent) -> Option<Value> {
    match event {
        ClientEvent::Session { event, .. } => Some(event),
        ClientEvent::Resync { .. } => panic!("the position was lost"),
        _ => None,
    }
}

#[test]
fn cuts_in_the_middle_of_a_turn_lose_and_repeat_nothing() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), backend.credential());
        let opened = client.create(NewSession::new("default")).await.unwrap();
        client.submit(&opened.key, Submit::new("SLOW")).await.unwrap();

        let (mut turn, mut drops) = (Vec::new(), 0);
        while !turn.last().is_some_and(is_end) {
            turn.push(events.until(30, chat_event).await);
            if [30, 90, 150].contains(&turn.len()) {
                drops += 1;
                proxy.cut();
                if drops == 2 {
                    // Long enough for a few failed attempts.
                    proxy.refuse(true);
                    pause(&rt, 1500).await;
                    assert!(!matches!(client.state(), ConnState::Online { .. }));
                    proxy.refuse(false);
                }
            }
        }
        assert_eq!(drops, 3);
        assert_continuous(&turn, opened.last_seq);
        let end = &turn.last().unwrap()["payload"];
        assert_eq!(end["outcome"], "completed");
        assert_eq!(deltas(&turn).trim_end(), end["text"].as_str().unwrap().trim_end());

        // The chat is still subscribed after all that.
        client.submit(&opened.key, Submit::new("안녕")).await.unwrap();
        let last = turn.last().unwrap()["seq"].as_u64().unwrap();
        assert_continuous(&events.turn(&opened.key).await, last);
        client.delete(&opened.key).await.unwrap();
    });
}

#[test]
fn requests_wait_for_the_connection() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), backend.credential());
        let key = client.create(NewSession::new("default")).await.unwrap().key;

        proxy.refuse(true);
        proxy.cut();
        events.until(20, |e| matches!(e, ClientEvent::State(ConnState::Offline { .. })).then_some(())).await;
        let short = client.call_within("gateway.ping", json!({}), std::time::Duration::from_millis(300));
        assert_eq!(short.await.unwrap_err().reason(), "offline");

        // The prompt is accepted here, travels when the connection is back, and runs once.
        let submit = client.submit(&key, Submit::new("오프라인에서 보낸 말"));
        let back = async {
            pause(&rt, 1000).await;
            proxy.refuse(false);
            client.reconnect_now();
        };
        let (receipt, ()) = futures::join!(submit, back);
        receipt.unwrap();
        assert_eq!(events.turn(&key).await.pop().unwrap()["payload"]["outcome"], "completed");
        assert_eq!(client.messages(&key, None).await.unwrap().rows.len(), 2);

        // The answer of a submit gets lost: the client asks again by itself with the same id.
        let submit = Submit::new("답이 사라진 말");
        proxy.freeze(true);
        let lost = client.submit(&key, submit);
        let heal = async {
            pause(&rt, 500).await;
            proxy.cut();
            proxy.freeze(false);
        };
        let (receipt, ()) = futures::join!(lost, heal);
        receipt.unwrap();
        events.turn(&key).await;
        assert_eq!(client.messages(&key, None).await.unwrap().rows.len(), 4);
        client.delete(&key).await.unwrap();
    });
}

#[test]
fn a_silent_connection_is_noticed_when_asked() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), backend.credential());
        events.online().await;
        // A healthy socket survives the question.
        client.reconnect_now();
        pause(&rt, 6000).await;
        assert!(matches!(client.state(), ConnState::Online { .. }));

        proxy.freeze(true);
        client.reconnect_now();
        events.until(12, |e| matches!(e, ClientEvent::State(ConnState::Offline { .. })).then_some(())).await;
        proxy.freeze(false);
        events.online().await;
    });
}

#[test]
fn an_answer_on_a_dead_socket_is_not_taken_for_given() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), backend.credential());
        let request = |event: ClientEvent| match event {
            ClientEvent::ServerRequest { id, method, .. } if method == "clarify" => Some(id),
            _ => None,
        };
        let call = json!({"questions": [{"question": "언어는?", "choices": ["Rust", "Python"]}]});
        let answer = || json!({"answers": {"q0": "Rust"}, "outcome": "submitted"});

        // It never gets there: the caller hears of it, and the question comes back.
        let key = ask(&client, &format!("CALL(clarify)[{call}]")).await;
        let id = events.until(20, request).await;
        proxy.lose(true);
        let sent = client.answer_server_request(&id, answer());
        let heal = async {
            pause(&rt, 500).await;
            proxy.cut();
            proxy.lose(false);
        };
        let (sent, ()) = futures::join!(sent, heal);
        assert_eq!(sent.unwrap_err().reason(), "connection_lost");
        assert_eq!(events.until(20, request).await, id);

        // It gets there and only the confirmation is lost: that is a success.
        proxy.freeze(true);
        let sent = client.answer_server_request(&id, answer());
        let heal = async {
            pause(&rt, 500).await;
            proxy.cut();
            proxy.freeze(false);
        };
        let (sent, ()) = futures::join!(sent, heal);
        sent.unwrap();
        assert_eq!(events.turn(&key).await.pop().unwrap()["payload"]["outcome"], "completed");
        client.delete(&key).await.unwrap();
    });
}

#[test]
fn a_large_file_on_a_slow_line_does_not_end_the_connection() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let proxy = Proxy::start(&rt, backend.address(), None).await;
        let (client, mut events) = connect(&rt, proxy.endpoint(), backend.credential());
        let key = client.create(NewSession::new("default")).await.unwrap().key;
        events.waiting();
        // 16 MB on the wire: 20 seconds.
        proxy.throttle(800_000);
        let upload = client.upload(&key, "큰 파일.bin", "application/octet-stream", vec![7; 12 << 20]);
        let looks = async {
            for _ in 0..8 {
                // The window comes to the front.
                pause(&rt, 2000).await;
                client.reconnect_now();
            }
        };
        let (file, ()) = futures::join!(upload, looks);
        file.unwrap();
        assert!(!events.waiting().iter().any(|e| matches!(e, ClientEvent::State(_))), "the socket was replaced");
        proxy.throttle(0);
        client.delete(&key).await.unwrap();
    });
}

#[test]
fn dropping_the_client_closes_the_socket() {
    let Some(backend) = backend(TOKEN) else {
        return;
    };
    test(async |rt| {
        let (client, stream) =
            hermes_client::Client::connect(rt.clone(), backend.endpoint(), backend.credential(), |_| {});
        client.call("gateway.ping", json!({})).await.unwrap();
        let second = client.clone();
        drop(client);
        second.call("gateway.ping", json!({})).await.unwrap();
        drop(second);
        // The stream ends when the connection task is gone.
        let rest: Vec<ClientEvent> = futures::StreamExt::collect(stream).await;
        assert!(!rest.iter().any(|e| matches!(e, ClientEvent::State(ConnState::Offline { .. }))));

        // Also while nothing answers.
        let nobody = hermes_client::Endpoint::parse("127.0.0.1:1").unwrap();
        let (client, stream) = hermes_client::Client::connect(rt, nobody, Credential::None, |_| {});
        assert_eq!(client.get("/api/health").await.unwrap_err().reason(), "unreachable");
        drop(client);
        let _: Vec<ClientEvent> = futures::StreamExt::collect(stream).await;
    });
}

/// `HLN_RESTART` is a shell command that kills the gateway behind `HLN_LIVE` and starts it again.
#[test]
fn a_gateway_crash_gives_a_fresh_snapshot() {
    let (Some(backend), Ok(restart)) = (backend(TOKEN), std::env::var("HLN_RESTART")) else {
        return;
    };
    test(async |rt| {
        let (client, mut events) = connect(&rt, backend.endpoint(), backend.credential());
        let running = client.create(NewSession::new("default")).await.unwrap().key;
        let idle = client.create(NewSession::new("default")).await.unwrap().key;
        client.submit(&idle, Submit::new("안녕")).await.unwrap();
        events.turn(&idle).await;
        client.submit(&running, Submit::new("SLOW")).await.unwrap();
        events.until(20, |e| chat_event(e).filter(|e| e["type"] == "message.delta")).await;

        let command = move || Command::new("sh").args(["-c", &restart]).status();
        assert!(rt.spawn_blocking(command).await.unwrap().unwrap().success());
        client.reconnect_now();
        let mut fresh = HashMap::new();
        // After several crashes in a row the server makes everybody wait.
        while fresh.len() < 2 {
            let (key, snapshot) = events
                .until(60, |event| match event {
                    ClientEvent::Resync { key, snapshot, .. } => Some((key, snapshot)),
                    ClientEvent::Session { event, .. } if is_end(&event) => {
                        panic!("nobody ended this turn")
                    }
                    _ => None,
                })
                .await;
            assert!(fresh.insert(key, snapshot).is_none(), "one snapshot for each chat");
        }
        assert!(fresh[&idle]["pending"].as_array().unwrap().is_empty());
        let lost = &fresh[&running]["pending"][0];
        assert_eq!((&lost["status"], &lost["text"]), (&json!("unknown"), &json!("SLOW")));

        // The user gives the lost turn up; then both chats go on.
        let (id, generation) = (lost["admission_id"].as_str().unwrap(), lost["execution_generation"].as_i64().unwrap());
        client.discard_lost(&running, id, generation).await.unwrap();
        for key in [&running, &idle] {
            client.submit(key, Submit::new("안녕")).await.unwrap();
            let turn = events.turn(key).await;
            assert_eq!(turn.last().unwrap()["payload"]["outcome"], "completed");
            assert_continuous(&turn, turn[0]["seq"].as_u64().unwrap() - 1);
            client.delete(key).await.unwrap();
        }
    });
}
