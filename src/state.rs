//! The watch's state folder (`~/Library/Application Support/lagoon-slack` unless `--state-dir`), its files readable by
//! their owner only: `state.json` (when watching began, what was seen, what lagoon has not taken yet), `names.json`
//! (how ids are shown) and `channels.json` (the channels read every pass: the ones you follow and the ones found because
//! you were tagged there). `lagoon-slack channels` changes `channels.json` while a watch runs; the watch reads it again
//! at every full pass and keeps those changes when it rewrites it. The files are the ones the Go lagoon-slack wrote, so
//! either reads the other's.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

pub const STATE_FILE: &str = "state.json";
pub const NAMES_FILE: &str = "names.json";
pub const CHANNELS_FILE: &str = "channels.json";

/// Most timestamps remembered as seen.
const MAX_SEEN: usize = 5000;
/// Most events kept for a push lagoon has not taken yet.
const MAX_PENDING: usize = 500;

/// One Slack message for lagoon's Inbox, in the shape its ingest reads (lagoon-daemon `ingest/slack.rs`): the text in
/// Slack's markup, with `names` saying how the ids in it are shown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    pub ts: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub channel: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub permalink: String,
    #[serde(default)]
    pub bot: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "or_default")]
    pub names: BTreeMap<String, String>,
}

/// Kinds of event.
pub const MENTION: &str = "mention";
pub const DM: &str = "dm";
pub const SELF: &str = "self";
pub const GROUP: &str = "group";
pub const CHANNEL: &str = "channel";

/// What survives a restart.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    /// When watching began (Unix seconds): nothing older is delivered.
    #[serde(default)]
    pub since: f64,
    #[serde(default, deserialize_with = "or_default")]
    pub seen: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "or_default")]
    pub pending: Vec<Event>,
}

/// A channel read every pass. Found ones (`auto`) are found again every few hours; ones you follow stay, and with
/// `all` every post is delivered, not only the ones that tag you or your groups.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Followed {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
    /// When you followed it (Unix seconds): with `all`, no older post is delivered. 0: since watching began.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub since: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Channels {
    /// When the found channels were last looked for (Unix seconds).
    #[serde(default)]
    pub at: f64,
    #[serde(default, deserialize_with = "or_default")]
    pub list: Vec<Followed>,
}

