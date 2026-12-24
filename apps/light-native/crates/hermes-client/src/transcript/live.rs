use super::{Transcript, field, text, tools};
use crate::model::*;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Turn {
    id: Option<String>,
    pub admission: Option<String>,
    ended: bool,
    pub steered: bool,
    had_reasoning: bool,
    stopping: bool,
    segment: u64,
    end: u64,
    gap: bool,
    after_tool: bool,
    text: Option<RowId>,
    reasoning: Option<RowId>,
    blocks: Vec<RowId>,
    tools: HashMap<String, RowId>,
}

impl Turn {
    /// These calls have their rows already.
    pub fn adopt(&mut self, tools: &HashMap<String, RowId>) {
        self.after_tool |= !tools.is_empty();
        self.tools.extend(tools.iter().map(|(call, row)| (call.clone(), *row)));
    }

    fn chunk(&mut self, p: &Value) -> Option<String> {
        let s = field(p, "text")?;
        let segment = number(p, "segment", self.segment)?;
        if segment > i64::MAX as u64 {
            return None;
        }
        let higher = segment > self.segment;
        let cursor = if higher { 0 } else { self.end };
        let offset = number(p, "offset", cursor)?;
        let end = offset.checked_add(s.encode_utf16().count() as u64)?;
        if segment < self.segment || end <= cursor {
            return None;
        }
        let mut skip = cursor.saturating_sub(offset);
        let mut chars = s.chars();
        while skip > 0 {
            skip = skip.checked_sub(chars.next()?.len_utf16() as u64)?;
        }
        if higher {
            self.segment = segment;
            self.text = None;
            self.gap = false;
        }
        self.end = end;
        let mut tail = chars.as_str();
        if self.after_tool {
            tail = tail.trim_start_matches('\n');
        }
        if offset > cursor {
            self.gap = true;
            return Some(format!("…{tail}"));
        }
        (!tail.is_empty()).then(|| tail.to_owned())
    }
}

fn number(p: &Value, key: &str, default: u64) -> Option<u64> {
    p.get(key).map_or(Some(default), Value::as_u64)
}

impl Transcript {
    /// Set while interrupt is outstanding. Clear on refusal.
    pub fn set_stopping(&mut self, stopping: bool) {
        self.turn.stopping = stopping;
    }

