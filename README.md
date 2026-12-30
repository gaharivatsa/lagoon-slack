# lagoon-slack

A Slack MCP server that works as **you**, with your own Slack web session, for any MCP client: **Claude Code,
Claude Desktop, Codex**, and lagoon (a desktop workspace for coding agents, not public yet). No Slack
app, no admin approval, no OAuth: if you can use Slack in a browser, your agent can read and (when you allow it) write
Slack the same way.

One small binary, written in Rust. Stdio only, your session kept in the macOS Keychain, sign-in from the MCP itself,
the most dangerous tools never offered, and a read-only watcher that can feed an inbox.

## Install

**Download** (Apple Silicon and Intel Macs, nothing else needed):

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/gaharivatsa/lagoon-slack/releases/latest/download/lagoon-slack-macos.tar.gz | tar -xz -C ~/.local/bin
~/.local/bin/lagoon-slack --version
```

Downloaded with a browser instead? macOS then blocks it as "not verified": run
`xattr -d com.apple.quarantine ~/.local/bin/lagoon-slack` once. Each release lists the file's SHA-256 beside it.

**Or build it** (needs Apple's command line tools, Rust and cmake):

```sh
xcode-select --install                                        # once: Apple's compiler
curl -sSf https://sh.rustup.rs | sh -s -- -y && . "$HOME/.cargo/env"   # once: Rust
brew install cmake                                            # once
git clone https://github.com/gaharivatsa/lagoon-slack && cd lagoon-slack
make install                                                  # builds it, copies it to ~/.local/bin/lagoon-slack
```

## Quick start

1. **Install** it (above).
2. **Copy your Slack session.** Open Slack in your browser, signed in. Open the developer tools (⌥⌘I), choose the
   **Network** tab, click anything in Slack, then right-click a request to `slack.com/api/…` › **Copy** › **Copy as
   cURL**.
3. **Sign in:** `~/.local/bin/lagoon-slack auth`. It reads what you copied, checks it with Slack, and saves it in your
   Keychain: `Saved: signed in as @you on Your Team`.
4. **Add it to your agent:**
   - Claude Code: `claude mcp add --scope user lagoon-slack -- ~/.local/bin/lagoon-slack mcp`
   - Claude Desktop, Codex: see [Using it from an MCP client](#using-it-from-an-mcp-client).
5. **Start a new session** and ask: *"What are my unread Slack messages?"* or *"Summarise #general today"*. In Claude
   Code, `/mcp` shows `lagoon-slack` connected.
6. **When Slack signs you out** (it does now and then), repeat steps 2 and 3, or copy the request and ask your agent to
   *"log in to Slack"*. No restart needed.

## What you need

- **macOS.** The session is kept in the Keychain (`/usr/bin/security`) and the clipboard is read with `pbpaste`.
- **Slack open in a browser** (Chrome, Brave, Edge, Arc, Vivaldi, Opera, Firefox, Safari) or the Slack desktop app,
  signed in to your workspace.
- To build it yourself: **Rust** (stable, 1.88 or newer) and **cmake**. cmake builds BoringSSL, which lets
  lagoon-slack talk to Slack the way a browser does.

## Signing in

lagoon-slack uses your web session, the same two values your browser sends Slack:

| Value | What it is |
| --- | --- |
| `xoxc-…` | the session token, sent with every API call |
| `xoxd-…` | the `d` cookie that goes with it; Slack refuses the token without it |

**Copy them once from the browser:** open Slack, then the developer tools (⌥⌘I), the **Network** tab, click anything in
Slack, right-click a request to `slack.com/api/…`, **Copy › Copy as cURL**. That copy carries both values. Any browser's
copy works: Chrome, Brave, Edge, Arc, Firefox, Safari, even Windows' "Copy as cURL (cmd)" or "Copy as PowerShell".
Then sign in in any of these ways:

```sh
lagoon-slack auth                        # reads the copied request from the clipboard
lagoon-slack auth 'xoxc-…' 'xoxd-…'      # or the two values themselves (Application › Cookies › d for the cookie)
lagoon-slack auth 'xoxc-…'               # or the token alone (or a "Copy as fetch", which leaves cookies out)
```

With the token alone, the `d` cookie is taken from the browsers on your Mac: Brave, Chrome, Edge, Arc, Vivaldi, Opera,
Chromium, the Slack app and Firefox, every profile, the most recently used first, until Slack accepts one
(`--cookie-source chrome` to look in one only). Only a store that holds a Slack cookie is opened, so macOS asks once,
for that browser only. Safari keeps its cookies closed to other apps: from Safari, copy the request as cURL.

Or from your agent: copy the request, then ask it to **"log in to Slack"**. It calls `slack_login` with no arguments,
which reads the clipboard, so the session never enters the conversation.

The session is checked with Slack (`auth.test`) before it is saved in the Keychain as `lagoon-slack-xoxc` and
`lagoon-slack-xoxd` (under your login name). A value goes to `security` on its standard input, never on a command line,
and no part of a token is ever printed or logged.

```sh
lagoon-slack auth --check      # who you are signed in as (exit 0); 3 signed out, 4 no session, 5 Slack refused it
lagoon-slack auth --sign-out   # forget the session: nothing reads Slack until you sign in again
```

**Slack ends these sessions now and then** (you signed out in the browser, it rotated the token, an admin reset
sessions). The tools then answer "not signed in": copy a fresh request and sign in again, from the command line or with
`slack_login`. A running MCP server or watcher picks up the new session by itself, with no restart.

Where the session comes from, in order: `SLACK_MCP_XOXC_TOKEN` + `SLACK_MCP_XOXD_TOKEN` when both are set; else the
Keychain's `lagoon-slack-xoxc/-xoxd`; else `slack-mcp-xoxc/-xoxd` Keychain items, if you have them.

## Using it from an MCP client

It speaks MCP over **stdio only**: the client starts `lagoon-slack mcp` (or just `lagoon-slack`) and talks over its
pipes. With no session, or one Slack refuses, it still starts, signed out, so you can sign in from the client.

**Claude Code**
```sh
claude mcp add --scope user lagoon-slack -- ~/.local/bin/lagoon-slack mcp
```

**Claude Desktop** (`~/Library/Application Support/Claude/claude_desktop_config.json`, then restart Claude)
```json
{ "mcpServers": { "lagoon-slack": { "command": "/Users/YOU/.local/bin/lagoon-slack", "args": ["mcp"] } } }
```

**Codex** (`~/.codex/config.toml`)
```toml
[mcp_servers.lagoon-slack]
command = "/Users/YOU/.local/bin/lagoon-slack"
args = ["mcp"]
```

**lagoon:** Settings › Connections › Slack › Add. lagoon then asks before each tool you have not set to Allow, and can
sign you in from its Inbox when Slack ends the session.

## The tools (22)

Your client decides each tool: allow the read tools, keep the ones that act as you on "ask". Answers are JSON, with
people and channels by name (`@ada`, `#general`) and times in UTC.

