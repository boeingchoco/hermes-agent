//! Between the JSON of the gateway and the types of `api.rs`. Pure functions only.

use crate::api::{
    Applied, Model, ModelProvider, Models, Profile, Receipt, Sidebar, SlashCommand, SlashResult, Submit, SubmitMode,
};
use crate::error::{Error, Result};
use crate::model::{Prompt, SessionKey, SessionSummary, Slice};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use std::collections::HashSet;
use url::form_urlencoded::Serializer;

/// Sources of conversations that live on another platform.
pub(crate) const MESSAGING: &str = "telegram,discord,slack,teams,mattermost,matrix,signal,whatsapp,whatsapp_cloud,bluebubbles,\
photon,homeassistant,email,sms,irc,line,simplex,buzz,ntfy,raft,webhook,api_server,googlechat,google_chat,weixin,wecom,\
qqbot,yuanbao,dingtalk,feishu";
/// Runs of the machinery, not chats.
pub(crate) const INTERNAL: &str = "acp,kanban,oneshot,subagent,tool";

pub(crate) fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

pub(crate) fn optional(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

pub(crate) fn required(value: &Value, name: &str) -> Result<String> {
    optional(&value[name]).ok_or_else(|| Error::Protocol(format!("an answer without {name}")))
}

pub(crate) fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(crate) fn strings(value: &Value) -> Vec<String> {
    list(value).iter().filter_map(optional).collect()
}

pub(crate) fn integer(value: &Value) -> i64 {
    value.as_i64().unwrap_or_default()
}

/// Lists send booleans, single rows send 0 and 1.
fn flag(value: &Value) -> bool {
    value.as_bool().unwrap_or_else(|| value.as_i64().is_some_and(|number| number != 0))
}

/// Text without quotes, numbers as they are.
pub(crate) fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

pub(crate) fn merge(target: &mut Value, fields: &Value) {
    for (name, value) in fields.as_object().into_iter().flatten() {
        target[name] = value.clone();
    }
}

pub(crate) fn encode(part: &str) -> String {
    utf8_percent_encode(part, NON_ALPHANUMERIC).to_string()
}

pub(crate) fn session_path(key: &SessionKey, rest: &str, query: &[(&str, &str)]) -> String {
    let mut params = Serializer::new(String::new());
    params.extend_pairs(query);
    if !key.profile.is_empty() {
        params.append_pair("profile", &key.profile);
    }
    let params = params.finish();
    let mark = if params.is_empty() { "" } else { "?" };
    format!("/api/sessions/{}{rest}{mark}{params}", encode(&key.id))
}

pub(crate) fn with_session(mut params: Value, key: &SessionKey) -> Value {
    params["session_id"] = key.id.clone().into();
    params
}

pub(crate) fn config_params(profile: &str, session: Option<&SessionKey>, key: &str) -> Value {
    let params = json!({"key": key, "profile": profile});
    match session {
        Some(session) => with_session(params, session),
        None => params,
    }
}

pub(crate) fn profile(row: &Value) -> Option<Profile> {
    let name = optional(&row["name"])?;
    Some(Profile {
        label: optional(&row["display_name"]).unwrap_or_else(|| name.clone()),
        is_default: row["is_default"] == true,
        model: optional(&row["model"]),
        provider: optional(&row["provider"]),
        name,
    })
}

fn is_messaging(source: &str) -> bool {
    MESSAGING.split(',').any(|known| known == source)
}

/// `profile` fills in for rows that do not name theirs.
pub(crate) fn summary(row: &Value, profile: Option<&str>) -> SessionSummary {
    let trimmed = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let title = trimmed(&row["title"]);
    let source = text(&row["source"]);
    let slice = match source.as_str() {
        "cron" => Slice::Cron,
        source if is_messaging(source) => Slice::Messaging,
        _ => Slice::Recent,
    };
    SessionSummary {
        id: optional(&row["id"]).unwrap_or_else(|| text(&row["session_id"])),
        profile: optional(&row["profile"]).or_else(|| profile.map(str::to_owned)).unwrap_or_default(),
        has_title: title.is_some(),
        label: title.or_else(|| trimmed(&row["preview"])).unwrap_or_default(),
        source,
        slice,
        last_active: row["last_active"].as_f64().unwrap_or_default(),
        message_count: row["message_count"].as_u64().unwrap_or_default(),
        model: optional(&row["model"]),
        cwd: optional(&row["cwd"]),
        archived: flag(&row["archived"]),
        pinned: flag(&row["pinned"]),
        unread: flag(&row["unread"]),
    }
}

/// Whether a single row belongs in the chat list, by the rules the server uses for the whole list.
pub(crate) fn is_listed(row: &Value) -> bool {
    let internal = row["source"].as_str().is_some_and(|source| INTERNAL.split(',').any(|known| known == source));
    !internal
        && !flag(&row["archived"])
        && !flag(&row["hidden"])
        && row["message_count"].as_u64() != Some(0)
        && row["end_reason"] != "compression"
}

/// The rows of a list answer without repeats: pinned rows are added to every page.
pub(crate) fn rows(part: &Value) -> Option<Vec<SessionSummary>> {
    let mut seen = HashSet::new();
    let rows = part["sessions"].as_array()?.iter().map(|row| summary(row, None));
    Some(rows.filter(|row| seen.insert((row.profile.clone(), row.id.clone()))).collect())
}

pub(crate) fn sidebar(body: &Value) -> Sidebar {
    // A new branch still has the source "gui" and shows up under messaging as well.
    let only = |part: &Value, slice: Slice| {
        rows(part).map(|mut rows| {
            rows.retain(|row| row.slice == slice);
            rows
        })
    };
    let truncated = body["recents"]["profiles_truncated"].as_object();
    Sidebar {
        recents: only(&body["recents"], Slice::Recent),
        messaging: only(&body["messaging"], Slice::Messaging),
        cron: only(&body["cron"], Slice::Cron),
        has_more: truncated.is_some_and(|profiles| profiles.values().any(|more| more == true)),
    }
}

pub(crate) fn submit_params(submit: &Submit) -> Result<Value> {
    let (images, files): (Vec<_>, Vec<_>) = submit.attachments.iter().partition(|attachment| attachment.image);
    let mut text = submit.text.clone();
    if text.trim().is_empty() {
        if submit.attachments.is_empty() {
            return Err(Error::Invalid("There is nothing to send.".into()));
        }
        // The server would run a turn without any words.
        text = if files.is_empty() { "What do you see in this image?".into() } else { String::new() };
    }
    if !files.is_empty() {
        let files: Vec<_> = files.iter().map(|file| file.reference.as_str()).collect();
        text = format!("{}\n\n{text}", files.join("\n")).trim_end().to_owned();
    }
    // Without `submission_id` the server treats this socket as an old client from then on.
    let mut params = json!({"text": text, "submission_id": submit.submission_id, "clarify_batch": true});
    if !images.is_empty() {
        let images = images.iter().map(|image| json!({"path": image.reference, "mime": image.mime}));
        params["attachments"] = images.collect();
    }
    match &submit.mode {
        SubmitMode::Now => {}
        SubmitMode::Queue => params["queued"] = true.into(),
        SubmitMode::Interrupt { admission_id } => params["interrupt_admission_id"] = admission_id.clone().into(),
    }
    if let Some(goal) = &submit.goal_resume {
        params["goal_resume"] = goal.clone();
    }
    Ok(params)
}

pub(crate) fn to_receipt(value: &Value) -> Receipt {
    Receipt {
        admission_id: text(&value["admission_id"]),
        status: text(&value["status"]),
        outcome: optional(&value["outcome"]),
        generation: value["execution_generation"].as_i64(),
    }
}

/// Batches of questions, `sudo` and `secret` are JSON-RPC requests of the server; the rest are events.
pub(crate) fn is_request(prompt: &Prompt) -> bool {
    prompt.id.starts_with("srq-") || prompt.raw["method"].is_string()
}

pub(crate) fn applied(result: &Value) -> Applied {
    match result["status"].as_str() {
        Some("deferred") => Applied::NextTurn,
        Some("confirmation_required") => {
            Applied::Confirm { token: text(&result["confirm"]), message: text(&result["confirm_message"]) }
        }
        _ => Applied::Now,
    }
}

pub(crate) fn models(body: &Value) -> Models {
    let provider = |row: &Value| ModelProvider {
        slug: text(&row["slug"]),
        name: optional(&row["name"]).unwrap_or_else(|| text(&row["slug"])),
        aliases: strings(&row["aliases"]),
        models: (strings(&row["models"]).into_iter())
            .map(|id| {
                let known = &row["capabilities"][&id];
                Model { reasoning: known["reasoning"].as_bool(), fast: known["fast"].as_bool(), id }
            })
            .collect(),
    };
    Models {
        model: text(&body["model"]),
        provider: text(&body["provider"]),
        providers: list(&body["providers"]).iter().map(provider).collect(),
    }
}

pub(crate) fn slash_catalog(body: &Value) -> Vec<SlashCommand> {
    let aliases = |name: &str| {
        let canon = body["canon"].as_object().into_iter().flatten();
        canon.filter(|(alias, target)| *target == name && *alias != name).map(|(alias, _)| alias.clone()).collect()
    };
    let command = |pair: &Value| {
        let name = optional(&pair[0])?;
        let known = &body["commands"][&name];
        // Those only make sense in a terminal, on a messaging platform or on their own pages.
        if matches!(known["desktop"].as_str(), Some("terminal" | "messaging" | "settings" | "advanced" | "hidden")) {
            return None;
        }
        let skill = !body["skills"][&name].is_null();
        Some(SlashCommand {
            description: text(&pair[1]),
            aliases: aliases(&name),
            options: strings(&body["sub"][&name]),
            takes_text: skill || matches!(known["argument_mode"].as_str(), Some("text" | "mixed")),
            skill,
            on_server: skill || known["slash_exec"] == true,
            name,
        })
    };
    list(&body["pairs"]).iter().filter_map(command).collect()
}

pub(crate) fn slash_result(result: &Value) -> SlashResult {
    let message = || text(&result["message"]);
    match result["type"].as_str() {
        Some("skill" | "send") => SlashResult::Submit {
            text: message(),
            display: optional(&result["display"]).unwrap_or_else(message),
            notice: optional(&result["notice"]),
            goal_resume: Some(result["goal_resume"].clone()).filter(|goal| !goal.is_null()),
        },
        Some("prefill") => SlashResult::Prefill(message()),
        Some("alias") => SlashResult::Alias(text(&result["target"])),
        _ => SlashResult::Output(text(&result["output"])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Attachment;

    fn key(id: &str) -> SessionKey {
        SessionKey { profile: "work".into(), id: id.into() }
    }

    #[test]
    fn paths_carry_the_profile() {
        assert_eq!(
            session_path(&key("local-1"), "/messages", &[("limit", "5")]),
            "/api/sessions/local%2D1/messages?limit=5&profile=work"
        );
        let nameless = SessionKey { profile: String::new(), id: "a/b".into() };
        assert_eq!(session_path(&nameless, "", &[]), "/api/sessions/a%2Fb");
    }

    #[test]
    fn a_row_becomes_a_summary() {
        let row = json!({"id":"s1","source":"local","title":"  ","preview":" 안녕 ","archived":0,"pinned":1,"unread":true,
            "last_active":17.5,"message_count":4,"model":"m","cwd":null});
        let summary = summary(&row, Some("work"));
        assert_eq!((summary.label.as_str(), summary.has_title, summary.profile.as_str()), ("안녕", false, "work"));
        assert_eq!(
            (summary.archived, summary.pinned, summary.unread, summary.slice),
            (false, true, true, Slice::Recent)
        );
        assert!(is_listed(&row));
        for (field, value) in [
            ("archived", json!(1)),
            ("hidden", json!(true)),
            ("message_count", json!(0)),
            ("end_reason", json!("compression")),
            ("source", json!("tool")),
        ] {
            let mut row = row.clone();
            row[field] = value;
            assert!(!is_listed(&row), "{field}");
        }
    }

    #[test]
    fn a_failed_part_is_not_an_empty_part() {
        let row = |id: &str, source: &str| json!({"id":id,"profile":"default","source":source});
        let body = json!({
            "recents":{"sessions":[row("a","gui"),row("a","gui"),row("b","cli")],"profiles_truncated":{"default":true}},
            "cron":{"failed":true,"errors":["x"]},
            "messaging":{"sessions":[row("a","gui"),row("t","telegram")]}});
        let sidebar = sidebar(&body);
        let ids = |rows: &Option<Vec<SessionSummary>>| {
            rows.as_ref().map(|rows| rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>())
        };
        assert_eq!(ids(&sidebar.recents), Some(vec!["a".into(), "b".into()]));
        assert_eq!(ids(&sidebar.messaging), Some(vec!["t".into()]));
        assert_eq!(ids(&sidebar.cron), None);
        assert!(sidebar.has_more);
    }

    #[test]
    fn submit_puts_files_into_the_text_and_images_beside_it() {
        let mut submit = Submit::new("읽어 줘");
        let image =
            Attachment { name: "a.png".into(), mime: "image/png".into(), image: true, reference: "/srv/a.png".into() };
        let file = Attachment {
            name: "m.txt".into(),
            mime: "text/plain".into(),
            image: false,
            reference: "@file:m.txt".into(),
        };
        submit.attachments = vec![image.clone(), file];
        submit.mode = SubmitMode::Queue;
        let params = submit_params(&submit).unwrap();
        assert_eq!(params["text"], "@file:m.txt\n\n읽어 줘");
        assert_eq!(params["attachments"], json!([{"path":"/srv/a.png","mime":"image/png"}]));
        assert_eq!((&params["queued"], &params["submission_id"]), (&json!(true), &json!(submit.submission_id)));

        let picture_only = Submit { attachments: vec![image], ..Submit::new(" ") };
        assert_eq!(submit_params(&picture_only).unwrap()["text"], "What do you see in this image?");
        assert_eq!(submit_params(&Submit::new(" \n")).unwrap_err().reason(), "invalid");
    }

    #[test]
    fn model_changes_have_three_results() {
        assert_eq!(applied(&json!({"operation":"model","revision":1})), Applied::Now);
        assert_eq!(applied(&json!({"status":"deferred"})), Applied::NextTurn);
        let ask = json!({"status":"confirmation_required","confirm":"T","confirm_message":"Large"});
        assert_eq!(applied(&ask), Applied::Confirm { token: "T".into(), message: "Large".into() });
    }

    #[test]
    fn slash_answers() {
        let skill = slash_result(&json!({"type":"skill","message":"[IMPORTANT …","display":"/arxiv x"}));
        assert!(
            matches!(skill, SlashResult::Submit { display, notice: None, goal_resume: None, .. } if display == "/arxiv x")
        );
        assert_eq!(slash_result(&json!({"type":"exec","output":"ok"})), SlashResult::Output("ok".into()));
        let catalog = slash_catalog(&json!({
            "pairs":[["/new","New"],["/redraw","Repaint"],["/arxiv","Papers"],["/reasoning","Effort"]],
            "canon":{"/new":"/new","/reset":"/new"},"sub":{"/reasoning":["low","high"]},"skills":{"/arxiv":{"usage":0}},
            "commands":{"/new":{"argument_mode":"text","desktop":null,"slash_exec":false},"/redraw":{"desktop":"terminal"},
                "/reasoning":{"argument_mode":"options","slash_exec":true}}}));
        let names: Vec<_> = catalog.iter().map(|c| (c.name.as_str(), c.on_server, c.skill)).collect();
        assert_eq!(names, [("/new", false, false), ("/arxiv", true, true), ("/reasoning", true, false)]);
        assert_eq!(
            (&catalog[0].aliases, &catalog[2].options),
            (&vec!["/reset".to_owned()], &vec!["low".to_owned(), "high".to_owned()])
        );
    }
}
