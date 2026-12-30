//! Slack's Web API with the person's session: every call is a form POST to `<workspace>/api/<method>` carrying the
//! `xoxc-` token as `token` and the `d` cookie as a cookie, over a client that presents itself as Chrome (TLS and
//! headers), because Slack can refuse a browser session that arrives from something that is plainly not a browser.
//! Straight to Slack: no proxy, not even the system's or `HTTPS_PROXY`, and certificates checked against the system's
//! roots.

use std::time::Duration;

use serde_json::Value;
use wreq_util::Emulation;

use crate::session::Session;

/// Slack's answers that mean the session is over (signed out, rotated, revoked): sign in again.
const SESSION_ENDED: [&str; 5] = ["invalid_auth", "not_authed", "token_revoked", "token_expired", "account_inactive"];
/// The most a call waits for Slack.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The most one file's upload waits (the whole file on a slow line).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Where Slack keeps files: the only place a file is read from or sent to.
const FILES: &str = "https://files.slack.com/";
/// The longest wait a rate limit is honoured for before the call gives up.
const MAX_RATE_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum SlackError {
    #[error("Slack no longer accepts this session ({0}): sign in again")]
    SessionEnded(String),
    #[error("Slack answered {0}")]
    Slack(String),
    #[error("Slack is limiting calls: try again in {0} s")]
    RateLimited(u64),
    #[error("{0}")]
    Input(String),
    #[error("could not reach Slack: {0}")]
    Network(String),
}

impl SlackError {
    pub fn session_ended(&self) -> bool {
        matches!(self, SlackError::SessionEnded(_))
    }
}

/// Who the session is (`auth.test`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub user: String,
    pub user_id: String,
    pub team: String,
    pub team_id: String,
    /// An Enterprise Grid's id, when the workspace is part of one.
    pub enterprise_id: String,
    /// The workspace's address (`https://acme.slack.com/`).
    pub url: String,
}

impl Who {
    pub fn words(&self) -> String {
        format!("@{} on {}", self.user, self.team)
    }
}

/// One session's client.
pub struct Slack {
    http: wreq::Client,
    session: Session,
    /// `https://slack.com/api/` until auth.test names the workspace, then its own address.
    base: String,
}

impl std::fmt::Debug for Slack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slack").field("base", &self.base).finish_non_exhaustive()
    }
}

impl Slack {
    /// The cookies the web client sends: `d` (the session), and `d-s`, the time the browser last saw it, which Slack
    /// expects beside `d` (without it Slack refuses the session).
    fn cookies(&self) -> String {
        format!("d={}; d-s={}", cookie_value(&self.session.cookie), crate::mcp::now_secs() - 10)
    }

    pub fn new(session: Session) -> Result<Self, SlackError> {
        let http =
            wreq::Client::builder().emulation(Emulation::Chrome137).no_proxy().timeout(CALL_TIMEOUT).build().map_err(|e| SlackError::Network(e.to_string()))?;
        Ok(Slack { http, session, base: "https://slack.com/api/".to_string() })
    }

    /// Asks Slack who the session is, and uses the workspace's own address from then on.
    pub async fn auth_test(&mut self) -> Result<Who, SlackError> {
        let who = self.who().await?;
        if who.url.starts_with("https://") && who.url.ends_with(".slack.com/") {
            self.base = format!("{}api/", who.url);
        }
        Ok(who)
    }

    /// Who the session is, asked of Slack now (`auth.test`).
    pub async fn who(&self) -> Result<Who, SlackError> {
        let v = self.call("auth.test", &[]).await?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        Ok(Who { user: s("user"), user_id: s("user_id"), team: s("team"), team_id: s("team_id"), enterprise_id: s("enterprise_id"), url: s("url") })
    }

    /// Calls a Web API method with form parameters; the answer's JSON when Slack says `ok`.
    pub async fn call(&self, method: &str, params: &[(&str, String)]) -> Result<Value, SlackError> {
        let mut form: Vec<(&str, &str)> = vec![("token", self.session.token.as_str())];
        form.extend(params.iter().map(|(k, v)| (*k, v.as_str())));
        let mut waited = Duration::ZERO;
        loop {
            let started = std::time::Instant::now();
            let response = self
                .http
                .post(format!("{}{method}", self.base))
                .header("Cookie", self.cookies())
                .form(&form)
                .send()
                .await
                .map_err(|e| SlackError::Network(e.to_string()))?;
            if response.status().as_u16() == 429 {
                let after = response.headers().get("Retry-After").and_then(|h| h.to_str().ok()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5);
                let wait = Duration::from_secs(after.max(1));
                if waited + wait > MAX_RATE_WAIT {
                    return Err(SlackError::RateLimited(after));
                }
                tracing::info!("{method}: Slack is limiting calls; waiting {after} s");
                tokio::time::sleep(wait).await;
                waited += wait;
                continue;
            }
            let body: Value = response.json().await.map_err(|e| SlackError::Network(format!("{method}: {e}")))?;
            tracing::debug!(method, ms = started.elapsed().as_millis() as u64, "slack call");
            return answer(method, body);
        }
    }
}

