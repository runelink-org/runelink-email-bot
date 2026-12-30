//! A bot that posts the emails of mailboxes in Runelink forums. It signs in to
//! a host as a normal user, and only reads the mailboxes.

mod config;
mod host;
mod html;
mod imap;
mod index;
mod mailbox;
mod markdown;
mod parse;
mod post;
mod sender;
mod sync;

use std::{path::PathBuf, process::ExitCode};

use tokio::task::JoinSet;

use mailbox::Syncer;

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    )
    .init();
    // Libraries log passwords and emails at the trace level
    log::set_max_level(log::max_level().min(log::LevelFilter::Debug));
    let path = std::env::args_os()
        .nth(1)
        .map_or("config.toml".into(), PathBuf::from);
    let config = match config::read(&path) {
        Ok(config) => config,
        Err(error) => {
            log::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let mut syncers = JoinSet::new();
    for mailbox in config.mailboxes {
        let mut syncer = Syncer::new(config.account.clone(), mailbox);
        syncers.spawn(async move { syncer.run().await });
    }
    // They only end by panicking, after which the bot has to start again
    syncers.join_next().await;
    ExitCode::FAILURE
}
