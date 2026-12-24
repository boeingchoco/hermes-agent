use hermes_client::{model::*, transcript::Transcript};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

#[derive(Default)]
struct Shadow {
    transcript: Transcript,
    rows: Vec<Row>,
}

fn buffer(kind: &mut RowKind) -> &mut String {
    match kind {
        RowKind::Reasoning { text, .. } | RowKind::Text { markdown: text, .. } => text,
        _ => panic!("Append targeted a non-text row"),
    }
}

impl Shadow {
    fn check(&mut self, changes: &[Change]) {
        let after = self.transcript.rows();
        for change in changes {
            match *change {
                Change::Reset => self.rows = after.to_vec(),
                Change::Remove { index, count } => {
                    self.rows.drain(index..index + count);
                }
                Change::Update { index } => {
                    assert_eq!(self.rows[index].id, after[index].id);
                    self.rows[index] = after[index].clone();
                }
                Change::Insert { index, count } => {
                    let mut inserted = after[index..index + count].to_vec();
                    // Insert creates an empty streaming row. The same batch
                    // carries the first chunk in its own Append.
                    for c in changes {
                        if let Change::Append { index: i, .. } = c
                            && (index..index + count).contains(i)
                        {
                            buffer(&mut inserted[*i - index].kind).clear();
                        }
                    }
                    self.rows.splice(index..index, inserted);
                }
                Change::Append { index, ref text } => buffer(&mut self.rows[index].kind).push_str(text),
            }
        }
        assert_eq!(self.rows, after);
        assert_eq!(self.rows.iter().map(|r| r.id).collect::<HashSet<_>>().len(), after.len());
    }
    fn apply(&mut self, e: &Value) -> Vec<Change> {
        let changes = self.transcript.apply(e);
        if matches!(e["type"].as_str(), Some("message.delta" | "reasoning.delta")) && !changes.is_empty() {
            assert!(matches!(
                changes.as_slice(),
                [Change::Append { .. }] | [Change::Insert { count: 1, .. }, Change::Append { .. }]
            ));
        }
        self.check(&changes);
        changes
    }
    fn load(&mut self, rows: Vec<Value>, snapshot: &Value, replay: &[Value]) {
        let changes = self.transcript.load(rows, snapshot, replay);
        assert_eq!(changes, [Change::Reset]);
        self.check(&changes);
    }
    fn reconcile(&mut self, rows: Vec<Value>) -> Vec<Change> {
        let changes = self.transcript.reconcile(rows.clone());
        self.check(&changes);
        let again = self.transcript.reconcile(rows);
        assert!(again.is_empty(), "second reconcile: {again:?}");
        self.check(&again);
        changes
    }
    fn texts(&self) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(|r| match &r.kind {
                RowKind::Text { markdown, .. } => Some(markdown.as_str()),
                _ => None,
            })
            .collect()
    }
    fn tools(&self) -> Vec<&ToolRow> {
        self.rows
            .iter()
            .filter_map(|r| match &r.kind {
                RowKind::Tool(t) => Some(t.as_ref()),
                _ => None,
            })
            .collect()
    }
}

fn fixture(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(format!("{name}.jsonl"));
    fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn page(name: &str, line: usize) -> Vec<Value> {
    fixture(name)[line - 1]["body"]["messages"].as_array().unwrap().clone()
}

fn event(line: &Value) -> Option<&Value> {
    if line["dir"] != "in" {
        return None;
    }
    let frame = &line["frame"];
    match frame["method"].as_str()? {
        "event" => Some(&frame["params"]),
        _ => Some(frame),
    }
}

fn replay(name: &str) -> Shadow {
    let mut s = Shadow::default();
    for e in fixture(name).iter().filter_map(event) {
        s.apply(e);
    }
    s
}

#[test]
fn every_fixture_reproduces_rows_after_every_event() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let name = path.file_stem().unwrap().to_str().unwrap();
        let mut sessions = HashMap::<(String, String), Shadow>::new();
        for line in fixture(name) {
            if let Some(messages) = line["body"]["messages"].as_array() {
                let mut s = Shadow::default();
                s.load(messages.clone(), &Value::Null, &[]);
                assert!(s.reconcile(messages.clone()).is_empty());
            }
            let frame = &line["frame"];
            let result = &frame["result"];
            let conn = line["conn"].as_str().unwrap_or_default();
            let mut feed = |e: &Value| {
                let sid = e["session_id"].as_str().or_else(|| e["params"]["session_id"].as_str()).unwrap_or_default();
                sessions.entry((conn.into(), sid.into())).or_default().apply(e);
            };
            if let Some(e) = event(&line) {
                feed(e);
            }
            if let Some(events) = result["events"].as_array() {
                for e in events {
                    feed(e);
                }
            }
            if let Some(snapshot) = result["session_id"].as_str()
                && result["running"].is_boolean()
            {
                sessions.entry((conn.into(), snapshot.into())).or_default().load(vec![], result, &[]);
            }
        }
    }
}

