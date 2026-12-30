//! What each Slack tool does, on Slack's Web API (and `client.counts` for unreads, the web app's own count of them).
//! Answers are JSON for the agent; people and channels are named as people read them (`@ada`, `#general`).

use std::path::PathBuf;

use base64::Engine;
use serde_json::{Value, json};

use crate::directory::channel_of;
use crate::format::{self, is_activity, since};
use crate::mcp::{Live, now_secs};
use crate::people;
use crate::slack::SlackError;
use rmcp::model::JsonObject;

/// The most a file download reads.
const MAX_FILE: usize = 5 * 1024 * 1024;
/// The most one message's files hold together (they are read into memory).
const MAX_UPLOAD: u64 = 100 * 1024 * 1024;
/// The most files one message takes (Slack's own limit in its app).
const MAX_UPLOAD_FILES: usize = 10;

fn arg<'a>(args: &'a JsonObject, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default()
}

fn flag(args: &JsonObject, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true"))).unwrap_or(default)
}

fn number(args: &JsonObject, key: &str, default: u64, max: u64) -> u64 {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(default).clamp(1, max)
}

fn required<'a>(args: &'a JsonObject, key: &str) -> Result<&'a str, SlackError> {
    let v = arg(args, key);
    if v.is_empty() {
        return Err(SlackError::Slack(format!("{key} is needed")));
    }
    Ok(v)
}

/// Runs one tool (not the session ones).
pub async fn call(live: &Live, name: &str, args: &JsonObject) -> Result<Value, SlackError> {
    match name {
        "conversations_history" => history(live, args).await,
        "conversations_replies" => replies(live, args).await,
        "conversations_search_messages" => search(live, args).await,
        "conversations_unreads" => unreads(live, args).await,
        "channels_list" => channels_list(live, args).await,
        "channels_me" => channels_me(live, args).await,
        "users_search" => users_search(live, args).await,
        "usergroups_list" => usergroups_list(live, args).await,
        "saved_list" => saved_list(live, args).await,
        "attachment_get_data" => attachment(live, args).await,
        "attachment_upload" => upload(live, args).await,
        "conversations_add_message" => post(live, args).await,
        "reactions_add" => reaction(live, args, "reactions.add").await,
        "reactions_remove" => reaction(live, args, "reactions.remove").await,
        "conversations_mark" => mark(live, args).await,
        "conversations_join" => membership(live, args, "conversations.join").await,
        "conversations_leave" => membership(live, args, "conversations.leave").await,
        "saved_update" => saved_update(live, args).await,
        "usergroups_me" => usergroups_me(live, args).await,
        other => Err(SlackError::Slack(format!("there is no tool called {other}"))),
    }
}

async fn channel(live: &Live, args: &JsonObject) -> Result<String, SlackError> {
    live.directory.channel_id(&live.slack, required(args, "channel_id")?).await
}

async fn messages(live: &Live, list: Option<&Vec<Value>>, activity: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for m in list.into_iter().flatten() {
        if !activity && is_activity(m) {
            continue;
        }
        out.push(format::message(&live.slack, &live.directory, m).await);
    }
    out
}

fn next_cursor(v: &Value) -> Value {
    match v.pointer("/response_metadata/next_cursor").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => json!(c),
        _ => Value::Null,
    }
}

async fn history(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let id = channel(live, args).await?;
    let limit = match arg(args, "limit") {
        "" => "1d",
        l => l,
    };
    let mut params = vec![("channel", id.clone())];
    match (since(limit, now_secs()), limit.parse::<u64>()) {
        (Some(oldest), _) => {
            params.push(("oldest", oldest.to_string()));
            params.push(("limit", "200".to_string()));
        }
        (None, Ok(n)) => params.push(("limit", n.clamp(1, 200).to_string())),
        (None, Err(_)) => return Err(SlackError::Slack("limit is a range (1d, 7d, 2w) or a number".into())),
    }
    if !arg(args, "cursor").is_empty() {
        params.push(("cursor", arg(args, "cursor").to_string()));
    }
    let v = live.slack.call("conversations.history", &params).await?;
    let list = messages(live, v.get("messages").and_then(Value::as_array), flag(args, "include_activity_messages", false)).await;
    Ok(json!({ "channel": id, "messages": list, "next_cursor": next_cursor(&v) }))
}

