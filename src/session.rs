//! The person's Slack session: the `xoxc-` token their browser sends with every API call and the `d` cookie that goes
//! with it. Found in what they paste (a request copied as cURL, the two values, or the token alone), kept in the macOS
//! Keychain through `/usr/bin/security` (a value only ever on its standard input, never on a command line), and looked
//! up in a fixed order. Nothing here prints or logs a token or cookie.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;

/// The Keychain items this program saves.
pub const TOKEN_ITEM: &str = "lagoon-slack-xoxc";
pub const COOKIE_ITEM: &str = "lagoon-slack-xoxd";
/// Items an earlier Slack MCP setup may have saved: read when ours are not there.
const OLD_TOKEN_ITEM: &str = "slack-mcp-xoxc";
const OLD_COOKIE_ITEM: &str = "slack-mcp-xoxd";
/// What our items hold after a sign-out: no session, on purpose (the older items are not read either).
const SIGNED_OUT: &str = "signed-out";

static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"xoxc-[0-9]+-[0-9]+-[0-9]+-[0-9a-f]{40,}|xoxc-[0-9A-Za-z-]{20,}").expect("token pattern"));
static COOKIE_IN_HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bd=(xoxd-[0-9A-Za-z%+/=._-]+)").expect("cookie pattern"));
static BARE_COOKIE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^0-9A-Za-z])(xoxd-[0-9A-Za-z%+/=._-]+)").expect("bare cookie pattern"));

/// A session: the token and its cookie.
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    pub token: String,
    pub cookie: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Session(…)")
    }
}

/// What a paste carried: the token, and the cookie when it had one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pasted {
    pub token: String,
    pub cookie: Option<String>,
}

/// Finds the token, and the cookie when the paste has one: `d=xoxd-…` in a copied request's cookie header, or a bare
/// `xoxd-…` beside the token.
pub fn from_paste(text: &str) -> Result<Pasted, String> {
    // Chrome's "Copy as cURL (cmd)" (Windows) puts a caret before every special character (`^%^2F`, `^"`).
    let unescaped;
    let text = if text.contains("^\"") || text.contains("^%") {
        unescaped = text.replace('^', "");
        unescaped.as_str()
    } else {
        text
    };
    let token = TOKEN.find(text).map(|m| m.as_str().to_string()).ok_or_else(|| {
        "no xoxc- token in what was pasted: copy a Slack request as cURL from the browser's network tab, or paste the xoxc- token and the xoxd- cookie"
            .to_string()
    })?;
    let cookie = COOKIE_IN_HEADER.captures(text).or_else(|| BARE_COOKIE.captures(text)).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
    Ok(Pasted { token, cookie })
}

/// Where a session was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Environment,
    OurItems,
    OldItems,
}

impl Source {
    pub fn words(self) -> &'static str {
        match self {
            Source::Environment => "SLACK_MCP_XOXC_TOKEN / SLACK_MCP_XOXD_TOKEN",
            Source::OurItems => "lagoon-slack-xoxc / lagoon-slack-xoxd",
            Source::OldItems => "slack-mcp-xoxc / slack-mcp-xoxd",
        }
    }
}

/// Why no session was found.
#[derive(Debug, thiserror::Error)]
pub enum FindError {
    #[error("no saved session: sign in with `lagoon-slack auth` (or slack_login)")]
    None,
    #[error("signed out of Slack (lagoon-slack auth --sign-out): sign in again")]
    SignedOut,
    #[error("could not read the Keychain: {0}")]
    Keychain(String),
}

/// The session in use: the environment's when set (both values), else our Keychain items, else the older ones.
pub fn find() -> Result<(Session, Source), FindError> {
    if let (Ok(token), Ok(cookie)) = (std::env::var("SLACK_MCP_XOXC_TOKEN"), std::env::var("SLACK_MCP_XOXD_TOKEN"))
        && !token.is_empty()
        && !cookie.is_empty()
    {
        return Ok((Session { token, cookie }, Source::Environment));
    }
    let keychain = Keychain::default();
    for (token_item, cookie_item, source) in [(TOKEN_ITEM, COOKIE_ITEM, Source::OurItems), (OLD_TOKEN_ITEM, OLD_COOKIE_ITEM, Source::OldItems)] {
        let Some(token) = keychain.get(token_item).map_err(FindError::Keychain)? else { continue };
        if source == Source::OurItems && token == SIGNED_OUT {
            return Err(FindError::SignedOut);
        }
        let Some(cookie) = keychain.get(cookie_item).map_err(FindError::Keychain)? else { continue };
        if !token.is_empty() && !cookie.is_empty() {
            return Ok((Session { token, cookie }, source));
        }
    }
    Err(FindError::None)
}

/// Saves a session in our items.
pub fn save(session: &Session) -> Result<(), String> {
    let keychain = Keychain::default();
    keychain.set(TOKEN_ITEM, &session.token)?;
    keychain.set(COOKIE_ITEM, &session.cookie)
}

