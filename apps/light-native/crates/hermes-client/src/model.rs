//! Types shared by the network layer, the transcript folder and the UI.
//!
//! `transcript` turns stored rows and live events into [`Row`]s and reports what
//! changed as [`Change`]s, so the UI touches only the rows that moved.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Session ids are opaque. Client state is keyed by profile and id together.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub profile: String,
    pub id: String,
}

/// One entry of the sidebar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub profile: String,
    /// Trimmed title, else the start of the first message, else empty.
    pub label: String,
    pub has_title: bool,
    pub source: String,
    pub slice: Slice,
    /// Epoch seconds.
    pub last_active: f64,
    pub message_count: u64,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub archived: bool,
    pub pinned: bool,
    pub unread: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Slice {
    #[default]
    Recent,
    /// Telegram, Slack and similar. Readable here, not writable.
    Messaging,
    /// Scheduled runs. Readable here, not writable.
    Cron,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Idle,
    Running,
    /// An approval or a question is open.
    Waiting,
}

/// Identity of a transcript row for as long as the transcript is loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId(pub u64);

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: RowId,
    pub kind: RowKind,
    /// Epoch seconds, when known.
    pub at: Option<f64>,
    /// Highest stored row id folded into this row: the target of "branch from here".
    pub stored_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RowKind {
    User(UserRow),
    /// Assistant markdown. While `streaming`, text only grows and arrives as [`Change::Append`].
    Text {
        markdown: String,
        streaming: bool,
    },
    Reasoning {
        text: String,
        streaming: bool,
    },
    Tool(Box<ToolRow>),
    /// One quiet centred line; `body` opens on click.
    Notice {
        title: String,
        body: Option<String>,
    },
    Error(ErrorRow),
    /// The turn was stopped by the user.
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserRow {
    pub text: String,
    pub attachments: Vec<AttachmentChip>,
    pub delivery: Delivery,
    pub steer: bool,
    /// Ours, when this client sent it.
    pub submission_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Delivery {
    /// Drawn, not yet acknowledged.
    Sending,
    /// Waiting for the running turn to finish.
    Queued,
    #[default]
    Sent,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentChip {
    pub name: String,
    pub image: bool,
    /// Path on the server, or a `data:` URL. Never a local path.
    pub reference: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolRow {
    pub call_id: String,
    pub name: String,
    /// One line: the command, the path, the query.
    pub summary: String,
    pub status: ToolStatus,
    pub args: Value,
    pub detail: ToolDetail,
    pub duration_s: Option<f64>,
    /// The result was cut by the server; load the full row with this stored id.
    pub truncated_row: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Ok,
    /// Ended without a clear result: stopped, exit code 1 without output, file not found.
    Neutral,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolDetail {
    None,
    Terminal {
        command: String,
        output: String,
        exit_code: Option<i64>,
    },
    /// Code or file content, with a language name for highlighting when known.
    Code {
        language: Option<String>,
        text: String,
    },
    /// Unified diff.
    Diff(String),
    Todos(Vec<Todo>),
    /// Anything else, pretty-printed.
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    #[serde(default)]
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ErrorRow {
    pub message: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub retryable: bool,
}

/// What a mutation of the transcript did to its rows. Indices refer to the
/// list as it is after all previous changes of the same batch were applied.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Everything may differ: reload the list and keep the scroll at the end.
    Reset,
    Insert {
        index: usize,
        count: usize,
    },
    Remove {
        index: usize,
        count: usize,
    },
    /// The row at `index` changed in place.
    Update {
        index: usize,
    },
    /// `text` was appended to the markdown or reasoning of the row at `index`.
    Append {
        index: usize,
        text: String,
    },
}

/// Something the server waits for the user to answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    /// Identity used to answer; never answer "the latest" prompt.
    pub id: String,
    pub kind: PromptKind,
    /// The raw request, for fields the answer has to quote.
    pub raw: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PromptKind {
    Approval {
        command: String,
        description: String,
        choices: Vec<ApprovalChoice>,
    },
    Clarify {
        questions: Vec<Question>,
    },
    /// A password or key. Never logged, never stored.
    Secret {
        title: String,
        detail: String,
    },
    /// A request this client cannot answer; the user has to use another client.
    Unsupported {
        title: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApprovalChoice {
    Once,
    Session,
    Always,
    Deny,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub id: String,
    pub text: String,
    pub choices: Vec<String>,
    pub multiple: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub context_used: u64,
    pub context_max: u64,
    pub input: u64,
    pub output: u64,
    pub cost_usd: Option<f64>,
}
