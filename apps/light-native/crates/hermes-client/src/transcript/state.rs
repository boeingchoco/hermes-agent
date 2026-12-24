use super::{Transcript, array, field, text, tools};
use crate::model::*;
use serde_json::Value;
use std::collections::HashSet;

impl Transcript {
    pub(super) fn session_info(&mut self, p: &Value, out: &mut Vec<Change>) {
        let info = &mut self.info;
        for (key, slot) in [
            ("model", &mut info.model),
            ("provider", &mut info.provider),
            ("title", &mut info.title),
            ("reasoning_effort", &mut info.reasoning_effort),
            ("cwd", &mut info.cwd),
        ] {
            if let Some(v) = p.get(key)
                && (v.is_null() || v.is_string())
            {
                *slot = field(p, key).map(str::to_owned);
            }
        }
        if let Some(held) = p["queue_held"].as_bool() {
            info.queue_held = held;
        }
        if let Some(g) = p["execution_generation"].as_u64() {
            info.execution_generation = info.execution_generation.max(g);
        }
        self.set_usage(&p["usage"]);
        if p["running"] == false {
            self.status = None;
        }
        if let Some(pending) = p["pending"].as_array() {
            self.queue(pending, out);
        }
        if let Some(running) = p["running"].as_bool() {
            self.running = running;
            if !running {
                self.close_blocks(out);
                self.close_tools(false, out);
            }
        }
    }

    fn queue(&mut self, pending: &[Value], out: &mut Vec<Change>) {
        self.info.pending = pending.to_vec();
        let visible: Vec<_> = pending
            .iter()
            .filter(|r| {
                r["automation"] != true
                    && r["display_kind"] != "hidden"
                    && matches!(field(r, "status"), Some("queued" | "started" | "unknown"))
            })
            .collect();
        let ids: HashSet<_> = visible.iter().filter_map(|r| field(r, "input_id")).collect();
        for i in (self.keys.len()..self.rows.len()).rev() {
            if let RowKind::User(u) = &self.rows[i].kind
                && u.delivery == Delivery::Queued
                && u.submission_id.as_deref().is_some_and(|id| !ids.contains(id))
            {
                self.remove(i, out);
            }
        }
        for r in visible {
            let Some(id) = field(r, "input_id") else {
                continue;
            };
            let steer = r["steering"] == true || r["display_kind"] == "steer";
            self.turn.steered |= steer;
            let delivery = match field(r, "status") {
                Some("queued") if !steer => Delivery::Queued,
                Some("unknown") => {
                    self.status = Some("This turn was lost".into());
                    Delivery::Sent
                }
                _ => Delivery::Sent,
            };
            if r["status"] == "started"
                && !steer
                && let Some(a) = field(r, "admission_id")
            {
                self.turn.admission = Some(a.into());
            }
            if let Some(index) = self.find_user(id) {
                let last = index + 1 == self.rows.len();
                if let RowKind::User(user) = &mut self.rows[index].kind
                    && (user.delivery != delivery || user.steer != steer)
                {
                    // The running turn wrote more rows after this one was queued.
                    let late = user.delivery == Delivery::Queued && delivery == Delivery::Sent && !steer && !last;
                    user.delivery = delivery;
                    user.steer = steer;
                    if late {
                        let row = self.rows.remove(index);
                        out.push(Change::Remove { index, count: 1 });
                        out.push(Change::Insert { index: self.rows.len(), count: 1 });
                        self.rows.push(row);
                        self.index_from(index);
                    } else {
                        out.push(Change::Update { index });
                    }
                }
            } else if let Some(body) = r["text"].as_str() {
                let mut user = text::user(body, Some(id), vec![], steer);
                user.delivery = delivery;
                self.insert(self.rows.len(), RowKind::User(user), out);
            }
        }
    }

    pub(super) fn cancel_queued(&mut self, admission: &str, out: &mut Vec<Change>) {
        if let Some(id) =
            self.info.pending.iter().find(|v| v["admission_id"] == admission).and_then(|r| field(r, "input_id"))
            && let Some(index) = self.find_user(id)
            && index >= self.keys.len()
            && matches!(&self.rows[index].kind,RowKind::User(u) if u.delivery==Delivery::Queued)
        {
            self.remove(index, out);
        }
        self.info.pending.retain(|r| r["admission_id"] != admission);
    }

