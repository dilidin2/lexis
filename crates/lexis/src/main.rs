//! Headless entry point of the Lexis bot.
//!
//! Port of `src/index.ts`. Loads config, authenticates the broadcaster (and
//! optionally a separate bot account), wires the components together,
//! connects EventSub, and runs until SIGINT/SIGTERM.
//!
//! The TS `main().catch(...)` `[FATAL]` handler covers unhandled promise
//! rejections; the Rust equivalent failure paths (auth failure, missing
//! config) already log `[ERROR]` and exit(1) where they occur.

use std::sync::Arc;

use lexis_core::auth::{load_tokens, AccountType, TokenData};
use lexis_core::autonomy::AutonomyManager;
use lexis_core::chat_activity::ChatActivityBuffer;
use lexis_core::command::CommandHandler;
use lexis_core::config::load_config;
use lexis_core::eventsub::{ChatMessageEvent, EventSubWebSocket};
use lexis_core::helix::HelixClient;
use lexis_core::llm::LlmClient;
use lexis_core::logger::Logger;
use lexis_core::memory_long_term::LongTermMemory;
use lexis_core::memory_short_term::ShortTermMemory;

/// JS `ensureBroadcasterAuth` (`src/index.ts:25`), now backed by the shared
/// twitch-auth store. Token lives in the fleet store; on first run the
/// Device Code Flow bootstraps it automatically (standalone-friendly).
async fn ensure_broadcaster_auth() -> TokenData {
    println!("[INFO] Checking broadcaster authentication...");

    // ensure_login bootstraps with a Device Code Flow when no token exists,
    // so a standalone binary works with no hub and no CLI installed.
    if let Err(e) = twitch_auth::ensure_login_async(twitch_auth::Account::Broadcaster).await {
        eprintln!("[ERROR] Broadcaster authentication failed: {e}");
        std::process::exit(1);
    }

    match load_tokens(AccountType::Broadcaster) {
        Some(tokens) => {
            println!("[INFO] Broadcaster authenticated as {}", tokens.user_login);
            tokens
        }
        None => {
            eprintln!("[ERROR] Broadcaster token missing after validation");
            std::process::exit(1);
        }
    }
}

/// JS `ensureBotAuth` (`src/index.ts:69`), now backed by the shared
/// twitch-auth store. On first run the Device Code Flow bootstraps it.
async fn ensure_bot_auth() -> TokenData {
    println!("[INFO] Checking bot account authentication...");

    if let Err(e) = twitch_auth::ensure_login_async(twitch_auth::Account::Bot).await {
        eprintln!("[ERROR] Bot account authentication failed: {e}");
        std::process::exit(1);
    }

    match load_tokens(AccountType::Bot) {
        Some(tokens) => {
            println!("[INFO] Bot account authenticated as {}", tokens.user_login);
            tokens
        }
        None => {
            eprintln!("[ERROR] Bot token missing after validation");
            std::process::exit(1);
        }
    }
}

/// JS `setupGracefulShutdown`'s `shutdown` (`src/index.ts:118`).
async fn shutdown(
    signal: &str,
    autonomy: &AutonomyManager,
    command_handler: &CommandHandler,
    short_term: &tokio::sync::Mutex<ShortTermMemory>,
    websocket: &mut EventSubWebSocket,
) {
    println!("\n[INFO] Received {signal}, shutting down gracefully...");
    autonomy.stop();
    command_handler.flush().await;
    // The rolling memory belongs to this session: empty it on shutdown so
    // the next start begins clean instead of with the previous session's
    // conversation.
    short_term.lock().await.clear();
    println!("[INFO] Short-term memory cleared");
    websocket.disconnect();
    std::process::exit(0);
}

/// What the CLI arguments ask for.
#[derive(Debug, PartialEq)]
enum Cli {
    /// Run the bot; the bool is the separate-bot-account mode (--bot).
    Run(bool),
    /// Print usage and exit 0.
    Help,
    /// Print the version and exit 0.
    Version,
    /// Unrecognized argument: usage error (exit 2).
    Unknown(String),
}

/// Parse CLI args. The TS original only looked for `--bot` and silently
/// ignored everything else, so `lexis --version` booted the bot. Unknown
/// args are now a usage error instead; `--help`/`--version` answer.
fn parse_cli_args(args: &[String]) -> Cli {
    let mut bot_mode = false;
    for arg in args {
        match arg.as_str() {
            "--bot" => bot_mode = true,
            "-h" | "--help" => return Cli::Help,
            "-V" | "--version" => return Cli::Version,
            other => return Cli::Unknown(other.to_string()),
        }
    }
    Cli::Run(bot_mode)
}

#[cfg(test)]
mod tests {
    use super::{parse_cli_args, Cli};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_args_runs_broadcaster_mode() {
        assert_eq!(parse_cli_args(&args(&[])), Cli::Run(false));
    }

    #[test]
    fn bot_flag_selects_bot_mode() {
        assert_eq!(parse_cli_args(&args(&["--bot"])), Cli::Run(true));
    }

    #[test]
    fn help_and_version_are_answered_not_run() {
        assert_eq!(parse_cli_args(&args(&["--help"])), Cli::Help);
        assert_eq!(parse_cli_args(&args(&["-h"])), Cli::Help);
        assert_eq!(parse_cli_args(&args(&["--version"])), Cli::Version);
        assert_eq!(parse_cli_args(&args(&["-V"])), Cli::Version);
    }

