//! lagoon-slack: Slack as you, for MCP clients (Claude Code, Claude Desktop, Codex, lagoon) and lagoon's Inbox.

mod auth;
mod browser;
mod channels;
mod directory;
mod format;
mod log;
mod mcp;
mod people;
mod session;
mod slack;
mod state;
mod tools;
mod watch;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "lagoon-slack", version, about = "Slack as you, for MCP clients (Claude Code, Claude Desktop, Codex, lagoon) and lagoon's Inbox.")]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// The Slack tools over stdio (the default).
    Mcp,
    /// Save your Slack session in the Keychain, check it, or sign out.
    Auth(auth::AuthArgs),
    /// Push your mentions, DMs, group tags, notes to yourself and followed channels into lagoon's Inbox (read-only).
    Watch(watch::WatchArgs),
    /// The channels the watch reads: list, all, follow, unfollow.
    Channels(channels::ChannelsArgs),
}

#[tokio::main]
async fn main() {
    // Logs go to standard error: standard output is the MCP connection. SLACK_MCP_LOG_FORMAT=json for JSON lines.
    let filter = tracing_subscriber::EnvFilter::try_from_env("SLACK_MCP_LOG_LEVEL").unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,rmcp=warn"));
    let json = std::env::var("SLACK_MCP_LOG_FORMAT").as_deref() == Ok("json");
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).event_format(log::Lines { json }).init();
    let cli = Cli::parse();
    let code = match cli.command {
        Some(Cmd::Auth(args)) => auth::run(args).await,
        Some(Cmd::Watch(args)) => watch::run(args).await,
        Some(Cmd::Channels(args)) => channels::run(args).await,
        Some(Cmd::Mcp) | None => mcp::serve().await,
    };
    std::process::exit(code);
}
