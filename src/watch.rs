//! lagoon-slack watch: asks Slack, as you, for what concerns you and pushes what is new into lagoon's Inbox:
//!
//!   - mentions of you (search `<@you>`) and of the user groups you are in (search `<!subteam^S…>`),
//!   - DMs and group DMs, read or not (search `is:dm`), and unread ones,
//!   - unread channel messages that tag you or your groups (Slack's search does not index bots' posts),
//!   - notes to yourself (your self-DM's history),
//!   - the channels you follow (`lagoon-slack channels`: every post, or only the ones that tag you) and the channels
//!     where you or your groups were tagged in the last day, found again every few hours.
//!
//! Between full passes a quick look (one `client.counts` call every few seconds) notices a new DM or tag and starts a
//! pass at once. It only reads: it never posts, reacts, marks as read, joins or leaves. Only messages newer than its first
//! start are delivered, each once; a push lagoon did not take is kept and sent again. Its log lines are what lagoon's
//! host reads: "Watching Slack…" (running), "delivered N new", "poll: …" (a pass that failed; Slack's `invalid_auth`
//! means signed out), and, when it cannot start, "No Slack session…" or "Authentication failed…".

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use clap::Args;
use regex::Regex;
use serde_json::{Value, json};

use crate::format::{is_activity, utc};
use crate::mcp::{Live, connect, now_secs};
use crate::session::{self, FindError};
use crate::state::{self, CHANNEL, CHANNELS_FILE, Channels, DM, Event, Followed, GROUP, MENTION, NAMES_FILE, SELF, STATE_FILE, State};

/// How often the found channels are looked for again, and the groups you are in read again.
const REDISCOVER_EVERY: Duration = Duration::from_secs(6 * 3600);
const GROUPS_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The most channels read when looking for ones that tag you (one history call each).
const MAX_DISCOVER: usize = 60;
/// The most channels followed for every post that a quick look reads when Slack's counts do not say their newest post.
const MAX_LOOK_CHANNELS: usize = 3;
/// The most unread conversations read in a pass, and messages read from each.
const MAX_UNREAD: usize = 100;
const UNREAD_MESSAGES: &str = "20";
/// Search results read per search, and messages read from a followed channel and from your notes.
const SEARCH_COUNT: &str = "40";
const FOLLOWED_MESSAGES: &str = "30";
const NOTES_MESSAGES: &str = "20";
/// lagoon's limit on events in one push (lagoon-daemon `ingest/slack.rs` MAX_EVENTS_PER_PUSH).
const MAX_PER_PUSH: usize = 500;
/// The most a push to lagoon waits.
const PUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// The ids in Slack's markup: people (`<@U…>`), groups (`<!subteam^S…>`, `<@S…>`) and channels (`<#C…>`).
static ID_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(?:@|!subteam\^|#)([UWSCG][A-Z0-9]{6,})").expect("id token"));

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// How often to make a full pass (searches, unreads, followed channels): 1m, 90s, 2m30s.
    #[arg(long, default_value = "1m")]
    interval: String,
    /// How often to look whether a DM or a tag arrived (one call); 0: full passes only.
    #[arg(long, default_value = "5s")]
    look: String,
    /// The least time between two full passes a look starts.
    #[arg(long, default_value = "10s")]
    gap: String,
    /// lagoon's Inbox ingest address (this computer only: the push carries lagoon's token).
    #[arg(long, default_value = "http://127.0.0.1:7791/ingest/slack")]
    lagoon: String,
    /// lagoon's ingest token file [default: ~/Library/Application Support/Lagoon/core/ingest.token].
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Where the watch keeps what it has seen, names and the channels it reads [default: ~/Library/Application Support/lagoon-slack].
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Also append each message, readable, to this file ("" = <state-dir>/feed.txt, "-" = none).
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    feed: String,
    /// Your Slack user id [default: who the session is].
    #[arg(long, default_value = "")]
    me: String,
    /// Your self-DM's channel id, for notes to yourself [default: looked up].
    #[arg(long, default_value = "")]
    self_dm: String,
    /// Ask once, deliver, and stop.
    #[arg(long)]
    once: bool,
}

