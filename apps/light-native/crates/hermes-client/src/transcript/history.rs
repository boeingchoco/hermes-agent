use super::{Note, Transcript, array, field, stored};
use crate::model::{Change, Delivery, Row, RowId, RowKind};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::{discriminant, take};

impl Transcript {
    /// `replay` holds the log of the running turn and may go on with events that came in since. They can be
    /// applied again without harm.
    pub fn load(&mut self, stored: Vec<Value>, snapshot: &Value, replay: &[Value]) -> Vec<Change> {
        let raw = unique(stored);
        let known: HashSet<_> = raw.iter().filter_map(stored::identity).collect();
        let mut notes = take(&mut self.notes);
        notes.retain(|note| note.after.as_ref().is_some_and(|after| known.contains(after)));
        *self = Self { next: self.next, raw, notes, ..Self::default() };
        self.epoch = field(snapshot, "replay_epoch").map(str::to_owned);
        self.running = snapshot["running"] == true;
        self.refold(false);
        self.session_info(&snapshot["info"], &mut vec![]);
        self.session_info(snapshot, &mut vec![]);
        self.set_todos(&snapshot["todo_state"]);
        self.restore_prompts(snapshot);
        let watermark = snapshot["last_sequence"].as_u64().unwrap_or_default();
        if self.running || replay.iter().any(|e| e["type"] == "message.start") {
            self.replay(replay, watermark);
            if self.seq <= watermark && self.running {
                self.restore_prompts(snapshot);
            }
        }
        self.seq = self.seq.max(watermark);
        vec![Change::Reset]
    }

