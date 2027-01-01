//! A bot that posts the emails of mailboxes in Runelink forums. It signs in to
//! a host as a normal user, and only reads the mailboxes.

mod control;
mod credentials;
mod help;
mod host;
mod html;
mod imap;
mod index;
mod login;
mod mailbox;
mod markdown;
mod parse;
mod post;
mod sender;
mod settings;
mod status;
mod sync;

use std::process::ExitCode;

use crate::{control::Control, credentials::Credentials};

const USAGE: &str = "\
Usage: runelink-email-bot                  Run the bot
       runelink-email-bot login            Sign the bot in to Runelink
       runelink-email-bot login <address>  Sign in to a mailbox";

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    )
    .init();
    // Libraries log passwords and emails at the trace level
    log::set_max_level(log::max_level().min(log::LevelFilter::Debug));
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(|arg| &**arg).collect::<Vec<_>>();
    let result = match args[..] {
        [] => run().await,
        ["login"] => login::log_in_bot().await,
        ["login", address] => login::log_in_mailbox(address).await,
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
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