#[test]
fn stored_tools_and_page_boundaries() {
    let mut s = Shadow::default();
    s.load(page("transcript-basic", 2), &Value::Null, &[]);
    let tools = s.tools();
    assert_eq!(tools.len(), 8);
    assert!(matches!(&tools[0].detail,ToolDetail::Terminal{output,..} if output.contains("done")));
    assert!(matches!(&tools[1].detail,ToolDetail::Code{text,..} if text.starts_with("# notes\nline two")));
    assert!(matches!(&tools[2].detail,ToolDetail::Todos(t) if t.len()==3));
    assert_eq!(tools[2].name, "todo_list");
    assert!(matches!(&tools[3].detail,ToolDetail::Code{text,..} if text.contains("world")));
    assert!(matches!(&tools[4].detail,ToolDetail::Diff(d) if d.contains("+세계")));
    assert!(matches!(&tools[5].detail,ToolDetail::Text(t) if t.contains("notes.md:2")));
    assert_eq!(tools[6].status, ToolStatus::Ok);
    assert_eq!(tools[7].status, ToolStatus::Neutral);
    assert!(tools.iter().all(|t| !t.summary.is_empty() && !t.summary.contains('\n')));
    let mut paged = Shadow::default();
    for i in 1..=5 {
        let changes = paged.transcript.prepend(page("transcript-page-split", i));
        paged.check(&changes);
    }
    assert_eq!(paged.rows.len(), s.rows.len());
    for (a, b) in paged.rows.iter().zip(&s.rows) {
        assert_eq!(a.kind, b.kind);
        assert_eq!(a.stored_id, b.stored_id);
    }
}

#[test]
fn stored_kinds_and_attachments() {
    let mut s = Shadow::default();
    s.load(page("transcript-kinds", 4), &Value::Null, &[]);
    assert!(matches!(&s.rows[0].kind,RowKind::User(u) if u.attachments[0].reference.starts_with("data:image")));
    assert!(matches!(&s.rows[1].kind, RowKind::Reasoning { .. }));
    assert!(matches!(&s.tools()[0].detail,ToolDetail::Code{text,..} if text=="x"));
    assert!(matches!(&s.tools()[1].detail,ToolDetail::Text(text) if text.contains("HBM4")));
    assert!(matches!(&s.tools()[2].detail,ToolDetail::Terminal{output,..} if output=="고아 결과"));
    assert_eq!(s.texts(), ["결과야", "파트로 된 답"]);
    s.load(page("transcript-special", 4), &Value::Null, &[]);
    assert!(matches!(&s.rows[0].kind,RowKind::User(u) if u.attachments[0].image && u.text=="이 그림을 봐줘"));
    assert!(
        matches!(&s.rows[2].kind,RowKind::User(u) if u.attachments[0].name=="notes.md" && u.text=="파일을 요약해줘")
    );
    s.load(page("transcript-special", 1), &Value::Null, &[]);
    assert!(matches!(&s.tools()[0].detail,ToolDetail::Text(text) if text.contains("B안")));
    s.load(page("transcript-special", 5), &Value::Null, &[]);
    assert!(matches!(&s.tools()[0].detail,ToolDetail::Text(text) if text.contains("deleg_")));
    assert!(s.rows.iter().any(|r| matches!(&r.kind,RowKind::Notice{body:Some(s),..} if !s.contains("BATCH COMPLETE"))));
    s.load(page("transcript-special", 2), &Value::Null, &[]);
    assert!(s.rows.iter().any(|r| r.kind == RowKind::Stopped));
    s.load(page("transcript-steer", 1), &Value::Null, &[]);
    assert!(s.rows.iter().any(|r| matches!(&r.kind,RowKind::User(u) if u.steer && !u.text.contains("OUT-OF-BAND"))));
    s.load(page("transcript-compacted", 1), &Value::Null, &[]);
    assert_eq!(s.rows.len(), 14);
    assert_eq!(s.rows[3].stored_id, Some(820));
    s.load(page("transcript-basic", 4), &Value::Null, &[]);
    assert!(matches!(&s.rows[1].kind,RowKind::Error(e) if !e.retryable && e.message.contains("401")));
}