/// Forgets the session: our items hold the signed-out mark until the next sign-in.
pub fn sign_out() -> Result<(), String> {
    let keychain = Keychain::default();
    keychain.set(TOKEN_ITEM, SIGNED_OUT)?;
    keychain.set(COOKIE_ITEM, SIGNED_OUT)
}

/// The login Keychain through `/usr/bin/security`, items under the person's account name. Items made this way belong
/// to `security` itself, so a rebuilt lagoon-slack never makes macOS ask again.
pub struct Keychain {
    tool: String,
    account: String,
}

impl Default for Keychain {
    fn default() -> Self {
        Keychain { tool: "/usr/bin/security".to_string(), account: login_name() }
    }
}

/// The person's login name (`ada.lovelace`), the account the Go lagoon-slack saved its items under. Not `$USER`:
/// on a Mac signed in through a company identity it is an address (`name@identity.example`), and items saved under it
/// were a second copy the Go binary never read.
fn login_name() -> String {
    // SAFETY: getpwuid returns null or a pointer to the system's own record; the name is copied out at once.
    let from_system = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_name.is_null() { None } else { std::ffi::CStr::from_ptr((*pw).pw_name).to_str().ok().map(str::to_string) }
    };
    from_system
        .filter(|n| !n.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok().filter(|n| !n.is_empty()))
        .or_else(|| std::env::var("USER").ok().filter(|n| !n.is_empty()))
        .unwrap_or_else(|| "lagoon-slack".to_string())
}

impl Keychain {
    /// The item's value under the login name, else under `$USER` (where slack-set-xoxc and early Rust builds saved);
    /// `None` when there is neither. Never "any account": that picked an old copy over the current one.
    pub fn get(&self, service: &str) -> Result<Option<String>, String> {
        if let Some(v) = self.get_as(&self.account, service)? {
            return Ok(Some(v));
        }
        match std::env::var("USER") {
            Ok(user) if !user.is_empty() && user != self.account => self.get_as(&user, service),
            _ => Ok(None),
        }
    }

