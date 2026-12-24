//! Pure transcript reducer. Use one instance per session.
mod history;
mod live;
mod state;
mod stored;
mod text;
mod tools;

use crate::model::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty())
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn parse(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| v.clone())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub execution_generation: u64,
    pub queue_held: bool,
    pub pending: Vec<Value>,
    pub subagents: HashMap<String, Value>,
}

/// Something that was on the screen and that the server does not store, such as the reason why it could
/// not store the answer. It keeps its place behind the stored row `after`.
struct Note {
    after: Option<String>,
    id: RowId,
    kind: RowKind,
}

#[derive(Default)]
pub struct Transcript {
    rows: Vec<Row>,
    positions: HashMap<RowId, usize>,
    next: u64,
    raw: Vec<Value>,
    keys: Vec<stored::Key>,
    bindings: HashMap<RowId, i64>,
    notes: Vec<Note>,
    /// Live rows that become notes when the stored rows arrive without them.
    loose: HashSet<RowId>,
    turn: live::Turn,
    started: HashSet<String>,
    running: bool,
    status: Option<String>,
    usage: Usage,
    info: SessionInfo,
    prompts: Vec<Prompt>,
    todos: Vec<Todo>,
    todo_revision: u64,
    epoch: Option<String>,
    seq: u64,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }
    pub fn prompts(&self) -> &[Prompt] {
        &self.prompts
    }
    pub fn running(&self) -> bool {
        self.running
    }
    pub fn status_line(&self) -> Option<&str> {
        self.status.as_deref()
    }
    pub fn usage(&self) -> &Usage {
        &self.usage
    }
    pub fn todos(&self) -> &[Todo] {
        &self.todos
    }
    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    /// Resolve immediately before branch/rewind. Compaction may rebind an
    /// otherwise identical row without invalidating its rendered content.
    pub fn stored_id(&self, id: RowId) -> Option<i64> {
        self.bindings.get(&id).copied().or_else(|| self.rows.get(*self.positions.get(&id)?)?.stored_id)
    }

    /// This row is only on the screen: the server did not store it.
    pub fn is_unsaved(&self, id: RowId) -> bool {
        self.notes.iter().any(|note| note.id == id)
    }

    /// The stored user rows that are loaded, hidden ones too. Tells whether an edit would hit a newer one.
    pub fn user_rows(&self) -> HashSet<i64> {
        self.raw.iter().filter(|row| row["role"] == "user").filter_map(|row| row["id"].as_i64()).collect()
    }

    fn allocate(&mut self) -> RowId {
        self.next += 1;
        RowId(self.next)
    }

    fn index_from(&mut self, start: usize) {
        for (i, row) in self.rows.iter().enumerate().skip(start) {
            self.positions.insert(row.id, i);
        }
    }

    fn insert(&mut self, index: usize, kind: RowKind, out: &mut Vec<Change>) -> RowId {
        let id = self.allocate();
        self.rows.insert(index, Row { id, kind, at: None, stored_id: None });
        self.index_from(index);
        out.push(Change::Insert { index, count: 1 });
        id
    }

    fn remove(&mut self, index: usize, out: &mut Vec<Change>) {
        let row = self.rows.remove(index);
        self.positions.remove(&row.id);
        self.index_from(index);
        out.push(Change::Remove { index, count: 1 });
    }

    fn find_user(&self, id: &str) -> Option<usize> {
        self.rows.iter().rposition(|r| matches!(&r.kind,RowKind::User(u) if u.submission_id.as_deref()==Some(id)))
    }

    /// Call after the server accepts a steer or redirect. Neither sends
    /// the user's words back over the event stream.
    pub fn local_steer(&mut self, text: impl AsRef<str>) -> Vec<Change> {
        let user = text::user(text.as_ref(), None, vec![], true);
        let mut out = Vec::new();
        if !user.text.is_empty() || !user.attachments.is_empty() {
            self.turn.steered = true;
            self.insert(self.rows.len(), RowKind::User(user), &mut out);
        }
        out
    }

    pub fn local_send(
        &mut self,
        submission_id: impl AsRef<str>,
        text: impl AsRef<str>,
        attachments: Vec<AttachmentChip>,
    ) -> Vec<Change> {
        let id = submission_id.as_ref();
        if id.is_empty() {
            return vec![];
        }
        let mut user = text::user(text.as_ref(), Some(id), attachments, false);
        user.delivery = Delivery::Sending;
        if let Some(index) = self.find_user(id) {
            if matches!(&self.rows[index].kind,RowKind::User(u) if matches!(u.delivery,Delivery::Failed(_))) {
                self.rows[index].kind = RowKind::User(user);
                return vec![Change::Update { index }];
            }
            return vec![];
        }
        let mut out = vec![];
        self.insert(self.rows.len(), RowKind::User(user), &mut out);
        out
    }

    /// The server has this message: it waits, runs or is stored there.
    pub fn delivered(&self, submission_id: &str) -> bool {
        self.find_user(submission_id).is_some_and(|index| {
            matches!(&self.rows[index].kind, RowKind::User(u) if matches!(u.delivery, Delivery::Queued | Delivery::Sent))
        })
    }

    /// Takes a message that did not get to the server off the screen.
    pub fn local_remove(&mut self, submission_id: &str) -> Vec<Change> {
        let mut out = vec![];
        if let Some(index) = self.find_user(submission_id)
            && !self.delivered(submission_id)
        {
            self.remove(index, &mut out);
        }
        out
    }

    pub fn local_failed(&mut self, submission_id: impl AsRef<str>, reason: impl AsRef<str>) -> Vec<Change> {
        if let Some(index) = self.find_user(submission_id.as_ref())
            && let RowKind::User(u) = &mut self.rows[index].kind
            && u.delivery == Delivery::Sending
        {
            u.delivery = Delivery::Failed(reason.as_ref().into());
            return vec![Change::Update { index }];
        }
        vec![]
    }
}
