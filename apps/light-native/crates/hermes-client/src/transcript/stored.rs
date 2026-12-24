use super::{Note, array, field, parse, text, tools};
use crate::model::{Row, RowId, RowKind, ToolStatus};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key(String, std::mem::Discriminant<RowKind>, usize);

pub(super) fn identity(raw: &Value) -> Option<String> {
    field(raw, "message_uid").map(|s| format!("uid:{s}")).or_else(|| raw["id"].as_i64().map(|id| format!("row:{id}")))
}

impl Key {
    /// The stored row this belongs to, or `None` for a note of ours.
    pub fn stored(&self) -> Option<&str> {
        (!self.0.starts_with("note:")).then_some(&self.0)
    }

    pub fn note(&self) -> Option<usize> {
        self.0.strip_prefix("note:")?.parse().ok()
    }
}

#[derive(Default)]
pub(super) struct Fold {
    pub rows: Vec<Row>,
    pub keys: Vec<Key>,
    by_id: HashMap<String, VecDeque<usize>>,
    by_name: HashMap<String, VecDeque<usize>>,
    group_start: usize,
}

impl Fold {
    pub fn build(raw: &[Value], notes: &[Note], running: bool) -> Self {
        let mut fold = Self::default();
        fold.notes(notes, None);
        for (i, r) in raw.iter().enumerate() {
            let start = fold.rows.len();
            fold.add(r);
            if fold.rows.len() > start {
                let key = identity(r).unwrap_or_else(|| format!("anonymous:{i}"));
                let mut counts = HashMap::new();
                for row in &fold.rows[start..] {
                    let kind = std::mem::discriminant(&row.kind);
                    let part = counts.entry(kind).or_insert(0);
                    fold.keys.push(Key(key.clone(), kind, *part));
                    *part += 1;
                }
            }
            if !notes.is_empty()
                && let Some(id) = identity(r)
            {
                fold.notes(notes, Some(&id));
            }
        }
        if !running {
            fold.close(false);
        }
        fold
    }

    fn notes(&mut self, notes: &[Note], after: Option<&str>) {
        for (n, note) in notes.iter().enumerate().filter(|(_, note)| note.after.as_deref() == after) {
            self.keys.push(Key(format!("note:{n}"), std::mem::discriminant(&note.kind), 0));
            self.rows.push(Row { id: note.id, kind: note.kind.clone(), at: None, stored_id: None });
        }
    }

    fn close(&mut self, stopped: bool) {
        for row in &mut self.rows[self.group_start..] {
            if let RowKind::Tool(t) = &mut row.kind
                && t.status == ToolStatus::Running
            {
                t.status = if stopped { ToolStatus::Neutral } else { ToolStatus::Warning };
            }
        }
        self.group_start = self.rows.len();
    }

    fn push(&mut self, r: &Value, kind: RowKind) {
        self.rows.push(Row { id: RowId(0), kind, at: r["timestamp"].as_f64(), stored_id: r["id"].as_i64() });
    }

    fn add(&mut self, r: &Value) {
        let meta = parse(&r["display_metadata"]);
        if meta["model_only"] == true {
            return;
        }
        let role = field(r, "role").unwrap_or_default();
        let mut kind = field(r, "display_kind").unwrap_or_default();
        if kind == "hidden" {
            if role == "user" {
                self.close(false);
            }
            return;
        }
        let value = r.get("display_content").filter(|v| !v.is_null()).unwrap_or(&r["content"]);
        if role == "tool" && kind.is_empty() {
            self.result(r, value);
            return;
        }
        let mut chips = Vec::new();
        let body = text::content(value, &mut chips);
        if kind.is_empty() && role == "user" && body.starts_with("[IMPORTANT: Background process") {
            kind = "process_complete";
        }
        if let Some(notice) = text::notice(kind, &body, &meta) {
            self.close(false);
            self.push(r, notice);
            return;
        }
        match role {
            "user" => {
                self.close(false);
                let user = text::user(&body, field(&meta, "submission_id"), chips, kind == "steer");
                if !user.text.is_empty() || !user.attachments.is_empty() {
                    self.push(r, RowKind::User(user));
                }
            }
            "assistant" => {
                let reasoning = text::reasoning(r);
                if !reasoning.is_empty() {
                    self.push(r, RowKind::Reasoning { text: reasoning, streaming: false });
                }
                for part in array(&r["display_commentary"]) {
                    if let Some(s) = part.as_str().or_else(|| field(part, "text")) {
                        self.markdown(r, s.into());
                    }
                }
                self.markdown(r, body);
                for c in array(&r["tool_calls"]) {
                    let f = c.get("function").unwrap_or(c);
                    let Some(name) = field(f, "name") else {
                        continue;
                    };
                    let id = field(c, "id").or_else(|| field(c, "call_id")).unwrap_or_default();
                    let label = &r["tool_call_labels"][id][0];
                    let tool = tools::call(
                        id,
                        name,
                        &f["arguments"],
                        field(label, "preview").or_else(|| field(label, "text")).unwrap_or_default(),
                    );
                    let index = self.rows.len();
                    self.by_id.entry(id.into()).or_default().push_back(index);
                    self.by_name.entry(tool.name.clone()).or_default().push_back(index);
                    self.push(r, RowKind::Tool(Box::new(tool)));
                }
                if r["finish_reason"] == "interrupted" || meta["interrupted"] == true {
                    self.close(true);
                    self.push(r, RowKind::Stopped);
                }
            }
            "tool" => self.result(r, value),
            "system" if !body.trim().is_empty() => {
                self.close(false);
                self.push(r, RowKind::Notice { title: body, body: None });
            }
            _ => {}
        }
    }

    fn markdown(&mut self, r: &Value, markdown: String) {
        if !markdown.trim().is_empty() {
            self.push(r, RowKind::Text { markdown, streaming: false });
        }
    }

    fn result(&mut self, r: &Value, value: &Value) {
        let name = field(r, "tool_name").unwrap_or_default();
        let id = field(r, "tool_call_id").unwrap_or_default();
        let queue = if id.is_empty() { self.by_name.get_mut(name) } else { self.by_id.get_mut(id) };
        if let Some(queue) = queue {
            while let Some(i) = queue.pop_front() {
                let row = &mut self.rows[i];
                if let RowKind::Tool(t) = &mut row.kind
                    && t.detail == crate::model::ToolDetail::None
                {
                    tools::finish(t, value, r);
                    row.stored_id = row.stored_id.max(r["id"].as_i64());
                    return;
                }
            }
        }
        let mut tool = tools::call(id, if name.is_empty() { "tool" } else { name }, &Value::Null, "");
        tools::finish(&mut tool, value, r);
        self.push(r, RowKind::Tool(Box::new(tool)));
    }
}
