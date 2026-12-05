//! Finding people: an id (`users.info`), an email (`users.lookupByEmail`), or a name through Slack's people search
//! (the endpoint the web app's search box uses), which looks across the workspace without reading every user.

use serde_json::{Value, json};

use crate::directory::{Person, person_of};
use crate::slack::{Slack, SlackError};

static TEAM: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// The workspace people search runs in (the Grid's id when there is one), set at each sign-in.
pub fn set_team(team: &str) {
    if let Ok(mut t) = TEAM.write() {
        *t = team.to_string();
    }
}

/// People matching `query`: one by id or email, else by name, at most `limit`.
pub async fn search(slack: &Slack, query: &str, limit: usize) -> Result<Vec<Person>, SlackError> {
    let q = query.trim().trim_start_matches('@');
    if looks_like_user_id(q) {
        let v = slack.call("users.info", &[("user", q.to_string())]).await?;
        return Ok(v.get("user").and_then(person_of).into_iter().collect());
    }
    if q.contains('@') {
        let v = slack.call("users.lookupByEmail", &[("email", q.to_string())]).await?;
        return Ok(v.get("user").and_then(person_of).into_iter().collect());
    }
    let team = TEAM.read().map(|t| t.clone()).unwrap_or_default();
    if team.is_empty() {
        return Err(SlackError::Slack("people search needs a signed-in workspace".into()));
    }
    let body = json!({ "query": q, "count": limit.clamp(1, 100), "fuzz": 1, "uax29_tokenizer": false, "filter": "NOT deactivated" });
    let v = slack.edge(&team, "users/search", body).await?;
    Ok(v.get("results").and_then(Value::as_array).into_iter().flatten().filter_map(person_of).take(limit).collect())
}

fn looks_like_user_id(q: &str) -> bool {
    (q.starts_with('U') || q.starts_with('W')) && q.len() >= 9 && q.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    #[test]
    fn user_ids_are_told_apart_from_names() {
        assert!(super::looks_like_user_id("U07VCEPP3A1"));
        assert!(!super::looks_like_user_id("ada"));
        assert!(!super::looks_like_user_id("Ullrich"));
    }
}
