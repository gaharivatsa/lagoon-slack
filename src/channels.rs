//! lagoon-slack channels: the channels the watch reads, beyond your DMs, tags and notes. Changes go to channels.json in
//! the watch's state folder; a running watch picks them up at its next pass. With `--json` each prints, for a program
//! (lagoon's Settings), `{"followed": [...]}` and, for `all`, `"channels": [...]`.

use std::path::PathBuf;
use std::sync::LazyLock;

use clap::Args;
use regex::Regex;
use serde::Serialize;

use crate::mcp::{Live, connect, now_secs};
use crate::session;
use crate::state::{self, Followed};

const USAGE: &str = "lagoon-slack channels: the channels the watch reads, beyond your DMs, tags and notes.
  lagoon-slack channels                               list them
  lagoon-slack channels all                           every channel you can see, to choose from
  lagoon-slack channels follow [--tags-only] <#name>  every new post from now on (or only the ones that tag you)
  lagoon-slack channels unfollow <#name>
With --json each prints JSON for a program (lagoon's Settings): {\"followed\": [...]} and, for all, \"channels\".
A channel is its #name or its id (C…). Only posts from the moment you follow are delivered, so following a busy
channel does not fill the Inbox with what it said before. A running watch picks the change up at its next pass.";

/// The longest `all` reads the channel list for (lagoon waits 110 s for an answer).
const ALL_WAIT: std::time::Duration = std::time::Duration::from_secs(80);

/// A channel's id as Slack writes it (public C…, older private G…).
static CHANNEL_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[CG][A-Z0-9]{8,}$").expect("channel id"));

#[derive(Debug, Args)]
#[command(after_help = USAGE)]
pub struct ChannelsArgs {
    /// list (the default), all, follow or unfollow.
    what: Option<String>,
    /// The channel to follow or unfollow: its #name or its id.
    channel: Option<String>,
    /// The watch's state folder [default: ~/Library/Application Support/lagoon-slack].
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// follow: only the posts that tag you or your groups.
    #[arg(long)]
    tags_only: bool,
    /// Print JSON for a program.
    #[arg(long)]
    json: bool,
}

/// A channel you can see, for choosing one to follow.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct Visible {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    private: bool,
    #[serde(skip_serializing_if = "is_zero")]
    members: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What `--json` prints.
#[derive(Debug, Serialize)]
struct Listing<'a> {
    followed: &'a [Followed],
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<&'a [Visible]>,
}

pub async fn run(args: ChannelsArgs) -> i32 {
    let dir = args.state_dir.clone().unwrap_or_else(state::default_dir);
    let outcome = match (args.what.as_deref().unwrap_or("list"), args.channel.as_deref()) {
        ("list", None) => list(&dir, args.json),
        ("all", None) => all(&dir, args.json).await,
        ("follow", Some(channel)) => follow(&dir, channel, !args.tags_only, args.json).await,
        ("unfollow", Some(channel)) => unfollow(&dir, channel, args.json).await,
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match outcome {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("lagoon-slack channels: {e}");
            1
        }
    }
}