#[test]
fn live_turns() {
    let s = replay("turn-tools-2");
    assert_eq!(s.texts(), ["도구를 실행할게.", "도구를 실행할게.", "도구 실행이 끝났어."]);
    assert_eq!(s.tools().len(), 2);
    assert_eq!(s.transcript.usage().input, 3600);
    assert!(!s.transcript.running());
    assert_eq!(s.transcript.info().model.as_deref(), Some("mock-model"));
    let s = replay("turn-think");
    let reasoning = fixture("turn-think")
        .iter()
        .filter_map(event)
        .find(|e| e["type"] == "message.complete")
        .unwrap()["payload"]["reasoning"]
        .clone();
    assert!(matches!(&s.rows[1].kind,RowKind::Reasoning{text,streaming:false} if reasoning==*text));
    assert_eq!(s.rows.len(), 3);
    assert!(matches!(&replay("turn-fail").rows[1].kind,RowKind::Error(e) if !e.retryable && e.provider.is_some()));
    assert_eq!(replay("turn-slow-steer").texts().len(), 2);
    assert_eq!(replay("turn-slow-queue").texts().len(), 2);
    assert!(replay("turn-slow-interrupt").rows.iter().any(|r| r.kind == RowKind::Stopped));
    assert_eq!(replay("tool-todo").transcript.todos()[0].status, "completed");
    assert!(
        replay("subagent")
            .rows
            .iter()
            .any(|r| matches!(&r.kind,RowKind::Notice{title,..} if title.contains("Subagent")))
    );
}

#[test]
fn remote_answers_and_restore() {
    for name in ["approval-once", "clarify-event-choice", "clarify-batch-lock", "prompt-secret", "prompt-sudo-skipped"]
    {
        let mut s = Shadow::default();
        let mut opened = false;
        let mut settled = false;
        for e in fixture(name).iter().filter_map(event) {
            s.apply(e);
            if let Some(card) = s.transcript.prompts().first() {
                opened = true;
                match &card.kind {
                    PromptKind::Approval { choices, .. } => assert_eq!(choices.len(), 4),
                    PromptKind::Clarify { questions } => assert!(!questions.is_empty()),
                    PromptKind::Secret { title, .. } => assert!(!title.is_empty()),
                    _ => panic!(),
                }
            }
            if matches!(e["type"].as_str(), Some("approval.settled" | "clarify.settled" | "request.cancel")) {
                assert!(s.transcript.prompts().is_empty());
                settled = true;
            }
        }
        assert!(opened && settled, "{name}");
    }
    for name in ["approval-restore-two-clients", "clarify-batch-lock"] {
        let lines = fixture(name);
        let snapshot = lines
            .iter()
            .map(|v| &v["frame"]["result"])
            .find(|r| r["prompts"][0].is_object() || r["open_requests"][0].is_object())
            .unwrap();
        let mut s = Shadow::default();
        s.load(vec![], snapshot, &[]);
        assert_eq!(s.transcript.prompts().len(), 1);
    }
}

#[test]
fn attach_midturn_and_replayed_overlap() {
    let lines = fixture("session-attach-midturn");
    let snapshot = lines.iter().map(|v| &v["frame"]["result"]).find(|r| r["running"] == true).unwrap();
    let replay = lines.iter().find_map(|v| v["frame"]["result"]["events"].as_array()).unwrap();
    let mut s = Shadow::default();
    s.load(vec![], snapshot, replay);
    assert_eq!(s.texts().len(), 1);
    assert!(!s.texts()[0].starts_with('…'));
    for e in replay {
        assert!(s.apply(e).is_empty());
    }
}

fn e(kind: &str, p: Value) -> Value {
    json!({"type":kind,"payload":p})
}
#[test]
fn utf16_gap_overlap_segments_and_completion() {
    let mut s = Shadow::default();
    s.apply(&e("message.start", json!({"turn_id":"a"})));
    for (offset, text) in [(0, "a😄"), (1, "😄x"), (2, "😄"), (0, "a"), (6, "z")] {
        s.apply(&e("message.delta", json!({"segment":0,"offset":offset,"text":text})));
    }
    assert_eq!(s.texts(), ["a😄x…z"]);
    s.apply(&e("message.complete", json!({"outcome":"completed","text":"a😄xyz!"})));
    assert_eq!(s.texts(), ["a😄xyz!"]);
    assert!(s.apply(&e("message.delta", json!({"text":"late"}))).is_empty());
}

