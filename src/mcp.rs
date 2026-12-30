//! The Slack tools over MCP (stdio). The server starts whether or not there is a usable session: while there is none,
//! every tool but the three session ones answers how to sign in, and each call looks in the Keychain again, so a
//! sign-in made anywhere (`lagoon-slack auth`, lagoon's sign-in box, another client's `slack_login`) is picked up with
//! no restart; when Slack ends the session mid-way, the next call does the same. Tool arguments are never logged.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, JsonObject, ListToolsResult, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::directory::{Directory, Person};
use crate::session::{self, FindError, Session};
use crate::slack::{Slack, SlackError, Who};
use crate::{auth, people, tools};

/// A signed-in session, ready for calls.
pub struct Live {
    pub slack: Slack,
    pub who: Who,
    pub directory: Directory,
}

const NOT_SIGNED_IN: &str = "Not signed in to Slack. Copy a request to slack.com as cURL from the browser's Network tab (or the xoxc- token and the xoxd- cookie), then call slack_login with no arguments: it reads the clipboard.";

#[derive(Clone)]
pub struct Mcp {
    live: Arc<RwLock<Option<Arc<Live>>>>,
    /// Signed out on purpose (slack_logout): the Keychain is not read again until slack_login.
    signed_out: Arc<RwLock<bool>>,
}

impl Mcp {
    pub fn new() -> Self {
        Mcp { live: Arc::new(RwLock::new(None)), signed_out: Arc::new(RwLock::new(false)) }
    }

    /// The live session: the one in use, else the Keychain's when Slack accepts it.
    pub async fn live(&self) -> Option<Arc<Live>> {
        if let Some(live) = self.live.read().await.clone() {
            return Some(live);
        }
        if *self.signed_out.read().await {
            return None;
        }
        let session = match session::find() {
            Ok((s, _)) => s,
            Err(e) => {
                tracing::info!("no usable Slack session: {e}");
                return None;
            }
        };
        let live = match connect(session).await {
            Ok(l) => Arc::new(l),
            Err(e) => {
                tracing::info!("the saved Slack session could not be used: {e}");
                return None;
            }
        };
        warm(&live);
        *self.live.write().await = Some(live.clone());
        Some(live)
    }

    /// Slack ended the session: forget it, so the next call reads the Keychain again.
    async fn ended(&self) {
        *self.live.write().await = None;
    }

    async fn login(&self, args: &JsonObject) -> Result<String, String> {
        let given = args.get("request").and_then(Value::as_str).unwrap_or_default().to_string();
        let (text, from) = if given.trim().is_empty() {
            let out = std::process::Command::new("/usr/bin/pbpaste")
                .output()
                .map_err(|_| "Could not read the clipboard. Copy the request again, or give it as `request`.".to_string())?;
            (String::from_utf8_lossy(&out.stdout).into_owned(), "the clipboard")
        } else {
            (given, "what was given")
        };
        let pasted = session::from_paste(&text).map_err(|e| format!("Nothing to sign in with in {from}: {e}"))?;
        let source = args.get("cookie_source").and_then(Value::as_str);
        let (session, cookie_from) = match pasted.cookie {
            Some(cookie) => (Session { token: pasted.token, cookie }, "it".to_string()),
            None => {
                let (session, _, place) =
                    auth::with_browser_cookie(&pasted.token, source).await.map_err(|e| format!("Nothing to sign in with in {from}: {e}"))?;
                (session, place)
            }
        };
        let live = connect(session.clone()).await.map_err(|_| {
            "Slack did not accept this session (Slack replaces it often): copy a fresh request and call slack_login again straight away.".to_string()
        })?;
        let words = live.who.words();
        session::save(&session)
            .map_err(|e| format!("Signed in as {words} for now, but it could not be saved in the Keychain ({e}): sign in again after a restart."))?;
        *self.signed_out.write().await = false;
        let live = Arc::new(live);
        warm(&live);
        *self.live.write().await = Some(live);
        tracing::info!("slack_login: signed in");
        Ok(format!("Signed in as {words} (session from {from}, cookie from {cookie_from}). Saved in the Keychain; every Slack tool uses it now."))
    }

