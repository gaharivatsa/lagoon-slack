//! Slack messages as the tools return them: one JSON object per message, with who sent it as a handle, the time in
//! UTC, Slack's markup made readable (`<@U1>` → `@ada`, `<#C1|general>` → `#general`, `<https://x|label>` →
//! `label (https://x)`), and the thread, reactions and files when there are some.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::directory::Directory;
use crate::slack::Slack;

static MENTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<@([UW][A-Z0-9]+)(?:\|[^>]*)?>").expect("mention"));
static CHANNEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<#([CG][A-Z0-9]+)(?:\|([^>]*))?>").expect("channel"));
static GROUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<!subteam\^([A-Z0-9]+)(?:\|([^>]*))?>").expect("group"));
static SPECIAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<!(here|channel|everyone)(?:\|[^>]*)?>").expect("special"));
static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(https?://[^|>]+)(?:\|([^>]*))?>").expect("link"));

/// Message subtypes that are activity, not conversation: left out unless asked for.
const ACTIVITY: [&str; 6] = ["channel_join", "channel_leave", "group_join", "group_leave", "channel_topic", "channel_purpose"];

/// Whether a message is activity (someone joined, a topic changed).
pub fn is_activity(m: &Value) -> bool {
    m.get("subtype").and_then(Value::as_str).is_some_and(|s| ACTIVITY.contains(&s))
}

/// One message for a tool's answer.
pub async fn message(slack: &Slack, directory: &Directory, m: &Value) -> Value {
    let mut out = Map::new();
    let ts = m.get("ts").and_then(Value::as_str).unwrap_or_default();
    out.insert("ts".into(), json!(ts));
    out.insert("time".into(), json!(utc(ts)));
    let user = m.get("user").and_then(Value::as_str).unwrap_or_default();
    let from = if !user.is_empty() {
        directory.handle(slack, user).await
    } else {
        m.get("username").or_else(|| m.pointer("/bot_profile/name")).and_then(Value::as_str).unwrap_or("a bot").to_string()
    };
    out.insert("from".into(), json!(from));
    if !user.is_empty() {
        out.insert("user_id".into(), json!(user));
    }
    if m.get("bot_id").is_some() || m.get("subtype").and_then(Value::as_str) == Some("bot_message") {
        out.insert("bot".into(), json!(true));
    }
    let text = m.get("text").and_then(Value::as_str).unwrap_or_default();
    out.insert("text".into(), json!(readable(slack, directory, text).await));
    if let Some(thread) = m.get("thread_ts").and_then(Value::as_str)
        && thread != ts
    {
        out.insert("thread_ts".into(), json!(thread));
    }
    if let Some(n) = m.get("reply_count").and_then(Value::as_u64)
        && n > 0
    {
        out.insert("thread_ts".into(), json!(ts));
        out.insert("replies".into(), json!(n));
    }
    let reactions: Vec<String> = m
        .get("reactions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| Some(format!(":{}: ×{}", r.get("name")?.as_str()?, r.get("count").and_then(Value::as_u64).unwrap_or(1))))
        .collect();
    if !reactions.is_empty() {
        out.insert("reactions".into(), json!(reactions));
    }
    let files: Vec<Value> = m
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| Some(json!({ "id": f.get("id")?.as_str()?, "name": f.get("name").and_then(Value::as_str).unwrap_or_default() })))
        .collect();
    if !files.is_empty() {
        out.insert("files".into(), json!(files));
    }
    if let Some(link) = m.get("permalink").and_then(Value::as_str) {
        out.insert("link".into(), json!(link));
    }
    Value::Object(out)
}

/// Slack's markup made readable; mentions become handles (people looked up one at a time, as needed).
pub async fn readable(slack: &Slack, directory: &Directory, text: &str) -> String {
    let mut out = text.to_string();
    let ids: Vec<String> = MENTION.captures_iter(text).filter_map(|c| c.get(1).map(|m| m.as_str().to_string())).collect();
    for id in ids {
        let handle = directory.handle(slack, &id).await;
        let pattern = Regex::new(&format!(r"<@{}(?:\|[^>]*)?>", regex::escape(&id))).expect("escaped id");
        out = pattern.replace_all(&out, regex::NoExpand(&handle)).into_owned();
    }
    let channels: Vec<(String, String, Option<String>)> = CHANNEL
        .captures_iter(&out)
        .filter_map(|c| {
            Some((c.get(0)?.as_str().to_string(), c.get(1)?.as_str().to_string(), c.get(2).map(|l| l.as_str().to_string()).filter(|l| !l.is_empty())))
        })
        .collect();
    for (whole, id, label) in channels {
        let shown = match label {
            Some(l) => format!("#{l}"),
            None => directory.channel_name(&id).await.unwrap_or(id),
        };
        out = out.replace(&whole, &shown);
    }
    out =
        GROUP.replace_all(&out, |c: &regex::Captures<'_>| c.get(2).map(|n| n.as_str().to_string()).unwrap_or_else(|| format!("@group:{}", &c[1]))).into_owned();
    out = SPECIAL.replace_all(&out, "@$1").into_owned();
    out = LINK
        .replace_all(&out, |c: &regex::Captures<'_>| match c.get(2) {
            Some(label) if label.as_str() != &c[1] => format!("{} ({})", label.as_str(), &c[1]),
            _ => c[1].to_string(),
        })
        .into_owned();
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// A Slack timestamp (`1764079200.000100`) as `2025-11-25T14:00:00Z`; empty when it does not parse.
pub fn utc(ts: &str) -> String {
    let Some(secs) = ts.split('.').next().and_then(|s| s.parse::<i64>().ok()) else { return String::new() };
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// Days since 1970-01-01 as a calendar date (proleptic Gregorian).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Seconds since the epoch for a written range ("1d", "7d", "2w", "12h") back from now; `None` for a plain count.
pub fn since(range: &str, now_secs: i64) -> Option<i64> {
    let (n, unit) = range.trim().split_at(range.trim().len().checked_sub(1)?);
    let n: i64 = n.parse().ok()?;
    let secs = match unit {
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        "m" => 30 * 86_400,
        _ => return None,
    };
    Some(now_secs - n * secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_times_read_in_utc() {
        assert_eq!(utc("1764079200.000100"), "2025-11-25T14:00:00Z");
        assert_eq!(utc("0"), "1970-01-01T00:00:00Z");
        assert_eq!(utc("nope"), "");
    }

    #[test]
    fn written_ranges_become_oldest_times() {
        assert_eq!(since("1d", 100_000), Some(100_000 - 86_400));
        assert_eq!(since("2w", 2_000_000), Some(2_000_000 - 14 * 86_400));
        assert_eq!(since("50", 0), None);
    }
}