    /// Accept event params or a server request {id, method, params}.
    pub fn apply(&mut self, event: &Value) -> Vec<Change> {
        let mut out = Vec::new();
        if event["method"].is_string() {
            self.prompt("", event);
            return out;
        }
        let Some(kind) = field(event, "type") else {
            return out;
        };
        let p = &event["payload"];
        if !p.is_object() {
            return out;
        }
        if let Some(stamp) = event.get("seq") {
            let Some(seq) = stamp.as_u64().filter(|n| *n <= i64::MAX as u64) else {
                return out;
            };
            if let Some(epoch) = field(event, "replay_epoch")
                && self.epoch.as_deref() != Some(epoch)
            {
                self.epoch = Some(epoch.into());
                self.seq = 0;
            }
            if seq <= self.seq {
                return out;
            }
            self.seq = seq;
        }
        let admission = field(event, "admission_id").or_else(|| field(p, "admission_id"));
        if kind == "message.complete"
            && p["status"].is_null()
            && matches!(field(p, "outcome"), Some("steered" | "cancelled"))
        {
            if let Some(a) = admission {
                self.cancel_queued(a, &mut out);
            }
            return out;
        }
        match kind {
            "session.info" | "session.updated" | "session.title" => self.session_info(p, &mut out),
            "session.usage" => {
                self.set_usage(p);
                self.set_usage(&p["usage"]);
            }
            "subagent.spawn_requested"
            | "subagent.start"
            | "subagent.thinking"
            | "subagent.progress"
            | "subagent.tool"
            | "subagent.complete" => {
                if let Some(id) = field(p, "subagent_id") {
                    self.info.subagents.insert(id.into(), p.clone());
                }
            }
            "todo.updated" => self.set_todos(p),
            "approval.request" | "clarify.request" | "secret.request" | "sudo.request" | "request.open"
            | "server.request" => self.prompt(kind, p),
            "approval.settled" | "clarify.settled" | "request.cancel" | "secret.settled" | "sudo.settled" => {
                if let Some(id) = field(p, "prompt_id").or_else(|| field(p, "id")) {
                    self.prompts.retain(|x| x.id != id);
                }
            }
            "thinking.delta" | "status.update" | "notification.show" | "tool.progress" => {
                if let Some(s) = p["text"].as_str().or_else(|| field(p, "message")) {
                    self.status = (!s.is_empty()).then(|| s.into());
                }
            }
            "notification.clear" => self.status = None,
            "tool.generating" => {
                if let Some(name) = field(p, "name") {
                    self.status = Some(name.into());
                }
            }
            "error" => {
                if let Some(s) = field(p, "message") {
                    let row = self.insert(self.rows.len(), text::error(s, p), &mut out);
                    self.loose.insert(row);
                }
            }
            "background.complete" | "btw.complete" => {
                if let Some(s) = field(p, "text") {
                    let title = field(p, "question").unwrap_or("Background task completed").into();
                    let row = self.insert(self.rows.len(), RowKind::Notice { title, body: Some(s.into()) }, &mut out);
                    self.loose.insert(row);
                }
            }
            "message.start" | "message.delta" | "reasoning.delta" | "message.interim" | "message.complete"
            | "tool.start" | "tool.complete" => {
                let generation = event["execution_generation"].as_u64().unwrap_or(self.info.execution_generation);
                if generation < self.info.execution_generation {
                    return out;
                }
                if kind == "message.start" {
                    self.start(p, admission, generation, &mut out);
                } else if !self.turn.ended
                    && !matches!((admission,self.turn.admission.as_deref()),(Some(a),Some(b)) if a!=b)
                    && !matches!((field(p,"turn_id"),self.turn.id.as_deref()),(Some(a),Some(b)) if a!=b)
                {
                    if kind == "message.complete" {
                        self.complete(p, &mut out);
                    } else if !self.turn.stopping {
                        self.stream(kind, p, &mut out);
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn start(&mut self, p: &Value, admission: Option<&str>, generation: u64, out: &mut Vec<Change>) {
        let Some(id) = field(p, "turn_id") else {
            return;
        };
        if !self.started.insert(id.into()) {
            return;
        }
        self.close_blocks(out);
        self.close_tools(false, out);
        self.turn = Turn { id: Some(id.into()), admission: admission.map(str::to_owned), ..Turn::default() };
        self.running = true;
        if let Some(a) = admission
            && let Some(user_id) =
                self.info.pending.iter().find(|u| u["admission_id"] == a).and_then(|u| field(u, "input_id"))
            && let Some(index) = self.find_user(user_id)
            && let RowKind::User(user) = &mut self.rows[index].kind
            && user.delivery != Delivery::Sent
        {
            user.delivery = Delivery::Sent;
            out.push(Change::Update { index });
        }
        self.status = None;
        self.info.execution_generation = generation;
        if let Some(title) = field(p, "display_text")
            && p["display_kind"] != "hidden"
            && !matches!(self.rows.last().map(|r|&r.kind),Some(RowKind::Notice{title:t,..}) if t==title)
        {
            self.insert(self.rows.len(), RowKind::Notice { title: title.into(), body: None }, out);
        }
    }

    fn stream(&mut self, kind: &str, p: &Value, out: &mut Vec<Change>) {
        match kind {
            "message.delta" => {
                if let Some(s) = self.turn.chunk(p) {
                    self.turn.after_tool = false;
                    self.append(false, s, out);
                }
            }
            "reasoning.delta" => {
                if let Some(s) = field(p, "text") {
                    self.turn.had_reasoning = true;
                    self.append(true, s.into(), out);
                }
            }
            "message.interim" => {
                let Some(segment) = number(p, "segment", self.turn.segment) else {
                    return;
                };
                if segment > i64::MAX as u64 || segment < self.turn.segment || !p["text"].is_string() {
                    return;
                }
                self.close_blocks(out);
                if p["already_streamed"] == false
                    && let Some(s) = field(p, "text")
                {
                    self.insert(self.rows.len(), RowKind::Text { markdown: s.into(), streaming: false }, out);
                }
                self.turn.text = None;
                self.turn.reasoning = None;
                self.turn.steered |= p["text"] == "";
                self.turn.segment = segment.saturating_add(1);
                self.turn.end = 0;
                self.turn.gap = false;
            }
            "tool.start" | "tool.complete" => self.tool(p, kind == "tool.complete", out),
            _ => {}
        }
    }

    fn append(&mut self, reasoning: bool, chunk: String, out: &mut Vec<Change>) {
        let block = if reasoning { self.turn.reasoning } else { self.turn.text };
        let index = if let Some(index) = block.and_then(|id| self.positions.get(&id).copied()) {
            index
        } else {
            let kind = if reasoning {
                RowKind::Reasoning { text: String::new(), streaming: true }
            } else {
                RowKind::Text { markdown: String::new(), streaming: true }
            };
            let index = self.rows.len();
            let id = self.insert(index, kind, out);
            if reasoning {
                self.turn.reasoning = Some(id);
            } else {
                self.turn.text = Some(id);
            }
            self.turn.blocks.push(id);
            index
        };
        match &mut self.rows[index].kind {
            RowKind::Text { markdown, .. } => markdown.push_str(&chunk),
            RowKind::Reasoning { text, .. } => text.push_str(&chunk),
            _ => return,
        }
        out.push(Change::Append { index, text: chunk });
    }

    pub(super) fn close_blocks(&mut self, out: &mut Vec<Change>) {
        for id in self.turn.blocks.drain(..) {
            let Some(&index) = self.positions.get(&id) else {
                continue;
            };
            match &mut self.rows[index].kind {
                RowKind::Text { streaming, .. } | RowKind::Reasoning { streaming, .. } if *streaming => {
                    *streaming = false;
                    out.push(Change::Update { index });
                }
                _ => {}
            }
        }
    }

    fn tool(&mut self, p: &Value, done: bool, out: &mut Vec<Change>) {
        let Some(id) = field(p, "tool_id").or_else(|| field(p, "tool_call_id")) else {
            return;
        };
        if done && p.get("result").is_none() {
            return;
        }
        if let Some(&index) = self.turn.tools.get(id).and_then(|id| self.positions.get(id)) {
            if done
                && let RowKind::Tool(tool) = &mut self.rows[index].kind
                && tool.detail == ToolDetail::None
            {
                tools::finish(tool, &p["result"], p);
                out.push(Change::Update { index });
            }
            return;
        }
        let Some(name) = field(p, "name").or_else(|| field(p, "tool_name")) else {
            return;
        };
        self.close_blocks(out);
        self.turn.text = None;
        self.turn.reasoning = None;
        self.turn.after_tool = true;
        self.turn.gap = false;
        let mut tool = tools::call(id, name, &p["args"], field(p, "context").unwrap_or_default());
        if done {
            tools::finish(&mut tool, &p["result"], p);
        }
        let row = self.insert(self.turn_end(), RowKind::Tool(Box::new(tool)), out);
        self.turn.tools.insert(id.into(), row);
    }

    pub(super) fn close_tools(&mut self, stopped: bool, out: &mut Vec<Change>) {
        let status = if stopped { ToolStatus::Neutral } else { ToolStatus::Warning };
        for id in self.turn.tools.values() {
            if let Some(&index) = self.positions.get(id)
                && let RowKind::Tool(t) = &mut self.rows[index].kind
                && t.detail == ToolDetail::None
                && (t.status == ToolStatus::Running || stopped && t.status != status)
            {
                t.status = status;
                out.push(Change::Update { index });
            }
        }
    }

    fn turn_end(&self) -> usize {
        self.rows
            .iter()
            .rposition(|row| !matches!(&row.kind, RowKind::User(user) if user.delivery == Delivery::Queued))
            .map_or(0, |i| i + 1)
    }

    fn complete(&mut self, p: &Value, out: &mut Vec<Change>) {
        let failed = p["outcome"] == "failed" || p["status"] == "error";
        let stopped = p["status"] == "interrupted";
        if !failed && !stopped && p["outcome"] != "completed" && p["status"] != "complete" && !p["text"].is_string() {
            return;
        }
        self.running = false;
        self.turn.ended = true;
        self.status = None;
        self.prompts.retain(|prompt| {
            prompt.raw["execution_generation"].as_u64().is_some_and(|g| g > self.info.execution_generation)
        });
        self.set_usage(&p["usage"]);
        if let Some(reason) = field(p, "reasoning") {
            if let Some(&index) = self.turn.reasoning.and_then(|id| self.positions.get(&id)) {
                if let RowKind::Reasoning { text, .. } = &mut self.rows[index].kind
                    && reason != text
                    && (reason.starts_with(text.as_str()) || reason == text.trim())
                {
                    *text = reason.into();
                    out.push(Change::Update { index });
                }
            } else if !self.turn.had_reasoning {
                let index =
                    self.turn.text.and_then(|id| self.positions.get(&id).copied()).unwrap_or_else(|| self.turn_end());
                self.insert(index, RowKind::Reasoning { text: reason.into(), streaming: false }, out);
            }
        }
        let persisted = &p["persisted_turn"];
        if let Some(id) = field(persisted, "submission_id")
            && let Some(index) = self.find_user(id)
            && let RowKind::User(u) = &mut self.rows[index].kind
        {
            let mut changed = u.delivery != Delivery::Sent;
            u.delivery = Delivery::Sent;
            if !self.turn.steered
                && persisted["complete"] == true
                && let Some(target) = persisted["user_row_id"].as_i64()
                && self.rows[index].stored_id != Some(target)
            {
                self.rows[index].stored_id = Some(target);
                changed = true;
            }
            if changed {
                out.push(Change::Update { index });
            }
        }
        self.close_tools(stopped, out);
        let body = field(p, "text").or_else(|| field(p, "content")).unwrap_or_default();
        let final_id = persisted["final_assistant_row_id"].as_i64();
        if failed {
            self.insert(self.turn_end(), text::error(body, p), out);
        } else if let Some(&index) = self.turn.text.and_then(|id| self.positions.get(&id)) {
            let row = &mut self.rows[index];
            if let RowKind::Text { markdown, .. } = &mut row.kind {
                let replace =
                    !body.is_empty() && body != markdown && (self.turn.gap || body.starts_with(markdown.as_str()));
                if replace {
                    *markdown = body.into();
                }
                if replace || final_id.is_some() && row.stored_id != final_id {
                    row.stored_id = final_id.or(row.stored_id);
                    out.push(Change::Update { index });
                }
            }
        } else if !body.is_empty() {
            let index = self.turn_end();
            self.insert(index, RowKind::Text { markdown: body.into(), streaming: false }, out);
            self.rows[index].stored_id = final_id;
        }
        self.close_blocks(out);
        if stopped {
            self.insert(self.turn_end(), RowKind::Stopped, out);
        }
        if let Some(warning) = field(p, "warning") {
            let row = self.insert(self.turn_end(), RowKind::Notice { title: warning.into(), body: None }, out);
            self.loose.insert(row);
        }
        // Some failed turns are not stored, and on a full disk not even the good ones.
        if failed || p["failure_reason"] == "disk_full" {
            let queued = |row: &Row| matches!(&row.kind, RowKind::User(user) if user.delivery != Delivery::Sent);
            let live = self.rows.iter().skip(self.keys.len()).filter(|row| !queued(row));
            self.loose.extend(live.map(|row| row.id));
        }
        let mut seen = std::collections::HashSet::new();
        out.retain(|c| !matches!(c,Change::Update{index} if !seen.insert(*index)));
    }
}