    async fn whoami(&self) -> String {
        let Some(live) = self.live().await else {
            return match session::find() {
                Err(FindError::SignedOut) => "Signed out of Slack: call slack_login to sign in.".to_string(),
                _ => NOT_SIGNED_IN.to_string(),
            };
        };
        match live.slack.who().await {
            Ok(who) => format!("Signed in as {}.", who.words()),
            Err(e) if e.session_ended() => {
                self.ended().await;
                format!("Slack no longer accepts this session ({e}). Copy a fresh request and call slack_login.")
            }
            Err(_) => format!("Signed in as {} (Slack did not answer just now).", live.who.words()),
        }
    }

    async fn logout(&self) -> Result<String, String> {
        *self.signed_out.write().await = true;
        *self.live.write().await = None;
        session::sign_out().map_err(|e| format!("Stopped using the session, but the Keychain items could not be marked signed out: {e}"))?;
        tracing::info!("slack_logout: signed out");
        Ok("Signed out of Slack: no tool reads Slack until slack_login.".to_string())
    }
}

/// A session checked with Slack, with its workspace's directory.
pub async fn connect(session: Session) -> Result<Live, SlackError> {
    let mut slack = Slack::new(session)?;
    let who = slack.auth_test().await?;
    people::set_team(if who.enterprise_id.is_empty() { &who.team_id } else { &who.enterprise_id });
    let directory = Directory::open(&who.team_id);
    directory.learn_if_new(Person { id: who.user_id.clone(), name: who.user.clone(), real_name: String::new(), is_bot: false }).await;
    Ok(Live { slack, who, directory })
}

/// Reads the workspace's whole channel list in the background when it has never been read (minutes in a big
/// workspace), so a channel by name and `channels_list` do not wait for it.
pub fn warm(live: &Arc<Live>) {
    let live = live.clone();
    tokio::spawn(async move {
        if live.directory.channels_complete().await {
            return;
        }
        tracing::info!("reading the channel list in the background");
        match live.directory.read_channels(&live.slack, None).await {
            Ok(_) => tracing::info!("channel list read"),
            Err(e) => tracing::info!("channel list: {e} (read on at the next ask)"),
        }
    });
}

fn text(s: impl Into<String>) -> CallToolResponse {
    CallToolResult::success(vec![ContentBlock::text(s.into())]).into()
}

fn error(s: impl Into<String>) -> CallToolResponse {
    CallToolResult::error(vec![ContentBlock::text(s.into())]).into()
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)).unwrap_or(0)
}

impl ServerHandler for Mcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(Implementation::new("lagoon-slack", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(definitions()))
    }

    async fn call_tool(&self, request: CallToolRequestParams, _context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        tracing::info!(tool = %name, "tool call");
        match name.as_str() {
            "slack_login" => return Ok(self.login(&args).await.map_or_else(error, text)),
            "slack_whoami" => return Ok(text(self.whoami().await)),
            "slack_logout" => return Ok(self.logout().await.map_or_else(error, text)),
            _ => {}
        }
        if !definitions().iter().any(|t| t.name == name) {
            return Ok(error(format!("There is no tool called {name}.")));
        }
        let Some(live) = self.live().await else { return Ok(error(NOT_SIGNED_IN)) };
        match tools::call(&live, &name, &args).await {
            Ok(v) => Ok(text(serde_json::to_string(&v).unwrap_or_default())),
            Err(e) => {
                if e.session_ended() {
                    self.ended().await;
                }
                Ok(error(e.to_string()))
            }
        }
    }
}