impl Channels {
    /// The channels you follow (not the found ones).
    pub fn yours(&self) -> Vec<Followed> {
        self.list.iter().filter(|c| !c.auto).cloned().collect()
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(b: &bool) -> bool {
    !*b
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(f: &f64) -> bool {
    *f == 0.0
}

/// A `null` (what Go writes for an empty list) read as empty.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// `~/Library/Application Support/lagoon-slack`.
pub fn default_dir() -> PathBuf {
    std::env::var("HOME").map_or_else(|_| PathBuf::from(".lagoon-slack"), |h| PathBuf::from(h).join("Library/Application Support/lagoon-slack"))
}

/// A file of the folder; a missing one is the default.
pub fn read<T: DeserializeOwned + Default>(dir: &Path, name: &str) -> Result<T, String> {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(T::default()),
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{name}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// Replaces a file whole (a temporary file renamed over it), readable by its owner only.
pub fn write<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(value).map_err(|e| format!("{name}: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!("{name}.tmp"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(&json))
        .and_then(|()| std::fs::rename(&tmp, dir.join(name)));
    if let Err(e) = written {
        // A failed write or rename leaves no half-written temporary file behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{name}: {e}"));
    }
    Ok(())
}

/// The newest timestamps (Slack's sort as numbers do: the same digits before the point, for years).
pub fn trim_seen(seen: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = seen.into_iter().collect();
    out.sort();
    let extra = out.len().saturating_sub(MAX_SEEN);
    out.drain(..extra);
    out
}

/// The events waiting for lagoon, the oldest dropped past the cap.
pub fn keep_pending(mut events: Vec<Event>) -> Vec<Event> {
    let extra = events.len().saturating_sub(MAX_PENDING);
    events.drain(..extra);
    events
}

/// The channels the watch reads: the ones you follow, then the ones it found you tagged in.
pub fn followed(dir: &Path) -> Result<Vec<Followed>, String> {
    Ok(read::<Channels>(dir, CHANNELS_FILE)?.list)
}

/// Follows a channel from now on: every new post with `all`, only the ones that tag you or your groups without.
/// Following again with the same choice keeps the moment it began.
pub fn follow(dir: &Path, mut channel: Followed, now: f64) -> Result<(), String> {
    let mut c: Channels = read(dir, CHANNELS_FILE)?;
    channel.auto = false;
    channel.since = now;
    if let Some(old) = c.list.iter().find(|old| old.id == channel.id)
        && !old.auto
        && old.all == channel.all
        && old.since != 0.0
    {
        channel.since = old.since;
    }
    c.list.retain(|old| old.id != channel.id);
    c.list.push(channel);
    write(dir, CHANNELS_FILE, &c)
}

/// Stops reading a channel; says whether it was read. One found because you were tagged in it is found again when you
/// are next tagged there.
pub fn unfollow(dir: &Path, id: &str) -> Result<bool, String> {
    let mut c: Channels = read(dir, CHANNELS_FILE)?;
    let before = c.list.len();
    c.list.retain(|old| old.id != id);
    if c.list.len() == before {
        return Ok(false);
    }
    write(dir, CHANNELS_FILE, &c)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lagoon-slack-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = folder("failed-write");
        // The target is a non-empty directory, so the rename fails after the temporary file is written.
        std::fs::create_dir_all(dir.join("state.json/x")).unwrap();
        assert!(write(&dir, "state.json", &vec![1, 2, 3]).is_err());
        assert!(!dir.join("state.json.tmp").exists(), "the temporary file is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_go_watchs_files_are_read() {
        let dir = folder("go");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CHANNELS_FILE), r#"{"at": 0, "list": null}"#).unwrap();
        std::fs::write(dir.join(STATE_FILE), r#"{"since": 1764079200, "seen": ["1764079200.000100"]}"#).unwrap();
        assert!(followed(&dir).unwrap().is_empty());
        let st: State = read(&dir, STATE_FILE).unwrap();
        assert_eq!((st.since, st.seen.len(), st.pending.len()), (1_764_079_200.0, 1, 0));
        let none: State = read(&folder("missing"), STATE_FILE).unwrap();
        assert_eq!(none.since, 0.0);
    }

    #[test]
    fn following_again_keeps_when_it_began_and_unfollowing_says_whether_it_was_followed() {
        let dir = folder("follow");
        let ch = |all| Followed { id: "C0ALERTS01".into(), name: "#alerts".into(), auto: false, all, since: 0.0 };
        follow(&dir, ch(true), 100.0).unwrap();
        follow(&dir, ch(true), 200.0).unwrap();
        assert_eq!(followed(&dir).unwrap()[0].since, 100.0);
        follow(&dir, ch(false), 300.0).unwrap();
        assert_eq!(followed(&dir).unwrap()[0].since, 300.0);
        assert!(unfollow(&dir, "C0ALERTS01").unwrap());
        assert!(!unfollow(&dir, "C0ALERTS01").unwrap());
        let mode = std::fs::metadata(dir.join(CHANNELS_FILE)).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777).unwrap();
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn caps_keep_the_newest() {
        let seen = trim_seen((0..MAX_SEEN + 3).map(|i| format!("17640{i:05}.000100")));
        assert_eq!(seen.len(), MAX_SEEN);
        assert_eq!(seen[0], "1764000003.000100");
        let pending = keep_pending((0..MAX_PENDING + 2).map(|i| Event { ts: i.to_string(), ..Event::default() }).collect());
        assert_eq!((pending.len(), pending[0].ts.as_str()), (MAX_PENDING, "2"));
    }
}