async fn replies(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let id = channel(live, args).await?;
    let mut params = vec![("channel", id.clone()), ("ts", required(args, "thread_ts")?.to_string()), ("limit", number(args, "limit", 100, 1000).to_string())];
    if !arg(args, "cursor").is_empty() {
        params.push(("cursor", arg(args, "cursor").to_string()));
    }
    let v = live.slack.call("conversations.replies", &params).await?;
    let list = messages(live, v.get("messages").and_then(Value::as_array), flag(args, "include_activity_messages", false)).await;
    Ok(json!({ "channel": id, "messages": list, "next_cursor": next_cursor(&v) }))
}

/// Slack's search syntax from the filters: `in:`, `from:`, `with:`, `before:`, `after:`, `on:`, `during:`, `is:thread`.
async fn search(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let mut query = arg(args, "search_query").to_string();
    let mut add = |part: String| {
        if !query.is_empty() {
            query.push(' ');
        }
        query.push_str(&part);
    };
    let in_channel = arg(args, "filter_in_channel");
    if !in_channel.is_empty() {
        add(format!(
            "in:{}",
            if in_channel.starts_with('#') || in_channel.starts_with('C') || in_channel.starts_with('G') {
                in_channel.to_string()
            } else {
                format!("#{in_channel}")
            }
        ));
    }
    for (key, op) in [("filter_in_im_or_mpim", "in"), ("filter_users_from", "from"), ("filter_users_with", "with")] {
        let who = arg(args, key);
        if !who.is_empty() {
            add(format!("{op}:{}", if who.starts_with('@') || who.starts_with('U') { who.to_string() } else { format!("@{who}") }));
        }
    }
    for (key, op) in [("filter_date_before", "before"), ("filter_date_after", "after"), ("filter_date_on", "on"), ("filter_date_during", "during")] {
        let when = arg(args, key);
        if !when.is_empty() {
            add(format!("{op}:{when}"));
        }
    }
    if flag(args, "filter_threads_only", false) {
        add("is:thread".to_string());
    }
    if query.trim().is_empty() {
        return Err(SlackError::Slack("give search_query or a filter".into()));
    }
    let page = arg(args, "cursor").parse::<u64>().unwrap_or(1).max(1);
    let count = number(args, "limit", 20, 100);
    let v = live
        .slack
        .call("search.messages", &[("query", query.clone()), ("count", count.to_string()), ("page", page.to_string()), ("sort", "timestamp".to_string())])
        .await?;
    let mut list = Vec::new();
    for m in v.pointer("/messages/matches").and_then(Value::as_array).into_iter().flatten() {
        let mut item = format::message(&live.slack, &live.directory, m).await;
        let where_ = m
            .pointer("/channel/name")
            .and_then(Value::as_str)
            .map(|n| format!("#{n}"))
            .or_else(|| m.pointer("/channel/id").and_then(Value::as_str).map(str::to_string));
        if let (Some(o), Some(w)) = (item.as_object_mut(), where_) {
            o.insert("channel".into(), json!(w));
        }
        list.push(item);
    }
    let pages = v.pointer("/messages/paging/pages").and_then(Value::as_u64).unwrap_or(1);
    let next = if page < pages { json!(format!("{}", page + 1)) } else { Value::Null };
    Ok(json!({ "query": query, "total": v.pointer("/messages/total").and_then(Value::as_u64).unwrap_or(0), "messages": list, "next_cursor": next }))
}