    pub(super) fn set_usage(&mut self, v: &Value) {
        let u = &mut self.usage;
        for (key, slot) in [
            ("context_used", &mut u.context_used),
            ("context_max", &mut u.context_max),
            ("input", &mut u.input),
            ("output", &mut u.output),
        ] {
            if let Some(n) = v[key].as_u64() {
                *slot = n;
            }
        }
        if let Some(cost) = v.get("cost_usd").or_else(|| v.get("estimated_cost_usd")) {
            u.cost_usd = cost.as_f64();
        }
    }

    pub(super) fn set_todos(&mut self, v: &Value) {
        let revision = v["revision"].as_u64().unwrap_or_default();
        if revision >= self.todo_revision
            && let Some(todos) = tools::todos(v)
        {
            self.todos = todos;
            self.todo_revision = revision;
        }
    }

    pub(super) fn restore_prompts(&mut self, snapshot: &Value) {
        for key in ["prompts", "open_requests"] {
            if let Some(prompts) = snapshot[key].as_array() {
                self.prompts.retain(|p| p.raw.get("method").is_some() != (key == "open_requests"));
                for p in prompts {
                    self.prompt(field(p, "kind").unwrap_or_default(), p);
                }
            }
        }
    }

    pub(super) fn prompt(&mut self, kind: &str, v: &Value) {
        if let Some(prompt) = parse_prompt(kind, v) {
            self.prompts.retain(|p| p.id != prompt.id);
            self.prompts.push(prompt);
        }
    }
}

fn question(q: &Value) -> Option<Question> {
    Some(Question {
        id: field(q, "qid").unwrap_or("q0").into(),
        text: field(q, "question")?.into(),
        choices: array(&q["choices"]).iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        multiple: q["multi_select"] == true,
    })
}

fn parse_prompt(kind: &str, v: &Value) -> Option<Prompt> {
    let id = field(v, "prompt_id").or_else(|| field(v, "id"))?;
    let p = v.get("params").unwrap_or(v);
    let kind = match field(v, "method").unwrap_or(kind) {
        "approval" | "approval.request" => PromptKind::Approval {
            // Folder, website and schedule approvals have no command, only a description.
            command: field(p, "command").unwrap_or_default().into(),
            description: field(p, "description").or_else(|| field(p, "why")).unwrap_or_default().into(),
            choices: array(&p["choices"])
                .iter()
                .filter_map(|v| match v.as_str()? {
                    "once" => Some(ApprovalChoice::Once),
                    "session" => Some(ApprovalChoice::Session),
                    "always" => Some(ApprovalChoice::Always),
                    "deny" => Some(ApprovalChoice::Deny),
                    _ => None,
                })
                .collect(),
        },
        "clarify" | "clarify.request" => {
            let questions = if let Some(batch) = p["questions"].as_array() {
                batch.iter().filter_map(question).collect()
            } else {
                vec![question(p)?]
            };
            if questions.is_empty() {
                return None;
            }
            PromptKind::Clarify { questions }
        }
        "sudo" | "sudo.request" => {
            PromptKind::Secret { title: "Sudo password".into(), detail: field(p, "command")?.into() }
        }
        "secret" | "secret.request" => PromptKind::Secret {
            title: field(p, "prompt").or_else(|| field(p, "env_var"))?.into(),
            detail: field(&p["metadata"], "help").or_else(|| field(p, "env_var")).unwrap_or_default().into(),
        },
        _ => return None,
    };
    let mut raw = v.clone();
    if matches!(kind, PromptKind::Secret { .. }) {
        for key in ["value", "password", "secret"] {
            if let Some(o) = raw.as_object_mut() {
                o.remove(key);
            }
            if let Some(o) = raw.get_mut("params").and_then(Value::as_object_mut) {
                o.remove(key);
            }
        }
    }
    Some(Prompt { id: id.into(), kind, raw })
}
