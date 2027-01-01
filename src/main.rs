//! A bot that posts the emails of mailboxes in Runelink forums. It signs in to
//! a host as a normal user, and only reads the mailboxes.

mod control;
mod credentials;
mod discovery;
mod help;
mod host;
mod html;
mod imap;
mod index;
mod login;
mod mailbox;
mod markdown;
mod microsoft;
#[cfg(test)]
mod mock;
mod parse;
mod post;
mod sender;
mod settings;
mod status;
mod sync;

use clap::{Parser, Subcommand};
use log::LevelFilter;

use crate::{control::Control, credentials::Credentials, login::LoginArgs};

/// Posts the emails of mailboxes in Runelink. Without a command, this runs the
/// bot
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign the bot in to Runelink, or log in to a mailbox
    Login(LoginArgs),
}

#[tokio::main]
async fn main() {
    let command = Cli::parse().command;
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    );
    if matches!(&command, Some(Command::Login(args)) if args.address.is_some())
    {
        // It logs an error for each certificate of another name, which are
        // common when looking for a mail server
        logger.filter_module("rustls_platform_verifier", LevelFilter::Off);
    }
    logger.init();
    // Libraries log passwords and emails at the trace level
    log::set_max_level(log::max_level().min(LevelFilter::Debug));
    let result = match command {
        None => run().await,
        Some(Command::Login(args)) => login::log_in(args).await,
    };
    if let Err(error) = &result {
        eprintln!("{error}");
    }
    // Returning would wait for DNS lookups that were given up
    std::process::exit(result.is_err().into());
}

async fn run() -> Result<(), String> {
    let credentials = Credentials::find()?;
    let account = credentials.bot()?.ok_or_else(|| {
        format!(
            "{credentials} doesn't say who the bot is. Run `runelink-email-bot \
             login` first"
        )
    })?;
    match Control::new(account, credentials).run().await {}
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn flags_make_sense() {
        Cli::command().debug_assert();
        let parses = |args: &str| {
            let args = ["bot", "login"].into_iter().chain(args.split(' '));
            Cli::try_parse_from(args).is_ok()
        };
        assert!(parses("a@b.c --imap-server b.c:993 --password-stdin"));
        assert!(parses("--server a@b.c --token-stdin"));
        assert!(parses("a@b.c --microsoft --username d@b.c"));
        assert!(!parses("a@b.c --token-stdin"));
        assert!(!parses("--password-stdin"));
        assert!(!parses("a@b.c --microsoft --password-stdin"));
        assert!(!parses("a@b.c --microsoft --imap-server b.c"));
        // Flags of a mailbox and of the bot don't mix
        for flag in [
            "--password-stdin",
            "--username a",
            "--imap-server b.c",
            "--microsoft",
        ] {
            assert!(!parses(&format!("--server a@b.c {flag}")));
        }
    }
}