/// Unread conversations from `client.counts` (the web app's own unread counts), with their unread messages.
async fn unreads(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let counts = live.slack.call("client.counts", &[("thread_counts_by_channel", "true".to_string())]).await?;
    let kinds = match arg(args, "channel_types") {
        "dm" => vec!["ims"],
        "group_dm" => vec!["mpims"],
        "channels" => vec!["channels"],
        _ => vec!["ims", "mpims", "channels"],
    };
    let muted = if flag(args, "include_muted", false) { Vec::new() } else { muted_channels(live).await };
    let mentions_only = flag(args, "mentions_only", false);
    let mut unread: Vec<(String, u64, String)> = Vec::new();
    for kind in kinds {
        for c in counts.get(kind).and_then(Value::as_array).into_iter().flatten() {
            let id = c.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            let has = c.get("has_unreads").and_then(Value::as_bool).unwrap_or(false);
            let mentions = c.get("mention_count").and_then(Value::as_u64).unwrap_or(0);
            if id.is_empty() || !has || muted.contains(&id) || (mentions_only && mentions == 0 && kind != "ims") {
                continue;
            }
            let last_read = c.get("last_read").and_then(Value::as_str).unwrap_or("0").to_string();
            unread.push((id, mentions + u64::from(kind == "ims"), last_read));
        }
    }
    unread.sort_by_key(|a| std::cmp::Reverse(a.1));
    unread.truncate(number(args, "max_channels", 50, 200) as usize);
    let with_messages = flag(args, "include_messages", true);
    let per = number(args, "max_messages_per_channel", 10, 100);
    let mut out = Vec::new();
    for (id, mentions, last_read) in unread {
        let name = live.directory.channel_name(&id).await.unwrap_or_else(|| id.clone());
        let mut item = json!({ "channel": id, "name": name, "mentions": mentions });
        if with_messages {
            let v = live.slack.call("conversations.history", &[("channel", id.clone()), ("oldest", last_read), ("limit", per.to_string())]).await;
            if let (Ok(v), Some(o)) = (v, item.as_object_mut()) {
                o.insert("messages".into(), json!(messages(live, v.get("messages").and_then(Value::as_array), false).await));
            }
        }
        out.push(item);
    }
    Ok(json!({ "unread": out }))
}

async fn muted_channels(live: &Live) -> Vec<String> {
    let Ok(v) = live.slack.call("users.prefs.get", &[]).await else { return Vec::new() };
    v.pointer("/prefs/muted_channels").and_then(Value::as_str).unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

async fn channels_list(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let (mut all, complete) = live.directory.channels(&live.slack, Some(std::time::Instant::now() + std::time::Duration::from_secs(20))).await?;
    let query = arg(args, "query").trim_start_matches('#').to_lowercase();
    let types = arg(args, "channel_types");
    all.retain(|c| {
        (query.is_empty() || c.name.to_lowercase().contains(&query))
            && (types.is_empty() || (c.private && types.contains("private")) || (!c.private && types.contains("public")))
    });
    all.sort_by(|a, b| b.members.cmp(&a.members).then_with(|| a.name.cmp(&b.name)));
    let start = arg(args, "cursor").parse::<usize>().unwrap_or(0);
    let limit = number(args, "limit", 100, 1000) as usize;
    let total = all.len();
    let page: Vec<_> = all.into_iter().skip(start).take(limit).collect();
    let next = if start + page.len() < total { json!(format!("{}", start + page.len())) } else { Value::Null };
    let mut answer = json!({ "total": total, "channels": page, "next_cursor": next });
    if !complete {
        answer["note"] = json!(
            "Not every channel yet: Slack gives this workspace's channel list slowly, and the rest is being read in the background. These are the ones read so far, with every channel you are in."
        );
    }
    Ok(answer)
}

async fn channels_me(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let types = match arg(args, "channel_types") {
        "" => "public_channel,private_channel",
        t => t,
    };
    let mut params = vec![("types", types.to_string()), ("exclude_archived", "true".to_string()), ("limit", number(args, "limit", 200, 1000).to_string())];
    if !arg(args, "cursor").is_empty() {
        params.push(("cursor", arg(args, "cursor").to_string()));
    }
    let v = live.slack.call("users.conversations", &params).await?;
    let mut list = Vec::new();
    for c in v.get("channels").and_then(Value::as_array).into_iter().flatten() {
        let Some(mut ch) = channel_of(c) else { continue };
        if let Some(user) = c.get("user").and_then(Value::as_str) {
            ch.name = live.directory.handle(&live.slack, user).await;
        }
        list.push(ch);
    }
    Ok(json!({ "channels": list, "next_cursor": next_cursor(&v) }))
}

async fn users_search(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let query = required(args, "query")?;
    let limit = number(args, "limit", 10, 100) as usize;
    let mut found = people::search(&live.slack, query, limit).await?;
    // Slack's people search does not match a dotted handle whole (`ada.lovelace`): its first part is searched, and the
    // ones whose handle begins with it kept.
    let wanted = query.trim_start_matches('@').to_lowercase();
    if found.is_empty() && wanted.contains(['.', '_', '-']) && !wanted.contains('@') {
        let first = wanted.split(['.', '_', '-']).next().unwrap_or_default();
        if !first.is_empty() {
            found = people::search(&live.slack, first, 50).await?.into_iter().filter(|p| p.name.to_lowercase().starts_with(&wanted)).take(limit).collect();
        }
    }
    live.directory.learn(found.clone()).await;
    Ok(json!({ "people": found }))
}

async fn usergroups_list(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let v = live
        .slack
        .call(
            "usergroups.list",
            &[
                ("include_users", flag(args, "include_users", false).to_string()),
                ("include_count", flag(args, "include_count", true).to_string()),
                ("include_disabled", flag(args, "include_disabled", false).to_string()),
            ],
        )
        .await?;
    let groups: Vec<Value> = v
        .get("usergroups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|g| {
            let mut o = json!({ "id": g.get("id"), "handle": g.get("handle").and_then(Value::as_str).map(|h| format!("@{h}")), "name": g.get("name"), "description": g.get("description") });
            if let Some(map) = o.as_object_mut() {
                if let Some(n) = g.get("user_count") {
                    map.insert("members".into(), n.clone());
                }
                if let Some(users) = g.get("users") {
                    map.insert("users".into(), users.clone());
                }
            }
            o
        })
        .collect();
    Ok(json!({ "usergroups": groups }))
}