#[test]
fn large_transcript_and_reconcile() {
    let mut s = Shadow::default();
    s.load((1..=10000).map(|i| json!({"role":"assistant","id":i,"content":"text"})).collect(), &Value::Null, &[]);
    let changes = s.transcript.local_send("abc", "question", vec![]);
    s.check(&changes);
    s.apply(&e(
        "session.info",
        json!({"running":true,"pending":[{"input_id":"abc","status":"started","text":"question"}]}),
    ));
    s.apply(&e("message.start", json!({"turn_id":"a"})));
    for chunk in ["first", "second", "third"] {
        let changes = s.apply(&e("message.delta", json!({"text":chunk})));
        assert_eq!(changes.last(), Some(&Change::Append { index: 10001, text: chunk.into() }));
    }
    s.apply(&e("message.complete", json!({"outcome":"completed","text":"firstsecondthird"})));
    let newest = vec![
        json!({"role":"user","display_metadata":{"submission_id":"abc"},"content":"question","id":10001,"message_uid":"u"}),
        json!({"role":"assistant","content":"firstsecondthird","timestamp":42,"id":10002,"message_uid":"a"}),
    ];
    let before = s.rows.clone();
    assert!(s.reconcile(newest.clone()).is_empty());
    assert_eq!(before, s.rows);
    let mut revised = newest;
    revised[1]["content"] = json!("replacement");
    assert_eq!(s.reconcile(revised), [Change::Update { index: 10001 }]);
    assert_eq!(s.rows[10001].id, before[10001].id);
}

#[test]
fn shuffled_duplicate_malformed_and_extreme_inputs() {
    let mut seed = 7701u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed as usize
    };
    let mut events: Vec<_> = fixture("turn-tools-2").iter().filter_map(event).cloned().collect();
    for v in [Value::Null, json!(false), json!(-1), json!(u64::MAX), json!(["x"]), json!({"text":1})] {
        events.push(e("message.delta", json!({"text":"😄X","offset":v,"segment":v})));
        events.push(e("message.delta", json!({"text":"test","offset":v})));
        events.push(e("message.interim", json!({"text":"","segment":v})));
        events.push(e("tool.complete", v.clone()));
        events.push(e("anything", v));
    }
    for event in &mut events {
        if let Some(o) = event.as_object_mut() {
            o.remove("seq");
        }
    }
    let mut s = Shadow::default();
    for round in 0..50 {
        s.load(vec![], &Value::Null, &[]);
        for i in 0..events.len() {
            let j = next() % events.len();
            events.swap(i, j);
        }
        for event in &events {
            s.apply(event);
            if next() % 3 == 0 {
                s.apply(event);
            }
        }
        let mut rows = page("transcript-basic", 2);
        for i in 0..rows.len() {
            let j = next() % rows.len();
            rows.swap(i, j);
        }
        rows.push(rows[0].clone());
        rows.push(json!({"role":"assistant","tool_calls":[null,1,{}],"id":round+1000}));
        s.reconcile(rows);
    }
}

#[test]
fn tool_reconcile_keeps_streamed_ids_and_only_inserts_new_commentary() {
    let mut s = Shadow::default();
    s.apply(&e("message.start", json!({"turn_id":"first"})));
    s.apply(&e("message.delta", json!({"text":"looking"})));
    s.apply(&e("tool.start", json!({"tool_id":"c","name":"terminal","context":"pwd","args":{"command":"pwd"}})));
    s.apply(&e(
        "tool.complete",
        json!({"tool_id":"c","result":"{\"output\":\"/tmp\",\"exit_code\":0}","duration_s":0.1}),
    ));
    s.apply(&e("message.delta", json!({"text":"done","segment":1,"offset":0})));
    s.apply(&e("message.complete", json!({"text":"done","outcome":"completed"})));
    let answer = s.rows[2].id;
    let mut rows = vec![
        json!({"role":"assistant","id":1,"message_uid":"a","content":"looking","tool_calls":[{"id":"c","function":{"name":"terminal","arguments":"{\"command\":\"pwd\"}"}}]}),
        json!({"role":"tool","tool_call_id":"c","id":2,"message_uid":"b","content":{"output":"/tmp","exit_code":0}}),
        json!({"role":"assistant","content":"done","id":3,"message_uid":"c"}),
    ];
    assert!(s.reconcile(rows.clone()).is_empty());
    assert_eq!(s.transcript.stored_id(s.rows[1].id), Some(2));
    rows[2]["id"] = json!(71);
    assert!(s.reconcile(rows.clone()).is_empty());
    assert_eq!(s.transcript.stored_id(answer), Some(71));
    rows[2]["display_reasoning"] = json!("checking");
    assert_eq!(s.reconcile(rows), [Change::Insert { index: 2, count: 1 }]);
    assert_eq!(s.rows[3].id, answer);
}

