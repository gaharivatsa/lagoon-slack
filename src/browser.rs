//! The `d` cookie from the browsers on this Mac, for a paste that carried only the token ("Copy as fetch" leaves
//! cookies out; so does a request copied without them). Chromium-family browsers (Brave, Chrome, Edge, Arc, Vivaldi,
//! Opera, Chromium, the Slack app) encrypt cookie values with a key kept in the Keychain ("<Browser> Safe Storage",
//! saved under the browser's name): the key is PBKDF2-HMAC-SHA1 of that password (salt "saltysalt", 1003 rounds, 16
//! bytes) and each value is AES-128-CBC with an IV of 16 spaces after a 3-byte version tag ("v10"); newer versions put a
//! 32-byte hash of the cookie's domain before the value. Firefox keeps it in plain text. Safari's store is closed to
//! other apps by macOS: there, copy the request as cURL (it carries the cookie). Every profile is looked in (Default,
//! Profile 1, …), databases are opened read-only and immutable so the browser can keep running, and a store without a
//! Slack cookie is never decrypted, so macOS asks for no key it does not need.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aes::cipher::{BlockModeDecrypt, KeyIvInit};
use rusqlite::{Connection, OpenFlags};

use crate::session::Keychain;

/// A browser whose cookies lagoon-slack can read.
#[derive(Debug, Clone, Copy)]
pub struct Browser {
    /// Its name on the command line (`chrome`).
    pub key: &'static str,
    /// Its name in words (`Chrome`).
    pub name: &'static str,
    /// Its folder under the home folder, holding `Cookies` or profile folders that do.
    dir: &'static str,
    /// The Keychain item holding its key's password; `None`: values are not encrypted (Firefox).
    safe_storage: Option<&'static str>,
}

pub const BROWSERS: [Browser; 9] = [
    Browser { key: "brave", name: "Brave", dir: "Library/Application Support/BraveSoftware/Brave-Browser", safe_storage: Some("Brave Safe Storage") },
    Browser { key: "chrome", name: "Chrome", dir: "Library/Application Support/Google/Chrome", safe_storage: Some("Chrome Safe Storage") },
    Browser { key: "edge", name: "Edge", dir: "Library/Application Support/Microsoft Edge", safe_storage: Some("Microsoft Edge Safe Storage") },
    Browser { key: "arc", name: "Arc", dir: "Library/Application Support/Arc/User Data", safe_storage: Some("Arc Safe Storage") },
    Browser { key: "vivaldi", name: "Vivaldi", dir: "Library/Application Support/Vivaldi", safe_storage: Some("Vivaldi Safe Storage") },
    Browser { key: "opera", name: "Opera", dir: "Library/Application Support/com.operasoftware.Opera", safe_storage: Some("Opera Safe Storage") },
    Browser { key: "chromium", name: "Chromium", dir: "Library/Application Support/Chromium", safe_storage: Some("Chromium Safe Storage") },
    Browser { key: "slack", name: "the Slack app", dir: "Library/Application Support/Slack", safe_storage: Some("Slack Safe Storage") },
    Browser { key: "firefox", name: "Firefox", dir: "Library/Application Support/Firefox/Profiles", safe_storage: None },
];

/// The browsers' names on the command line, for messages.
pub fn keys() -> String {
    BROWSERS.iter().map(|b| b.key).collect::<Vec<_>>().join(", ")
}

/// The browser called `key` (`chrome`).
pub fn named(key: &str) -> Option<Browser> {
    BROWSERS.iter().find(|b| b.key == key.trim().to_lowercase()).copied()
}

/// One cookie store holding a Slack `d` cookie.
#[derive(Debug, Clone)]
pub struct Store {
    pub browser: Browser,
    path: PathBuf,
    /// The profile folder (`Default`, `Profile 1`), empty when the browser has none.
    profile: String,
    changed: SystemTime,
}