async fn saved_list(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let filter = match arg(args, "filter") {
        "" => "saved",
        f => f,
    };
    let mut params = vec![("filter", filter.to_string()), ("limit", number(args, "limit", 50, 200).to_string())];
    if !arg(args, "cursor").is_empty() {
        params.push(("cursor", arg(args, "cursor").to_string()));
    }
    let v = live.slack.call("saved.list", &params).await?;
    let items = v.get("saved_items").or_else(|| v.get("items")).cloned().unwrap_or_else(|| json!([]));
    Ok(json!({ "items": items, "next_cursor": next_cursor(&v) }))
}

async fn attachment(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let v = live.slack.call("files.info", &[("file", required(args, "file_id")?.to_string())]).await?;
    let file = v.get("file").cloned().unwrap_or_default();
    let url = file.get("url_private_download").or_else(|| file.get("url_private")).and_then(Value::as_str).unwrap_or_default();
    let bytes = live.slack.download(url, MAX_FILE).await?;
    let mime = file.get("mimetype").and_then(Value::as_str).unwrap_or_default();
    let name = file.get("name").and_then(Value::as_str).unwrap_or_default();
    let texty = mime.starts_with("text/") || mime.contains("json") || mime.contains("xml") || mime.contains("csv");
    let content = match (texty, String::from_utf8(bytes.clone())) {
        (true, Ok(t)) => json!({ "encoding": "text", "content": t }),
        _ => json!({ "encoding": "base64", "content": base64::engine::general_purpose::STANDARD.encode(&bytes) }),
    };
    Ok(json!({ "name": name, "mimetype": mime, "size": file.get("size"), "file": content }))
}

/// Where SLACK_MCP_ADD_MESSAGE_TOOL lets a message go: every channel, these (`C1,C2`), or all but these (`!C1`).
fn may_post(channel: &str) -> bool {
    std::env::var("SLACK_MCP_ADD_MESSAGE_TOOL").map_or(true, |rule| allowed_by(&rule, channel))
}

fn allowed_by(rule: &str, channel: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() || matches!(rule, "true" | "1" | "yes" | "on") {
        return true;
    }
    if let Some(except) = rule.strip_prefix('!') {
        return !except.split(',').map(str::trim).any(|c| c == channel);
    }
    rule.split(',').map(str::trim).any(|c| c == channel)
}

/// The message's blocks as Slack takes them (a JSON list), when any are given.
fn blocks(args: &JsonObject) -> Result<Option<String>, SlackError> {
    match args.get("blocks") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) if list.is_empty() => Ok(None),
        Some(list @ Value::Array(_)) => Ok(Some(list.to_string())),
        Some(_) => Err(SlackError::Slack("blocks is a list of Block Kit blocks".into())),
    }
}