#[test]
fn local_retry_queue_cancel_and_interrupt() {
    let mut s = Shadow::default();
    let changes = s.transcript.local_send("a", "first", vec![]);
    s.check(&changes);
    let changes = s.transcript.local_failed("a", "offline");
    s.check(&changes);
    assert!(matches!(&s.rows[0].kind,RowKind::User(u) if matches!(u.delivery,Delivery::Failed(_))));
    let changes = s.transcript.local_send("a", "first", vec![]);
    s.check(&changes);
    s.apply(
        &json!({"type":"message.start","execution_generation":4,"admission_id":"running","payload":{"turn_id":"a"}}),
    );
    s.apply(&e(
        "session.info",
        json!({"running":true,"pending":[
            {"status":"started","admission_id":"running","input_id":"a","text":"first"},
            {"status":"queued","admission_id":"next","input_id":"b","text":"second"},
            {"status":"queued","automation":true,"input_id":"auto","text":"hidden"}
        ]}),
    ));
    assert_eq!(s.rows.len(), 2);
    s.apply(&e("message.complete", json!({"outcome":"cancelled","admission_id":"next"})));
    assert_eq!(s.rows.len(), 1);
    s.apply(&e("message.complete", json!({"outcome":"completed","admission_id":"wrong","text":"oops"})));
    assert!(s.transcript.running());
    s.apply(&e("message.interim", json!({"segment":0,"already_streamed":false,"text":"working"})));
    s.apply(&e("tool.start", json!({"name":"terminal","tool_id":"x","args":{"command":"pwd"}})));
    s.transcript.set_stopping(true);
    assert!(s.apply(&e("message.delta", json!({"text":"late"}))).is_empty());
    s.apply(&e(
        "message.complete",
        json!({"status":"interrupted","outcome":"cancelled","admission_id":"running","text":""}),
    ));
    assert_eq!(s.tools()[0].status, ToolStatus::Neutral);
    assert_eq!(s.rows.last().unwrap().kind, RowKind::Stopped);
    assert_eq!(s.texts(), ["working"]);
    let q = replay("queue-edit-cancel-hold");
    assert!(matches!(q.rows[2].kind, RowKind::Stopped));
    assert!(matches!(&q.rows[3].kind,RowKind::User(u) if u.delivery==Delivery::Sent));
}

#[test]
fn hidden_data_repeated_tools_and_partial_inventory() {
    let mut s = Shadow::default();
    let rows = vec![
        json!({"role":"assistant","content":"no","display_metadata":"{\"model_only\":true}"}),
        json!({"role":"user","display_kind":"hidden","content":"no"}),
        json!({"role":"user","content":"@file:folder/a.txt\n\nask\nMEDIA:/a.png\n--- Context Warnings ---\nno"}),
        json!({"role":"assistant","reasoning_details":"[{\"text\":\"once\"}]","tool_calls":[
            {"id":"x","function":{"name":"terminal"}},{"id":"x","function":{"name":"terminal"}},{"function":{"name":"memory"}}]}),
        json!({"role":"tool","tool_call_id":"x","content":{"exit_code":1,"output":""}}),
        json!({"role":"tool","tool_call_id":"x","content":"raw text"}),
        json!({"role":"tool","tool_name":"memory","content":{"error":"failed"}}),
        json!({"role":"assistant","finish_reason":"interrupted"}),
    ];
    s.load(rows,&json!({"info":{"title":"title","model":"model","usage":{"context_max":6000}},"todo_state":{"revision":5,"todos":[{"content":"todo"}]}}),&[]);
    assert!(matches!(&s.rows[0].kind,RowKind::User(u) if u.attachments.len()==2 && u.text=="ask"));
    assert!(matches!(&s.rows[1].kind,RowKind::Reasoning{text,..} if text=="once"));
    assert_eq!(s.tools()[0].status, ToolStatus::Neutral);
    assert_eq!(s.tools()[1].detail, ToolDetail::Text("raw text".into()));
    assert_eq!(s.tools()[2].status, ToolStatus::Warning);
    assert_eq!(s.rows[5].kind, RowKind::Stopped);
    s.apply(&e("session.info", json!({"running":true,"execution_generation":9})));
    s.apply(&e("session.info", json!({"provider":"custom","execution_generation":1})));
    s.apply(&e("session.usage", json!({"usage":{"context_used":10,"cost_usd":0.2}})));
    s.apply(&e("todo.updated", json!({"revision":4,"todos":[]})));
    assert_eq!(s.transcript.info().execution_generation, 9);
    assert!(s.transcript.running());
    assert_eq!(s.transcript.info().model.as_deref(), Some("model"));
    assert_eq!(s.transcript.usage().context_max, 6000);
    assert_eq!(s.transcript.usage().cost_usd, Some(0.2));
    assert_eq!(s.transcript.todos().len(), 1);
}