    /// An item by its name alone, whatever its account: a browser's "Safe Storage" key, saved under the browser's name.
    pub fn get_any_account(&self, service: &str) -> Result<Option<String>, String> {
        let out = Command::new(&self.tool).args(["find-generic-password", "-s", service, "-w"]).output().map_err(|e| format!("could not run security: {e}"))?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string()));
        }
        if String::from_utf8_lossy(&out.stderr).contains("could not be found") {
            return Ok(None);
        }
        Err(format!("reading {service}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }

    fn get_as(&self, account: &str, service: &str) -> Result<Option<String>, String> {
        let out = Command::new(&self.tool)
            .args(["find-generic-password", "-a", account, "-s", service, "-w"])
            .output()
            .map_err(|e| format!("could not run security: {e}"))?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string()));
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("could not be found") {
            return Ok(None);
        }
        Err(format!("reading {service}: {}", err.trim()))
    }

    /// Saves a value, replacing one of the same name; the value goes through security's standard input.
    pub fn set(&self, service: &str, value: &str) -> Result<(), String> {
        if value.contains(['"', '\\', '\n', '\r']) || service.contains(['"', '\\', '\n', '\r', ' ']) {
            return Err(format!("refusing to save {service}: the value has a quote, backslash or line break"));
        }
        let mut child = Command::new(&self.tool)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run security: {e}"))?;
        let line = format!("add-generic-password -U -a \"{}\" -s \"{service}\" -w \"{value}\"\n", self.account);
        // The child's stdin is closed when the write ends (its handle drops here), so `security` sees the end of input.
        let written = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(line.as_bytes()).map_err(|e| format!("saving {service}: {e}")),
            None => Err("security took no input".to_string()),
        };
        if let Err(e) = written {
            // Reap the child before returning: a failed write must not leave a `security` process behind.
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        let out = child.wait_with_output().map_err(|e| format!("saving {service}: {e}"))?;
        let err = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() || !err.trim().is_empty() {
            return Err(format!("saving {service} in the Keychain failed: {}", err.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "xoxc-1234567890-1234567890-1234567890-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn a_failed_write_to_security_reaps_the_child() {
        use std::os::unix::fs::PermissionsExt;
        // A stand-in for `security` that closes its input and would otherwise linger.
        let dir = std::env::temp_dir().join(format!("lagoon-slack-keychain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("security");
        std::fs::write(&tool, "#!/bin/sh\nexec 0<&-\nwhile :; do sleep 1; done\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let k = Keychain { tool: tool.to_string_lossy().into_owned(), account: "me".into() };
        // A value large enough that the write cannot fit in the pipe once the child closed its end.
        let value = "a".repeat(1 << 20);
        let started = std::time::Instant::now();
        assert!(k.set("svc", &value).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "returned without waiting for the child to end on its own");
        // The stand-in is gone: killed and reaped, not left running (before, `?` returned and it kept looping).
        let left = Command::new("/usr/bin/pgrep").arg("-f").arg(tool.to_string_lossy().as_ref()).output().unwrap();
        assert!(left.stdout.is_empty(), "still running: {}", String::from_utf8_lossy(&left.stdout));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copied_request_gives_the_token_and_its_cookie() {
        let curl = format!("curl 'https://acme.slack.com/api/client.counts' -H 'cookie: b=1; d=xoxd-Q%2Bw%3D; lc=2' --data-raw 'token={TOKEN}'");
        assert_eq!(from_paste(&curl), Ok(Pasted { token: TOKEN.into(), cookie: Some("xoxd-Q%2Bw%3D".into()) }));
    }

    #[test]
    fn every_browsers_copy_is_read() {
        let token = "xoxc-1234-5678-9012-aaaabbbbccccddddeeeeffff0000111122223333";
        let body = format!(
            "$'------WebKitFormBoundaryX\\r\\nContent-Disposition: form-data; name=\"token\"\\r\\n\\r\\n{token}\\r\\n------WebKitFormBoundaryX--\\r\\n'"
        );
        let copies = [
            // Chrome, Brave, Edge, Arc (cookies with -b)
            format!(
                "curl 'https://acme.slack.com/api/client.counts' \\\n  -H 'accept: */*' \\\n  -b 'd-s=1788764357; b=.f1; d=xoxd-abc%2Bdef%3D%3D; lc=1' \\\n  --data-raw {body}"
            ),
            // older Chrome (cookies as a header)
            format!("curl 'https://acme.slack.com/api/client.counts' -H 'cookie: b=.f1; d=xoxd-abc%2Bdef%3D%3D; d-s=1' --data-raw {body}"),
            // Firefox
            format!(
                "curl 'https://acme.slack.com/api/client.counts' -X POST -H 'User-Agent: Mozilla/5.0 Firefox/140.0' -H 'Cookie: b=.f1; d=xoxd-abc%2Bdef%3D%3D; d-s=1' --data-binary {body}"
            ),
            // Safari
            format!("curl 'https://acme.slack.com/api/client.counts' \\\n-X 'POST' \\\n-H 'Cookie: d=xoxd-abc%2Bdef%3D%3D; b=.f1' \\\n--data-binary {body}"),
            // Chrome on Windows, "Copy as cURL (cmd)"
            format!(
                "curl ^\"https://acme.slack.com/api/client.counts^\" -b ^\"b=.f1; d=xoxd-abc^%^2Bdef^%^3D^%^3D; d-s=1^\" --data-raw ^\"------WebKitFormBoundaryX^\\r^\\nContent-Disposition: form-data; name=^\\^\"token^\\^\"^\\r^\\n^\\r^\\n{token}^\\r^\\n^\""
            ),
            // "Copy as PowerShell"
            format!(
                "$session.Cookies.Add((New-Object System.Net.Cookie(\"d\", \"xoxd-abc%2Bdef%3D%3D\", \"/\", \".slack.com\")))\nInvoke-WebRequest -Body ([System.Text.Encoding]::UTF8.GetBytes(\"name=`\"token`\"`r`n`r`n{token}`r`n\"))"
            ),
            // a HAR entry
            format!("{{\"cookies\": [{{\"name\": \"d\", \"value\": \"xoxd-abc%2Bdef%3D%3D\"}}], \"postData\": {{\"text\": \"token={token}&x=1\"}}}}"),
        ];
        for copy in &copies {
            let p = from_paste(copy).unwrap_or_else(|e| panic!("{e}: {copy}"));
            assert_eq!(p.token, token, "{copy}");
            assert_eq!(p.cookie.as_deref(), Some("xoxd-abc%2Bdef%3D%3D"), "{copy}");
        }
        // "Copy as fetch" leaves cookies out: the token alone, the cookie then comes from the browser's store.
        let fetch = format!(
            "fetch(\"https://acme.slack.com/api/client.counts\", {{\"body\": \"------X\\r\\nname=\\\"token\\\"\\r\\n\\r\\n{token}\\r\\n\", \"credentials\": \"include\"}});"
        );
        let p = from_paste(&fetch).unwrap();
        assert_eq!((p.token.as_str(), p.cookie), (token, None));
    }

    #[test]
    fn the_two_values_or_the_token_alone_work_too() {
        assert_eq!(from_paste(&format!("{TOKEN}\nxoxd-ABC%2Fdef")).unwrap().cookie.as_deref(), Some("xoxd-ABC%2Fdef"));
        assert_eq!(from_paste(TOKEN).unwrap().cookie, None);
        assert!(from_paste("hello").unwrap_err().contains("no xoxc- token"));
    }

    #[test]
    fn a_session_never_prints() {
        let s = Session { token: TOKEN.into(), cookie: "xoxd-secret".into() };
        assert_eq!(format!("{s:?}"), "Session(…)");
    }
}