/// The channel a message or a file goes to, when posting there is allowed.
async fn posting_channel(live: &Live, args: &JsonObject) -> Result<String, SlackError> {
    let id = channel(live, args).await?;
    if !may_post(&id) {
        return Err(SlackError::Slack(format!("posting to {id} is not allowed by SLACK_MCP_ADD_MESSAGE_TOOL")));
    }
    Ok(id)
}

async fn post(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let id = posting_channel(live, args).await?;
    let mut params = vec![("channel", id.clone()), ("text", required(args, "text")?.to_string()), ("mrkdwn", "true".to_string())];
    if let Some(blocks) = blocks(args)? {
        params.push(("blocks", blocks));
    }
    if !arg(args, "thread_ts").is_empty() {
        params.push(("thread_ts", arg(args, "thread_ts").to_string()));
    }
    let v = live.slack.call("chat.postMessage", &params).await?;
    Ok(json!({ "posted": true, "channel": v.get("channel"), "ts": v.get("ts") }))
}

/// A file read from this Mac, ready to send.
#[derive(Debug, PartialEq, Eq)]
struct LocalFile {
    name: String,
    bytes: Vec<u8>,
}

/// The files to send: a list of paths (or one path), each absolute or from `~`.
fn file_paths(args: &JsonObject) -> Result<Vec<PathBuf>, SlackError> {
    let written: Vec<&str> = match args.get("file_paths") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(list)) => {
            list.iter().map(Value::as_str).collect::<Option<_>>().ok_or_else(|| SlackError::Input("file_paths is a list of paths".into()))?
        }
        _ => Vec::new(),
    };
    if written.is_empty() {
        return Err(SlackError::Input("file_paths is needed: the files' full paths".into()));
    }
    if written.len() > MAX_UPLOAD_FILES {
        return Err(SlackError::Input(format!("a message takes at most {MAX_UPLOAD_FILES} files")));
    }
    written
        .into_iter()
        .map(|p| {
            let path = match (p.strip_prefix("~/"), std::env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(p),
            };
            // This program's own folder is wherever its client started it, so a relative path would name a surprise.
            if path.is_absolute() { Ok(path) } else { Err(SlackError::Input(format!("{p}: give the file's full path"))) }
        })
        .collect()
}