fn print_json(dir: &std::path::Path, channels: Option<&[Visible]>) -> Result<(), String> {
    let followed = state::followed(dir)?;
    let json = serde_json::to_string(&Listing { followed: &followed, channels }).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

/// One channel as the list shows it.
fn describe(c: &Followed) -> String {
    match (c.auto, c.all) {
        (true, _) => format!("{}  posts that tag you or your groups (found: you were tagged there)", c.name),
        (false, true) if c.since > 0.0 => format!("{}  every post since {}", c.name, local(c.since)),
        (false, true) => format!("{}  every post", c.name),
        (false, false) => format!("{}  posts that tag you or your groups", c.name),
    }
}

/// A moment as "2 Dec 15:04", in this Mac's time zone.
fn local(seconds: f64) -> String {
    jiff::Timestamp::from_second(seconds as i64)
        .map_or_else(|_| String::new(), |t| t.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%-d %b %H:%M").to_string())
}

fn list(dir: &std::path::Path, json: bool) -> Result<(), String> {
    if json {
        return print_json(dir, None);
    }
    let followed = state::followed(dir)?;
    if followed.is_empty() {
        println!("No channels yet: the watch reads your DMs, tags and notes. `lagoon-slack channels follow #name` adds one.");
    }
    for c in &followed {
        println!("{}", describe(c));
    }
    Ok(())
}

/// The session in the Keychain, checked with Slack.
async fn signed_in() -> Result<Live, String> {
    let (session, _) = session::find().map_err(|e| format!("No Slack session: {e}"))?;
    connect(session).await.map_err(|e| if e.session_ended() { format!("Authentication failed: {e}") } else { e.to_string() })
}

async fn all(dir: &std::path::Path, json: bool) -> Result<(), String> {
    let live = signed_in().await?;
    // lagoon waits 110 s for this; a big workspace's list takes minutes the first time, and is read on from where it
    // stopped at the next ask.
    let (channels, complete) = live.directory.channels(&live.slack, Some(std::time::Instant::now() + ALL_WAIT)).await.map_err(|e| e.to_string())?;
    if !complete {
        eprintln!(
            "lagoon-slack channels: not every channel yet ({} so far, with every channel you are in): Slack gives this workspace's list slowly; ask again to read on.",
            channels.len()
        );
    }
    let mut visible: Vec<Visible> =
        channels.into_iter().filter(|c| c.name.starts_with('#')).map(|c| Visible { id: c.id, name: c.name, private: c.private, members: c.members }).collect();
    visible.sort_by(|a, b| a.name.cmp(&b.name));
    if json {
        return print_json(dir, Some(&visible));
    }
    for c in &visible {
        println!("{}", c.name);
    }
    Ok(())
}

/// A channel from what was written: its id, or its #name (with or without the #) — looked up in what the watch already
/// reads, then among the channels you can see. Its id and #name.
async fn pick(dir: &std::path::Path, written: &str) -> Result<(String, String), String> {
    let written = written.trim();
    let followed = state::followed(dir)?;
    if CHANNEL_ID.is_match(written) {
        if let Some(c) = followed.iter().find(|c| c.id == written) {
            return Ok((c.id.clone(), c.name.clone()));
        }
        let name = match signed_in().await {
            Ok(live) => match live.directory.channel_name(written).await {
                Some(n) => Some(n),
                None => live
                    .directory
                    .channels(&live.slack, Some(std::time::Instant::now() + std::time::Duration::from_secs(20)))
                    .await
                    .ok()
                    .and_then(|(list, _)| list.into_iter().find(|c| c.id == written).map(|c| c.name)),
            },
            Err(_) => None,
        };
        return Ok((written.to_string(), name.unwrap_or_else(|| written.to_string())));
    }
    let name = format!("#{}", written.trim_start_matches('#'));
    if let Some(c) = followed.iter().find(|c| c.name.eq_ignore_ascii_case(&name)) {
        return Ok((c.id.clone(), c.name.clone()));
    }
    let live = signed_in().await?;
    let id = live.directory.channel_id(&live.slack, &name).await.map_err(|_| format!("no channel {written:?} that you can see (a #name, or its id C…)"))?;
    Ok((id, name))
}

async fn follow(dir: &std::path::Path, written: &str, all: bool, json: bool) -> Result<(), String> {
    let (id, name) = pick(dir, written).await?;
    state::follow(dir, Followed { id: id.clone(), name, auto: false, all, since: 0.0 }, now_secs() as f64)?;
    if json {
        return print_json(dir, None);
    }
    if let Some(c) = state::followed(dir)?.iter().find(|c| c.id == id) {
        println!("Following {}.", describe(c));
    }
    Ok(())
}

async fn unfollow(dir: &std::path::Path, written: &str, json: bool) -> Result<(), String> {
    let (id, name) = pick(dir, written).await?;
    let gone = state::unfollow(dir, &id)?;
    if json {
        return print_json(dir, None);
    }
    if gone {
        println!("{name}: not followed any more.");
    } else {
        println!("{name} was not followed.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_json_is_what_lagoons_settings_read() {
        let followed = vec![Followed { id: "C0ALERTS01".into(), name: "#alerts".into(), auto: false, all: true, since: 100.0 }];
        let visible = vec![Visible { id: "C0GENERAL1".into(), name: "#general".into(), private: false, members: 40 }];
        let json = serde_json::to_string(&Listing { followed: &followed, channels: Some(&visible) }).unwrap();
        assert_eq!(
            json,
            r##"{"followed":[{"id":"C0ALERTS01","name":"#alerts","auto":false,"all":true,"since":100.0}],"channels":[{"id":"C0GENERAL1","name":"#general","members":40}]}"##
        );
        let none = serde_json::to_string(&Listing { followed: &[], channels: None }).unwrap();
        assert_eq!(none, r#"{"followed":[]}"#);
    }

    #[test]
    fn a_found_channel_says_why_it_is_read() {
        let c = Followed { id: "C1".into(), name: "#ops".into(), auto: true, all: false, since: 0.0 };
        assert_eq!(describe(&c), "#ops  posts that tag you or your groups (found: you were tagged there)");
    }

    #[test]
    fn channel_ids_are_told_apart_from_names() {
        assert!(CHANNEL_ID.is_match("C0ALERTS01") && CHANNEL_ID.is_match("G01234567"));
        assert!(!CHANNEL_ID.is_match("alerts") && !CHANNEL_ID.is_match("#C0ALERTS01"));
    }
}