#[test]
fn stale_and_overlapping_replay_after_attach() {
    let mut s = Shadow::default();
    s.load(
        vec![],
        &json!({"running":true,"execution_generation":2,"replay_epoch":"x","last_sequence":8}),
        &[
            json!({"type":"message.start","seq":1,"execution_generation":1,"payload":{"turn_id":"old"}}),
            json!({"type":"message.delta","seq":2,"execution_generation":1,"payload":{"text":"old"}}),
            json!({"type":"message.start","seq":7,"execution_generation":2,"payload":{"turn_id":"new"}}),
            json!({"type":"message.delta","seq":8,"execution_generation":2,"payload":{"text":"new"}}),
        ],
    );
    assert_eq!(s.texts(), ["new"]);
    assert!(
        s.apply(&json!({"type":"message.delta","seq":8,"replay_epoch":"x","payload":{"text":"duplicate"}})).is_empty()
    );
    let changes = s.transcript.prepend(vec![json!({"role":"system","id":1,"content":"older"})]);
    s.check(&changes);
    s.apply(&e("message.delta", json!({"offset":3,"text":"!"})));
    s.apply(&e("session.info", json!({"running":false})));
    s.apply(&e("message.complete", json!({"status":"complete","text":"new!!","reasoning":"thought"})));
    assert_eq!(s.texts(), ["new!!"]);
    assert!(matches!(&s.rows[1].kind,RowKind::Reasoning{text,..} if text=="thought"));
}

#[test]
fn expand_a_cut_result_and_keep_it_across_refresh() {
    let rows = page("transcript-preview", 1);
    let full = &fixture("transcript-preview")[1]["body"];
    let mut s = Shadow::default();
    s.load(rows.clone(), &Value::Null, &[]);
    assert_eq!(s.tools()[0].truncated_row, Some(845));
    let changes = s.transcript.fill_row(full);
    assert!(matches!(changes.as_slice(), [Change::Update { .. }]));
    s.check(&changes);
    assert_eq!(s.tools()[0].truncated_row, None);
    assert!(matches!(&s.tools()[0].detail,ToolDetail::Terminal{output,..} if output.len()>10000));
    assert!(s.reconcile(rows).is_empty());
}

#[test]
fn restore_pending_and_settle_only_the_target_prompt() {
    let mut s = Shadow::default();
    s.load(
        vec![],
        &json!({"running":true,"pending":[
        {"input_id":"a","text":"one","status":"started","admission_id":"a"},
        {"input_id":"b","text":"two","status":"queued","admission_id":"b"}
    ],"prompts":[{"kind":"clarify","prompt_id":"q","question":"which?"}],
    "open_requests":[{"method":"secret","id":"s","params":{"env_var":"TOKEN","value":"discard"}}]}),
        &[],
    );
    assert_eq!(s.transcript.prompts().len(), 2);
    assert!(s.transcript.prompts()[1].raw["params"].get("value").is_none());
    s.apply(&e("request.cancel", json!({"id":"s"})));
    assert_eq!(s.transcript.prompts()[0].id, "q");
    s.apply(&e("clarify.settled", json!({"prompt_id":"q"})));
    assert!(s.transcript.prompts().is_empty());
    s.apply(&e("tool.start", json!({"tool_id":"c","name":"terminal"})));
    s.apply(&e("session.info", json!({"running":false,"pending":[]})));
    assert_eq!(s.tools()[0].status, ToolStatus::Warning);
    s.apply(&e("message.complete", json!({"outcome":"cancelled","status":"interrupted","admission_id":"a"})));
    assert_eq!(s.tools()[0].status, ToolStatus::Neutral);
}

