//! Names for ids and ids for names: the workspace's channels and the people seen so far, kept on disk per workspace in
//! `~/Library/Caches/lagoon-slack/<team>/` and never thrown away by age. People are looked up one at a time
//! (`users.info`) and never read in bulk: a sweep of `users.list` is what Slack answers by ending the session. The
//! channel list is read once (`conversations.list`) and again only when a name is not found, at most hourly.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::slack::{Slack, SlackError};

/// The shortest time between two reads of the whole channel list.
const CHANNELS_AGAIN: Duration = Duration::from_secs(3600);
/// The most channels read.
const MAX_CHANNELS: usize = 20_000;
/// The longest a name lookup reads the whole channel list for.
const LOOKUP_WAIT: Duration = Duration::from_secs(50);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    /// The handle (`ada`).
    pub name: String,
    /// The name people see (`Ada Lovelace`).
    pub real_name: String,
    #[serde(default)]
    pub is_bot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    /// `#general`, or `@ada` for a DM.
    pub name: String,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub members: u64,
    #[serde(default)]
    pub topic: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    people: HashMap<String, Person>,
    channels: HashMap<String, Channel>,
    /// When a read of the whole channel list last finished.
    #[serde(default)]
    channels_read: Option<SystemTime>,
    /// Where an unfinished read of the whole list stopped (Slack's cursor): the next read goes on from there.
    #[serde(default)]
    channels_cursor: String,
    /// When the channels you are in were last read.
    #[serde(default)]
    members_read: Option<SystemTime>,
}

/// One workspace's directory.
pub struct Directory {
    file: Option<PathBuf>,
    store: Mutex<Store>,
    /// Held while the whole channel list is read, so two reads never run at once.
    reading: Mutex<()>,
}