**Signing in**

| Tool | What it does |
| --- | --- |
| `slack_login` | Checks a session with Slack, saves it in the Keychain and uses it at once (no restart). With no arguments it reads the clipboard; `request` takes a copied request or the two values (they then stay in the chat history); `cookie_source` picks the browser to read a missing cookie from. |
| `slack_whoami` | Who you are signed in as, asked of Slack now; or why you are not. Reads only. |
| `slack_logout` | Forgets the session. |

**Reading**

| Tool | What it does |
| --- | --- |
| `conversations_history` | Messages of a channel or DM (by id, `#name` or `@person`), by count or time (`1d`, `7d`) |
| `conversations_replies` | A thread's replies |
| `conversations_search_messages` | Search messages, by person, channel, DM, date, threads only |
| `conversations_unreads` | Unread conversations and their unread messages (or only the ones that mention you) |
| `channels_list`, `channels_me` | Every channel you can see; the ones you are in |
| `users_search` | People by name, handle, email or id |
| `usergroups_list` | The workspace's user groups |
| `saved_list` | Your "Save for later" items |
| `attachment_get_data` | A file attached to a message (text, or base64; at most 5 MB) |

**Acting as you**

| Tool | What it does | Switch |
| --- | --- | --- |
| `conversations_add_message` | Posts a message as you (channel, DM, thread), as text or as Block Kit blocks (a table) | `SLACK_MCP_ADD_MESSAGE_TOOL` (or limit it: `C123,C456`, `!C789`) |
| `attachment_upload` | Sends files from this Mac as you, in one message (channel, DM, thread; at most 10 files, 100 MB together) | `SLACK_MCP_ADD_MESSAGE_TOOL`, with the same limits |
| `reactions_add`, `reactions_remove` | Adds or removes an emoji reaction | `SLACK_MCP_REACTION_TOOL` |
| `conversations_mark` | Marks a channel or DM as read | `SLACK_MCP_MARK_TOOL` |
| `conversations_join`, `conversations_leave` | Joins or leaves a channel | `SLACK_MCP_MEMBERSHIP_TOOL` |
| `saved_update` | Marks one saved item done, or sets its due date | `SLACK_MCP_SAVED_WRITE_TOOL` |
| `usergroups_me` | Lists, joins or leaves your own user groups | `SLACK_MCP_USERGROUPS_WRITE_TOOL` |