pub async fn run(args: WatchArgs) -> i32 {
    if let Err(e) = loopback(&args.lagoon) {
        eprintln!("lagoon-slack watch: {e}");
        return 2;
    }
    let durations = (duration(&args.interval), duration(&args.look), duration(&args.gap));
    let (Ok(every), Ok(look), Ok(gap)) = durations else {
        eprintln!("lagoon-slack watch: --interval, --look and --gap are durations such as 1m, 5s, 90s or 0");
        return 2;
    };
    if every.is_zero() {
        eprintln!("lagoon-slack watch: --interval cannot be 0");
        return 2;
    }
    let session = match session::find() {
        Ok((s, _)) => s,
        Err(e @ (FindError::None | FindError::SignedOut)) => {
            tracing::error!("No Slack session: {e}");
            return 1;
        }
        Err(e) => {
            tracing::error!(error = %e, "No Slack session could be read");
            return 1;
        }
    };
    let live = match connect(session).await {
        Ok(live) => live,
        Err(e) if e.session_ended() => {
            tracing::error!(error = %e, "Authentication failed");
            return 1;
        }
        Err(e) => {
            tracing::error!(error = %e, "Could not reach Slack");
            return 1;
        }
    };
    let me = if args.me.is_empty() { live.who.user_id.clone() } else { args.me.clone() };
    let self_dm = if args.self_dm.is_empty() { find_self_dm(&live, &me).await } else { args.self_dm.clone() };
    let dir = args.state_dir.clone().unwrap_or_else(state::default_dir);
    let feed = match args.feed.as_str() {
        "-" => None,
        "" => Some(Feed { path: dir.join("feed.txt") }),
        path => Some(Feed { path: PathBuf::from(path) }),
    };
    let lagoon = match Lagoon::new(args.lagoon.clone(), args.token_file.clone().unwrap_or_else(default_token_file)) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "Could not make the client for lagoon's Inbox");
            return 1;
        }
    };
    let mut w = Watcher::new(live, lagoon, feed, me, self_dm, dir);
    if let Err(e) = w.load() {
        tracing::error!(dir = %w.dir.display(), error = %e, "Could not read the watch's state");
        return 1;
    }
    tracing::info!(
        me = %w.me,
        self_dm = %w.self_dm,
        inbox = %args.lagoon,
        delivering_messages_newer_than = %utc(&format!("{}", w.seen.since as i64)),
        every = %args.interval,
        look = %args.look,
        "Watching Slack for lagoon's Inbox (read-only)"
    );
    if args.once {
        let (n, problem) = w.poll().await;
        tracing::info!(new = n, "Delivered");
        if let Some(p) = problem {
            tracing::error!(error = %p, "poll: {p}");
            return 1;
        }
        return 0;
    }
    tokio::select! {
        () = w.run(every, look, gap) => {}
        () = shutdown() => tracing::info!("Stopped"),
    }
    0
}

/// Ctrl-C or SIGTERM (lagoon stopping the watch).
async fn shutdown() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = term => {}
    }
}

/// `~/Library/Application Support/Lagoon/core/ingest.token`: where the Lagoon app keeps lagoon-core's ingest token.
fn default_token_file() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_default().join("Library/Application Support/Lagoon/core/ingest.token")
}

/// Your self-DM (`conversations.open` with yourself); empty when Slack does not say (then no notes to yourself).
async fn find_self_dm(live: &Live, me: &str) -> String {
    match live.slack.call("conversations.open", &[("users", me.to_string()), ("return_im", "true".to_string())]).await {
        Ok(v) => v.pointer("/channel/id").and_then(Value::as_str).unwrap_or_default().to_string(),
        Err(e) => {
            tracing::info!("Notes to yourself are not watched: Slack did not say which DM is yours ({e})");
            String::new()
        }
    }
}

/// Refuses an Inbox address that is not this computer: the push carries lagoon's token.
fn loopback(raw: &str) -> Result<(), String> {
    let bad = || format!("--lagoon must be http://127.0.0.1:<port>/ingest/slack, not {raw:?}");
    let rest = raw.strip_prefix("http://").ok_or_else(bad)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(bad());
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    let local = host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if local { Ok(()) } else { Err(format!("--lagoon must be on this computer (127.0.0.1 or localhost), not {host}: the push carries lagoon's token")) }
}

/// A written duration: `90s`, `1m`, `2m30s`, `500ms`, `1h`, or `0`.
fn duration(written: &str) -> Result<Duration, ()> {
    let mut rest = written.trim();
    if rest == "0" {
        return Ok(Duration::ZERO);
    }
    if rest.is_empty() {
        return Err(());
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
        let (n, after) = rest.split_at(digits);
        let n: f64 = n.parse().map_err(|_| ())?;
        let unit_len = after.find(|c: char| c.is_ascii_digit()).unwrap_or(after.len());
        let (unit, next) = after.split_at(unit_len);
        let seconds = match unit {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return Err(()),
        };
        total += Duration::try_from_secs_f64(n * seconds).map_err(|_| ())?;
        rest = next;
    }
    Ok(total)
}

/// Whether the text tags you or one of your groups.
fn tags_me(text: &str, me: &str, groups: &[String]) -> bool {
    (!me.is_empty() && text.contains(&format!("<@{me}>")))
        || groups.iter().any(|g| text.contains(&format!("<!subteam^{g}")) || text.contains(&format!("<@{g}>")))
}

/// What a message in a conversation you read is to you: a DM, a mention of you or your groups, a post of a channel you
/// follow for every post; `None`: not for the Inbox.
fn kind_of(text: &str, me: &str, groups: &[String], dm: bool, every_post: bool) -> Option<&'static str> {
    if dm {
        Some(DM)
    } else if tags_me(text, me, &[]) {
        Some(MENTION)
    } else if tags_me(text, "", groups) {
        Some(GROUP)
    } else if every_post {
        Some(CHANNEL)
    } else {
        None
    }
}