impl Slack {
    /// A call to the endpoints Slack's web app uses beside the Web API (`https://edgeapi.slack.com/cache/<team>/<path>`),
    /// with a JSON body; the answer's JSON when Slack says `ok`.
    pub async fn edge(&self, team: &str, path: &str, mut body: Value) -> Result<Value, SlackError> {
        if let Some(o) = body.as_object_mut() {
            o.insert("token".into(), Value::String(self.session.token.clone()));
        }
        let response = self
            .http
            .post(format!("https://edgeapi.slack.com/cache/{team}/{path}"))
            .header("Cookie", self.cookies())
            .json(&body)
            .send()
            .await
            .map_err(|e| SlackError::Network(e.to_string()))?;
        if response.status().as_u16() == 429 {
            return Err(SlackError::RateLimited(5));
        }
        let answer_body: Value = response.json().await.map_err(|e| SlackError::Network(format!("{path}: {e}")))?;
        answer(path, answer_body)
    }

    /// Downloads a file's private address with the session (a message's attachment), at most `max` bytes.
    pub async fn download(&self, url: &str, max: usize) -> Result<Vec<u8>, SlackError> {
        if !url.starts_with(FILES) {
            return Err(SlackError::Slack("not a Slack file address".into()));
        }
        let response = self
            .http
            .get(url)
            .header("Cookie", self.cookies())
            .header("Authorization", format!("Bearer {}", self.session.token))
            .send()
            .await
            .map_err(|e| SlackError::Network(e.to_string()))?;
        let bytes = response.bytes().await.map_err(|e| SlackError::Network(e.to_string()))?;
        Ok(bytes.iter().take(max).copied().collect())
    }

    /// Sends a file's bytes to the one-time address Slack gave for it (`files.getUploadURLExternal`). The address is
    /// the permission: neither the token nor the cookie goes with it.
    pub async fn upload(&self, url: &str, bytes: Vec<u8>) -> Result<(), SlackError> {
        if !url.starts_with(FILES) {
            return Err(SlackError::Slack("not a Slack file address".into()));
        }
        let response = self
            .http
            .post(url)
            .timeout(UPLOAD_TIMEOUT)
            .header("Content-Type", "application/octet-stream")
            .body(bytes)
            .send()
            .await
            .map_err(|e| SlackError::Network(e.to_string()))?;
        if !response.status().is_success() {
            return Err(SlackError::Slack(format!("{} to the file's upload", response.status().as_u16())));
        }
        Ok(())
    }
}

/// A `d` value as a cookie carries it: one copied from a browser is URL-escaped already and is sent as it is; one with
/// characters a cookie cannot carry (`/`, `+`, `=` unescaped) is escaped.
fn cookie_value(value: &str) -> String {
    if value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)) {
        return value.to_string();
    }
    value
        .bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => (b as char).to_string(),
            b' ' => "+".to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// Slack's answer, or what went wrong in words.
fn answer(method: &str, body: Value) -> Result<Value, SlackError> {
    if body.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(body);
    }
    let error = body.get("error").and_then(Value::as_str).unwrap_or("an unknown error").to_string();
    if SESSION_ENDED.contains(&error.as_str()) {
        return Err(SlackError::SessionEnded(error));
    }
    Err(SlackError::Slack(format!("{error} to {method}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_copied_cookie_is_sent_as_it_is_and_a_raw_one_escaped() {
        assert_eq!(cookie_value("xoxd-abc%2Fdef%3D"), "xoxd-abc%2Fdef%3D");
        assert_eq!(cookie_value("xoxd-abc/def+g=="), "xoxd-abc%2Fdef%2Bg%3D%3D");
    }

    #[test]
    fn an_ended_session_is_told_apart_from_other_errors() {
        assert!(answer("auth.test", json!({"ok": false, "error": "invalid_auth"})).unwrap_err().session_ended());
        let other = answer("chat.postMessage", json!({"ok": false, "error": "not_in_channel"})).unwrap_err();
        assert!(!other.session_ended());
        assert_eq!(other.to_string(), "Slack answered not_in_channel to chat.postMessage");
        assert!(answer("api.test", json!({"ok": true})).is_ok());
    }
}