#[test]
fn late_reasoning_and_steer_are_single_rows() {
    let mut s = Shadow::default();
    s.apply(&e("message.start", json!({"turn_id":"one"})));
    s.apply(&e("message.delta", json!({"text":"before"})));
    let changes = s.transcript.local_steer("change");
    s.check(&changes);
    s.apply(&e("message.interim", json!({"already_streamed":true,"text":"","segment":0})));
    s.apply(&e("message.delta", json!({"text":"after","segment":1,"offset":0})));
    s.apply(&e("message.complete", json!({"status":"complete","text":"after","reasoning":"think"})));
    assert_eq!(s.texts(), ["before", "after"]);
    assert!(matches!(&s.rows[1].kind,RowKind::User(u) if u.steer));
    assert!(matches!(&s.rows[2].kind,RowKind::Reasoning{text,..} if text=="think"));
}

#[test]
fn a_queued_message_moves_below_the_turn_it_waited_for() {
    let info = |running: bool, status: &str| {
        e(
            "session.info",
            json!({"running": running, "pending": [
            {"admission_id": "a2", "input_id": "s2", "status": status, "text": "next", "automation": false}]}),
        )
    };
    let mut s = Shadow::default();
    s.apply(&e("message.start", json!({"turn_id": "t1"})));
    s.apply(&e("message.delta", json!({"text": "one", "turn_id": "t1", "segment": 0, "offset": 0})));
    s.apply(&info(true, "queued"));
    s.apply(&e("tool.start", json!({"tool_id": "c1", "name": "terminal", "args": {"command": "ls"}})));
    s.apply(&info(true, "started"));
    assert!(
        matches!(&s.rows.last().unwrap().kind, RowKind::User(u) if u.text == "next" && u.delivery == Delivery::Sent)
    );
    assert_eq!(s.rows.len(), 3);
}

#[test]
fn an_approval_without_a_command_shows_its_description() {
    let mut s = Shadow::default();
    s.apply(&e(
        "approval.request",
        json!({"kind": "access", "prompt_id": "p1", "description": "Read ~/Documents",
        "choices": ["once", "deny"], "execution_generation": 1}),
    ));
    assert!(matches!(&s.transcript.prompts()[0].kind,
        PromptKind::Approval { command, description, choices } if command.is_empty() && description == "Read ~/Documents" && choices.len() == 2));
}

#[test]
fn steps_that_are_stored_already_are_not_drawn_again() {
    let lines = fixture("approval-restore-two-clients");
    let at = lines.iter().position(|l| l["frame"]["result"]["messages"][1].is_object()).unwrap();
    let snapshot = &lines[at]["frame"]["result"];
    let mut stored = snapshot["messages"].as_array().unwrap().clone();
    for row in &mut stored {
        row["id"] = row["row_id"].clone();
    }
    let log: Vec<Value> = lines[..at].iter().filter(|l| l["conn"] != "second").filter_map(event).cloned().collect();
    for from in [0, log.iter().position(|e| e["type"] == "message.delta").unwrap() + 1] {
        let mut s = Shadow::default();
        s.load(stored.clone(), snapshot, &log[from..]);
        assert_eq!(s.texts(), ["도구를 실행할게."]);
        assert_eq!(s.tools().len(), 1);
        assert_eq!(s.tools()[0].status, ToolStatus::Running);
        assert_eq!(s.transcript.prompts().len(), 1);
        for e in lines[at..].iter().filter(|l| l["conn"] != "second").filter_map(event) {
            s.apply(e);
        }
        assert!(!s.transcript.running());
        assert_eq!(s.tools().len(), 1, "the stored call gets its result");
        assert_ne!(s.tools()[0].status, ToolStatus::Running);
        assert_eq!(s.texts().len(), 2, "{:?}", s.texts());
    }
}

