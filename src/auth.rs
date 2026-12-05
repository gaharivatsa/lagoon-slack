//! `lagoon-slack auth`: save a session (from a paste, the arguments, standard input or the clipboard), check the saved
//! one, or sign out. Its lines are the ones lagoon reads: "Saved: signed in as …", "Signed in as … (from …)",
//! "not accepted by Slack: …", "no saved session", and the exit codes of --check (0 signed in, 3 signed out, 4 no
//! session, 5 Slack refused it).

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use crate::browser;
use crate::session::{self, FindError, Session};
use crate::slack::{Slack, SlackError, Who};

#[derive(Debug, clap::Args)]
pub struct AuthArgs {
    /// The copied request, or the xoxc- token (and the xoxd- cookie); `-` reads standard input; nothing reads the clipboard.
    pub paste: Vec<String>,
    /// Ask Slack who the saved session is, and change nothing.
    #[arg(long)]
    pub check: bool,
    /// Forget the saved session: nothing reads Slack until the next sign-in.
    #[arg(long = "sign-out")]
    pub sign_out: bool,
    /// Where to read the d cookie when the paste has none: brave, chrome, edge, arc, vivaldi, opera, chromium, slack (the
    /// desktop app) or firefox [default: every browser on this Mac, the most recently used first].
    #[arg(long = "cookie-source")]
    pub cookie_source: Option<String>,
}

pub async fn run(args: AuthArgs) -> i32 {
    if args.check {
        return check().await;
    }
    if args.sign_out {
        return match session::sign_out() {
            Ok(()) => {
                eprintln!("Signed out: lagoon-slack's Slack session is forgotten until you sign in again.");
                0
            }
            Err(e) => fail(&e),
        };
    }
    let text = match pasted(&args.paste) {
        Ok(t) => t,
        Err(e) => return fail(&e),
    };
    let found = match session::from_paste(&text) {
        Ok(p) => p,
        Err(e) => return fail(&e),
    };
    let (session, who) = match found.cookie {
        Some(cookie) => {
            eprintln!("d cookie: from the copied request");
            let session = Session { token: found.token, cookie };
            match who_is(&session).await {
                Ok(who) => (session, who),
                Err(e) => {
                    let why = match &e {
                        SlackError::SessionEnded(code) => code.clone(),
                        other => other.to_string(),
                    };
                    eprintln!("lagoon-slack auth: Slack did not accept this session: {why}");
                    eprintln!("Slack replaces a session token often: copy a fresh request and run this again straight away.");
                    return 1;
                }
            }
        }
        None => match with_browser_cookie(&found.token, args.cookie_source.as_deref()).await {
            Ok((session, who, place)) => {
                eprintln!("d cookie: from {place}");
                (session, who.words())
            }
            Err(e) => return fail(&e),
        },
    };
    if let Err(e) = session::save(&session) {
        return fail(&e);
    }
    eprintln!("Saved: signed in as {who}. Restart lagoon-slack (in lagoon: reconnect Slack in Settings › Connections).");
    0
}

/// A session for `token` with the `d` cookie from this Mac's browsers (`only`: one of them): each store holding a
/// Slack cookie, the most recently used first, until Slack accepts one. The session, who it is, and where the cookie was.
pub async fn with_browser_cookie(token: &str, only: Option<&str>) -> Result<(Session, Who, String), String> {
    let only = match only.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => Some(browser::named(k).ok_or_else(|| {
            format!("the cookie source is one of {} (Safari's cookies are closed to other apps: copy the request as cURL there)", browser::keys())
        })?),
        None => None,
    };
    let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_default();
    let stores = browser::slack_stores(&home, only);
    if stores.is_empty() {
        let looked = only.map_or_else(|| format!("any browser on this Mac ({})", browser::keys()), |b| b.name.to_string());
        return Err(format!(
            "what was copied has the token but no d cookie, and {looked} has no Slack cookie to go with it. Copy the request as cURL (\"Copy as fetch\" leaves cookies out), or give the xoxd- value with the token."
        ));
    }
    let mut passwords = HashMap::new();
    let mut why = Vec::new();
    for store in &stores {
        let cookie = match browser::read(store, &mut passwords) {
            Ok(c) => c,
            Err(e) => {
                why.push(e);
                continue;
            }
        };
        let session = Session { token: token.to_string(), cookie };
        let mut slack = Slack::new(session.clone()).map_err(|e| e.to_string())?;
        match slack.auth_test().await {
            Ok(who) => return Ok((session, who, store.place())),
            Err(SlackError::SessionEnded(code)) => why.push(format!("{}: {code}", store.place())),
            Err(e) => why.push(format!("{}: {e}", store.place())),
        }
    }
    Err(format!(
        "no browser's Slack cookie goes with this token ({}). Copy a fresh request as cURL from the browser you are signed in to Slack with, and run this again straight away.",
        why.join("; ")
    ))
}

async fn who_is(session: &Session) -> Result<String, SlackError> {
    let mut slack = Slack::new(session.clone())?;
    Ok(slack.auth_test().await?.words())
}

async fn check() -> i32 {
    let (session, source) = match session::find() {
        Ok(found) => found,
        Err(FindError::SignedOut) => {
            eprintln!("Signed out.");
            return 3;
        }
        Err(e @ FindError::None) => {
            eprintln!("lagoon-slack auth: no saved session: {e}");
            return 4;
        }
        Err(e) => return fail(&e.to_string()),
    };
    match who_is(&session).await {
        Ok(who) => {
            eprintln!("Signed in as {who} (from {}).", source.words());
            0
        }
        Err(SlackError::SessionEnded(code)) => {
            eprintln!("The saved session ({}) is not accepted by Slack: {code}", source.words());
            eprintln!("Run `lagoon-slack auth` with a fresh request.");
            5
        }
        Err(e) => fail(&e.to_string()),
    }
}

/// The paste: the arguments, `-` for standard input (at most 1 MiB), or the clipboard.
fn pasted(args: &[String]) -> Result<String, String> {
    match args {
        [only] if only == "-" => {
            let mut text = String::new();
            std::io::stdin().take(1 << 20).read_to_string(&mut text).map_err(|e| format!("reading standard input: {e}"))?;
            Ok(text)
        }
        [] => {
            let out = Command::new("/usr/bin/pbpaste")
                .output()
                .map_err(|_| "could not read the clipboard; pass the request with `lagoon-slack auth - < file`".to_string())?;
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        many => Ok(many.join(" ")),
    }
}

fn fail(why: &str) -> i32 {
    eprintln!("lagoon-slack auth: {why}");
    1
}