impl Store {
    /// Where, in words: "Chrome (Profile 1)".
    pub fn place(&self) -> String {
        if self.profile.is_empty() || self.profile == "Default" { self.browser.name.to_string() } else { format!("{} ({})", self.browser.name, self.profile) }
    }
}

/// The cookie databases of a browser: `Cookies` in its folder and in each profile folder; Firefox's `cookies.sqlite` in
/// each profile.
fn databases(b: &Browser, home: &Path) -> Vec<(PathBuf, String)> {
    let dir = home.join(b.dir);
    let mut out = Vec::new();
    if b.safe_storage.is_some() && dir.join("Cookies").is_file() {
        out.push((dir.join("Cookies"), String::new()));
    }
    let Ok(entries) = std::fs::read_dir(&dir) else { return out };
    for entry in entries.flatten() {
        let profile = entry.file_name().to_string_lossy().into_owned();
        let path = if b.safe_storage.is_none() {
            entry.path().join("cookies.sqlite")
        } else if profile == "Default" || profile.starts_with("Profile ") {
            entry.path().join("Cookies")
        } else {
            continue;
        };
        if path.is_file() {
            out.push((path, profile));
        }
    }
    out
}

/// The stores holding a Slack `d` cookie, in every browser (or `only` one), the most recently changed first: the
/// browser just used to copy the request comes first.
pub fn slack_stores(home: &Path, only: Option<Browser>) -> Vec<Store> {
    let mut out: Vec<Store> = BROWSERS
        .iter()
        .filter(|b| only.is_none_or(|o| o.key == b.key))
        .flat_map(|b| databases(b, home).into_iter().map(move |(path, profile)| (*b, path, profile)))
        .filter(|(b, path, _)| raw_cookie(b, path).is_ok_and(|v| v.is_some()))
        .map(|(browser, path, profile)| {
            let changed = std::fs::metadata(&path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            Store { browser, path, profile, changed }
        })
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.changed));
    out
}

/// The store's `d` value, decrypted when it is encrypted. `passwords` keeps each browser's key password once read, so
/// macOS asks at most once per browser.
pub fn read(store: &Store, passwords: &mut HashMap<&'static str, String>) -> Result<String, String> {
    let raw = raw_cookie(&store.browser, &store.path)
        .map_err(|e| format!("reading {}'s cookies: {e}", store.place()))?
        .ok_or_else(|| format!("{} has no Slack cookie", store.place()))?;
    let Some(item) = store.browser.safe_storage else {
        return cookie_in(&raw).ok_or_else(|| format!("{}'s d cookie is not an xoxd- value", store.place()));
    };
    if let Some(plain) = cookie_in(&raw) {
        return Ok(plain);
    }
    let password = match passwords.get(item) {
        Some(p) => p.clone(),
        None => {
            let p = Keychain::default().get_any_account(item)?.ok_or_else(|| format!("the Keychain has no \"{item}\" item"))?;
            passwords.insert(item, p.clone());
            p
        }
    };
    let plain = decrypt(&raw, &password).ok_or_else(|| format!("{}'s d cookie could not be decrypted", store.place()))?;
    cookie_in(&plain).ok_or_else(|| format!("{}'s d cookie is not an xoxd- value: are you signed in to Slack there?", store.place()))
}