#[test]
fn what_the_server_could_not_store_stays_in_its_place() {
    let user = |id: i64, submission: &str, text: &str| json!({"id": id, "role": "user", "content": text, "display_metadata": {"submission_id": submission}});
    let first = vec![user(1, "a", "첫 질문"), json!({"id": 2, "role": "assistant", "content": "첫 답"})];
    let mut s = Shadow::default();
    s.load(first.clone(), &json!({"last_sequence": 1}), &[]);
    let ask = |s: &mut Shadow, seq: u64, id: &str, complete: Value| {
        let changes = s.transcript.local_send(id, format!("질문 {id}"), vec![]);
        s.check(&changes);
        let pending = json!([{"admission_id": id, "input_id": id, "status": "started", "text": format!("질문 {id}")}]);
        s.apply(&json!({"type": "session.info", "seq": seq, "payload": {"pending": pending, "running": true}}));
        s.apply(&json!({"type": "message.start", "seq": seq + 1, "admission_id": id, "payload": {"turn_id": id}}));
        s.apply(&json!({"type": "message.delta", "seq": seq + 2, "payload": {"text": format!("답 {id}")}}));
        s.apply(&json!({"type": "message.complete", "seq": seq + 3, "payload": complete}));
    };
    let words = |s: &Shadow| -> Vec<String> {
        let word = |r: &Row| match &r.kind {
            RowKind::User(u) => u.text.clone(),
            RowKind::Text { markdown, .. } => markdown.clone(),
            RowKind::Notice { title, .. } => format!("({title})"),
            RowKind::Error(e) => format!("!{}", e.message),
            other => format!("{other:?}"),
        };
        s.rows.iter().map(word).collect()
    };

    // The disk was full: only the event has the answer.
    let full = json!({"status": "complete", "outcome": "completed", "text": "답 b", "warning": "디스크가 가득 찼어요",
                      "failure_reason": "disk_full"});
    ask(&mut s, 2, "b", full);
    let kept = ["첫 질문", "첫 답", "질문 b", "답 b", "(디스크가 가득 찼어요)"];
    assert_eq!(words(&s), kept);
    s.reconcile(first.clone());
    assert_eq!(words(&s), kept);

    // Too long for the model: nothing of it is stored, not even the question.
    ask(&mut s, 10, "c", json!({"status": "error", "outcome": "failed", "text": "너무 길어요"}));
    s.reconcile(first.clone());
    let kept = [&kept[..], &["질문 c", "답 c", "!너무 길어요"]].concat();
    assert_eq!(words(&s), kept);

    // The next turn works and comes after them.
    ask(&mut s, 20, "d", json!({"status": "complete", "outcome": "completed", "text": "답 d"}));
    let stored =
        [first.clone(), vec![user(3, "d", "질문 d"), json!({"id": 4, "role": "assistant", "content": "답 d"})]];
    s.reconcile(stored.concat());
    assert_eq!(words(&s), [&kept[..], &["질문 d", "답 d"]].concat());

    // Reading everything again keeps them, a rewind to before their place does not.
    s.load(stored.concat(), &Value::Null, &[]);
    assert_eq!(words(&s), [&kept[..], &["질문 d", "답 d"]].concat());
    s.load(vec![], &Value::Null, &[]);
    assert!(s.rows.is_empty());
}

#[test]
fn a_page_after_a_very_long_turn_does_not_reach_the_known_rows() {
    let row =
        |id: i64| json!({"id": id, "role": if id == 1 { "user" } else { "assistant" }, "content": format!("{id}")});
    let mut s = Shadow::default();
    assert!(s.transcript.is_fresh());
    s.load((1..=3).map(row).collect(), &Value::Null, &[]);
    assert!(s.transcript.overlaps(&(3..=9).map(row).collect::<Vec<_>>()));
    assert!(!s.transcript.overlaps(&(5..=9).map(row).collect::<Vec<_>>()));
    assert_eq!(s.transcript.user_rows(), HashSet::from([1]));
}

#[test]
fn a_message_is_delivered_or_can_be_taken_back() {
    let mut s = Shadow::default();
    let changes = s.transcript.local_send("a", "하나", vec![]);
    s.check(&changes);
    assert!(!s.transcript.delivered("a"));
    let changes = s.transcript.local_failed("a", "끊김");
    s.check(&changes);
    let pending = json!([{"admission_id": "x", "input_id": "a", "status": "queued", "text": "하나"}]);
    s.apply(&json!({"type": "session.info", "seq": 1, "payload": {"pending": pending}}));
    assert!(s.transcript.delivered("a"), "the server has it although the answer to the request was lost");
    assert!(s.transcript.local_remove("a").is_empty());
    let changes = s.transcript.local_send("b", "둘", vec![]);
    s.check(&changes);
    let changes = s.transcript.local_remove("b");
    s.check(&changes);
    assert_eq!(s.rows.len(), 1);
}
