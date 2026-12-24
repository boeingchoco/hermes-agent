use super::{array, field, parse};
use crate::model::{Todo, ToolDetail, ToolRow, ToolStatus};
use serde_json::Value;

pub(super) fn todos(v: &Value) -> Option<Vec<Todo>> {
    serde_json::from_value(v.get("todos")?.clone()).ok()
}

pub(super) fn call(id: &str, name: &str, args: &Value, label: &str) -> ToolRow {
    let mut args = parse(args);
    let mut name = name.to_owned();
    if name == "tool_call"
        && let [inner] = array(&args["calls"])
        && let Some(inner_name) = field(inner, "name")
    {
        name = inner_name.into();
        args = parse(&inner["arguments"]);
    }
    let summary = if !label.trim().is_empty() {
        label
    } else {
        ["command", "pattern", "query", "path", "goal", "question", "url"]
            .into_iter()
            .find_map(|k| field(&args, k))
            .or_else(|| field(&args["questions"][0], "question"))
            .or_else(|| field(&args["todos"][0], "content"))
            .unwrap_or(&name)
    }
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ");
    ToolRow {
        call_id: id.into(),
        name,
        summary,
        args,
        status: ToolStatus::Running,
        detail: ToolDetail::None,
        duration_s: None,
        truncated_row: None,
    }
}

pub(super) fn finish(tool: &mut ToolRow, result: &Value, payload: &Value) {
    let result = parse(result);
    tool.duration_s = payload["duration_s"].as_f64();
    if payload["content_truncated"] == true {
        tool.truncated_row = payload["id"].as_i64();
    }
    tool.status = status(&tool.name, &result, payload["is_error"] == true);
    tool.detail = detail(tool, &result, payload);
}

fn status(name: &str, r: &Value, flagged: bool) -> ToolStatus {
    use ToolStatus::*;
    let exit = r["exit_code"].as_i64().unwrap_or_default();
    let error = match &r["error"] {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    };
    if r["success"] == true || r["ok"] == true {
        return Ok;
    }
    if !error
        && !flagged
        && r["success"] != false
        && r["ok"] != false
        && !matches!(field(r, "status"), Some("failed" | "error"))
        && (name != "terminal" || exit == 0)
    {
        return Ok;
    }
    match name {
        "terminal" if exit != 0 && field(r, "output").is_some() => Ok,
        "terminal" if exit == 1 => Neutral,
        "read_file" if field(r, "error").is_some_and(|s| s.starts_with("File not found:")) => Neutral,
        "memory" => Warning,
        _ => Error,
    }
}

fn code(path: &str, text: String) -> ToolDetail {
    let language = path.rsplit_once('.').map(|(_, ext)| {
        match ext {
            "rs" => "rust",
            "py" => "python",
            "js" => "javascript",
            "ts" => "typescript",
            "md" => "markdown",
            "sh" => "bash",
            "yml" => "yaml",
            other => other,
        }
        .to_owned()
    });
    ToolDetail::Code { language, text }
}

fn strip_number(line: &str) -> &str {
    if let Some((number, text)) = line.split_once('|')
        && !number.trim().is_empty()
        && number.trim().bytes().all(|b| b.is_ascii_digit())
    {
        return text;
    }
    line
}

fn clean_diff(diff: &str) -> String {
    let mut chars = diff.chars();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.next() == Some('[') {
            chars.by_ref().find(|b| ('@'..='~').contains(b));
        } else {
            text.push(c);
        }
    }
    text
}

fn detail(tool: &ToolRow, r: &Value, p: &Value) -> ToolDetail {
    let args = &tool.args;
    let path = field(args, "path").or_else(|| field(r, "resolved_path")).unwrap_or_default();
    let error = field(r, "user_summary").or_else(|| field(r, "error"));
    if let Some(raw) = r.as_str() {
        return ToolDetail::Text(raw.into());
    }
    match tool.name.as_str() {
        "terminal" => ToolDetail::Terminal {
            command: field(args, "command").unwrap_or_default().into(),
            output: field(r, "output").or(error).unwrap_or_default().into(),
            exit_code: r["exit_code"].as_i64(),
        },
        _ if error.is_some() => ToolDetail::Text(error.unwrap_or_default().into()),
        "read_file" if let Some(text) = r["content"].as_str() => {
            code(path, text.split('\n').map(strip_number).collect::<Vec<_>>().join("\n"))
        }
        "write_file" if let Some(text) = args["content"].as_str() => code(path, text.into()),
        "patch" if let Some(diff) = field(r, "diff").or_else(|| field(p, "inline_diff")) => {
            ToolDetail::Diff(clean_diff(diff))
        }
        "search_files" if let Some(matches) = r["matches"].as_array() => {
            let mut lines = vec![format!("{} matches", r["total_count"].as_u64().unwrap_or(matches.len() as u64))];
            for item in matches {
                lines.push(format!(
                    "{}:{}  {}",
                    field(item, "path").unwrap_or_default(),
                    item["line"],
                    field(item, "content").unwrap_or_default()
                ));
            }
            ToolDetail::Text(lines.join("\n"))
        }
        "todo_list" if let Some(items) = todos(r) => ToolDetail::Todos(items),
        "clarify" if let Some(answers) = r["responses"].as_array() => ToolDetail::Text(
            answers
                .iter()
                .map(|a| {
                    format!(
                        "{}\n{}",
                        field(a, "question").unwrap_or_default(),
                        field(a, "user_response").or_else(|| field(a, "status")).unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
        "delegate_task" => {
            let mut lines: Vec<_> =
                ["status", "delegation_id", "summary"].into_iter().filter_map(|key| field(r, key)).collect();
            for key in ["goals", "subagent_ids"] {
                lines.extend(array(&r[key]).iter().filter_map(Value::as_str));
            }
            if lines.is_empty() { pretty(r) } else { ToolDetail::Text(lines.join("\n")) }
        }
        _ => pretty(r),
    }
}

fn pretty(value: &Value) -> ToolDetail {
    ToolDetail::Text(serde_json::to_string_pretty(value).unwrap_or_default())
}