/// The `.slack.com` `d` cookie as stored (encrypted for Chromium; a Chromium store may also hold it in plain text).
fn raw_cookie(b: &Browser, db: &Path) -> rusqlite::Result<Option<Vec<u8>>> {
    let uri = format!("file:{}?mode=ro&immutable=1", db.display());
    let conn = Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)?;
    let query = if b.safe_storage.is_some() {
        "SELECT CASE WHEN length(encrypted_value) > 0 THEN encrypted_value ELSE CAST(value AS BLOB) END FROM cookies WHERE name = 'd' AND host_key LIKE '%slack.com' ORDER BY length(encrypted_value) + length(value) DESC LIMIT 1"
    } else {
        "SELECT CAST(value AS BLOB) FROM moz_cookies WHERE name = 'd' AND host LIKE '%slack.com' ORDER BY lastAccessed DESC LIMIT 1"
    };
    match conn.query_row(query, [], |row| row.get::<_, Vec<u8>>(0)) {
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The value decrypted, padding removed; `None` when it is not a Chromium v10/v11 value or the key is wrong.
pub fn decrypt(encrypted: &[u8], password: &str) -> Option<Vec<u8>> {
    let body = encrypted.strip_prefix(b"v10").or_else(|| encrypted.strip_prefix(b"v11"))?;
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    let iv = [b' '; 16];
    let mut buf = body.to_vec();
    let plain = cbc::Decryptor::<aes::Aes128>::new(&key.into(), &iv.into()).decrypt_padded::<aes::cipher::block_padding::Pkcs7>(&mut buf).ok()?;
    Some(plain.to_vec())
}

/// The `xoxd-` value in a cookie (after the 32-byte domain hash newer Chromium puts first).
fn cookie_in(plain: &[u8]) -> Option<String> {
    let text = if plain.starts_with(b"xoxd-") { plain } else { plain.get(32..)? };
    if !text.starts_with(b"xoxd-") {
        return None;
    }
    String::from_utf8(text.to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockModeEncrypt;

    fn encrypt(plain: &[u8], password: &str) -> Vec<u8> {
        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
        let ct = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into()).encrypt_padded_vec::<aes::cipher::block_padding::Pkcs7>(plain);
        [b"v10".as_slice(), &ct].concat()
    }

    #[test]
    fn a_chromium_cookie_decrypts_with_or_without_the_domain_hash() {
        let old = encrypt(b"xoxd-abc%2Fdef", "pw");
        assert_eq!(decrypt(&old, "pw").and_then(|p| cookie_in(&p)).as_deref(), Some("xoxd-abc%2Fdef"));
        let new = encrypt(&[[7u8; 32].as_slice(), b"xoxd-new"].concat(), "pw");
        assert_eq!(decrypt(&new, "pw").and_then(|p| cookie_in(&p)).as_deref(), Some("xoxd-new"));
        assert_eq!(decrypt(&old, "wrong").and_then(|p| cookie_in(&p)), None);
    }

    #[test]
    fn browsers_are_known_by_name() {
        assert_eq!(named("Chrome").map(|b| b.name), Some("Chrome"));
        assert_eq!(named("firefox").map(|b| b.safe_storage.is_none()), Some(true));
        assert!(named("safari").is_none());
    }

    #[test]
    fn every_profile_and_firefox_store_is_found() {
        let home = std::env::temp_dir().join(format!("lagoon-slack-browsers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let chrome = home.join("Library/Application Support/Google/Chrome");
        for profile in ["Default", "Profile 1", "Guest Profile"] {
            std::fs::create_dir_all(chrome.join(profile)).unwrap();
            std::fs::write(chrome.join(profile).join("Cookies"), b"").unwrap();
        }
        let firefox = home.join("Library/Application Support/Firefox/Profiles/abc.default-release");
        std::fs::create_dir_all(&firefox).unwrap();
        let conn = Connection::open(firefox.join("cookies.sqlite")).unwrap();
        conn.execute_batch("CREATE TABLE moz_cookies (name TEXT, value TEXT, host TEXT, lastAccessed INTEGER); INSERT INTO moz_cookies VALUES ('d', 'xoxd-fire%2Ffox', '.slack.com', 1);").unwrap();
        drop(conn);
        let mut found: Vec<String> = databases(&named("chrome").unwrap(), &home).into_iter().map(|(_, p)| p).collect();
        found.sort();
        assert_eq!(found, vec!["Default", "Profile 1"]);
        let stores = slack_stores(&home, None);
        assert_eq!(stores.iter().map(Store::place).collect::<Vec<_>>(), vec!["Firefox (abc.default-release)"]);
        assert_eq!(read(&stores[0], &mut HashMap::new()).unwrap(), "xoxd-fire%2Ffox");
        let _ = std::fs::remove_dir_all(&home);
    }
}