/// Writes `json` to `file` through a temporary file of its own (two saves never share one), removed if anything fails.
fn write_atomically(file: &std::path::Path, json: &[u8]) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(dir) = file.parent() else { return Ok(()) };
    std::fs::create_dir_all(dir)?;
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = file.with_extension(format!("json.{}.{n}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Whether a moment is within the last hour.
fn recent(t: Option<SystemTime>) -> bool {
    t.and_then(|t| t.elapsed().ok()).is_some_and(|age| age < CHANNELS_AGAIN)
}

impl Directory {
    /// The directory of workspace `team_id`, read from its cache file when there is one.
    pub fn open(team_id: &str) -> Self {
        let file = cache_dir().map(|d| d.join(team_id).join("directory.json"));
        let store = file.as_ref().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Directory { file, store: Mutex::new(store), reading: Mutex::new(()) }
    }

    async fn save(&self) {
        let Some(file) = self.file.clone() else { return };
        let json = {
            let store = self.store.lock().await;
            serde_json::to_vec(&*store)
        };
        let Ok(json) = json else { return };
        // The directory is a cache: a failed save is retried by the next one. The file is hundreds of KB, so it is
        // written on the blocking pool, not on the async runtime's threads.
        let _ = tokio::task::spawn_blocking(move || write_atomically(&file, &json)).await;
    }

    /// A person by id: the cache, else `users.info` (one person, never the whole list).
    pub async fn person(&self, slack: &Slack, id: &str) -> Option<Person> {
        if let Some(p) = self.store.lock().await.people.get(id).cloned() {
            return Some(p);
        }
        let v = slack.call("users.info", &[("user", id.to_string())]).await.ok()?;
        let person = person_of(v.get("user")?)?;
        self.store.lock().await.people.insert(person.id.clone(), person.clone());
        self.save().await;
        Some(person)
    }

    /// Remembers people a call already returned (search results, user group members).
    pub async fn learn(&self, people: impl IntoIterator<Item = Person>) {
        let mut store = self.store.lock().await;
        for p in people {
            store.people.insert(p.id.clone(), p);
        }
    }

    /// Remembers someone only when they are not known yet (the signed-in person, from auth.test).
    pub async fn learn_if_new(&self, person: Person) {
        self.store.lock().await.people.entry(person.id.clone()).or_insert(person);
    }

    /// A shown name for a user id (`@ada`), or the id when it cannot be found.
    pub async fn handle(&self, slack: &Slack, id: &str) -> String {
        match self.person(slack, id).await {
            Some(p) => format!("@{}", p.name),
            None => id.to_string(),
        }
    }

    /// A channel id from what a person or agent wrote: an id (`C…`, `G…`, `D…`), `#name`, or `@handle` (their DM). A
    /// name is looked for among the channels known, then the ones you are in, then the whole list (for at most a
    /// minute: a big workspace's list takes minutes, and is read on from there next time).
    pub async fn channel_id(&self, slack: &Slack, written: &str) -> Result<String, SlackError> {
        let written = written.trim();
        if let Some(handle) = written.strip_prefix('@') {
            let person = self.person_named(slack, handle).await?.ok_or_else(|| SlackError::Slack(format!("no one called @{handle} was found")))?;
            let v = slack.call("conversations.open", &[("users", person.id)]).await?;
            return v.pointer("/channel/id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| SlackError::Slack("no DM channel came back".into()));
        }
        if let Some(name) = written.strip_prefix('#') {
            if let Some(id) = self.find_channel(name).await {
                return Ok(id);
            }
            self.read_member_channels(slack).await?;
            if let Some(id) = self.find_channel(name).await {
                return Ok(id);
            }
            let complete = self.read_channels(slack, Some(Instant::now() + LOOKUP_WAIT)).await?;
            return self.find_channel(name).await.ok_or_else(|| {
                SlackError::Slack(if complete {
                    format!("no channel called #{name} that you can see")
                } else {
                    format!("#{name} is not among the channels read so far (Slack gives this workspace's channel list slowly; the rest is read in the background): give its id (C…), or ask again in a few minutes")
                })
            });
        }
        Ok(written.to_string())
    }

    async fn find_channel(&self, name: &str) -> Option<String> {
        let wanted = format!("#{}", name.to_lowercase());
        self.store.lock().await.channels.values().find(|c| c.name.to_lowercase() == wanted).map(|c| c.id.clone())
    }

    /// Someone by handle: the people seen so far, else Slack's people search — by the whole handle, then by its first
    /// part (the search finds `ada` but not `ada.lovelace`).
    pub async fn person_named(&self, slack: &Slack, handle: &str) -> Result<Option<Person>, SlackError> {
        let wanted = handle.trim_start_matches('@').to_lowercase();
        if let Some(p) = self.store.lock().await.people.values().find(|p| p.name.to_lowercase() == wanted).cloned() {
            return Ok(Some(p));
        }
        let first = wanted.split(['.', '_', '-']).next().unwrap_or_default().to_string();
        for query in [wanted.clone(), first] {
            if query.is_empty() {
                continue;
            }
            let found = crate::people::search(slack, &query, 20).await?;
            self.learn(found.clone()).await;
            if let Some(p) = found.into_iter().find(|p| p.name.to_lowercase() == wanted) {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    /// Whether the whole channel list has been read.
    pub async fn channels_complete(&self) -> bool {
        self.store.lock().await.channels_read.is_some()
    }

    /// The channels known: the ones you are in, and as much of the whole list as can be read by `deadline` (all of it
    /// with none); and whether that is all of them.
    pub async fn channels(&self, slack: &Slack, deadline: Option<Instant>) -> Result<(Vec<Channel>, bool), SlackError> {
        self.read_member_channels(slack).await?;
        let complete = self.read_channels(slack, deadline).await?;
        Ok((self.store.lock().await.channels.values().cloned().collect(), complete))
    }

    /// The channels you are in (`users.conversations`: a few pages, quick), at most hourly.
    async fn read_member_channels(&self, slack: &Slack) -> Result<(), SlackError> {
        if recent(self.store.lock().await.members_read) {
            return Ok(());
        }
        let mut cursor = String::new();
        let mut read = 0;
        loop {
            let mut params =
                vec![("types", "public_channel,private_channel".to_string()), ("exclude_archived", "true".to_string()), ("limit", "200".to_string())];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let v = slack.call("users.conversations", &params).await?;
            let page: Vec<Channel> = v.get("channels").and_then(Value::as_array).into_iter().flatten().filter_map(channel_of).collect();
            read += page.len();
            {
                let mut store = self.store.lock().await;
                for c in page {
                    store.channels.insert(c.id.clone(), c);
                }
            }
            cursor = v.pointer("/response_metadata/next_cursor").and_then(Value::as_str).unwrap_or_default().to_string();
            if cursor.is_empty() || read >= MAX_CHANNELS {
                break;
            }
        }
        self.store.lock().await.members_read = Some(SystemTime::now());
        self.save().await;
        Ok(())
    }

    /// Reads the whole channel list, unless it was read within the hour; it goes on from where an unfinished read
    /// stopped, and stops at `deadline` (progress kept). Whether the list is complete.
    pub async fn read_channels(&self, slack: &Slack, deadline: Option<Instant>) -> Result<bool, SlackError> {
        if recent(self.store.lock().await.channels_read) {
            return Ok(true);
        }
        // With a deadline (someone is waiting for an answer), a read already under way is not waited for: what is
        // known so far is the answer.
        let _reading = match deadline {
            Some(_) => match self.reading.try_lock() {
                Ok(guard) => guard,
                Err(_) => return Ok(self.channels_complete().await),
            },
            None => self.reading.lock().await,
        };
        if recent(self.store.lock().await.channels_read) {
            return Ok(true);
        }
        let mut cursor = self.store.lock().await.channels_cursor.clone();
        let mut pages = 0;
        let outcome = loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break Ok(false);
            }
            let mut params =
                vec![("types", "public_channel,private_channel".to_string()), ("exclude_archived", "true".to_string()), ("limit", "1000".to_string())];
            if !cursor.is_empty() {
                params.push(("cursor", cursor.clone()));
            }
            let v = match slack.call("conversations.list", &params).await {
                Ok(v) => v,
                Err(e) => break Err(e),
            };
            cursor = v.pointer("/response_metadata/next_cursor").and_then(Value::as_str).unwrap_or_default().to_string();
            let finished = {
                let mut store = self.store.lock().await;
                for c in v.get("channels").and_then(Value::as_array).into_iter().flatten().filter_map(channel_of) {
                    store.channels.insert(c.id.clone(), c);
                }
                store.channels_cursor = cursor.clone();
                let finished = cursor.is_empty() || store.channels.len() >= MAX_CHANNELS;
                if finished {
                    store.channels_read = Some(SystemTime::now());
                    store.channels_cursor.clear();
                }
                finished
            };
            pages += 1;
            if finished {
                break Ok(true);
            }
            if pages % 10 == 0 {
                self.save().await;
            }
        };
        self.save().await;
        outcome
    }

    /// A channel's shown name from its id, when known (`#general`).
    pub async fn channel_name(&self, id: &str) -> Option<String> {
        self.store.lock().await.channels.get(id).map(|c| c.name.clone())
    }
}

/// `~/Library/Caches/lagoon-slack`.
fn cache_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|h| PathBuf::from(h).join("Library/Caches/lagoon-slack"))
}

/// A person from a Slack user object.
pub fn person_of(u: &Value) -> Option<Person> {
    let id = u.get("id")?.as_str()?.to_string();
    let name = u.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let real_name =
        u.pointer("/profile/real_name").and_then(Value::as_str).or_else(|| u.get("real_name").and_then(Value::as_str)).unwrap_or_default().to_string();
    let is_bot = u.get("is_bot").and_then(Value::as_bool).unwrap_or(false);
    Some(Person { id, name, real_name, is_bot })
}

/// A channel from a Slack conversation object.
pub fn channel_of(c: &Value) -> Option<Channel> {
    let id = c.get("id")?.as_str()?.to_string();
    let name = c.get("name").and_then(Value::as_str).map(|n| format!("#{n}")).unwrap_or_else(|| id.clone());
    Some(Channel {
        id,
        name,
        private: c.get("is_private").and_then(Value::as_bool).unwrap_or(false),
        members: c.get("num_members").and_then(Value::as_u64).unwrap_or(0),
        topic: c.pointer("/topic/value").and_then(Value::as_str).unwrap_or_default().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failed_save_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("lagoon-slack-directory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("directory.json");
        std::fs::create_dir_all(file.join("x")).unwrap();
        assert!(write_atomically(&file, b"{}").is_err());
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&file).unwrap();
        write_atomically(&file, b"{\"a\":1}").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"{\"a\":1}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn people_and_channels_read_from_slack_objects() {
        let p = person_of(&json!({"id": "U1", "name": "ada", "profile": {"real_name": "Ada Lovelace"}})).unwrap();
        assert_eq!((p.name.as_str(), p.real_name.as_str(), p.is_bot), ("ada", "Ada Lovelace", false));
        let c = channel_of(&json!({"id": "C1", "name": "general", "is_private": false, "num_members": 40, "topic": {"value": "hi"}})).unwrap();
        assert_eq!((c.name.as_str(), c.members, c.topic.as_str()), ("#general", 40, "hi"));
    }
}