Every tool is offered by default. A switch set to `false` (or `0`, `no`, `off`) takes its tool away
(`SLACK_MCP_ATTACHMENT_TOOL` for `attachment_get_data`); `SLACK_MCP_ENABLED_TOOLS=a,b,c` offers only those (and the
three sign-in tools).

**Never offered**, whatever a switch or `SLACK_MCP_ENABLED_TOOLS` says, because they change the workspace for everyone
or clear things in bulk: `usergroups_create`, `usergroups_update`, `usergroups_users_update` (replaces a group's whole
member list) and `saved_clear_completed`.

**People and channels** are kept per workspace in `~/Library/Caches/lagoon-slack`. People are looked up one at a time
(`users.info`) and remembered; the whole user list is never read (`users.list` sweeps are what Slack answers by ending
a session). Channels you are in are read first, which is quick; the whole channel list is read in the background the
first time (in a large workspace Slack hands it out a few dozen at a time, so it takes minutes, and a read that is cut
short goes on where it stopped), then at most hourly when a name is not found.

## The inbox watcher (`lagoon-slack watch`)

For lagoon's Inbox, or anything that takes a JSON push. It only reads Slack: it never posts, reacts, marks as read,
joins or leaves. A full pass every minute, and between passes a quick look every 5 seconds (one call) that starts a pass
at once when something new arrives, for

- mentions of you, and of the user groups you are in;
- DMs and group DMs, read or not;
- unread channel messages that tag you or your groups (Slack's search does not see bots' posts; this does);
- notes to yourself (your self-DM);
- channels where you or your groups were tagged in the last day, and the channels you follow (below).

What is new is pushed to `--lagoon <url>` (this computer only) with the token in `--token-file` (lagoon's own: `POST
http://127.0.0.1:7791/ingest/slack`), each message once, only messages newer than the watcher's first start; when the
receiver is down they wait (up to 500). A readable `feed.txt` is kept too (`--feed -` for none). State lives in
`~/Library/Application Support/lagoon-slack` (owner-only); `lagoon-slack watch --help` lists the options.

```sh
lagoon-slack channels                               # what the watch reads beyond DMs, tags and notes
lagoon-slack channels follow '#alerts'              # every new post of #alerts, from now on
lagoon-slack channels follow --tags-only '#deploys' # only its posts that tag you or your groups
lagoon-slack channels unfollow '#alerts'
lagoon-slack channels all --json                    # every channel you can see (what lagoon's picker shows)
```

## Security and privacy

- **A session token is your Slack account.** Whoever has `xoxc` + `d` can read and post as you. It lives only in your
  login Keychain; this program never prints it, logs it, or puts it on a command line, and tool arguments are never
  logged.
- **Prefer `slack_login` with no arguments.** A session passed in a tool call is stored in your agent's chat history
  (and sent to its model); read from the clipboard, it is not.
- **Stdio only.** No network listener: a local HTTP or SSE server would let any process on the machine read Slack as you.
- **Straight to Slack.** Certificates are always checked against the system's roots; no proxy is used, not even the
  system's or `HTTPS_PROXY`, and no request or answer is ever recorded to disk.
- **Use it within your workspace's rules.** This uses your browser session, not an approved Slack app. Some workspaces
  do not allow that, and Slack may end a session it finds unusual. Your responsibility.

## Building and testing

```sh
make build      # target/release/lagoon-slack
make test       # cargo test
make check      # formatting, clippy and tests
make install    # build, then copy to ~/.local/bin
```

`SLACK_MCP_LOG_LEVEL=debug` logs every Slack call with its time (never its arguments); `SLACK_MCP_LOG_FORMAT=json`
writes one JSON object per line.

## Licence

MIT (see LICENSE).
