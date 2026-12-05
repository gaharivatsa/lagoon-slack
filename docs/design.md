# lagoon-slack (Rust): design

A Slack MCP server and inbox watcher that works as the person, with their own Slack web session. Written from Slack's
API documentation and this project's own tool definitions, as a new codebase (the earlier Go program is replaced,
not translated). Drop-in compatible with it: same binary name, commands, Keychain items, files, and the words lagoon
reads from `auth` and `channels --json`.

## Commands
| Command | Does |
| --- | --- |
| `lagoon-slack [mcp]` | MCP over stdio: 21 tools; starts signed out when there is no usable session |
| `lagoon-slack auth [paste…\|-]` | save a session (cURL copy, `xoxc`+`xoxd`, or the token alone + the browser's `d` cookie) |
| `lagoon-slack auth --check` / `--sign-out` | who is signed in (exit 0, 3 signed out, 4 none, 5 refused) / forget it |
| `lagoon-slack watch` | push what concerns the person to lagoon's Inbox (read-only) |
| `lagoon-slack channels [all\|follow\|unfollow] [--json]` | the channels the watch follows |

## Modules
- `session`: the paste parser, the Keychain (`/usr/bin/security`, values on stdin only; items owned by `security`, so a
  rebuilt binary never triggers Keychain prompts), the lookup order (environment, `lagoon-slack-*`, `slack-mcp-*`), and
  the signed-out mark.
- `browser`: the `d` cookie from a Chromium cookie store (Brave, Chrome, the Slack app): SQLite opened read-only, key
  from the browser's "Safe Storage" Keychain item, PBKDF2-SHA1 then AES-128-CBC (Chromium's documented scheme).
- `slack`: one HTTP client that presents itself as Chrome (TLS and headers, `wreq` with BoringSSL), posting form
  requests with the token and the `d` cookie; typed results; `invalid_auth` and friends become "the session ended";
  429 waits `Retry-After`.
- `directory`: users and channels kept on disk per workspace (`~/Library/Caches/lagoon-slack/<team>/`) and never
  re-read in bulk (a full `users.list` sweep gets sessions revoked); a missing user is fetched alone, the channel list
  at most hourly.
- `mcp`: the tools, a guard that answers "sign in first" while signed out, and `slack_login`'s arguments never logged.
- `watch`: calls Slack directly (no in-process MCP). A full pass every minute: searches for `<@you>`, `is:dm` and each
  of your groups' tokens since yesterday; `client.counts` for unread DMs, group DMs and channels that tag you (each read
  from where you read up to); your notes (self-DM); every followed channel. Between passes a quick look every 5 s (one
  `client.counts` call; a history call only when the counts do not say a conversation's newest message) starts a pass
  when something changed, at most one per 10 s. Found channels (tagged in the last day) are looked for every 6 h, at most
  60 per look. When Slack ends the session the next pass reads the Keychain again, so a sign-in anywhere is picked up.
- `state`: `state.json`, `names.json`, `channels.json` in `~/Library/Application Support/lagoon-slack` (owner-only),
  the same files the Go watch wrote, read either way.
- `channels`: list / all / follow / unfollow on `channels.json`; Slack is asked only for a name not already known.
- `log`: stderr lines; with `SLACK_MCP_LOG_FORMAT=json` one JSON object per line, `level` in lower case and the words in
  `message` (lagoon's host reads "Watching Slack…", "delivered N new", "poll: …", "No Slack session…",
  "Authentication failed").

## Never offered
`usergroups_create`, `usergroups_update`, `usergroups_users_update`, `saved_clear_completed`.

## Libraries (all MIT or Apache-2.0)
rmcp, wreq + wreq-util, tokio, clap, serde, regex, rusqlite (bundled SQLite), aes, cbc, pbkdf2, sha1, tracing, jiff.