/// A Slack timestamp as a number (0 when it does not parse).
fn ts_value(ts: &str) -> f64 {
    ts.parse().unwrap_or(0.0)
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn messages(v: &Value) -> Vec<Value> {
    v.get("messages").and_then(Value::as_array).cloned().unwrap_or_default()
}

/// A message's words: its text, else its attachments' (an app's post often has no text of its own).
fn words_of(m: &Value) -> String {
    let own = text(m, "text");
    if !own.trim().is_empty() {
        return own;
    }
    m.get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| ["pretext", "title", "text", "fallback"].iter().find_map(|k| a.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What was seen, and when watching began.
#[derive(Debug, Default)]
struct Seen {
    since: f64,
    ts: HashSet<String>,
}

impl Seen {
    /// Adds an event once, if it is newer than watching began and than `since` (a followed channel's: when you followed
    /// it); an older one is only remembered.
    fn keep(&mut self, out: &mut Vec<Event>, e: Event, since: f64) {
        if e.ts.is_empty() || !self.ts.insert(e.ts.clone()) {
            return;
        }
        if ts_value(&e.ts) >= self.since.max(since) && ts_value(&e.ts) > 0.0 {
            out.push(e);
        }
    }
}

/// What went wrong in one pass.
#[derive(Debug, Default)]
struct Pass {
    /// Slack answered at least one call.
    answered: bool,
    /// The first call that failed, for when none answered.
    failure: Option<String>,
    /// Slack ended the session.
    ended: Option<String>,
}

pub struct Watcher {
    live: Live,
    lagoon: Lagoon,
    feed: Option<Feed>,
    me: String,
    self_dm: String,
    dir: PathBuf,
    seen: Seen,
    pending: Vec<Event>,
    /// How ids are shown (`U…` → `@ada`, `S…` → `@oncall`, `C…` → `#general`), kept in names.json.
    names: BTreeMap<String, String>,
    /// The user groups you are in.
    groups: Vec<String>,
    groups_at: Option<Instant>,
    watched: Channels,
    /// Conversations' shown names that the directory does not have (group DMs).
    places: HashMap<String, String>,
    pass: Pass,
    /// Slack ended the session: the next pass reads the Keychain again before anything else.
    ended: bool,
}

impl Watcher {
    fn new(live: Live, lagoon: Lagoon, feed: Option<Feed>, me: String, self_dm: String, dir: PathBuf) -> Self {
        Watcher {
            live,
            lagoon,
            feed,
            me,
            self_dm,
            dir,
            seen: Seen::default(),
            pending: Vec::new(),
            names: BTreeMap::new(),
            groups: Vec::new(),
            groups_at: None,
            watched: Channels::default(),
            places: HashMap::new(),
            pass: Pass::default(),
            ended: false,
        }
    }

    /// Reads the state folder; a first start begins watching now.
    fn load(&mut self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let _ = std::fs::set_permissions(&self.dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let st: State = state::read(&self.dir, STATE_FILE)?;
        self.seen = Seen { since: if st.since == 0.0 { now_secs() as f64 } else { st.since }, ts: st.seen.into_iter().collect() };
        self.pending = st.pending;
        self.names = state::read(&self.dir, NAMES_FILE)?;
        self.watched = state::read(&self.dir, CHANNELS_FILE)?;
        Ok(())
    }

    /// Polls until stopped: a full pass every `every`, and between passes a quick look every `look`; when what the look
    /// sees changes, a full pass at once, at most one every `gap`. A look of 0: a full pass every `every`, nothing between.
    async fn run(&mut self, every: Duration, look: Duration, gap: Duration) {
        let mut last = String::new();
        let mut next_full = Instant::now();
        let mut last_full: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let seen = if look.is_zero() || self.ended { None } else { self.look().await };
            let changed = seen.as_ref().is_some_and(|s| *s != last);
            let gap_passed = last_full.is_none_or(|t| now.duration_since(t) >= gap);
            if now >= next_full || (changed && gap_passed) {
                self.full_pass().await;
                last_full = Some(now);
                next_full = now + every;
            }
            if let Some(s) = seen {
                last = s;
            }
            tokio::time::sleep(if look.is_zero() { every } else { look }).await;
        }
    }

    /// One full pass, its outcome logged in the words lagoon's host reads.
    async fn full_pass(&mut self) {
        let (n, problem) = self.poll().await;
        if let Some(p) = problem {
            tracing::warn!("poll: {p}");
        }
        if n > 0 {
            tracing::info!("delivered {n} new");
        }
    }

    /// Calls Slack; a failure is logged and remembered for the pass, and is no answer.
    async fn ask(&mut self, what: &str, method: &str, params: &[(&str, String)]) -> Option<Value> {
        match self.live.slack.call(method, params).await {
            Ok(v) => {
                self.pass.answered = true;
                Some(v)
            }
            Err(e) => {
                tracing::info!("{what}: {e}");
                if e.session_ended() {
                    self.pass.ended.get_or_insert_with(|| e.to_string());
                } else {
                    self.pass.failure.get_or_insert_with(|| e.to_string());
                }
                None
            }
        }
    }

    /// The quick look: one call (`client.counts`) for the DMs with unread messages and the channels that tag you, with
    /// their newest message, and the newest note to yourself and post of the channels you follow for every post — as one
    /// string that changes when something new arrives. `None` when Slack could not be asked.
    async fn look(&mut self) -> Option<String> {
        let counts = match self.live.slack.call("client.counts", &[]).await {
            Ok(v) => v,
            Err(e) => {
                tracing::info!("look: {e}");
                if e.session_ended() {
                    self.ended = true;
                    return Some("the session ended".to_string());
                }
                return None;
            }
        };
        let mut newest: HashMap<String, String> = HashMap::new();
        let mut parts = Vec::new();
        for kind in ["ims", "mpims", "channels"] {
            for c in counts.get(kind).and_then(Value::as_array).into_iter().flatten() {
                let id = text(c, "id");
                let latest = text(c, "latest");
                let mentions = c.get("mention_count").and_then(Value::as_u64).unwrap_or(0);
                let unread = c.get("has_unreads").and_then(Value::as_bool).unwrap_or(false);
                if id.is_empty() {
                    continue;
                }
                // A channel counts only its tags (any post in a busy channel would start a pass); a DM, any message.
                if kind == "channels" && mentions > 0 {
                    parts.push(format!("{id}:{mentions}"));
                } else if kind != "channels" && unread {
                    parts.push(format!("{id}@{latest}"));
                }
                if !latest.is_empty() {
                    newest.insert(id, latest);
                }
            }
        }
        parts.sort();
        tracing::debug!(waiting = parts.len(), newest_known = newest.len(), "look");
        // A note to yourself is never unread, nor is every post of a channel you follow: their newest message is looked
        // at too, from the counts when they say it, else one call each (for the first few channels).
        let mut wanted: Vec<(String, String)> = Vec::new();
        if !self.self_dm.is_empty() {
            wanted.push(("notes".to_string(), self.self_dm.clone()));
        }
        wanted.extend(self.watched.list.iter().filter(|c| c.all).map(|c| (c.id.clone(), c.id.clone())));
        let mut asked = 0;
        for (label, id) in wanted {
            let latest = match newest.get(&id) {
                Some(ts) => ts.clone(),
                None if asked < MAX_LOOK_CHANNELS => {
                    asked += 1;
                    match self.live.slack.call("conversations.history", &[("channel", id.clone()), ("limit", "1".to_string())]).await {
                        Ok(v) => v.pointer("/messages/0/ts").and_then(Value::as_str).unwrap_or_default().to_string(),
                        Err(e) => {
                            tracing::info!("look: {e}");
                            return None;
                        }
                    }
                }
                None => continue,
            };
            parts.push(format!("{label}@{latest}"));
        }
        Some(parts.join(","))
    }

    /// One full pass: what is new since the last, with names, to lagoon (and the feed file); how many were delivered, and
    /// what went wrong.
    async fn poll(&mut self) -> (usize, Option<String>) {
        self.pass = Pass::default();
        if self.ended
            && let Some(problem) = self.reconnect().await
        {
            return (0, Some(problem));
        }
        self.reload_channels();
        self.refresh_groups().await;
        self.rediscover().await;
        let mut fresh = self.collect().await;
        fresh.sort_by(|a, b| ts_value(&a.ts).total_cmp(&ts_value(&b.ts)));
        for e in &mut fresh {
            self.name(e).await;
        }
        let mut problems = Vec::new();
        if let Err(e) = state::write(&self.dir, NAMES_FILE, &self.names) {
            tracing::info!("names: {e}");
        }
        if let Some(feed) = &self.feed
            && let Err(e) = feed.push(&fresh)
        {
            tracing::info!("feed: {e}");
        }
        let mut out = std::mem::take(&mut self.pending);
        out.extend(fresh);
        let delivered = match self.deliver(&out).await {
            Ok(n) => n,
            Err(e) => {
                problems.push(e);
                self.pending = state::keep_pending(out);
                0
            }
        };
        let seen = state::trim_seen(self.seen.ts.iter().cloned());
        self.seen.ts = seen.iter().cloned().collect();
        let st = State { since: self.seen.since, seen, pending: self.pending.clone() };
        if let Err(e) = state::write(&self.dir, STATE_FILE, &st) {
            problems.push(format!("the watch's state could not be saved: {e}"));
        }
        if let Some(ended) = self.pass.ended.take() {
            self.ended = true;
            problems.insert(0, ended);
        } else if !self.pass.answered
            && let Some(failure) = self.pass.failure.take()
        {
            problems.insert(0, failure);
        }
        (delivered, (!problems.is_empty()).then(|| problems.join("; ")))
    }

    /// After Slack ended the session: the Keychain's session, when it is a new one Slack accepts (a sign-in anywhere).
    async fn reconnect(&mut self) -> Option<String> {
        let session = match session::find() {
            Ok((s, _)) => s,
            Err(e) => return Some(format!("Slack no longer accepts the session (invalid_auth), and {e}")),
        };
        match connect(session).await {
            Ok(live) if live.who.user_id == self.me => {
                tracing::info!("Signed in again as {}", live.who.words());
                self.live = live;
                self.ended = false;
                None
            }
            Ok(live) => Some(format!("the session saved now is {}, not the one this watch began with: start the watch again", live.who.words())),
            Err(e) => Some(e.to_string()),
        }
    }

    /// Reads channels.json again: `lagoon-slack channels` may have changed it since the last pass. A file that does not
    /// read is logged and the last list kept.
    fn reload_channels(&mut self) {
        match state::read::<Channels>(&self.dir, CHANNELS_FILE) {
            Ok(c) => self.watched = c,
            Err(e) => tracing::info!("channels: {e}"),
        }
    }

    /// Learns the groups you are in, and every group's handle for names, every few hours.
    async fn refresh_groups(&mut self) {
        if self.groups_at.is_some_and(|t| t.elapsed() < GROUPS_EVERY) {
            return;
        }
        self.groups_at = Some(Instant::now());
        let Some(v) = self.ask("groups", "usergroups.list", &[("include_users", "true".to_string())]).await else { return };
        self.groups.clear();
        for g in v.get("usergroups").and_then(Value::as_array).into_iter().flatten() {
            let id = text(g, "id");
            let handle = text(g, "handle");
            if id.is_empty() {
                continue;
            }
            if g.get("users").and_then(Value::as_array).is_some_and(|u| u.iter().any(|x| x.as_str() == Some(self.me.as_str()))) {
                self.groups.push(id.clone());
            }
            if !handle.is_empty() {
                self.names.insert(id, format!("@{handle}"));
            }
        }
    }

    /// Every few hours, the channels where you or your groups were tagged in the last day; the ones you follow stay.
    async fn rediscover(&mut self) {
        if self.watched.at != 0.0 && (now_secs() as f64 - self.watched.at) < REDISCOVER_EVERY.as_secs_f64() {
            return;
        }
        let yours: HashSet<String> = self.watched.yours().into_iter().map(|c| c.id).collect();
        let params = [("types", "public_channel,private_channel".to_string()), ("exclude_archived", "true".to_string()), ("limit", "200".to_string())];
        let Some(v) = self.ask("finding channels", "users.conversations", &params).await else { return };
        let oldest = (now_secs() - 86_400).to_string();
        let mut found = Vec::new();
        let mut checked = 0;
        for c in v.get("channels").and_then(Value::as_array).into_iter().flatten() {
            let id = text(c, "id");
            if id.is_empty() || id.starts_with('D') || yours.contains(&id) {
                continue;
            }
            if checked == MAX_DISCOVER {
                tracing::info!("looked at {MAX_DISCOVER} channels for tags; the rest wait for the next look");
                break;
            }
            checked += 1;
            let Some(h) = self
                .ask("finding channels", "conversations.history", &[("channel", id.clone()), ("oldest", oldest.clone()), ("limit", "100".to_string())])
                .await
            else {
                continue;
            };
            if messages(&h).iter().any(|m| tags_me(&words_of(m), &self.me, &self.groups)) {
                let name = text(c, "name");
                found.push(Followed { id: id.clone(), name: if name.is_empty() { id } else { format!("#{name}") }, auto: true, all: false, since: 0.0 });
            }
        }
        // Channels followed while this looked (the command line writes the file) are kept, and not found twice.
        let mine = state::read::<Channels>(&self.dir, CHANNELS_FILE).map_or_else(|_| self.watched.yours(), |latest| latest.yours());
        let followed: HashSet<String> = mine.iter().map(|c| c.id.clone()).collect();
        let mut list = mine;
        list.extend(found.into_iter().filter(|c| !followed.contains(&c.id)));
        self.watched = Channels { at: now_secs() as f64, list };
        if let Err(e) = state::write(&self.dir, CHANNELS_FILE, &self.watched) {
            tracing::info!("channels: {e}");
        }
    }

    /// Slack search, newest first; a failure is no matches.
    async fn search(&mut self, query: String) -> Vec<Value> {
        let params = [("query", query), ("count", SEARCH_COUNT.to_string()), ("sort", "timestamp".to_string())];
        self.ask("search", "search.messages", &params).await.and_then(|v| v.pointer("/messages/matches").and_then(Value::as_array).cloned()).unwrap_or_default()
    }

    /// A conversation's messages; a failure is none.
    async fn history(&mut self, what: &str, channel: &str, more: &[(&str, String)]) -> Vec<Value> {
        let mut params = vec![("channel", channel.to_string())];
        params.extend(more.iter().cloned());
        self.ask(what, "conversations.history", &params).await.map(|v| messages(&v)).unwrap_or_default()
    }

    /// Asks every source; one that fails is logged and the rest still run.
    async fn collect(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        let yesterday: String = utc(&(now_secs() - 86_400).to_string()).chars().take(10).collect();
        let me = self.me.clone();
        let groups = self.groups.clone();
        if !me.is_empty() {
            for m in self.search(format!("<@{me}> after:{yesterday}")).await {
                let e = self.event_of_match(&m, MENTION).await;
                self.seen.keep(&mut out, e, 0.0);
            }
        }
        // DMs, read or not: the unread ones below miss a DM read (on the phone, in the app) before the next pass.
        for m in self.search(format!("is:dm after:{yesterday}")).await {
            if text(&m, "user") != me || me.is_empty() {
                let e = self.event_of_match(&m, DM).await;
                self.seen.keep(&mut out, e, 0.0);
            }
        }
        // Unread: DMs, and channel messages that tag you or your groups (Slack's search does not index bots' posts).
        for (id, dm, last_read) in self.unread().await {
            for m in self.history("unread", &id, &[("oldest", last_read), ("limit", UNREAD_MESSAGES.to_string())]).await {
                if is_activity(&m) || (!me.is_empty() && text(&m, "user") == me) {
                    continue;
                }
                let Some(kind) = kind_of(&words_of(&m), &me, &groups, dm, false) else { continue };
                let place = if id.starts_with('D') { self.person_place(&m).await } else { self.place(&id).await };
                let e = self.event(&m, kind, &id, place).await;
                self.seen.keep(&mut out, e, 0.0);
            }
        }
        if !self.self_dm.is_empty() {
            let self_dm = self.self_dm.clone();
            for m in self.history("notes", &self_dm, &[("limit", NOTES_MESSAGES.to_string())]).await {
                if is_activity(&m) {
                    continue;
                }
                let place = format!("@{}", self.live.who.user);
                let e = self.event(&m, SELF, &self_dm, place).await;
                self.seen.keep(&mut out, e, 0.0);
            }
        }
        // The groups you are in: Slack's search on a group token is fuzzy, so only messages that carry it are kept.
        for g in &groups {
            let token = format!("<!subteam^{g}");
            for m in self.search(format!("{token}> after:{yesterday}")).await {
                let words = words_of(&m);
                if words.contains(&token) || words.contains(&format!("<@{g}>")) {
                    let e = self.event_of_match(&m, GROUP).await;
                    self.seen.keep(&mut out, e, 0.0);
                }
            }
        }
        for c in self.watched.list.clone() {
            for m in self.history("followed channel", &c.id, &[("limit", FOLLOWED_MESSAGES.to_string())]).await {
                if is_activity(&m) || (!me.is_empty() && text(&m, "user") == me) {
                    continue;
                }
                let Some(kind) = kind_of(&words_of(&m), &me, &groups, false, c.all) else { continue };
                let since = if kind == CHANNEL { c.since } else { 0.0 };
                // Where it was is the channel's: lagoon and the feed add "in #channel".
                let place = if c.name.is_empty() { c.id.clone() } else { c.name.clone() };
                let e = self.event(&m, kind, &c.id, place).await;
                self.seen.keep(&mut out, e, since);
            }
        }
        out
    }

    /// The unread conversations worth reading: DMs and group DMs with unread messages, channels that tag you; most
    /// tags first. Each with whether it is a DM and where you read up to.
    async fn unread(&mut self) -> Vec<(String, bool, String)> {
        let Some(counts) = self.ask("unreads", "client.counts", &[]).await else { return Vec::new() };
        let mut list: Vec<(u64, String, bool, String)> = Vec::new();
        for (kind, dm) in [("ims", true), ("mpims", true), ("channels", false)] {
            for c in counts.get(kind).and_then(Value::as_array).into_iter().flatten() {
                let id = text(c, "id");
                let unread = c.get("has_unreads").and_then(Value::as_bool).unwrap_or(false);
                let mentions = c.get("mention_count").and_then(Value::as_u64).unwrap_or(0);
                if id.is_empty() || id == self.self_dm || !(if dm { unread } else { mentions > 0 }) {
                    continue;
                }
                let last_read = c.get("last_read").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("0").to_string();
                list.push((mentions + u64::from(dm), id, dm, last_read));
            }
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.0));
        list.truncate(MAX_UNREAD);
        list.into_iter().map(|(_, id, dm, last_read)| (id, dm, last_read)).collect()
    }

    /// An event from a search match (which says its channel and carries its link).
    async fn event_of_match(&mut self, m: &Value, kind: &str) -> Event {
        let channel = m.get("channel").cloned().unwrap_or_default();
        let id = text(&channel, "id");
        let name = text(&channel, "name");
        let place = if channel.get("is_im").and_then(Value::as_bool) == Some(true) || id.starts_with('D') {
            self.person_place(m).await
        } else if channel.get("is_mpim").and_then(Value::as_bool) == Some(true) || name.starts_with("mpdm-") {
            name
        } else if !name.is_empty() {
            format!("#{name}")
        } else {
            self.place(&id).await
        };
        self.event(m, kind, &id, place).await
    }

    /// A DM's place: the person who wrote (you never are: your own messages are left out).
    async fn person_place(&self, m: &Value) -> String {
        let user = text(m, "user");
        if user.is_empty() {
            return "a DM".to_string();
        }
        self.live.directory.handle(&self.live.slack, &user).await
    }

    /// A conversation's shown name: the directory's (`#general`), else Slack's (`mpdm-ada--bob-1` for a group DM).
    async fn place(&mut self, id: &str) -> String {
        if let Some(name) = self.live.directory.channel_name(id).await {
            return name;
        }
        if let Some(name) = self.places.get(id) {
            return name.clone();
        }
        let name = match self.live.slack.call("conversations.info", &[("channel", id.to_string())]).await {
            Ok(v) => match v.pointer("/channel/name").and_then(Value::as_str) {
                Some(n) if v.pointer("/channel/is_mpim").and_then(Value::as_bool) == Some(true) => n.to_string(),
                Some(n) => format!("#{n}"),
                None => id.to_string(),
            },
            Err(_) => id.to_string(),
        };
        self.places.insert(id.to_string(), name.clone());
        name
    }

    /// One message as an event.
    async fn event(&self, m: &Value, kind: &str, channel_id: &str, place: String) -> Event {
        let ts = text(m, "ts");
        let user = text(m, "user");
        let bot_name = m.get("username").or_else(|| m.pointer("/bot_profile/name")).and_then(Value::as_str).unwrap_or_default().to_string();
        let user_name = if user.is_empty() {
            if bot_name.is_empty() { "a bot".to_string() } else { bot_name }
        } else {
            match self.live.directory.person(&self.live.slack, &user).await {
                Some(p) if !p.name.is_empty() => p.name,
                Some(p) if !p.real_name.is_empty() => p.real_name,
                _ if !bot_name.is_empty() => bot_name,
                _ => user.clone(),
            }
        };
        let bot = m.get("bot_id").is_some_and(|b| !b.is_null()) || text(m, "subtype") == "bot_message" || user.is_empty();
        let permalink = match text(m, "permalink") {
            link if link.starts_with("https://") => link,
            _ => self.permalink(channel_id, &ts, &text(m, "thread_ts")),
        };
        Event { kind: kind.to_string(), time: utc(&ts), ts, user, user_name, channel: place, text: words_of(m), permalink, bot, names: BTreeMap::new() }
    }

    /// A message's address in Slack: `https://<workspace>.slack.com/archives/<channel>/p<ts>`, with its thread.
    fn permalink(&self, channel: &str, ts: &str, thread: &str) -> String {
        let url = &self.live.who.url;
        if channel.is_empty() || ts.is_empty() || !url.starts_with("https://") {
            return String::new();
        }
        let base = format!("{}archives/{channel}/p{}", if url.ends_with('/') { url.clone() } else { format!("{url}/") }, ts.replace('.', ""));
        if thread.is_empty() || thread == ts { base } else { format!("{base}?thread_ts={thread}&cid={channel}") }
    }

    /// Names every id in an event's text (people looked up once and remembered; groups from refresh_groups).
    async fn name(&mut self, e: &mut Event) {
        let ids: Vec<String> = ID_TOKEN.captures_iter(&e.text).filter_map(|c| c.get(1).map(|m| m.as_str().to_string())).collect();
        for id in ids {
            if !self.names.contains_key(&id) {
                let label = match id.as_bytes().first() {
                    Some(b'U' | b'W') => Some(self.live.directory.handle(&self.live.slack, &id).await),
                    Some(b'C' | b'G') => Some(self.place(&id).await),
                    _ => None,
                };
                if let Some(label) = label.filter(|l| l.starts_with('@') || l.starts_with('#')) {
                    self.names.insert(id.clone(), label);
                }
            }
            if let Some(label) = self.names.get(&id) {
                e.names.insert(id, label.clone());
            }
        }
    }

    /// Sends the events to lagoon with the names they use; lagoon's failure keeps them for the next pass.
    async fn deliver(&self, events: &[Event]) -> Result<usize, String> {
        if events.is_empty() {
            return Ok(0);
        }
        let used: BTreeMap<String, String> = events.iter().flat_map(|e| e.names.clone()).collect();
        self.lagoon.push(events, &used).await?;
        Ok(events.len())
    }
}

/// lagoon's Inbox: POST `{items, names}` to its ingest address with its token, read from lagoon's token file on every
/// push, so a lagoon restarted with a new token is followed. The address is on this computer only, and no proxy is used.
struct Lagoon {
    url: String,
    token_file: PathBuf,
    http: wreq::Client,
}

impl Lagoon {
    fn new(url: String, token_file: PathBuf) -> Result<Self, wreq::Error> {
        let http = wreq::Client::builder().no_proxy().timeout(PUSH_TIMEOUT).build()?;
        Ok(Lagoon { url, token_file, http })
    }

    async fn push(&self, events: &[Event], names: &BTreeMap<String, String>) -> Result<(), String> {
        let token =
            std::fs::read_to_string(&self.token_file).map_err(|e| format!("lagoon's ingest token ({}): {e}; is lagoon running?", self.token_file.display()))?;
        for (i, chunk) in events.chunks(MAX_PER_PUSH).enumerate() {
            let mut body = json!({ "items": chunk });
            if i == 0 && !names.is_empty() {
                body["names"] = json!(names);
            }
            let response = self
                .http
                .post(&self.url)
                .header("x-lagoon-token", token.trim())
                .json(&body)
                .send()
                .await
                .map_err(|e| format!("lagoon's Inbox did not answer ({}): {e}", self.url))?;
            let status = response.status();
            if !status.is_success() {
                let why: String = response.text().await.unwrap_or_default().trim().chars().take(300).collect();
                return Err(format!("lagoon's Inbox refused the push: {status} {why}"));
            }
        }
        Ok(())
    }
}

/// A text file each new message is appended to, as a person reads it.
struct Feed {
    path: PathBuf,
}

impl Feed {
    fn push(&self, events: &[Event]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file =
            std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        file.write_all(feed_text(events, &jiff::tz::TimeZone::system()).as_bytes()).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// Events as the feed file shows them.
fn feed_text(events: &[Event], zone: &jiff::tz::TimeZone) -> String {
    let mut out = String::new();
    for e in events {
        let stamp = e
            .time
            .parse::<jiff::Timestamp>()
            .map_or_else(|_| e.time.clone(), |t| t.to_zoned_datetime(zone.clone()).strftime("%Y-%m-%d %H:%M:%S %Z").to_string());
        let label = match e.kind.as_str() {
            MENTION => "MENTION".to_string(),
            DM => "DM".to_string(),
            SELF => "SELF".to_string(),
            GROUP => "GROUP".to_string(),
            CHANNEL => "CHANNEL".to_string(),
            other => other.to_uppercase(),
        };
        let from = [&e.user_name, &e.user].into_iter().find(|s| !s.is_empty()).map_or("?", |s| s.as_str());
        out.push_str(&format!("[{stamp}] {label} from {from}"));
        if !e.channel.is_empty() {
            out.push_str(&format!(" in {}", e.channel));
        }
        out.push('\n');
        let body = e.text.trim_end_matches('\n');
        for line in if body.is_empty() { "(no text)" } else { body }.split('\n') {
            out.push_str(&format!("    {line}\n"));
        }
        if !e.permalink.is_empty() {
            out.push_str(&format!("    ↳ {}\n", e.permalink));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_computer_may_be_the_inbox() {
        for ok in ["http://127.0.0.1:7791/ingest/slack", "http://localhost:7791/ingest/slack", "http://[::1]:7791/ingest/slack"] {
            assert!(loopback(ok).is_ok(), "{ok}");
        }
        for bad in
            ["https://127.0.0.1/ingest/slack", "http://example.com/ingest/slack", "http://127.0.0.1@evil.com/", "http://10.0.0.2:7791/", "ftp://localhost/"]
        {
            assert!(loopback(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_read_as_go_writes_them() {
        assert_eq!(duration("1m"), Ok(Duration::from_secs(60)));
        assert_eq!(duration("2m30s"), Ok(Duration::from_secs(150)));
        assert_eq!(duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(duration("0"), Ok(Duration::ZERO));
        assert!(duration("soon").is_err() && duration("5").is_err() && duration("").is_err());
    }

    #[test]
    fn what_a_message_is_to_you() {
        let groups = vec!["S0ONCALL01".to_string()];
        assert_eq!(kind_of("hi", "U0ME", &groups, true, false), Some(DM));
        assert_eq!(kind_of("ping <@U0ME>", "U0ME", &groups, false, false), Some(MENTION));
        assert_eq!(kind_of("ping <!subteam^S0ONCALL01|@oncall>", "U0ME", &groups, false, false), Some(GROUP));
        assert_eq!(kind_of("deploy done", "U0ME", &groups, false, true), Some(CHANNEL));
        assert_eq!(kind_of("deploy done", "U0ME", &groups, false, false), None);
        assert_eq!(kind_of("ping <@U0ME2>", "U0ME", &[], false, false), None);
    }

    #[test]
    fn each_message_is_kept_once_and_only_when_newer_than_watching_and_following() {
        let mut seen = Seen { since: 100.0, ts: HashSet::new() };
        let mut out = Vec::new();
        let e = |ts: &str| Event { ts: ts.to_string(), ..Event::default() };
        seen.keep(&mut out, e("150.000100"), 0.0);
        seen.keep(&mut out, e("150.000100"), 0.0);
        seen.keep(&mut out, e("50.000100"), 0.0);
        seen.keep(&mut out, e("160.000100"), 200.0);
        seen.keep(&mut out, e(""), 0.0);
        assert_eq!(out.iter().map(|e| e.ts.as_str()).collect::<Vec<_>>(), vec!["150.000100"]);
        assert!(seen.ts.contains("50.000100") && seen.ts.contains("160.000100"));
    }

    #[test]
    fn an_apps_post_reads_from_its_attachments() {
        let m = json!({"text": "", "attachments": [{"fallback": "Build failed"}]});
        assert_eq!(words_of(&m), "Build failed");
        assert_eq!(words_of(&json!({"text": "hi"})), "hi");
    }

    #[test]
    fn the_feed_reads_like_the_go_watchs() {
        let e = Event {
            kind: MENTION.into(),
            ts: "1764079200.000100".into(),
            user_name: "ada".into(),
            channel: "#general".into(),
            text: "line one\nline two".into(),
            time: "2025-11-25T14:00:00Z".into(),
            permalink: "https://acme.slack.com/archives/C1/p1764079200000100".into(),
            ..Event::default()
        };
        let text = feed_text(&[e], &jiff::tz::TimeZone::UTC);
        assert_eq!(
            text,
            "[2025-11-25 14:00:00 UTC] MENTION from ada in #general\n    line one\n    line two\n    ↳ https://acme.slack.com/archives/C1/p1764079200000100\n\n"
        );
    }

    #[tokio::test]
    async fn a_push_reaches_lagoon_with_its_token_and_the_names() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length =
                        head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if body.len() >= length {
                        socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await.unwrap();
                        return text;
                    }
                }
            }
        });
        let token = std::env::temp_dir().join(format!("lagoon-slack-token-{}", std::process::id()));
        std::fs::write(&token, "secret-token\n").unwrap();
        let lagoon = Lagoon::new(format!("http://127.0.0.1:{port}/ingest/slack"), token.clone()).unwrap();
        let e = Event { kind: MENTION.into(), ts: "1764079200.000100".into(), text: "hi <@U08ABCDEF>".into(), ..Event::default() };
        let names = BTreeMap::from([("U08ABCDEF".to_string(), "@ada".to_string())]);
        lagoon.push(&[e], &names).await.unwrap();
        let request = server.await.unwrap();
        let _ = std::fs::remove_file(token);
        assert!(request.starts_with("POST /ingest/slack "));
        assert!(request.to_lowercase().contains("x-lagoon-token: secret-token\r\n"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["items"][0]["type"], "mention");
        assert_eq!(body["items"][0]["ts"], "1764079200.000100");
        assert_eq!(body["names"]["U08ABCDEF"], "@ada");
    }

    #[test]
    fn ids_in_markup_are_found() {
        let ids: Vec<&str> = ID_TOKEN
            .captures_iter("<@U08ABCDEF> in <#C0ALERTS01|alerts> for <!subteam^S0ONCALL01|@oncall>")
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect();
        assert_eq!(ids, vec!["U08ABCDEF", "C0ALERTS01", "S0ONCALL01"]);
    }
}