    /// Applies the log of the running turn. The server stores each step of a turn as soon as it runs, so
    /// the log begins with rows that are there already.
    fn replay(&mut self, log: &[Value], watermark: u64) {
        let generation = self.info.execution_generation;
        let is_covered = |e: &Value| e["seq"].as_u64().is_some_and(|s| s <= watermark);
        let of_turn = |e: &Value| generation == 0 || e["execution_generation"].as_u64().is_none_or(|g| g == generation);
        let start =
            log.iter().enumerate().rev().filter(|(_, e)| of_turn(e)).find_map(|(i, e)| match field(e, "type") {
                Some("message.start") => Some(i),
                Some("message.complete") if e["payload"]["status"].is_string() && is_covered(e) => Some(i + 1),
                _ => None,
            });
        let not_older =
            |e: &&Value| generation == 0 || e["execution_generation"].as_u64().is_none_or(|g| g >= generation);
        let log: Vec<&Value> = log[start.unwrap_or(0)..].iter().filter(not_older).collect();

        let own = |r: &Value| r["role"] == "user" && r["display_kind"] != "steer";
        let turn = &self.raw[self.raw.iter().rposition(own).map_or(0, |i| i + 1)..];
        let calls = turn.iter().flat_map(|r| array(&r["tool_calls"]));
        let calls: HashSet<_> = calls.filter_map(|c| field(c, "id").or_else(|| field(c, "call_id"))).collect();
        let texts = turn.iter().filter(|r| r["role"] == "assistant").filter_map(|r| field(r, "content"));
        let texts: HashSet<_> = texts.map(str::trim).collect();
        let is_stored = |e: &&Value| match field(e, "type") {
            Some("tool.start" | "tool.complete") => {
                field(&e["payload"], "tool_id").is_some_and(|id| calls.contains(id))
            }
            Some("message.interim") => field(&e["payload"], "text").is_some_and(|text| texts.contains(text.trim())),
            _ => false,
        };
        let stored = log.iter().rposition(is_stored);
        let tools: HashMap<_, _> = self
            .rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Tool(tool) if calls.contains(tool.call_id.as_str()) => Some((tool.call_id.clone(), row.id)),
                _ => None,
            })
            .collect();
        if log.first().is_none_or(|e| e["type"] != "message.start") {
            self.turn.adopt(&tools);
        }
        for (i, e) in log.into_iter().enumerate() {
            let done = stored.is_some_and(|last| i <= last);
            let seq = e["seq"].as_u64().unwrap_or_default();
            match field(e, "type") {
                Some("session.info") if is_covered(e) => {}
                Some("message.delta" | "reasoning.delta" | "message.interim") if done => {
                    self.seq = self.seq.max(seq);
                }
                Some("message.start") if done => {
                    let mut start = e.clone();
                    if let Some(payload) = start["payload"].as_object_mut() {
                        payload.remove("display_text");
                    }
                    self.apply(&start);
                    self.turn.adopt(&tools);
                }
                _ => {
                    self.apply(e);
                }
            }
        }
    }

    /// Takes over the state of the chat without its rows, for when those could not be read.
    pub fn refresh(&mut self, snapshot: &Value) -> Vec<Change> {
        let mut out = vec![];
        self.epoch = field(snapshot, "replay_epoch").map(str::to_owned);
        self.session_info(&snapshot["info"], &mut out);
        self.session_info(snapshot, &mut out);
        self.set_todos(&snapshot["todo_state"]);
        self.restore_prompts(snapshot);
        self.seq = snapshot["last_sequence"].as_u64().unwrap_or_default();
        out
    }

    pub fn prepend(&mut self, mut older: Vec<Value>) -> Vec<Change> {
        if older.is_empty() {
            return vec![];
        }
        older.append(&mut self.raw);
        self.raw = unique(older);
        self.refold(false)
    }

    /// Expand a REST tool preview. Accept either the GET body or its message.
    pub fn fill_row(&mut self, full: &Value) -> Vec<Change> {
        let row = full.get("message").filter(|m| m.is_object()).unwrap_or(full);
        let Some(id) = row["id"].as_i64() else {
            return vec![];
        };
        if row["content_truncated"] == true || row["content"].is_null() {
            return vec![];
        }
        let Some(preview) =
            self.raw.iter_mut().find(|r| r["role"] == "tool" && r["id"] == id && r["content_truncated"] == true)
        else {
            return vec![];
        };
        if let (Some(a), Some(b)) = (field(row, "message_uid"), field(preview, "message_uid"))
            && a != b
        {
            return vec![];
        }
        preview["content"] = row["content"].clone();
        preview["content_truncated"] = Value::Bool(false);
        self.refold(false)
    }

    /// Whether this page reaches back to a row that is loaded. If not, there are more rows in between.
    pub fn overlaps(&self, newest: &[Value]) -> bool {
        let known: HashSet<_> = self.raw.iter().filter_map(stored::identity).collect();
        newest.iter().filter_map(stored::identity).any(|id| known.contains(&id))
    }

    /// Nothing is loaded from the server yet.
    pub fn is_fresh(&self) -> bool {
        self.raw.is_empty()
    }

    pub fn reconcile(&mut self, newest: Vec<Value>) -> Vec<Change> {
        let mut newest = unique(newest);
        if newest.is_empty() {
            return vec![];
        }
        // A latest page replaces only the overlapping suffix. Numeric ids and
        // timestamps are not ordered across a compaction.
        let incoming: HashSet<_> = newest.iter().filter_map(stored::identity).collect();
        if let Some(start) = self.raw.iter().position(|r| stored::identity(r).is_some_and(|k| incoming.contains(&k))) {
            // An overlapping preview must not collapse a previously expanded result.
            let full: HashMap<_, _> = self.raw[start..]
                .iter()
                .filter(|r| r["role"] == "tool" && r["content_truncated"] != true)
                .filter_map(|r| stored::identity(r).map(|key| (key, &r["content"])))
                .collect();
            for r in &mut newest {
                if r["content_truncated"] == true
                    && let Some(content) = stored::identity(r).and_then(|k| full.get(&k))
                {
                    r["content"] = (*content).clone();
                    r["content_truncated"] = Value::Bool(false);
                }
            }
            self.raw.truncate(start);
        } else if incoming.is_empty() && self.raw.ends_with(&newest) {
            return vec![];
        }
        self.raw.extend(newest);
        self.keep_loose();
        self.refold(true)
    }

    /// Turns live rows without a stored counterpart into notes, so that they outlive the stored rows.
    fn keep_loose(&mut self) {
        let loose = take(&mut self.loose);
        if loose.is_empty() || self.running {
            self.loose = loose;
            return;
        }
        let folded = stored::Fold::build(&self.raw, &self.notes, false);
        let matched = match_rows(self.keys.clone(), &folded.keys, &self.rows, &folded.rows, true);
        let claimed: HashMap<_, _> =
            matched.into_iter().zip(&folded.keys).filter_map(|(i, key)| Some((i?, key))).collect();
        let mut after = None;
        for (i, row) in self.rows.iter().enumerate() {
            match claimed.get(&i) {
                Some(key) => after = key.stored().map(str::to_owned).or(after),
                None if loose.contains(&row.id) => {
                    self.notes.push(Note { after: after.clone(), id: row.id, kind: row.kind.clone() });
                }
                None => {}
            }
        }
    }

    fn refold(&mut self, reconcile: bool) -> Vec<Change> {
        let folded = stored::Fold::build(&self.raw, &self.notes, self.running);
        let mut rows = folded.rows;
        let old = take(&mut self.rows);
        let prefix = self.keys.len();
        let matched = match_rows(take(&mut self.keys), &folded.keys, &old, &rows, reconcile);
        self.bindings.clear();
        let mut updated = HashSet::new();
        let mut claimed = HashSet::new();
        for ((row, key), matched) in rows.iter_mut().zip(&folded.keys).zip(matched) {
            if key.note().is_some() {
                claimed.insert(row.id);
            } else if let Some(previous) = matched.and_then(|i| old.get(i)) {
                row.id = previous.id;
                claimed.insert(row.id);
                if let Some(id) = row.stored_id {
                    self.bindings.insert(row.id, id);
                }
                if let (RowKind::Tool(a), RowKind::Tool(b)) = (&mut row.kind, &previous.kind)
                    && a.call_id == b.call_id
                    && a.name == b.name
                {
                    a.duration_s = a.duration_s.or(b.duration_s);
                    if a.args == b.args {
                        a.summary.clone_from(&b.summary);
                    }
                }
                if row.kind == previous.kind {
                    // Change has no metadata-only variant. Keep the exact
                    // display snapshot so a shadow applying zero edits agrees.
                    row.at = previous.at;
                    row.stored_id = previous.stored_id;
                } else {
                    updated.insert(row.id);
                }
            } else {
                row.id = self.allocate();
            }
        }
        self.keys = folded.keys;
        let mut old_ids = Vec::new();
        for (i, row) in old.into_iter().enumerate() {
            old_ids.push(row.id);
            if i >= prefix
                && !claimed.contains(&row.id)
                && (!reconcile || self.running || matches!(&row.kind,RowKind::User(u) if u.delivery!=Delivery::Sent))
            {
                rows.push(row);
            }
        }
        let changes = edits(&self.positions, &old_ids, &rows, &updated);
        self.rows = rows;
        self.positions.clear();
        self.index_from(0);
        changes
    }
}