/// Serves the tools on standard input and output until the client goes away.
pub async fn serve() -> i32 {
    let server = Mcp::new();
    if server.live().await.is_none() {
        tracing::warn!("starting signed out: call slack_login to sign in");
    }
    match server.serve(rmcp::transport::stdio()).await {
        Ok(running) => {
            let _ = running.waiting().await;
            0
        }
        Err(e) => {
            tracing::error!(error = %e, "the MCP connection did not start");
            1
        }
    }
}

// ----- the tools' definitions -----

/// Whether a write tool is on (its switch set to false/0/no/off takes it away), and whether the enabled list has it.
fn offered(name: &str, switch: Option<&str>) -> bool {
    if let Ok(list) = std::env::var("SLACK_MCP_ENABLED_TOOLS") {
        let list: Vec<&str> = list.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if !list.is_empty() && !list.contains(&name) && !name.starts_with("slack_") {
            return false;
        }
    }
    match switch.and_then(|s| std::env::var(s).ok()) {
        Some(v) => !matches!(v.trim().to_lowercase().as_str(), "false" | "0" | "no" | "off"),
        None => true,
    }
}

struct Def {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    reads: bool,
    destroys: bool,
    switch: Option<&'static str>,
    params: Value,
    required: &'static [&'static str],
}

fn tool(d: &Def) -> Tool {
    let mut schema = JsonObject::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), d.params.clone());
    if !d.required.is_empty() {
        schema.insert("required".into(), json!(d.required));
    }
    let hints = ToolAnnotations::with_title(d.title).read_only(d.reads).destructive(d.destroys);
    Tool::new(d.name, d.description, Arc::new(schema)).with_annotations(hints)
}

fn s(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}
fn b(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}
fn n(description: &str) -> Value {
    json!({ "type": "number", "description": description })
}

