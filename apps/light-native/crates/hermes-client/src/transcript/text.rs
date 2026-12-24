use super::{array, field, parse};
use crate::model::{AttachmentChip, ErrorRow, RowKind, UserRow};
use serde_json::Value;

pub(super) fn content(value: &Value, chips: &mut Vec<AttachmentChip>) -> String {
    if let Some(s) = value.as_str() {
        return s.into();
    }
    let mut lines = Vec::new();
    for part in array(value) {
        if let Some(text) = field(part, "text") {
            lines.push(text);
        } else if let Some(url) =
            field(&part["image_url"], "url").or_else(|| field(part, "image_url")).or_else(|| field(part, "url"))
        {
            chip(chips, url, true);
        }
    }
    lines.join("\n")
}

fn chip(chips: &mut Vec<AttachmentChip>, path: &str, image: bool) {
    let path = path.trim();
    if path.is_empty() || chips.iter().any(|c| c.reference == path) {
        return;
    }
    let name = if path.starts_with("data:") {
        "image"
    } else {
        let mut name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        // The server puts `dashboard_<date>_<time>_<id>_` before the name at each upload.
        while let Some(rest) = name.strip_prefix("dashboard_") {
            match rest.splitn(4, '_').nth(3) {
                Some(rest) if !rest.is_empty() => name = rest,
                _ => break,
            }
        }
        name
    };
    chips.push(AttachmentChip { name: name.into(), reference: path.into(), image });
}

pub(super) fn user(text: &str, id: Option<&str>, mut chips: Vec<AttachmentChip>, steer: bool) -> UserRow {
    let mut lines = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if s.starts_with("--- Attached Context ---") || s.starts_with("--- Context Warnings ---") {
            break;
        }
        if s.starts_with("[OUT-OF-BAND USER MESSAGE") || s == "[/OUT-OF-BAND USER MESSAGE]" {
            continue;
        }
        if let Some(path) = s.strip_prefix("@image:") {
            chip(&mut chips, path, true);
        } else if let Some(path) = s.strip_prefix("MEDIA:") {
            let image = matches!(
                path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(),
                Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic")
            );
            chip(&mut chips, path, image);
        } else if lines.is_empty()
            && let Some(path) = s.strip_prefix("@file:")
        {
            chip(&mut chips, path, false);
        } else if !lines.is_empty() || !s.is_empty() {
            lines.push(line);
        }
    }
    UserRow {
        text: lines.join("\n").trim_end().into(),
        attachments: chips,
        steer,
        submission_id: id.map(str::to_owned),
        ..UserRow::default()
    }
}

pub(super) fn reasoning(row: &Value) -> String {
    ["display_reasoning", "reasoning", "reasoning_content"]
        .into_iter()
        .find_map(|k| field(row, k))
        .map(str::to_owned)
        .unwrap_or_else(|| content(&parse(&row["reasoning_details"]), &mut Vec::new()))
}

pub(super) fn error(message: &str, meta: &Value) -> RowKind {
    let surface = &meta["error_surface"];
    let mut parts = Vec::new();
    if let Some(error) = field(meta, "error")
        && error != message
    {
        parts.push(error);
    }
    if !message.is_empty() {
        parts.push(message);
    }
    RowKind::Error(ErrorRow {
        message: parts.join("\n\n"),
        provider: field(surface, "provider").map(str::to_owned),
        model: field(surface, "model").map(str::to_owned),
        retryable: surface["retryable"] == true,
    })
}

pub(super) fn notice(kind: &str, body: &str, meta: &Value) -> Option<RowKind> {
    let default = match kind {
        "failed_turn" => return Some(error(body, meta)),
        "process_complete" => "Background process finished",
        "async_delegation_complete" => "Subagent task completed",
        "model_switch" => "Model changed",
        "personality_switch" => "Personality changed",
        "auto_continue" => "Resumed interrupted turn",
        "content_refused" => field(&meta["content_refused"], "notice").unwrap_or("Content refused"),
        "plugin_card" => body,
        _ => return None,
    };
    let title = field(meta, "display_text").unwrap_or(default);
    let body = match kind {
        "async_delegation_complete" => body
            .split_once("--- ✓ TASK")
            .and_then(|(_, task)| task.split_once("---"))
            .map(|(_, s)| s)
            .unwrap_or_default(),
        _ => body,
    }
    .trim();
    Some(RowKind::Notice { title: title.into(), body: (!body.is_empty() && body != title).then(|| body.into()) })
}