fn anchor(kind: &RowKind) -> Option<&str> {
    match kind {
        RowKind::User(u) => u.submission_id.as_deref().or(Some(&u.text)),
        RowKind::Tool(t) => Some(&t.call_id),
        RowKind::Text { markdown, .. } => Some(markdown),
        RowKind::Reasoning { text, .. } => Some(text),
        RowKind::Notice { title, .. } => Some(title),
        RowKind::Error(e) => Some(&e.message),
        _ => None,
    }
}

// Reserve exact matches first. A server-only commentary row must not take
// the identity of an unchanged answer further down the same page.
fn match_rows(
    keys: Vec<stored::Key>,
    new_keys: &[stored::Key],
    old: &[Row],
    rows: &[Row],
    reconcile: bool,
) -> Vec<Option<usize>> {
    let start = keys.len();
    let known: HashMap<_, _> = keys.into_iter().zip(0..).collect();
    let mut matched: Vec<_> = new_keys.iter().map(|k| known.get(k).copied()).collect();
    if !reconcile || start == old.len() {
        return matched;
    }
    let mut exact = HashMap::<_, VecDeque<usize>>::new();
    for (i, r) in old.iter().enumerate().skip(start) {
        if let Some(key) = anchor(&r.kind) {
            exact.entry((discriminant(&r.kind), key)).or_default().push_back(i);
        }
    }
    let mut reserved = HashSet::new();
    for (row, slot) in rows.iter().zip(&mut matched) {
        if slot.is_none()
            && let Some(key) = anchor(&row.kind)
            && let Some(i) = exact.get_mut(&(discriminant(&row.kind), key)).and_then(VecDeque::pop_front)
        {
            *slot = Some(i);
            reserved.insert(i);
        }
    }
    let mut rest = HashMap::<_, VecDeque<usize>>::new();
    for (i, r) in old.iter().enumerate().skip(start) {
        if !reserved.contains(&i) && !matches!(r.kind, RowKind::User(_) | RowKind::Tool(_)) {
            rest.entry(discriminant(&r.kind)).or_default().push_back(i);
        }
    }
    for (row, slot) in rows.iter().zip(&mut matched) {
        if slot.is_none() {
            *slot = rest.get_mut(&discriminant(&row.kind)).and_then(VecDeque::pop_front);
        }
    }
    matched
}

fn edits(positions: &HashMap<RowId, usize>, old_ids: &[RowId], rows: &[Row], updated: &HashSet<RowId>) -> Vec<Change> {
    let mut changes = Vec::new();
    // Keep a longest increasing subsequence of old positions. A single
    // moved row should never invalidate all rows it jumped over.
    let mut tails = Vec::<usize>::new();
    let mut parent = vec![None; old_ids.len()];
    for row in rows {
        let Some(&i) = positions.get(&row.id) else {
            continue;
        };
        let slot = tails.partition_point(|&p| p < i);
        if slot > 0 {
            parent[i] = Some(tails[slot - 1]);
        }
        if slot == tails.len() {
            tails.push(i);
        } else {
            tails[slot] = i;
        }
    }
    let mut kept = HashSet::new();
    let mut cursor = tails.last().copied();
    while let Some(i) = cursor {
        kept.insert(old_ids[i]);
        cursor = parent[i];
    }
    let mut end = old_ids.len();
    while end > 0 {
        if kept.contains(&old_ids[end - 1]) {
            end -= 1;
            continue;
        }
        let mut index = end - 1;
        while index > 0 && !kept.contains(&old_ids[index - 1]) {
            index -= 1;
        }
        changes.push(Change::Remove { index, count: end - index });
        end = index;
    }
    for (index, row) in rows.iter().enumerate() {
        if !kept.contains(&row.id) {
            if let Some(Change::Insert { index: start, count }) = changes.last_mut()
                && *start + *count == index
            {
                *count += 1;
            } else {
                changes.push(Change::Insert { index, count: 1 });
            }
        } else if updated.contains(&row.id) {
            changes.push(Change::Update { index });
        }
    }
    changes
}

fn unique(rows: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    rows.into_iter().filter(|r| r.is_object() && stored::identity(r).is_none_or(|id| seen.insert(id))).collect()
}