    #[test]
    fn unknown_args_are_usage_errors() {
        assert_eq!(parse_cli_args(&args(&["--versionn"])), Cli::Unknown("--versionn".into()));
        assert_eq!(parse_cli_args(&args(&["--bot", "oops"])), Cli::Unknown("oops".into()));
    }
}

#[tokio::main]
async fn main() {
    // Parse arguments before anything boots: unknown args used to be
    // silently ignored, so `lexis --version` started the bot.
    let cli = parse_cli_args(&std::env::args().skip(1).collect::<Vec<_>>());
    let bot_mode = match cli {
        Cli::Run(bot_mode) => bot_mode,
        Cli::Help => {
            println!("usage: lexis [--bot]");
            println!();
            println!("Options:");
            println!("      --bot        run with the separate bot Twitch account");
            println!("  -h, --help       print this help");
            println!("  -V, --version    print the version");
            std::process::exit(0);
        }
        Cli::Version => {
            println!("lexis {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Cli::Unknown(arg) => {
            eprintln!("lexis: unrecognized argument '{arg}'");
            eprintln!("usage: lexis [--bot]  (try: lexis --help)");
            std::process::exit(2);
        }
    };

    // JS banner (`src/index.ts:131`).
    println!("╔══════════════════════════════════════════════════════════╗");
    println!("║                    LEXIS BOT                            ║");
    println!("║         AI-Powered Twitch Chat Companion                ║");
    println!("╚══════════════════════════════════════════════════════════╝\n");

    // (bot_mode was resolved by parse_cli_args before the banner.)
    println!(
        "[INFO] Bot mode: {}",
        if bot_mode {
            "separate bot account"
        } else {
            "broadcaster account"
        }
    );

    // Load config.
    let mut config = load_config();
    println!(
        "[INFO] Config loaded: model={}, prompt={}",
        config.llm.model, config.bot.system_prompt_file
    );

    // Authenticate broadcaster.
    let broadcaster_tokens = ensure_broadcaster_auth().await;

    // Use broadcaster user ID as channel user ID (deduced from token).
    config.twitch.channel_user_id = broadcaster_tokens.user_id.clone();
    println!("[INFO] Channel user ID: {}", config.twitch.channel_user_id);

    // Authenticate bot account or use broadcaster.
    let bot_tokens: TokenData = if bot_mode {
        ensure_bot_auth().await
    } else {
        println!("[INFO] Using broadcaster account for bot operations");
        broadcaster_tokens.clone()
    };

    // Initialize components.
    let logger = Logger::new();
    let llm = LlmClient::new(config.llm.clone(), logger.clone()).with_bus(
        lexis_core::peerbus::PeerBus::start(&config.peerbus, "lexis", env!("CARGO_PKG_VERSION")),
    );
    let short_term_memory = Arc::new(tokio::sync::Mutex::new(ShortTermMemory::new(
        &config.bot,
        &logger,
    )));
    let long_term_memory = Arc::new(tokio::sync::Mutex::new(LongTermMemory::new(
        llm.clone(),
        &logger,
    )));
    // One HelixClient holds both accounts so token refreshes happen in
    // exactly one place.
    let helix = Arc::new(tokio::sync::Mutex::new(HelixClient::new(
        broadcaster_tokens,
        Some(bot_tokens.clone()),
    )));
    let command_handler = Arc::new(CommandHandler::new(
        config.clone(),
        llm.clone(),
        short_term_memory.clone(),
        long_term_memory.clone(),
        helix.clone(),
    ));

    // Rolling buffer of live chat messages (all of them, not just the ones
    // the bot answered) so autonomy can react to the current conversation.
    let chat_activity = Arc::new(ChatActivityBuffer::new());

    // Setup autonomy (periodic self-initiated participation in chat).
    let autonomy = Arc::new(AutonomyManager::new(
        config.clone(),
        llm.clone(),
        short_term_memory.clone(),
        long_term_memory.clone(),
        helix.clone(),
        chat_activity.clone(),
        command_handler.clone(),
    ));
    autonomy.start();

    // Setup EventSub WebSocket (sharing the same HelixClient so token
    // refreshes happen in exactly one place).
    let mut websocket =
        EventSubWebSocket::new(config.twitch.channel_user_id.clone(), helix.clone());
    {
        let chat_activity = chat_activity.clone();
        let command_handler = command_handler.clone();
        websocket.set_on_message_callback(move |event: ChatMessageEvent| {
            chat_activity.add(&event.chatter_user_login, &event.message_text);
            command_handler.handle_event(&event);
        });
    }

    // Setup graceful shutdown. Register the signal handlers before
    // connecting (TS `setupGracefulShutdown` runs before `connect()`).
    let sigint = tokio::signal::ctrl_c();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to register SIGTERM handler");

    // Connect.
    websocket.connect();

    println!("\n[INFO] Lexis bot is running!");
    println!("[INFO] Channel: {}", config.twitch.channel_user_id);
    println!("[INFO] Bot account: {}", bot_tokens.user_login);
    println!("[INFO] Command: {}", config.bot.command_prefix);

    tokio::select! {
        _ = sigint => {
            shutdown("SIGINT", &autonomy, &command_handler, &short_term_memory, &mut websocket).await;
        }
        _ = sigterm.recv() => {
            shutdown("SIGTERM", &autonomy, &command_handler, &short_term_memory, &mut websocket).await;
        }
    }
}