/// Every tool offered now (the switches and SLACK_MCP_ENABLED_TOOLS decide the write ones).
pub fn definitions() -> Vec<Tool> {
    let channel = s("A channel or DM: its id (C…, G…, D…), #name, or @handle for your DM with that person.");
    let defs = [
        Def {
            name: "slack_login",
            title: "Sign in to Slack",
            description: "Sign this Slack connection in with your own Slack session (no Slack app needed): it is checked with Slack, saved in the macOS Keychain and used at once. Best called with no arguments right after copying a request to slack.com as cURL from the browser's Network tab: it reads the clipboard, so the session never enters the conversation.",
            reads: false,
            destroys: false,
            switch: None,
            params: json!({ "request": s("Optional: a copied request, or the xoxc- token and the xoxd- cookie. Anything given here stays in the chat history; leave it out to read the clipboard."), "cookie_source": { "type": "string", "enum": ["brave", "chrome", "edge", "arc", "vivaldi", "opera", "chromium", "slack", "firefox"], "description": "Where to read the d cookie when none was given (default: every browser on this Mac, the most recently used first)." } }),
            required: &[],
        },
        Def {
            name: "slack_whoami",
            title: "Who am I on Slack",
            description: "Who this Slack connection is signed in as, asked of Slack now; or why it is not signed in.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({}),
            required: &[],
        },
        Def {
            name: "slack_logout",
            title: "Sign out of Slack",
            description: "Forget the saved Slack session: no tool reads Slack until slack_login.",
            reads: false,
            destroys: true,
            switch: None,
            params: json!({}),
            required: &[],
        },
        Def {
            name: "conversations_history",
            title: "Read a channel or DM",
            description: "Messages of a channel or DM, newest first: by a time range back from now (1d, 7d, 2w) or a number of messages.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "channel_id": channel, "limit": s("A range back from now (12h, 1d, 7d, 2w; default 1d) or a number of messages (up to 200)."), "cursor": s("The next_cursor of an earlier answer, for older messages."), "include_activity_messages": b("Include joins, leaves and topic changes (default false).") }),
            required: &["channel_id"],
        },
        Def {
            name: "conversations_replies",
            title: "Read a thread",
            description: "The replies of a thread: the channel and the thread's ts (thread_ts of its first message).",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "channel_id": channel, "thread_ts": s("The thread's ts."), "limit": s("A number of replies (default 100)."), "cursor": s("The next_cursor of an earlier answer."), "include_activity_messages": b("Include activity messages (default false).") }),
            required: &["channel_id", "thread_ts"],
        },
        Def {
            name: "conversations_search_messages",
            title: "Search messages",
            description: "Search messages the way Slack's search box does, with filters by channel, DM, people, dates and threads.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "search_query": s("Words to find (Slack's search syntax works too)."), "filter_in_channel": s("Only in this channel (#name or id)."), "filter_in_im_or_mpim": s("Only in your DM with this person (@handle)."), "filter_users_from": s("Only messages from this person (@handle)."), "filter_users_with": s("Only conversations with this person (@handle)."), "filter_date_after": s("After a date (YYYY-MM-DD)."), "filter_date_before": s("Before a date (YYYY-MM-DD)."), "filter_date_on": s("On a date (YYYY-MM-DD)."), "filter_date_during": s("During a period (today, yesterday, week, month, or a month name)."), "filter_threads_only": b("Only messages in threads."), "limit": n("How many (default 20, at most 100)."), "cursor": s("The next_cursor of an earlier answer (a page number).") }),
            required: &[],
        },
        Def {
            name: "conversations_unreads",
            title: "Unread messages",
            description: "Unread messages across your channels and DMs, the ones that mention you first.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "channel_types": s("all (default), dm, group_dm, or channels."), "include_messages": b("Include the unread messages themselves (default true); false gives the counts only."), "include_muted": b("Include muted channels (default false)."), "mentions_only": b("Only conversations where you were mentioned (default false)."), "max_channels": n("At most this many conversations (default 50)."), "max_messages_per_channel": n("At most this many messages from each (default 10).") }),
            required: &[],
        },
        Def {
            name: "channels_list",
            title: "List channels",
            description: "The channels you can see, optionally matching a name, largest first.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "query": s("Only names containing this."), "channel_types": s("public_channel, private_channel, or both (default both)."), "limit": n("At most this many (default 100)."), "cursor": s("The next_cursor of an earlier answer.") }),
            required: &[],
        },
        Def {
            name: "channels_me",
            title: "My channels",
            description: "The channels, group DMs and DMs you are a member of.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "channel_types": s("public_channel, private_channel, mpim, im, comma-separated (default public_channel,private_channel)."), "limit": n("At most this many (default 200)."), "cursor": s("The next_cursor of an earlier answer.") }),
            required: &[],
        },
        Def {
            name: "users_search",
            title: "Find people",
            description: "People by name, handle, email or user id.",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "query": s("A name, handle, email or user id."), "limit": n("At most this many (default 10).") }),
            required: &["query"],
        },
        Def {
            name: "usergroups_list",
            title: "List user groups",
            description: "The workspace's user groups (mention groups like @engineering).",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "include_users": b("Include each group's members (default false)."), "include_count": b("Include member counts (default true)."), "include_disabled": b("Also list groups that were turned off (default false).") }),
            required: &[],
        },
        Def {
            name: "saved_list",
            title: "Saved for later",
            description: "Your items in Slack's \"Save for later\".",
            reads: true,
            destroys: false,
            switch: None,
            params: json!({ "filter": s("saved (default), completed, or archived."), "limit": n("At most this many (default 50)."), "cursor": s("The next_cursor of an earlier answer.") }),
            required: &[],
        },
        Def {
            name: "attachment_get_data",
            title: "Read an attachment",
            description: "A file attached to a message, by its file id: text files as text, others as base64 (at most 5 MB).",
            reads: true,
            destroys: false,
            switch: Some("SLACK_MCP_ATTACHMENT_TOOL"),
            params: json!({ "file_id": s("The file's id (F…).") }),
            required: &["file_id"],
        },
        Def {
            name: "attachment_upload",
            title: "Send files as you",
            description: "Send files from this computer as you to a channel, DM or thread, all in one message (at most 10 files, 100 MB together).",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_ADD_MESSAGE_TOOL"),
            params: json!({ "channel_id": channel, "file_paths": { "type": "array", "items": { "type": "string" }, "description": "The files' full paths on this computer." }, "text": s("The message above the files (Slack markdown)."), "thread_ts": s("Send in this thread (its ts).") }),
            required: &["channel_id", "file_paths"],
        },
        Def {
            name: "conversations_add_message",
            title: "Post a message as you",
            description: "Post a message as you in a channel, DM or thread.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_ADD_MESSAGE_TOOL"),
            params: json!({ "channel_id": channel, "text": s("The message (Slack markdown). With blocks: the text of the notification."), "blocks": { "type": "array", "items": { "type": "object" }, "description": "Block Kit blocks shown in place of text, for a layout text cannot give, such as a table block." }, "thread_ts": s("Reply in this thread (its ts).") }),
            required: &["channel_id", "text"],
        },
        Def {
            name: "reactions_add",
            title: "Add a reaction",
            description: "Add an emoji reaction to a message.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_REACTION_TOOL"),
            params: json!({ "channel_id": channel, "timestamp": s("The message's ts."), "emoji": s("The emoji's name, without colons (thumbsup).") }),
            required: &["channel_id", "timestamp", "emoji"],
        },
        Def {
            name: "reactions_remove",
            title: "Remove a reaction",
            description: "Remove your emoji reaction from a message.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_REACTION_TOOL"),
            params: json!({ "channel_id": channel, "timestamp": s("The message's ts."), "emoji": s("The emoji's name, without colons.") }),
            required: &["channel_id", "timestamp", "emoji"],
        },
        Def {
            name: "conversations_mark",
            title: "Mark as read",
            description: "Mark a channel or DM as read, up to a message (default: all of it).",
            reads: false,
            destroys: false,
            switch: Some("SLACK_MCP_MARK_TOOL"),
            params: json!({ "channel_id": channel, "ts": s("Read up to this message (default the newest).") }),
            required: &["channel_id"],
        },
        Def {
            name: "conversations_join",
            title: "Join a channel",
            description: "Join a public channel.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_MEMBERSHIP_TOOL"),
            params: json!({ "channel_id": channel }),
            required: &["channel_id"],
        },
        Def {
            name: "conversations_leave",
            title: "Leave a channel",
            description: "Leave a channel or group DM.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_MEMBERSHIP_TOOL"),
            params: json!({ "channel_id": channel }),
            required: &["channel_id"],
        },
        Def {
            name: "saved_update",
            title: "Update a saved item",
            description: "Mark one saved item done or not done, or set its due date.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_SAVED_WRITE_TOOL"),
            params: json!({ "item_id": s("The item's id (its channel id), from saved_list."), "ts": s("The item's message ts, from saved_list."), "mark": s("completed or uncompleted."), "date_due": n("A due time (Unix seconds); 0 clears it.") }),
            required: &["item_id", "ts"],
        },
        Def {
            name: "usergroups_me",
            title: "My user groups",
            description: "List the user groups you are in, or join or leave one yourself.",
            reads: false,
            destroys: true,
            switch: Some("SLACK_MCP_USERGROUPS_WRITE_TOOL"),
            params: json!({ "action": s("list (default), join, or leave."), "usergroup_id": s("The group's id (S…), for join and leave.") }),
            required: &[],
        },
    ];
    defs.iter().filter(|d| offered(d.name, d.switch)).map(tool).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_22_tools_and_the_dangerous_ones_are_not_among_them() {
        let names: Vec<String> = definitions().iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names.len(), 22, "{names:?}");
        for gone in ["usergroups_create", "usergroups_update", "usergroups_users_update", "saved_clear_completed"] {
            assert!(!names.contains(&gone.to_string()));
        }
        let whoami = definitions().into_iter().find(|t| t.name == "slack_whoami").unwrap();
        assert_eq!(whoami.annotations.and_then(|a| a.read_only_hint), Some(true));
    }
}