/// Reads every file, or says which one cannot be sent and why.
async fn read_files(paths: &[PathBuf]) -> Result<Vec<LocalFile>, SlackError> {
    let mut files = Vec::new();
    let mut total = 0;
    for path in paths {
        let refuse = |why: String| SlackError::Input(format!("{}: {why}", path.display()));
        let about = tokio::fs::metadata(path).await.map_err(|e| refuse(e.to_string()))?;
        if !about.is_file() {
            return Err(refuse("not a file".into()));
        }
        if about.len() == 0 {
            return Err(refuse("the file is empty, and Slack takes no empty files".into()));
        }
        total += about.len();
        if total > MAX_UPLOAD {
            return Err(refuse(format!("the files are over {} MB together", MAX_UPLOAD / 1024 / 1024)));
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        files.push(LocalFile { name, bytes: tokio::fs::read(path).await.map_err(|e| refuse(e.to_string()))? });
    }
    Ok(files)
}

/// Posts files as one message. Every file is read, then sent, before Slack is asked to post any, so one that fails
/// leaves nothing in the channel.
async fn upload(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let files = read_files(&file_paths(args)?).await?;
    let id = posting_channel(live, args).await?;
    let mut sent = Vec::new();
    for file in files {
        let v = live.slack.call("files.getUploadURLExternal", &[("filename", file.name.clone()), ("length", file.bytes.len().to_string())]).await?;
        let given = |key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        live.slack.upload(&given("upload_url"), file.bytes).await?;
        sent.push(json!({ "id": given("file_id"), "title": file.name }));
    }
    let mut params = vec![("files", json!(sent).to_string()), ("channel_id", id.clone())];
    for (key, param) in [("text", "initial_comment"), ("thread_ts", "thread_ts")] {
        if !arg(args, key).is_empty() {
            params.push((param, arg(args, key).to_string()));
        }
    }
    live.slack.call("files.completeUploadExternal", &params).await?;
    let first = sent.first().and_then(|f| f.get("id")).and_then(Value::as_str).unwrap_or_default();
    match shared_ts(live, first, &id).await {
        Some(ts) => Ok(json!({ "posted": true, "channel": id, "ts": ts, "files": sent })),
        None => Ok(json!({
            "posted": "not seen yet", "channel": id, "files": sent,
            "note": "Slack took the files but does not show them in the channel yet: read the channel before sending them again."
        })),
    }
}

/// The message a file was posted in. Slack posts it a moment after it says ok, so it is asked for a few times.
async fn shared_ts(live: &Live, file: &str, channel: &str) -> Option<String> {
    for _ in 0..10 {
        if let Ok(v) = live.slack.call("files.info", &[("file", file.to_string())]).await
            && let Some(ts) = share_in(&v, channel)
        {
            return Some(ts);
        }
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
    None
}

fn share_in(info: &Value, channel: &str) -> Option<String> {
    ["private", "public"].iter().find_map(|kind| info.pointer(&format!("/file/shares/{kind}/{channel}/0/ts")).and_then(Value::as_str).map(str::to_string))
}

async fn reaction(live: &Live, args: &JsonObject, method: &str) -> Result<Value, SlackError> {
    let id = channel(live, args).await?;
    let emoji = required(args, "emoji")?.trim_matches(':').to_string();
    live.slack.call(method, &[("channel", id.clone()), ("timestamp", required(args, "timestamp")?.to_string()), ("name", emoji.clone())]).await?;
    Ok(json!({ "done": true, "channel": id, "emoji": emoji }))
}

async fn mark(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let id = channel(live, args).await?;
    let ts = match arg(args, "ts") {
        "" => {
            let v = live.slack.call("conversations.history", &[("channel", id.clone()), ("limit", "1".to_string())]).await?;
            v.pointer("/messages/0/ts").and_then(Value::as_str).unwrap_or_default().to_string()
        }
        t => t.to_string(),
    };
    if ts.is_empty() {
        return Ok(json!({ "done": true, "channel": id, "note": "nothing to mark" }));
    }
    live.slack.call("conversations.mark", &[("channel", id.clone()), ("ts", ts.clone())]).await?;
    Ok(json!({ "done": true, "channel": id, "read_up_to": ts }))
}

async fn membership(live: &Live, args: &JsonObject, method: &str) -> Result<Value, SlackError> {
    let id = channel(live, args).await?;
    live.slack.call(method, &[("channel", id.clone())]).await?;
    Ok(json!({ "done": true, "channel": id }))
}

async fn saved_update(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let mut params = vec![("item_type", "message".to_string()), ("item_id", required(args, "item_id")?.to_string()), ("ts", required(args, "ts")?.to_string())];
    match arg(args, "mark") {
        "" => {}
        "completed" | "uncompleted" => params.push(("mark", arg(args, "mark").to_string())),
        _ => return Err(SlackError::Slack("mark is completed or uncompleted".into())),
    }
    if let Some(due) = args.get("date_due").and_then(Value::as_i64) {
        params.push(("date_due", due.to_string()));
    }
    live.slack.call("saved.update", &params).await?;
    Ok(json!({ "done": true }))
}

/// The groups you are in, or you joining or leaving one (its members read just before, with you added or taken out).
async fn usergroups_me(live: &Live, args: &JsonObject) -> Result<Value, SlackError> {
    let me = live.who.user_id.clone();
    match arg(args, "action") {
        "" | "list" => {
            let v = live.slack.call("usergroups.list", &[("include_users", "true".to_string())]).await?;
            let mine: Vec<Value> = v
                .get("usergroups")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|g| g.get("users").and_then(Value::as_array).is_some_and(|u| u.iter().any(|x| x.as_str() == Some(me.as_str()))))
                .map(|g| json!({ "id": g.get("id"), "handle": g.get("handle").and_then(Value::as_str).map(|h| format!("@{h}")), "name": g.get("name") }))
                .collect();
            Ok(json!({ "usergroups": mine }))
        }
        action @ ("join" | "leave") => {
            let group = required(args, "usergroup_id")?.to_string();
            let v = live.slack.call("usergroups.users.list", &[("usergroup", group.clone())]).await?;
            let mut users: Vec<String> =
                v.get("users").and_then(Value::as_array).into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)).collect();
            let had = users.contains(&me);
            if action == "join" && !had {
                users.push(me);
            } else if action == "leave" && had {
                users.retain(|u| u != &me);
            } else {
                return Ok(json!({ "done": true, "note": if action == "join" { "already a member" } else { "not a member" } }));
            }
            if users.is_empty() {
                return Err(SlackError::Slack("a user group cannot be left empty".into()));
            }
            live.slack.call("usergroups.users.update", &[("usergroup", group.clone()), ("users", users.join(","))]).await?;
            Ok(json!({ "done": true, "usergroup": group, "action": action }))
        }
        _ => Err(SlackError::Slack("action is list, join or leave".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_posting_rule_reads_lists_and_exceptions() {
        assert!(allowed_by("C1, C2", "C1") && !allowed_by("C1, C2", "C3"));
        assert!(allowed_by("!C9", "C1") && !allowed_by("!C9", "C9"));
        assert!(allowed_by("true", "C9") && allowed_by("", "C9"));
    }

    #[test]
    fn blocks_go_as_a_json_list_or_not_at_all() {
        let args = |v: Value| json!({ "blocks": v }).as_object().cloned().unwrap();
        let table = json!([{ "type": "table", "rows": [[{ "type": "raw_text", "text": "A" }]] }]);
        assert_eq!(blocks(&args(table.clone())).unwrap(), Some(table.to_string()));
        assert_eq!(blocks(&args(json!([]))).unwrap(), None);
        assert_eq!(blocks(&JsonObject::new()).unwrap(), None);
        assert!(blocks(&args(json!("[]"))).is_err());
    }

    fn given(v: Value) -> JsonObject {
        json!({ "file_paths": v }).as_object().cloned().unwrap()
    }

    #[test]
    fn files_are_named_by_full_path() {
        assert_eq!(file_paths(&given(json!(["/a/b.pdf", "/c.txt"]))).unwrap(), [PathBuf::from("/a/b.pdf"), PathBuf::from("/c.txt")]);
        assert_eq!(file_paths(&given(json!("/a/b.pdf"))).unwrap(), [PathBuf::from("/a/b.pdf")]);
        assert_eq!(file_paths(&given(json!(["~/b.pdf"]))).unwrap(), [std::env::home_dir().unwrap().join("b.pdf")]);
        for wrong in [json!(["b.pdf"]), json!([]), json!(null), json!([1]), json!(vec!["/a"; MAX_UPLOAD_FILES + 1])] {
            assert!(file_paths(&given(wrong.clone())).is_err(), "{wrong}");
        }
        assert!(file_paths(&JsonObject::new()).is_err());
    }

    #[tokio::test]
    async fn only_files_with_something_in_them_are_read() {
        let dir = std::env::temp_dir().join(format!("lagoon-slack-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (good, empty, huge) = (dir.join("good.txt"), dir.join("empty.txt"), dir.join("huge.bin"));
        std::fs::write(&good, "hello").unwrap();
        std::fs::write(&empty, "").unwrap();
        std::fs::File::create(&huge).unwrap().set_len(MAX_UPLOAD).unwrap();
        assert_eq!(read_files(std::slice::from_ref(&good)).await.unwrap(), [LocalFile { name: "good.txt".into(), bytes: b"hello".to_vec() }]);
        for (paths, why) in [
            (vec![good.clone(), empty], "empty"),
            (vec![dir.clone()], "not a file"),
            (vec![dir.join("none.txt")], "none.txt"),
            (vec![good, huge], "100 MB together"),
        ] {
            let said = read_files(&paths).await.unwrap_err().to_string();
            assert!(said.contains(why), "{said}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_message_of_a_posted_file_is_found_by_its_channel() {
        let info = json!({ "file": { "shares": { "private": { "D1": [{ "ts": "1.2" }] }, "public": { "C1": [{ "ts": "3.4" }] } } } });
        assert_eq!(share_in(&info, "D1").as_deref(), Some("1.2"));
        assert_eq!(share_in(&info, "C1").as_deref(), Some("3.4"));
        assert_eq!(share_in(&info, "C2"), None);
        assert_eq!(share_in(&json!({ "file": { "shares": {} } }), "D1"), None);
    }
}
